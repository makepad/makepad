//! The GPU renderer: shaders + the pass chain that runs them every frame.
//!
//! One frame of progressive rendering, in submission order (every stage is a
//! child of the next so the platform renders them in this order):
//!
//! ```text
//! gbuf    rasterize the scene (jittered projection) → (tri, u, v, depth)
//! trace   one low-discrepancy sample per pixel in the active row set,
//!         starting from the G-buffer hit (pinhole) or a lens-sampled
//!         primary ray (bokeh); accumulates linear sum + count (ping-pong)
//! gather  grouped scenes fold this dispatch's far entries into the tile atlas
//! resolve converts a transient invalid-sample sentinel back to clean sum/N
//! reject  increments a persistent per-pixel NaN/Inf/traversal diagnostic
//! moments running mean/mean² of luminance for variance (ping-pong)
//! guide   (denoise) G-buffer + straight dielectric continuation → (normal, depth)
//! atrous  (denoise) 4 edge-avoiding wavelet passes guided by normal,
//!         depth and the accumulated variance
//! far     sum the reference tiles at the current RGB gains
//! carry   retain traced base light between resolution rungs
//! tonemap add guided far light, then the display transform (`DisplayCurve`) → BGRA8 view
//! window  the widget draws the view target
//! ```
//!
//! Between scene and group-gain uploads the CPU sends draw uniforms and
//! tile rectangles. Rendering needs no image readback.
//!
//! SHADER LAW (bit us for a day): the script shader parser gives unary
//! minus the LOWEST precedence — `-a - b` emits `-(a - b)`. Never write a
//! unary minus followed by more terms; write `(0.0 - a) - b`. A bare `-x`
//! as a whole expression or argument is fine.

use crate::env_map::{EnvironmentFrame, EnvironmentLight};
use crate::pack::{PackedScene, DATA_SHIFT, DATA_W};
use crate::scene::SceneInput;
use crate::sky::{sky_uniforms, SkyUniforms};
use makepad_draw::*;
use std::collections::VecDeque;
use std::sync::Arc;

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw
    use mod.geom

    mod.draw.PtGbuf = mod.std.set_type_default() do #(DrawGbuf::script_shader(vm)){
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.DepthMeshVertex, geom.DepthMeshGeom)
        color_format: @Rgba32F
        alpha_blend: false
        cull_mode: @None
        v_bary: varying(vec4f)
        v_depth: varying(1.0)
        vertex: fn() {
            let view_p = self.view_proj * vec4(self.geom.pos.x, self.geom.pos.y, self.geom.pos.z, 1.0)
            let bias = min(max(self.geom.pos.w, 0.0) * 0.0000001, 0.00005)
            let p = vec4(view_p.x, view_p.y, view_p.z - bias * view_p.w, view_p.w)
            self.v_bary = self.geom.barycentric
            self.v_depth = p.w
            self.vertex_pos = p
        }
        fragment: fn() {
            self.fb0 = vec4(floor(self.v_bary.w + 0.5), self.v_bary.y, self.v_bary.z, self.v_depth)
        }
    }

    mod.draw.PtLightSample = struct {
        base: vec3
        far: vec4

        new: fn(base: vec3) -> Self {
            return self(base: base far: vec4(0.0, 0.0, 0.0, 0.0))
        }
    }
    let PtLightSample = mod.draw.PtLightSample

    // A leaf sheet toward one direction: BSDF value, shading-corrected cosine and sampling
    // density (0: no support).
    mod.draw.PtLeafEval = struct {
        f: vec3
        c: f32
        pb: f32

        new: fn(f: vec3, c: f32, pb: f32) -> Self {
            return self(f: f c: c pb: pb)
        }
    }
    let PtLeafEval = mod.draw.PtLeafEval

    mod.draw.PtAreaSample = struct {
        dir: vec3
        dist: f32
        radiance: vec3
        pdf: f32
        is_delta: f32
        valid: f32
    }
    let PtAreaSample = mod.draw.PtAreaSample

    mod.draw.PtAreaHit = struct {
        index: f32
        t: f32
        radiance: vec3
        pdf: f32
        hit: f32
    }
    let PtAreaHit = mod.draw.PtAreaHit

    mod.draw.PtTrace = mod.std.set_type_default() do #(DrawTrace::script_shader(vm)){
        ..mod.draw.DrawQuad
        draw_call_always: true
        // The float targets hold data (alpha is the sample count): a fragment replaces the texel
        // under it on every backend. Blending, which some backends apply to float targets, would
        // fold each tile into the carried copy beneath it.
        color_format: @Rgba32F
        alpha_blend: false
        tri_tex: texture_2d(float)
        attr_tex: texture_2d(float)
        bvh_tex: texture_2d(float)
        mat_tex: texture_2d(float)
        light_tex: texture_2d(float)
        atlas_tex: texture_2d(float)
        accum_tex: texture_2d(float)
        gbuf_tex: texture_2d(float)
        moment_tex: texture_2d(float)
        rejected_tex: texture_2d(float)
        env_tex: texture_2d(float)
        area_light_tex: texture_2d(float)
        light_tree_tex: texture_2d(float)

        res: uniform(vec2f)
        inv_res: uniform(vec2f)
        // Ray-generation pixel grid of the CURRENT resolution rung: the whole
        // camera frame maps across `1/cam_inv` pixels. Texture addressing
        // stays `inv_res` (the buffers are native-sized; a coarse rung lives
        // in their top-left corner).
        cam_inv: uniform(vec2f)
        tri_inv: uniform(vec2f)
        attr_inv: uniform(vec2f)
        bvh_inv: uniform(vec2f)
        mat_inv: uniform(vec2f)
        light_inv: uniform(vec2f)
        area_light_inv: uniform(vec2f)
        light_tree_inv: uniform(vec2f)
        n_area_lights: uniform(0.0)
        has_distant_lights: uniform(0.0)
        jitter: uniform(vec2f)
        seed: uniform(1.0)
        tile: uniform(vec4f)
        max_steps: uniform(2048.0)
        use_gbuffer: uniform(1.0)
        n_lights: uniform(0.0)
        inv_light_power: uniform(0.0)
        env_grid_dim: uniform(0.0)
        env_min: uniform(vec3f)
        env_inv_extent: uniform(vec3f)
        env_on: uniform(0.0)
        env_inv: uniform(vec2f)
        env_size: uniform(vec2f)
        env_row0: uniform(vec4f)
        env_row1: uniform(vec4f)
        env_row2: uniform(vec4f)
        env_strength: uniform(1.0)
        n_nodes: uniform(0.0)
        max_bounces: uniform(8.0)
        max_diffuse: uniform(4.0)
        max_glossy: uniform(16.0)
        max_transmission: uniform(16.0)
        clamp_direct: uniform(0.0)
        clamp_indirect: uniform(0.0)
        preview_clamp: uniform(0.0)
        shadow_skin: uniform(0.0)
        // Bounds diagonal and its cached square (PackedScene, CPU twin).
        scene_scale: uniform(vec2f)
        // Texture minification: one texel of the atlas, and the world size
        // one pixel of the CURRENT rung subtends (per unit ray length
        // for perspective, scene units for ortho).
        atlas_inv: uniform(vec2f)
        pixel_world: uniform(0.0)
        adaptive_min: uniform(0.0)
        adaptive_thresh: uniform(0.0005)
        cam_pos: uniform(vec3f)
        cam_right: uniform(vec3f)
        cam_up: uniform(vec3f)
        cam_fwd: uniform(vec3f)
        cam_tan: uniform(vec2f)
        ortho: uniform(vec2f)
        reset: uniform(0.0)
        lens: uniform(vec4f)
        sun_dir: uniform(vec4f)
        sun_radiance: uniform(vec4f)
        sun_pdf: uniform(1.0)
        sun_on: uniform(0.0)
        env_sun_prob: uniform(0.0)
        pz_y: uniform(vec4f)
        pz_x: uniform(vec4f)
        pz_yc: uniform(vec4f)
        pz_e: uniform(vec4f)
        pz_f0: uniform(vec4f)
        zenith: uniform(vec4f)
        sun_model: uniform(vec4f)
        world_up: uniform(vec4f)
        star_r0: uniform(vec4f)
        star_r1: uniform(vec4f)
        star_r2: uniform(vec4f)
        sky_strength: uniform(1.0)
        uniform_sky: uniform(0.0)
        debug_mode: uniform(0.0)
        brute: uniform(0.0)
        dbg_b: uniform(-1.0)
        // The medium: box low and density, box high and anisotropy; albedo and whether any
        // triangle is coverage-masked.
        vol_lo: uniform(vec4f)
        vol_hi: uniform(vec4f)
        vol_albedo: uniform(vec4f)

        vertex: fn() {
            let clipped = self.geom.pos * self.rect_size + self.rect_pos
            self.pos = self.geom.pos
            self.world = vec4(clipped.x, clipped.y, self.draw_depth, 1.0)
            return self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
        }

        // ---- integer hashing / low-discrepancy sampling (rng.rs twin) ----
        hash: fn(x_in: u32) -> u32 {
            var x = x_in
            x = x ^ (x >> 16u)
            x = x * 2146121005u
            x = x ^ (x >> 15u)
            x = x * 2221713035u
            x = x ^ (x >> 16u)
            return x
        }
        hash2: fn(a: u32, b: u32) -> u32 {
            return self.hash(a ^ self.hash(b + 2654435769u))
        }
        reverse_bits: fn(x_in: u32) -> u32 {
            var x = x_in
            x = ((x & 1431655765u) << 1u) | ((x >> 1u) & 1431655765u)
            x = ((x & 858993459u) << 2u) | ((x >> 2u) & 858993459u)
            x = ((x & 252645135u) << 4u) | ((x >> 4u) & 252645135u)
            x = ((x & 16711935u) << 8u) | ((x >> 8u) & 16711935u)
            return (x << 16u) | (x >> 16u)
        }
        owen: fn(x_in: u32, sd: u32) -> u32 {
            var x = self.reverse_bits(x_in)
            x = x ^ (x * 1025551850u)
            x = x + sd
            x = x * ((sd >> 16u) | 1u)
            x = x ^ (x * 89287766u)
            x = x ^ (x * 1403136100u)
            return self.reverse_bits(x)
        }
        sobol1: fn(index: u32) -> u32 {
            var v = 2147483648u
            var r = 0u
            var i = index
            for k in 0..32 {
                if i == 0u { break }
                if (i & 1u) != 0u { r = r ^ v }
                i = i >> 1u
                v = v ^ (v >> 1u)
            }
            return r
        }
        sobol2: fn(index: u32, pseed: u32, pair: u32) -> vec2 {
            // Each dimension pair shuffles the index with its own seed (Burley's padding): one
            // shared shuffle makes every pair a function of the same point, so the cross-pair
            // projections collapse onto curves and part of a pixel's error stays frozen for its
            // whole run, unseen by its moments (a flat env-lit board kept 4.4x the noise at 256).
            let idx = self.owen(index, self.hash2(pseed, 1374496523u + pair))
            let sx = self.hash2(pseed, pair * 2u)
            let sy = self.hash2(pseed, pair * 2u + 1u)
            let x = self.owen(self.reverse_bits(idx), sx)
            let y = self.owen(self.sobol1(idx), sy)
            return vec2(f32(x >> 8u), f32(y >> 8u)) * 0.000000059604644775390625
        }
        rand: fn(pseed: u32, index: u32, dim: u32) -> f32 {
            return f32(self.hash2(self.hash2(pseed, index), dim + 7777u) >> 8u) * 0.000000059604644775390625
        }

        // ---- data texture fetch ----
        tx: fn(i: u32, inv: vec2) -> vec2 {
            return (vec2(f32(i & 2047u), f32(i >> 11u)) + vec2(0.5, 0.5)) * inv
        }
        fetch_tri: fn(i: u32) -> vec4 { return self.tri_tex.sample_nearest(self.tx(i, self.tri_inv)) }
        fetch_attr: fn(i: u32) -> vec4 { return self.attr_tex.sample_nearest(self.tx(i, self.attr_inv)) }
        fetch_bvh: fn(i: u32) -> vec4 { return self.bvh_tex.sample_nearest(self.tx(i, self.bvh_inv)) }
        fetch_mat: fn(i: u32) -> vec4 { return self.mat_tex.sample_nearest(self.tx(i, self.mat_inv)) }
        fetch_mat_row: fn(mi: u32, row: u32) -> vec4 { return self.fetch_mat(mi * u32(#(crate::pack::MATERIAL_ROWS as f32)) + row) }
        fetch_light: fn(i: u32) -> vec4 { return self.light_tex.sample_nearest(self.tx(i, self.light_inv)) }
        fetch_area_light: fn(li: u32, row: u32) -> vec4 { return self.area_light_tex.sample_nearest(self.tx(li * 6u + row, self.area_light_inv)) }
        fetch_light_tree: fn(ni: u32, row: u32) -> vec4 { return self.light_tree_tex.sample_nearest(self.tx(ni * 4u + row, self.light_tree_inv)) }

        // ---- coverage and maps (PackedScene twin) ----
        tri_uv: fn(ti: u32, u: f32, v: f32) -> vec2 {
            let a0 = self.fetch_attr(ti * 4u)
            let a1 = self.fetch_attr(ti * 4u + 1u)
            let a2 = self.fetch_attr(ti * 4u + 2u)
            let a3 = self.fetch_attr(ti * 4u + 3u)
            return vec2(a0.w, a1.w) * (1.0 - u - v) + vec2(a2.w, a3.x) * u + vec2(a3.y, a3.z) * v
        }
        // False in a hole of a masked card: every walk treats it as a miss. Fetches in place,
        // without helper calls: the traversal loop's budget counts each call on every step.
        covers: fn(ti: u32, u: f32, v: f32) -> bool {
            let at = ti * 3u
            let mi = u32(self.tri_tex.sample_nearest((vec2(f32(at & 2047u), f32(at >> 11u)) + vec2(0.5, 0.5)) * self.tri_inv).w)
            let row = mi * u32(#(crate::pack::MATERIAL_ROWS as f32))
            let i7 = row + 7u
            let m7 = self.mat_tex.sample_nearest((vec2(f32(i7 & 2047u), f32(i7 >> 11u)) + vec2(0.5, 0.5)) * self.mat_inv)
            if m7.x < 0.0 { return true }
            var alpha = 1.0
            let i3 = row + 3u
            let m3 = self.mat_tex.sample_nearest((vec2(f32(i3 & 2047u), f32(i3 >> 11u)) + vec2(0.5, 0.5)) * self.mat_inv)
            if m3.x > 0.0 {
                let j = ti * 4u
                let k0 = vec2(f32(j & 2047u), f32(j >> 11u))
                let j1 = j + 1u
                let k1 = vec2(f32(j1 & 2047u), f32(j1 >> 11u))
                let j2 = j + 2u
                let k2 = vec2(f32(j2 & 2047u), f32(j2 >> 11u))
                let j3 = j + 3u
                let k3 = vec2(f32(j3 & 2047u), f32(j3 >> 11u))
                let a0 = self.attr_tex.sample_nearest((k0 + vec2(0.5, 0.5)) * self.attr_inv)
                let a1 = self.attr_tex.sample_nearest((k1 + vec2(0.5, 0.5)) * self.attr_inv)
                let a2 = self.attr_tex.sample_nearest((k2 + vec2(0.5, 0.5)) * self.attr_inv)
                let a3 = self.attr_tex.sample_nearest((k3 + vec2(0.5, 0.5)) * self.attr_inv)
                let uv = vec2(a0.w, a1.w) * (1.0 - u - v) + vec2(a2.w, a3.x) * u + vec2(a3.y, a3.z) * v
                alpha = self.atlas_tex.sample_nearest(m3.xy + fract(uv) * m3.zw).w
            }
            return m7.y * alpha >= m7.x
        }
        // (roughness before the lobe floor, metal) after the metallic-roughness map.
        rough_metal: fn(mi: u32, uv: vec2) -> vec2 {
            var rough = self.fetch_mat_row(mi, 0u).w
            var metal = self.fetch_mat_row(mi, 1u).w
            let m6 = self.fetch_mat_row(mi, 6u)
            if m6.x > 0.0 {
                let texel = self.atlas_tex.sample_nearest(m6.xy + fract(uv) * m6.zw)
                rough = rough * texel.y
                metal = metal * texel.z
            }
            let rough_map = self.fetch_mat_row(mi, 15u)
            if rough_map.x > 0.0 {
                rough = rough * self.atlas_tex.sample_nearest(rough_map.xy + fract(uv) * rough_map.zw).y
            }
            return vec2(clamp(rough, 0.0, 1.0), clamp(metal, 0.0, 1.0))
        }
        // xyz the normal map's shading normal, w 0 where it does not apply.
        mapped_normal: fn(ti: u32, mi: u32, uv: vec2, ng: vec3, ns: vec3, view: vec3) -> vec4 {
            let none = vec4(0.0, 0.0, 0.0, 0.0)
            let m5 = self.fetch_mat_row(mi, 5u)
            let scale = self.fetch_mat_row(mi, 7u).z
            if m5.x <= 0.0 || scale == 0.0 { return none }
            let t0 = self.fetch_tri(ti * 3u)
            let e1 = self.fetch_tri(ti * 3u + 1u).xyz - t0.xyz
            let e2 = self.fetch_tri(ti * 3u + 2u).xyz - t0.xyz
            let a0 = self.fetch_attr(ti * 4u)
            let a1 = self.fetch_attr(ti * 4u + 1u)
            let a2 = self.fetch_attr(ti * 4u + 2u)
            let a3 = self.fetch_attr(ti * 4u + 3u)
            let d1 = vec2(a2.w - a0.w, a3.x - a1.w)
            let d2 = vec2(a3.y - a0.w, a3.z - a1.w)
            let det = d1.x * d2.y - d1.y * d2.x
            if abs(det) <= 0.00000001 { return none }
            let side = if det > 0.0 { 1.0 } else { -1.0 }
            let tangent = (e1 * d2.y - e2 * d1.y) * side
            let bitangent = (e2 * d1.x - e1 * d2.x) * side
            var t = tangent - ns * dot(ns, tangent)
            if dot(t, t) <= 0.000000000001 * dot(tangent, tangent) { return none }
            t = normalize(t)
            var b = self.cross3(ns, t)
            let h = dot(b, bitangent)
            if h * h <= 0.000000000001 * dot(bitangent, bitangent) { return none }
            if h <= 0.0 { b = -b }
            let texel = self.atlas_tex.sample_nearest(m5.xy + fract(uv) * m5.zw)
            let q = vec3(2.0 * texel.x - 1.0, 2.0 * texel.y - 1.0, 2.0 * texel.z - 1.0)
            var m = t * (q.x * scale) + b * (q.y * scale) + ns * q.z
            if dot(m, m) <= 0.000000000001 { return none }
            m = normalize(m)
            if dot(m, ng) < 0.05 || dot(m, view) <= 0.0 { return none }
            return vec4(m, 1.0)
        }

        hit_tie_eps: fn(t: f32) -> f32 {
            return self.scene_scale.x * 0.00001 + abs(t) * 0.000002
        }

        // ---- BVH4 traversal with Woop watertight triangle tests ----
        // `block` (min, max): a shadow ray ends at the first front-facing certain blocker (an
        // opaque triangle, packed with a negative coplanar code) met inside that range and inside
        // the triangle by a margin m, returning tri -3. A later hop's origin sits up to 32 ray
        // errors aside, which moves the hit by that over the cosine: m covers it, along the ray and
        // across the triangle (tested times the cosine: in the plane, never). (1, -1) turns it off.
        trace: fn(ro: vec3, rd_in: vec3, tmax: f32, any_hit: f32, tmin: f32, skip: f32, block: vec2) -> vec4 {
            var safe_rd = rd_in
            if abs(safe_rd.x) < 0.000000001 { safe_rd.x = if safe_rd.x < 0.0 { -0.000000001 } else { 0.000000001 } }
            if abs(safe_rd.y) < 0.000000001 { safe_rd.y = if safe_rd.y < 0.0 { -0.000000001 } else { 0.000000001 } }
            if abs(safe_rd.z) < 0.000000001 { safe_rd.z = if safe_rd.z < 0.0 { -0.000000001 } else { 0.000000001 } }
            let inv = vec3(1.0, 1.0, 1.0) / safe_rd
            let adx = abs(rd_in.x)
            let ady = abs(rd_in.y)
            let adz = abs(rd_in.z)
            var mx = vec3(1.0, 0.0, 0.0)
            var my = vec3(0.0, 1.0, 0.0)
            var mz = vec3(0.0, 0.0, 1.0)
            if adz >= adx && adz >= ady {
                mx = vec3(1.0, 0.0, 0.0)
            } else if adx >= ady {
                mx = vec3(0.0, 1.0, 0.0)
                my = vec3(0.0, 0.0, 1.0)
                mz = vec3(1.0, 0.0, 0.0)
            } else {
                mx = vec3(0.0, 0.0, 1.0)
                my = vec3(1.0, 0.0, 0.0)
                mz = vec3(0.0, 1.0, 0.0)
            }
            let dz = dot(rd_in, mz)
            let sx = dot(rd_in, mx) / dz
            let sy = dot(rd_in, my) / dz
            let sz = 1.0 / dz
            var hit = vec4(tmax, -1.0, 0.0, 0.0)
            var hit_orig = 16777216u
            var hit_front = 0.0
            var hit_priority = 0u
            var hit_group = 0u
            var i = 0u
            let nn = u32(self.n_nodes)
            let ms = u32(self.max_steps)
            var steps = 0u
            loop {
                if i >= nn || steps >= ms { break }
                steps = steps + 1u
                let n0 = self.fetch_bvh(i * 2u)
                let n1 = self.fetch_bvh(i * 2u + 1u)
                let t0x = (n0.x - ro.x) * inv.x
                let t1x = (n1.x - ro.x) * inv.x
                let t0y = (n0.y - ro.y) * inv.y
                let t1y = (n1.y - ro.y) * inv.y
                let t0z = (n0.z - ro.z) * inv.z
                let t1z = (n1.z - ro.z) * inv.z
                let near = max(max(min(t0x, t1x), min(t0y, t1y)), max(min(t0z, t1z), tmin))
                var hit_limit = hit.x
                if any_hit < 0.5 && hit.y >= 0.0 && hit_group > 0u {
                    hit_limit = min(tmax, hit.x + self.hit_tie_eps(hit.x))
                }
                var far = min(min(max(t0x, t1x), max(t0y, t1y)), min(max(t0z, t1z), hit_limit))
                if far >= 0.0 { far = far * 1.00000072 }
                if near <= far {
                    if n0.w < 0.0 {
                        let first = u32(n1.w)
                        let count = min(u32(0.0 - n0.w), 8u)
                        for k in 0..count {
                            let ti = first + k
                            var do_tri = 1.0
                            if skip >= 0.0 && f32(ti) == skip { do_tri = 0.0 }
                            if do_tri > 0.5 {
                            let ta = self.fetch_tri(ti * 3u)
                            let tb = self.fetch_tri(ti * 3u + 1u)
                            let tc = self.fetch_tri(ti * 3u + 2u)
                            let va = ta.xyz - ro
                            let vb = tb.xyz - ro
                            let vc = tc.xyz - ro
                            let az = dot(va, mz)
                            let bz = dot(vb, mz)
                            let cz = dot(vc, mz)
                            let ax = dot(va, mx) - sx * az
                            let ay = dot(va, my) - sy * az
                            let bx = dot(vb, mx) - sx * bz
                            let by = dot(vb, my) - sy * bz
                            let cx = dot(vc, mx) - sx * cz
                            let cy = dot(vc, my) - sy * cz
                            let u = cx * by - cy * bx
                            let v = ax * cy - ay * cx
                            let w = bx * ay - by * ax
                            var valid = 1.0
                            if (u < 0.0 || v < 0.0 || w < 0.0) && (u > 0.0 || v > 0.0 || w > 0.0) { valid = 0.0 }
                            let det = u + v + w
                            if det == 0.0 { valid = 0.0 }
                            if valid > 0.5 {
                                let t = (u * sz * az + v * sz * bz + w * sz * cz) / det
                                if self.vol_albedo.w > 0.5 && t > tmin && t <= tmax && !self.covers(ti, v / det, w / det) { continue }
                                let orig = u32(tb.w)
                                var cand_front = 0.0
                                if det * sz > 0.0 { cand_front = 1.0 }
                                let code = self.fetch_attr(ti * 4u + 3u).w
                                if code < 0.0 && cand_front > 0.5 && t > tmin && t >= block.x && t <= block.y {
                                    let cr = self.cross3(tb.xyz - ta.xyz, tc.xyz - ta.xyz)
                                    let c = abs(dot(cr, rd_in))
                                    let e = 32.0 * max(self.ray_error(ro), self.ray_error(ro + rd_in * t))
                                    let ea = e * length(cr)
                                    if (t - block.x) * c >= ea && (block.y - t) * c >= ea && u / det * c > e * length(tb.xyz - tc.xyz) && v / det * c > e * length(tc.xyz - ta.xyz) && w / det * c > e * length(ta.xyz - tb.xyz) {
                                        return vec4(t, -3.0, 0.0, 0.0)
                                    }
                                }
                                let coplanar = if code < 0.0 { -1.0 - code } else { code }
                                let priority = u32(modf(coplanar, 4096.0))
                                let group = u32(floor(coplanar / 4096.0))
                                var take = 0.0
                                if hit.y < 0.0 {
                                    take = 1.0
                                } else {
                                    let prioritized = group > 0u && group == hit_group
                                    let tied = abs(t - hit.x) <= self.hit_tie_eps(max(t, hit.x))
                                    if prioritized && tied {
                                        // Facing outranks priority inside a
                                        // coplanar tie (CPU twin agrees):
                                        // the exposed side of a stacked
                                        // assembly is the one facing the ray.
                                        if cand_front != hit_front {
                                            take = cand_front
                                        } else if priority > hit_priority {
                                            take = 1.0
                                        } else if priority == hit_priority {
                                            if t < hit.x || (t == hit.x && orig < hit_orig) { take = 1.0 }
                                        }
                                    } else if t < hit.x || (t == hit.x && orig < hit_orig) {
                                        take = 1.0
                                    }
                                }
                                if t > tmin && t <= tmax && take > 0.5 {
                                    hit = vec4(t, f32(ti), v / det, w / det)
                                    hit_orig = orig
                                    hit_front = cand_front
                                    hit_priority = priority
                                    hit_group = group
                                    if any_hit > 0.5 { return hit }
                                }
                            }
                            }
                        }
                    }
                    i = i + 1u
                } else {
                    i = if n0.w < 0.0 { i + 1u } else { u32(n1.w) }
                }
            }
            if i < nn { return vec4(hit.x, -2.0, hit.z, hit.w) }
            return hit
        }

        // ---- the sky (sky.rs twin) ----
        sky: fn(v_in: vec3) -> vec3 {
            if self.uniform_sky > 0.0 {
                return vec3(self.uniform_sky, self.uniform_sky, self.uniform_sky)
            }
            if self.sky_strength <= 0.0 { return vec3(0.0, 0.0, 0.0) }
            let v = normalize(v_in)
            let up = self.world_up.xyz
            let altitude = dot(v, up)
            let ct = max(altitude, 0.01)
            let cg = clamp(dot(v, self.sun_model.xyz), -1.0, 1.0)
            let g = acos(cg)
            let cg2 = cg * cg
            let fy = (1.0 + self.pz_y.x * exp(self.pz_y.y / ct))
                * (1.0 + self.pz_y.z * exp(self.pz_y.w * g) + self.pz_e.x * cg2)
            let fx = (1.0 + self.pz_x.x * exp(self.pz_x.y / ct))
                * (1.0 + self.pz_x.z * exp(self.pz_x.w * g) + self.pz_e.y * cg2)
            let fc = (1.0 + self.pz_yc.x * exp(self.pz_yc.y / ct))
                * (1.0 + self.pz_yc.z * exp(self.pz_yc.w * g) + self.pz_e.z * cg2)
            let yl = self.zenith.x * fy * self.pz_f0.x
            let xc = self.zenith.y * fx * self.pz_f0.y
            let yc = max(self.zenith.z * fc * self.pz_f0.z, 0.0001)
            var yt = max(yl * self.sun_model.w, 0.0)
            yt = yt / (1.0 + yt)
            let bx = xc * (yt / yc)
            let bz = (1.0 - xc - yc) * (yt / yc)
            let r = max(3.2406 * bx - 1.5372 * yt - 0.4986 * bz, 0.0)
            let gr = max((0.0 - 0.9689) * bx + 1.8758 * yt + 0.0415 * bz, 0.0)
            let b = max(0.0557 * bx - 0.204 * yt + 1.057 * bz, 0.0)
            let m = max(max(r, gr), max(b, 1.0))
            var day = pow(vec3(r / m, gr / m, b / m), vec3(0.4545454, 0.4545454, 0.4545454))
            day = day * mix(1.0, 0.35, clamp((0.0 - altitude) * 3.0, 0.0, 1.0))

            let sun_t = self.sun_dir.xyz
            let gt = acos(clamp(dot(v, sun_t), -1.0, 1.0))
            let sun_height = dot(sun_t, up)
            let abss = exp(vec3(0.39, 0.57, 1.0)
                * ((0.0 - 0.485) / pow(max(sun_height + 0.033, 0.012), 0.75))) * 2.0
            let mie_d = clamp(1.0 - pow(gt * 0.55, 0.1), 0.0, 1.0)
            let mie = mie_d * mie_d * (3.0 - 2.0 * mie_d) * 1.4
            day = day + abss * mie
                * clamp((altitude + 0.033) * 90.0 + 0.5, 0.0, 1.0)

            let nb = self.zenith.w
            let nsky = mix(
                vec3(0.010, 0.012, 0.020),
                vec3(0.002, 0.003, 0.006),
                clamp(altitude * 1.4, 0.0, 1.0)
            )
            var result = mix(day, nsky, nb)
            let sd = vec3(
                dot(self.star_r0.xyz, v),
                dot(self.star_r1.xyz, v),
                dot(self.star_r2.xyz, v)
            )
            let su = atan2(sd.z, sd.x) * 0.15915494 + 0.5
            let sv = 0.5 - asin(clamp(sd.y, -1.0, 1.0)) * 0.31830989
            let fade = nb * clamp(altitude * 6.0 + 0.1, 0.0, 1.0)
            let suv = vec2(su * 1600.0, sv * 800.0)
            let sh = fract(sin(dot(floor(suv), vec2(127.1, 311.7))) * 43758.5453)
            let spark = step(0.995, sh)
                * pow(clamp(1.0 - length(fract(suv) - vec2(0.5, 0.5)) * 2.0, 0.0, 1.0), 3.0)
                * (0.3 + 0.7 * fract(sh * 57.31))
            let suv2 = vec2(su * 400.0, sv * 200.0)
            let sh2 = fract(sin(dot(floor(suv2), vec2(269.5, 183.3))) * 43758.5453)
            let spark2 = step(0.992, sh2)
                * pow(clamp(1.0 - length(fract(suv2) - vec2(0.5, 0.5)) * 2.4, 0.0, 1.0), 4.0)
                * (0.5 + 0.5 * fract(sh2 * 43.7))
            result = result + (vec3(0.85, 0.9, 1.0) * spark
                + vec3(1.0, 0.97, 0.9) * spark2) * fade
            return result * self.sky_strength
        }

        visible_sun: fn(v_in: vec3) -> vec3 {
            if self.env_on > 0.5 || self.uniform_sky > 0.0 || self.sky_strength <= 0.0 {
                return vec3(0.0, 0.0, 0.0)
            }
            let v = normalize(v_in)
            let altitude = dot(v, self.world_up.xyz)
            let gt = acos(clamp(dot(v, self.sun_dir.xyz), -1.0, 1.0))
            let absorption = exp(vec3(0.39, 0.57, 1.0)
                * ((0.0 - 0.485) / pow(max(altitude + 0.033, 0.02), 0.75))) * 2.0
            let limb = 1.0 - smoothstep(0.048, 0.055, gt)
            return absorption * (limb * 20.0)
                * clamp((altitude + 0.033) * 90.0 + 0.5, 0.0, 1.0)
                * self.sky_strength
        }

        // ---- Principled multi-layer BSDF + anisotropic GGX VNDF + rough dielectric + SSS ----
        // cross as written: the backend builtin may fuse its products, the CPU twin does not
        cross3: fn(a: vec3, b: vec3) -> vec3 {
            return vec3(a.y * b.z - a.z * b.y, a.z * b.x - a.x * b.z, a.x * b.y - a.y * b.x)
        }
        frame_tangent: fn(n: vec3, rot: f32) -> vec3 {
            let sgn = if n.z >= 0.0 { 1.0 } else { -1.0 }
            let a = (0.0 - 1.0) / (sgn + n.z)
            let b = n.x * n.y * a
            let t0 = vec3(1.0 + sgn * n.x * n.x * a, sgn * b, (0.0 - sgn) * n.x)
            let b0 = vec3(b, sgn + n.y * n.y * a, 0.0 - n.y)
            if abs(rot) > 0.000001 {
                let ang = rot * 6.28318530718
                return t0 * cos(ang) + b0 * sin(ang)
            }
            return t0
        }
        to_world: fn(n: vec3, l: vec3) -> vec3 {
            let sgn = if n.z >= 0.0 { 1.0 } else { -1.0 }
            let a = (0.0 - 1.0) / (sgn + n.z)
            let b = n.x * n.y * a
            let t = vec3(1.0 + sgn * n.x * n.x * a, sgn * b, (0.0 - sgn) * n.x)
            let bt = vec3(b, sgn + n.y * n.y * a, 0.0 - n.y)
            return t * l.x + bt * l.y + n * l.z
        }
        to_local_rot: fn(n: vec3, t: vec3, w: vec3) -> vec3 {
            let bt = self.cross3(n, t)
            return vec3(dot(w, t), dot(w, bt), dot(w, n))
        }
        to_world_rot: fn(n: vec3, t: vec3, l: vec3) -> vec3 {
            let bt = self.cross3(n, t)
            return t * l.x + bt * l.y + n * l.z
        }
        sample_cos: fn(n: vec3, r: vec2) -> vec3 {
            let rr = sqrt(r.x)
            let phi = 6.28318530718 * r.y
            return self.to_world(n, vec3(rr * cos(phi), rr * sin(phi), sqrt(max(1.0 - r.x, 0.0))))
        }
        aniso_alphas: fn(rough: f32, aniso: f32, min_r: f32) -> vec2 {
            let r = clamp(rough, min_r, 1.0)
            let r2 = max(r * r, 0.0009)
            let an = clamp(aniso, 0.0, 0.99)
            if an <= 0.0 { return vec2(r2, r2) }
            let aspect = sqrt(1.0 - 0.9 * an)
            return vec2(clamp(r2 / aspect, 0.0009, 1.0), clamp(r2 * aspect, 0.0009, 1.0))
        }
        ggx_d_aniso: fn(h: vec3, ax: f32, ay: f32) -> f32 {
            if h.z <= 0.0 { return 0.0 }
            let hx = h.x / ax
            let hy = h.y / ay
            let d = hx * hx + hy * hy + h.z * h.z
            return 1.0 / max(3.14159265 * ax * ay * d * d, 0.000000000001)
        }
        ggx_g1: fn(w: vec3, ax: f32, ay: f32) -> f32 {
            let az = abs(w.z)
            if az <= 0.000001 { return 0.0 }
            let tx = ax * w.x
            let ty = ay * w.y
            return 2.0 * az / max(az + sqrt(tx * tx + ty * ty + az * az), 0.000001)
        }
        ggx_lambda: fn(w: vec3, ax: f32, ay: f32) -> f32 {
            let az = abs(w.z)
            if az <= 0.000001 { return 1000000.0 }
            let tx = ax * w.x
            let ty = ay * w.y
            return 0.5 * (sqrt(1.0 + (tx * tx + ty * ty) / (az * az)) - 1.0)
        }
        ggx_g2: fn(v: vec3, l: vec3, ax: f32, ay: f32) -> f32 {
            return 1.0 / (1.0 + self.ggx_lambda(v, ax, ay) + self.ggx_lambda(l, ax, ay))
        }
        ggx_vis_aniso: fn(v: vec3, l: vec3, ax: f32, ay: f32) -> f32 {
            let nv = max(abs(v.z), 0.0001)
            let nl = max(abs(l.z), 0.0001)
            let vtx = ax * v.x
            let vty = ay * v.y
            let ltx = ax * l.x
            let lty = ay * l.y
            let gv = nl * sqrt(vtx * vtx + vty * vty + nv * nv)
            let gl = nv * sqrt(ltx * ltx + lty * lty + nl * nl)
            return 0.5 / max(gv + gl, 0.000001)
        }
        sample_ggx_vndf: fn(v_loc: vec3, ax: f32, ay: f32, r: vec2) -> vec3 {
            let vh = normalize(vec3(ax * v_loc.x, ay * v_loc.y, max(v_loc.z, 0.000001)))
            let phi = 6.28318530718 * r.x
            let z = (1.0 - r.y) * (1.0 + vh.z) - vh.z
            let st = sqrt(clamp(1.0 - z * z, 0.0, 1.0))
            let nh = vec3(st * cos(phi), st * sin(phi), z) + vh
            return normalize(vec3(ax * nh.x, ay * nh.y, max(nh.z, 0.0)))
        }
        pdf_ggx_vndf_reflect: fn(v_loc: vec3, h_loc: vec3, ax: f32, ay: f32) -> f32 {
            if v_loc.z <= 0.000001 || h_loc.z <= 0.0 { return 0.0 }
            return self.ggx_g1(v_loc, ax, ay) * self.ggx_d_aniso(h_loc, ax, ay) / (4.0 * v_loc.z)
        }
        fresnel_schlick: fn(f0: vec3, cos_t: f32) -> vec3 {
            let om = clamp(1.0 - cos_t, 0.0, 1.0)
            let om5 = om * om * om * om * om
            return f0 + (vec3(1.0, 1.0, 1.0) - f0) * om5
        }
        fresnel_conductor_f82: fn(f0: vec3, edge_tint: vec3, cos_t: f32) -> vec3 {
            let mu = clamp(cos_t, 0.0, 1.0)
            let one = vec3(1.0, 1.0, 1.0)
            let om = 1.0 - mu
            let om5 = om * om * om * om * om
            let schlick = f0 + (one - f0) * om5
            let f_at_82 = f0 + (one - f0) * 0.46266434
            let a = f_at_82 * (one - edge_tint) * 17.651386
            return clamp(schlick - a * (mu * om5 * om), vec3(0.0, 0.0, 0.0), one)
        }
        charlie_d: fn(nh: f32, rough: f32) -> f32 {
            let r = clamp(rough, 0.07, 1.0)
            let inv_r = 1.0 / r
            let sin2h = max(1.0 - nh * nh, 0.0001)
            return (2.0 + inv_r) * pow(sin2h, 0.5 * inv_r) / 6.28318530718
        }
        sheen_vis: fn(nv: f32, nl: f32) -> f32 {
            return 1.0 / (4.0 * max(nv + nl - nv * nl, 0.0001))
        }
        sheen_albedo: fn(cos_t: f32, rough: f32) -> f32 {
            let r = clamp(rough, 0.07, 1.0)
            let mu = clamp(cos_t, 0.0, 1.0)
            let grazing = pow(1.0 - mu, 1.5 + 2.0 * (1.0 - r))
            return clamp(0.18 * r + 0.72 * grazing, 0.0, 0.95)
        }
        sss_alpha: fn(a: vec3) -> vec3 {
            let c = clamp(a, vec3(0.0, 0.0, 0.0), vec3(0.999, 0.999, 0.999))
            let ex = c * (vec3(0.0 - 5.09406, 0.0 - 5.09406, 0.0 - 5.09406) + c * (vec3(2.61188, 2.61188, 2.61188) - c * 4.31805))
            return clamp(vec3(1.0, 1.0, 1.0) - exp(ex), vec3(0.0, 0.0, 0.0), vec3(0.999, 0.999, 0.999))
        }
        sample_hg: fn(dir: vec3, g_in: f32, r: vec2) -> vec3 {
            let g = clamp(g_in, 0.0 - 0.9, 0.9)
            var ct = 1.0 - 2.0 * r.x
            if abs(g) >= 0.001 {
                let sqr = (1.0 - g * g) / (1.0 - g + 2.0 * g * r.x)
                ct = clamp((1.0 + g * g - sqr * sqr) / (2.0 * g), 0.0 - 1.0, 1.0)
            }
            let st = sqrt(max(1.0 - ct * ct, 0.0))
            let phi = 6.28318530718 * r.y
            return self.to_world(dir, vec3(st * cos(phi), st * sin(phi), ct))
        }
        // The GGX lobe's directional albedo E and Schlick share B, the raster's fit.
        ggx_split_sum: mod.draw.ggx_split_sum
        // Returns (p_coat, p_spec, p_diff, p_sss) summing to 1.0.
        principled_probs: fn(nv: f32, p_base: vec4, p_spec: vec4, p_rough: vec4, p_coat: vec4, p_cs: vec4, p_ss: vec4) -> vec4 {
            let one = vec3(1.0, 1.0, 1.0)
            let nv_c = clamp(nv, 0.0, 1.0)
            let om = 1.0 - nv_c
            let om5 = om * om * om * om * om
            var coat_f = 0.0
            if p_coat.w > 0.0 {
                let fc = (p_cs.y - 1.0) / (p_cs.y + 1.0)
                let f0c = clamp(fc * fc, 0.0, 1.0)
                coat_f = p_coat.w * (f0c + (1.0 - f0c) * om5)
            }
            let under_coat = 1.0 - coat_f
            let fd = (p_rough.z - 1.0) / (p_rough.z + 1.0)
            let f0d = clamp(p_spec.xyz * clamp(fd * fd * 2.0 * p_spec.w, 0.0, 1.0), vec3(0.0, 0.0, 0.0), one)
            let f0_mix = mix(f0d, p_base.xyz, p_base.w)
            let fr = f0_mix + (one - f0_mix) * om5
            let w_spec = under_coat * max(max(fr.x, fr.y), fr.z)
            let kd = p_base.xyz * (1.0 - p_base.w)
            let diff_luma = under_coat * max(max(kd.x, kd.y), kd.z)
            let sss_w = clamp(p_ss.w, 0.0, 1.0)
            let w_sss = diff_luma * sss_w
            let w_diff = diff_luma * (1.0 - sss_w) + p_cs.z * 0.25
            let total = coat_f + w_spec + w_diff + w_sss
            if total <= 0.000001 { return vec4(0.0, 0.5, 0.5, 0.0) }
            let p_c = if p_coat.w > 0.0 { clamp(coat_f / total, 0.05, 0.85) } else { 0.0 }
            let rem = 1.0 - p_c
            let sub_total = w_spec + w_diff + w_sss
            if sub_total <= 0.000001 { return vec4(p_c, 0.5 * rem, 0.5 * rem, 0.0) }
            let p_s3 = if w_sss > 0.0 { clamp(rem * (w_sss / sub_total), 0.05 * rem, 0.90 * rem) } else { 0.0 }
            let rem2 = rem - p_s3
            let refl_total = w_spec + w_diff
            var p_sp = 0.5 * rem2
            if refl_total > 0.000001 {
                if w_diff <= 0.000001 {
                    p_sp = rem2
                } else {
                    p_sp = clamp(rem2 * (w_spec / refl_total), 0.05 * rem2, 0.95 * rem2)
                }
            }
            let p_df = max(rem2 - p_sp, 0.0)
            return vec4(p_c, p_sp, p_df, p_s3)
        }
        principled_eval: fn(v: vec3, l: vec3, p_base: vec4, p_spec: vec4, p_rough: vec4, p_coat: vec4, p_cs: vec4, p_ss: vec4) -> vec3 {
            if v.z <= 0.00001 || l.z <= 0.00001 { return vec3(0.0, 0.0, 0.0) }
            let h_raw = v + l
            if length(h_raw) <= 0.000001 { return vec3(0.0, 0.0, 0.0) }
            let h = normalize(h_raw)
            let nv = max(v.z, 0.0001)
            let nl = max(l.z, 0.0001)
            let nh = max(h.z, 0.0)
            let vh = max(dot(v, h), 0.0)
            let one = vec3(1.0, 1.0, 1.0)
            let ax = p_rough.x
            let ay = p_rough.y
            let r_eff = sqrt(sqrt(ax * ay))
            let d_base = self.ggx_d_aniso(h, ax, ay)
            let vis_base = self.ggx_vis_aniso(v, l, ax, ay)
            let e_ggx = max(self.ggx_split_sum(nv, r_eff).x, 0.05)
            let fd = (p_rough.z - 1.0) / (p_rough.z + 1.0)
            let f0_d = clamp(p_spec.xyz * clamp(fd * fd * 2.0 * p_spec.w, 0.0, 1.0), vec3(0.0, 0.0, 0.0), one)
            let fr_d = self.fresnel_schlick(f0_d, vh)
            let ms_d = one + f0_d * (p_rough.w * (1.0 / e_ggx - 1.0))
            let surf_diff = 1.0 - clamp(p_ss.w, 0.0, 1.0)
            var layered = p_base.xyz * (one - fr_d) * (0.31830988618 * surf_diff) + fr_d * (d_base * vis_base) * ms_d
            if p_base.w > 0.0 {
                let fr_m = self.fresnel_conductor_f82(p_base.xyz, p_spec.xyz, vh)
                let ms_m = one + p_base.xyz * (p_rough.w * (1.0 / e_ggx - 1.0))
                let base_metal = fr_m * (d_base * vis_base) * ms_m
                layered = mix(layered, base_metal, p_base.w)
            }
            if p_coat.w > 0.0 {
                let fc = (p_cs.y - 1.0) / (p_cs.y + 1.0)
                let f0c = clamp(fc * fc, 0.0, 1.0)
                let fc_h = f0c + (1.0 - f0c) * pow(clamp(1.0 - vh, 0.0, 1.0), 5.0)
                let fc_v = f0c + (1.0 - f0c) * pow(clamp(1.0 - nv, 0.0, 1.0), 5.0)
                let fc_l = f0c + (1.0 - f0c) * pow(clamp(1.0 - nl, 0.0, 1.0), 5.0)
                let d_coat = self.ggx_d_aniso(h, p_cs.x, p_cs.x)
                let vis_coat = self.ggx_vis_aniso(v, l, p_cs.x, p_cs.x)
                let coat_spec = one * (p_coat.w * fc_h * d_coat * vis_coat)
                let coat_tint = mix(one, p_coat.xyz, p_coat.w)
                let atten = 1.0 - p_coat.w * max(fc_v, fc_l)
                layered = layered * coat_tint * atten + coat_spec
            }
            if p_cs.z > 0.0 {
                let d_s = self.charlie_d(nh, p_cs.w)
                let v_s = self.sheen_vis(nv, nl)
                let sheen_brdf = p_ss.xyz * (p_cs.z * d_s * v_s)
                let e_max = max(self.sheen_albedo(nv, p_cs.w), self.sheen_albedo(nl, p_cs.w))
                let tint_peak = max(max(p_ss.x, p_ss.y), p_ss.z)
                let atten = clamp(1.0 - p_cs.z * tint_peak * e_max, 0.0, 1.0)
                layered = layered * atten + sheen_brdf
            }
            return layered
        }
        principled_pdf: fn(v: vec3, l: vec3, p_base: vec4, p_spec: vec4, p_rough: vec4, p_coat: vec4, p_cs: vec4, p_ss: vec4) -> f32 {
            if v.z <= 0.00001 || l.z <= 0.00001 { return 0.0 }
            let h_raw = v + l
            if length(h_raw) <= 0.000001 { return 0.0 }
            let h = normalize(h_raw)
            let pr = self.principled_probs(v.z, p_base, p_spec, p_rough, p_coat, p_cs, p_ss)
            var pdf = pr.z * l.z * 0.31830988618
            if pr.y > 0.0 { pdf = pdf + pr.y * self.pdf_ggx_vndf_reflect(v, h, p_rough.x, p_rough.y) }
            if pr.x > 0.0 { pdf = pdf + pr.x * self.pdf_ggx_vndf_reflect(v, h, p_cs.x, p_cs.x) }
            return pdf
        }
        eval_rough_dielectric: fn(v: vec3, l: vec3, eta: f32, ax: f32, ay: f32, trans: f32) -> f32 {
            if v.z <= 0.00001 || abs(l.z) <= 0.00001 { return 0.0 }
            if l.z > 0.0 {
                let h_raw = v + l
                if length(h_raw) <= 0.000001 { return 0.0 }
                let h = normalize(h_raw)
                let vh = max(dot(v, h), 0.0)
                let fr = self.solid_fresnel(vh, eta)
                return fr * self.ggx_d_aniso(h, ax, ay) * self.ggx_vis_aniso(v, l, ax, ay)
            }
            let h_raw = vec3(0.0, 0.0, 0.0) - (v * eta + l)
            if length(h_raw) <= 0.000001 { return 0.0 }
            var h = normalize(h_raw)
            if h.z < 0.0 { h = -h }
            let vh = dot(v, h)
            let lh = dot(l, h)
            if vh <= 0.0 || lh >= 0.0 { return 0.0 }
            let fr = self.solid_fresnel(vh, eta)
            let d = self.ggx_d_aniso(h, ax, ay)
            let g2 = self.ggx_g2(v, vec3(l.x, l.y, 0.0 - l.z), ax, ay)
            let denom = eta * vh + lh
            let denom2 = max(denom * denom, 0.00000001)
            return trans * (1.0 - fr) * d * g2 * vh * (0.0 - lh) / (v.z * (0.0 - l.z) * denom2)
        }
        pdf_rough_dielectric: fn(v: vec3, l: vec3, eta: f32, ax: f32, ay: f32) -> f32 {
            if v.z <= 0.00001 || abs(l.z) <= 0.00001 { return 0.0 }
            if l.z > 0.0 {
                let h_raw = v + l
                if length(h_raw) <= 0.000001 { return 0.0 }
                let h = normalize(h_raw)
                let vh = max(dot(v, h), 0.0)
                let fr = self.solid_fresnel(vh, eta)
                return fr * self.pdf_ggx_vndf_reflect(v, h, ax, ay)
            }
            let h_raw = vec3(0.0, 0.0, 0.0) - (v * eta + l)
            if length(h_raw) <= 0.000001 { return 0.0 }
            var h = normalize(h_raw)
            if h.z < 0.0 { h = -h }
            let vh = dot(v, h)
            let lh = dot(l, h)
            if vh <= 0.0 || lh >= 0.0 { return 0.0 }
            let fr = self.solid_fresnel(vh, eta)
            let d_v = self.ggx_g1(v, ax, ay) * vh * self.ggx_d_aniso(h, ax, ay) / v.z
            let denom = eta * vh + lh
            return (1.0 - fr) * d_v * (0.0 - lh) / max(denom * denom, 0.00000001)
        }
        // Shader twin of scene::thin_glass_haze.
        thin_glass_haze: fn(roughness: f32) -> f32 {
            let s = clamp(roughness / #(crate::scene::THIN_GLASS_FULL_HAZE_ROUGHNESS), 0.0, 1.0)
            return s * s * (3.0 - 2.0 * s)
        }
        fresnel_dielectric: fn(cosi_in: f32, ior: f32) -> f32 {
            let cosi = clamp(cosi_in, 0.0, 1.0)
            let sint2 = (1.0 - cosi * cosi) / (ior * ior)
            if sint2 >= 1.0 { return 1.0 }
            let cost = sqrt(1.0 - sint2)
            let rs = (cosi - ior * cost) / (cosi + ior * cost)
            let rp = (ior * cosi - cost) / (ior * cosi + cost)
            return 0.5 * (rs * rs + rp * rp)
        }
        // Exact solid-interface Fresnel: eta = incident/transmitted IOR.
        solid_fresnel: fn(cosi_in: f32, eta: f32) -> f32 {
            if eta == 1.0 { return 0.0 }
            let cosi = clamp(cosi_in, 0.0, 1.0)
            let sint2 = eta * eta * (1.0 - cosi * cosi)
            if sint2 >= 1.0 { return 1.0 }
            let cost = sqrt(1.0 - sint2)
            let rs = (eta * cosi - cost) / (eta * cosi + cost)
            let rp = (cosi - eta * cost) / (cosi + eta * cost)
            return 0.5 * (rs * rs + rp * rp)
        }
        // xyz = direction, w = reflected. ng is outward, not face-forward.
        solid_interface: fn(rd: vec3, ng: vec3, ior: f32, sample: f32) -> vec4 {
            let front = dot(ng, rd) < 0.0
            let eta = if front { 1.0 / ior } else { ior }
            let n = if front { ng } else { -ng }
            let cosi = clamp(0.0 - dot(rd, n), 0.0, 1.0)
            let fr = self.solid_fresnel(cosi, eta)
            if fr >= 1.0 || sample < fr {
                return vec4(rd - n * (2.0 * dot(rd, n)), 1.0)
            }
            let cost = sqrt(max(1.0 - eta * eta * (1.0 - cosi * cosi), 0.0))
            return vec4(normalize(rd * eta + n * (eta * cosi - cost)), 0.0)
        }
        medium_transmittance: fn(absorption: vec3, distance: f32) -> vec3 {
            if distance <= 0.0 { return vec3(1.0, 1.0, 1.0) }
            return pow(clamp(absorption, vec3(0.0, 0.0, 0.0), vec3(1.0, 1.0, 1.0)), vec3(distance, distance, distance))
        }
        // Material classes stay numeric: 1 is dielectric, 0 is opaque.
        // Material row 4.w separately selects a solid versus a thin sheet.
        material_class: fn(m2: vec4) -> f32 {
            if m2.y > 0.0 { return 1.0 }
            return 0.0
        }
        ray_error: fn(p: vec3) -> f32 {
            return self.scene_scale.x * 0.000000005 + max(max(abs(p.x), abs(p.y)), abs(p.z)) * 0.0000019073486
        }
        offset_ray: fn(p: vec3, ng: vec3, dir: vec3) -> vec3 {
            let n = if dot(ng, dir) >= 0.0 { ng } else { -ng }
            let eps = self.ray_error(p)
            return p + n * eps + dir * eps
        }
        spawn_trace: fn(p: vec3, ng: vec3, rd: vec3, tmax: f32, skip: f32, block: vec2) -> vec4 {
            let ro = self.offset_ray(p, ng, rd)
            var tmin = 0.0
            var h = vec4(tmax, -1.0, 0.0, 0.0)
            for step in 0..4 {
                h = self.trace(ro, rd, tmax, 0.0, tmin, skip, block)
                if h.y < 0.0 { return h }
                if h.x >= self.scene_scale.x * 0.00005 { return h }
                let ti = u32(h.y)
                let t0 = self.fetch_tri(ti * 3u)
                let t1 = self.fetch_tri(ti * 3u + 1u)
                let t2 = self.fetch_tri(ti * 3u + 2u)
                let n = normalize(self.cross3(t1.xyz - t0.xyz, t2.xyz - t0.xyz))
                if dot(n, rd) <= 0.0 { return h }
                // A real solid exit must survive even inside the neighbour band.
                let m2 = self.fetch_mat_row(u32(t0.w), 2u)
                let m4 = self.fetch_mat_row(u32(t0.w), 4u)
                if m4.w > 0.5 && m2.y > 0.0 { return h }
                // Nor is a covered texel of a masked card a neighbour artefact.
                if self.fetch_mat_row(u32(t0.w), 7u).x >= 0.0 { return h }
                let plane = abs(dot(n, p - t0.xyz)) / max(abs(dot(n, rd)), 0.000001)
                tmin = max(plane, h.x) + self.ray_error(p)
            }
            return h
        }
        // Legacy thin exported-pane pairing, shared by transport and guides.
        thin_transmission_trace: fn(p: vec3, ng: vec3, rd: vec3, ti: u32) -> vec4 {
            var hit = self.spawn_trace(p, ng, rd, self.scene_scale.x * 5000000.0, f32(ti), vec2(1.0, -1.0))
            if hit.y >= 0.0 && hit.x < self.scene_scale.x * 0.0001 {
                let back_ti = u32(hit.y)
                let back_t0 = self.fetch_tri(back_ti * 3u)
                let back_t1 = self.fetch_tri(back_ti * 3u + 1u)
                let back_t2 = self.fetch_tri(back_ti * 3u + 2u)
                let back_ng = normalize(self.cross3(back_t1.xyz - back_t0.xyz, back_t2.xyz - back_t0.xyz))
                let t0 = self.fetch_tri(ti * 3u)
                let t1 = self.fetch_tri(ti * 3u + 1u)
                let t2 = self.fetch_tri(ti * 3u + 2u)
                let raw_ng = normalize(self.cross3(t1.xyz - t0.xyz, t2.xyz - t0.xyz))
                if back_t0.w == t0.w && dot(back_ng, raw_ng) < -0.9 {
                    let back_w0 = 1.0 - hit.z - hit.w
                    let back_p = back_t0.xyz * back_w0 + back_t1.xyz * hit.z + back_t2.xyz * hit.w
                    hit = self.spawn_trace(back_p, back_ng, rd, self.scene_scale.x * 5000000.0, hit.y, vec2(1.0, -1.0))
                }
            }
            return hit
        }
        // Deterministic straight transmission; no RNG, reflection, or bend.
        // No guide when TIR prevents transmission or the budget is exhausted.
        guide_hit: fn(first: vec4, rd: vec3) -> vec4 {
            var hit = first
            for layer in 0..9 {
                if hit.y < 0.0 { return hit }
                let ti = u32(hit.y)
                let t0 = self.fetch_tri(ti * 3u)
                let m2 = self.fetch_mat_row(u32(t0.w), 2u)
                if m2.y <= 0.0 { return hit }
                if layer == 8u { break }
                let m4 = self.fetch_mat_row(u32(t0.w), 4u)
                let t1 = self.fetch_tri(ti * 3u + 1u)
                let t2 = self.fetch_tri(ti * 3u + 2u)
                let ng = normalize(self.cross3(t1.xyz - t0.xyz, t2.xyz - t0.xyz))
                let p = t0.xyz * (1.0 - hit.z - hit.w) + t1.xyz * hit.z + t2.xyz * hit.w
                if m4.w > 0.5 {
                    let eta = if dot(ng, rd) < 0.0 { 1.0 / m2.x } else { m2.x }
                    if self.solid_fresnel(abs(dot(ng, -rd)), eta) >= 1.0 { break }
                    hit = self.spawn_trace(p, ng, rd, self.scene_scale.x * 5000000.0, f32(ti), vec2(1.0, -1.0))
                } else {
                    hit = self.thin_transmission_trace(p, ng, rd, ti)
                }
            }
            return vec4(self.scene_scale.x * 5000000.0, -1.0, 0.0, 0.0)
        }
        shading_correction: fn(ng: vec3, ns: vec3, v: vec3, l: vec3) -> f32 {
            // Bounded at 4x (CPU twin agrees): the raw ratio is unbounded at
            // grazing geometry and turns modest NEE samples into fireflies.
            return min(abs((dot(v, ns) * dot(l, ng)) / max(dot(v, ng) * dot(l, ns), 0.000001)), 4.0)
        }
        finite3: fn(v: vec3) -> f32 {
            if v.x != v.x || v.y != v.y || v.z != v.z { return 0.0 }
            if abs(v.x) >= 1000000000000000000000000000000.0 || abs(v.y) >= 1000000000000000000000000000000.0 || abs(v.z) >= 1000000000000000000000000000000.0 { return 0.0 }
            return 1.0
        }
        // Power heuristic of a against b, scaled so large densities cannot overflow.
        mis: fn(a: f32, b: f32) -> f32 {
            let scale = max(a, b)
            if scale <= 0.0 { return 0.0 }
            let x = a / scale
            let y = b / scale
            return x * x / (x * x + y * y)
        }
        sample_ggx: fn(n: vec3, v: vec3, alpha: f32, r: vec2) -> vec3 {
            let a2 = alpha * alpha
            let ct = sqrt((1.0 - r.x) / (1.0 + (a2 - 1.0) * r.x))
            let st = sqrt(max(1.0 - ct * ct, 0.0))
            let phi = 6.28318530718 * r.y
            let h = self.to_world(n, vec3(st * cos(phi), st * sin(phi), ct))
            return h * (2.0 * dot(v, h)) - v
        }
        ggx_d: fn(nh: f32, a2: f32) -> f32 {
            let d = nh * nh * (a2 - 1.0) + 1.0
            return a2 / (3.14159265 * d * d)
        }
        // The GGX lobe scatters once: with `ms` 1 the light that bounces between microfacets comes
        // back as 1 + f0 (1 / E - 1), E the lobe's albedo at F0 = 1 (roughness sqrt(alpha)), so
        // rough metals keep their brightness. CPU twin: cpu_ref.rs `bsdf_eval`.
        bsdf_eval: fn(n: vec3, v: vec3, l: vec3, kd: vec3, f0: vec3, alpha: f32, ms_on: f32) -> vec3 {
            let h = normalize(v + l)
            let nl = max(dot(n, l), 0.0001)
            let nv = max(dot(n, v), 0.0001)
            let nh = max(dot(n, h), 0.0)
            let vh = max(dot(v, h), 0.0)
            let a2 = alpha * alpha
            let fr = f0 + (vec3(1.0, 1.0, 1.0) - f0) * pow(clamp(1.0 - vh, 0.0, 1.0), 5.0)
            let gv = nl * sqrt(nv * nv * (1.0 - a2) + a2)
            let gl = nv * sqrt(nl * nl * (1.0 - a2) + a2)
            let vis = 0.5 / max(gv + gl, 0.000001)
            let ms = vec3(1.0, 1.0, 1.0) + f0 * (ms_on * (1.0 / self.ggx_split_sum(nv, sqrt(alpha)).x - 1.0))
            return kd * (vec3(1.0, 1.0, 1.0) - fr) * 0.31830988618 + fr * (self.ggx_d(nh, a2) * vis) * ms
        }
        spec_prob: fn(f0: vec3, kd: vec3, nv: f32) -> f32 {
            let fr = f0 + (vec3(1.0, 1.0, 1.0) - f0) * pow(clamp(1.0 - nv, 0.0, 1.0), 5.0)
            let lf = max(max(fr.x, fr.y), fr.z)
            let lk = max(max(kd.x, kd.y), kd.z)
            return clamp(lf / (lf + lk + 0.0001), 0.05, 0.95)
        }
        // A thin sheet that sends `through` of its diffuse energy to the far side.
        leaf_eval: fn(l: vec3, n: vec3, ng: vec3, v: vec3, kd: vec3, kt: vec3, f0: vec3, alpha: f32, through: f32, ps: f32) -> PtLeafEval {
            let nl = dot(n, l)
            let gl = dot(ng, l)
            let corr = min(abs(dot(v, n) * gl) / max(abs(dot(v, ng) * nl), 0.000001), 4.0)
            if nl > 0.0 && gl > 0.0 {
                let h = normalize(v + l)
                let spec = self.ggx_d(max(dot(n, h), 0.0), alpha * alpha) * max(dot(n, h), 0.0) / (4.0 * max(dot(v, h), 0.0001))
                let f = self.bsdf_eval(n, v, l, kd * (1.0 - through), f0, alpha, 1.0)
                let pb = ps * spec + (1.0 - ps) * (1.0 - through) * nl * 0.31830988618
                return PtLeafEval.new(f, nl * corr, pb)
            }
            if nl < 0.0 && gl < 0.0 {
                let mirrored = l - n * (2.0 * nl)
                let vh = dot(v, normalize(v + mirrored))
                let fr = f0 + (vec3(1.0, 1.0, 1.0) - f0) * pow(clamp(1.0 - vh, 0.0, 1.0), 5.0)
                let f = (vec3(1.0, 1.0, 1.0) - fr) * kt * (through * 0.31830988618)
                let pb = (1.0 - ps) * through * (0.0 - nl) * 0.31830988618
                return PtLeafEval.new(f, (0.0 - nl) * corr, pb)
            }
            return PtLeafEval.new(vec3(0.0, 0.0, 0.0), 0.0, 0.0)
        }
        // xyz a direction, w its lobe: 0 specular, 1 front diffuse, 2 back diffuse.
        leaf_sample: fn(lobe: f32, r: vec2, n: vec3, v: vec3, alpha: f32, through: f32, ps: f32) -> vec4 {
            if lobe < ps { return vec4(self.sample_ggx(n, v, alpha, r), 0.0) }
            if lobe < ps + (1.0 - ps) * (1.0 - through) { return vec4(self.sample_cos(n, r), 1.0) }
            return vec4(self.sample_cos(-n, r), 2.0)
        }

        // The part (a, b) of the segment o + t d, 0 <= t <= far, inside the medium's box;
        // b <= a: none.
        medium_slab: fn(o: vec3, d: vec3, far: f32) -> vec2 {
            let lo = self.vol_lo.xyz
            let hi = self.vol_hi.xyz
            var a = 0.0
            var b = far
            if d.x == 0.0 {
                if o.x < lo.x || o.x > hi.x { return vec2(0.0, -1.0) }
            } else {
                let t0 = (lo.x - o.x) / d.x
                let t1 = (hi.x - o.x) / d.x
                a = max(a, min(t0, t1))
                b = min(b, max(t0, t1))
            }
            if d.y == 0.0 {
                if o.y < lo.y || o.y > hi.y { return vec2(0.0, -1.0) }
            } else {
                let t0 = (lo.y - o.y) / d.y
                let t1 = (hi.y - o.y) / d.y
                a = max(a, min(t0, t1))
                b = min(b, max(t0, t1))
            }
            if d.z == 0.0 {
                if o.z < lo.z || o.z > hi.z { return vec2(0.0, -1.0) }
            } else {
                let t0 = (lo.z - o.z) / d.z
                let t1 = (hi.z - o.z) / d.z
                a = max(a, min(t0, t1))
                b = min(b, max(t0, t1))
            }
            return vec2(a, b)
        }
        // Henyey-Greenstein; mu is the cosine between the ray and the light.
        henyey_greenstein: fn(mu_in: f32, g: f32) -> f32 {
            let mu = clamp(mu_in, -1.0, 1.0)
            var d = (1.0 + g) * (1.0 + g) - 2.0 * g * (1.0 + mu)
            if g >= 0.0 { d = (1.0 - g) * (1.0 - g) + 2.0 * g * (1.0 - mu) }
            return (1.0 - g * g) / (4.0 * 3.14159265358979 * d * sqrt(d))
        }
        // Volume variants override these two; elsewhere they cost nothing.
        medium_direct: fn(point: vec3, rd: vec3, tint: vec3, share: f32, u: f32, pseed: u32, sidx: u32, b: u32, base_in: vec3, far_in: vec4) -> PtLightSample {
            var result = PtLightSample.new(base_in)
            result.far = far_in
            return result
        }
        // A shadow walk's first leg from `p`; `from_point` starts inside the medium.
        shadow_leg: fn(p: vec3, ng: vec3, rd: vec3, tmax: f32, skip: f32, block: vec2, from_point: bool) -> vec4 {
            return self.spawn_trace(p, ng, rd, tmax, skip, block)
        }
        // The emitter record whose selection CDF holds u.
        select_light: fn(u: f32) -> u32 {
            var lo = 0u
            var hi = u32(self.n_lights)
            for search in 0..24 {
                if lo >= hi { break }
                let mid = (lo + hi) >> 1u
                if u < self.fetch_light(mid).w { hi = mid } else { lo = mid + 1u }
            }
            return min(lo, u32(self.n_lights) - 1u)
        }


        clamp_contrib: fn(c: vec3, lim: f32) -> vec3 {
            if lim <= 0.0 { return c }
            let pk = max(max(c.x, c.y), c.z)
            if self.finite3(c) > 0.5 && pk > lim { return c * (lim / pk) }
            return c
        }
        // ---- analytical studio lights & spatial Light Tree (lights.rs twin) ----
        light_node_importance: fn(ni: u32, p: vec3, n: vec3) -> f32 {
            let n0 = self.fetch_light_tree(ni, 0u)
            if n0.w <= 0.0 { return 0.0 }
            let n1 = self.fetch_light_tree(ni, 1u)
            let n2 = self.fetch_light_tree(ni, 2u)
            let center = (n0.xyz + n1.xyz) * 0.5
            let extent = (n1.xyz - n0.xyz) * 0.5
            let r2 = dot(extent, extent)
            let to_c = center - p
            let d2 = dot(to_c, to_c)
            let dist_sq = max(max(d2, r2 * 0.25), 0.0001)
            var dir = n
            if d2 > 0.00000001 { dir = to_c / sqrt(d2) }
            let sin_u = sqrt(min(r2 / max(d2, r2 + 0.000001), 1.0))
            let cos_i = clamp(dot(n, dir) + sin_u, 0.05, 1.0)
            var cos_e = 1.0
            if n1.w > (0.0 - 0.99) {
                let emit_cos = dot(vec3(0.0, 0.0, 0.0) - dir, n2.xyz) + sin_u
                if emit_cos >= n1.w - 0.1 { cos_e = clamp(emit_cos, 0.05, 1.0) } else { cos_e = 0.02 }
            }
            return n0.w * cos_i * cos_e / dist_sq
        }
        sample_light_tree: fn(p: vec3, n: vec3, u_in: f32) -> vec2 {
            var idx = 0u
            var pdf = 1.0
            var u = u_in
            let max_steps = 24u
            for step in 0..max_steps {
                let n2 = self.fetch_light_tree(idx, 2u)
                if n2.w < 0.0 {
                    let li = floor((0.0 - n2.w) - 1.0 + 0.5)
                    return vec2(li, pdf)
                }
                let n3 = self.fetch_light_tree(idx, 3u)
                let li = u32(n2.w + 0.5)
                let ri = u32(n3.x + 0.5)
                let wl = self.light_node_importance(li, p, n)
                let wr = self.light_node_importance(ri, p, n)
                let sum = wl + wr
                var pl = 0.5
                if sum > 0.0 { pl = clamp(wl / sum, 0.02, 0.98) }
                if u < pl {
                    u = clamp(u / pl, 0.0, 0.99999994)
                    pdf = pdf * pl
                    idx = li
                } else {
                    let pr = 1.0 - pl
                    u = clamp((u - pl) / pr, 0.0, 0.99999994)
                    pdf = pdf * pr
                    idx = ri
                }
            }
            return vec2(0.0, pdf)
        }
        pdf_light_tree: fn(p: vec3, n: vec3, li: u32) -> f32 {
            let r5 = self.fetch_area_light(li, 5u)
            let trail = u32(r5.y + 0.5)
            let depth = min(u32(r5.z + 0.5), 24u)
            var idx = 0u
            var pdf = 1.0
            for bit in 0..depth {
                let n2 = self.fetch_light_tree(idx, 2u)
                if n2.w < 0.0 { break }
                let n3 = self.fetch_light_tree(idx, 3u)
                let l_idx = u32(n2.w + 0.5)
                let r_idx = u32(n3.x + 0.5)
                let wl = self.light_node_importance(l_idx, p, n)
                let wr = self.light_node_importance(r_idx, p, n)
                let sum = wl + wr
                var pl = 0.5
                if sum > 0.0 { pl = clamp(wl / sum, 0.02, 0.98) }
                if ((trail >> bit) & 1u) != 0u {
                    pdf = pdf * (1.0 - pl)
                    idx = r_idx
                } else {
                    pdf = pdf * pl
                    idx = l_idx
                }
            }
            return pdf
        }
        spread_atten: fn(cos_l: f32, cos_spread: f32, inv_spread: f32) -> f32 {
            if inv_spread <= 0.0 { return 1.0 }
            let t = clamp((cos_l - cos_spread) * inv_spread, 0.0, 1.0)
            return t * t * (3.0 - 2.0 * t)
        }
        spherical_rect_sa: fn(p: vec3, pos: vec3, u_ax: vec3, v_ax: vec3) -> f32 {
            let exl = length(u_ax)
            let eyl = length(v_ax)
            if exl <= 0.0000001 || eyl <= 0.0000001 { return 0.0 }
            let x = u_ax / exl
            let y = v_ax / eyl
            let z = self.cross3(x, y)
            let s0 = pos - u_ax * 0.5 - v_ax * 0.5
            let d = s0 - p
            var z0 = dot(d, z)
            if z0 > 0.0 { z0 = 0.0 - z0 }
            if abs(z0) <= 0.000001 { return 0.0 }
            let x0 = dot(d, x)
            let y0 = dot(d, y)
            let x1 = x0 + exl
            let y1 = y0 + eyl
            let v00 = vec3(x0, y0, z0)
            let v01 = vec3(x0, y1, z0)
            let v10 = vec3(x1, y0, z0)
            let v11 = vec3(x1, y1, z0)
            let n0 = normalize(self.cross3(v00, v10))
            let n1 = normalize(self.cross3(v10, v11))
            let n2 = normalize(self.cross3(v11, v01))
            let n3 = normalize(self.cross3(v01, v00))
            let g0 = acos(clamp(0.0 - dot(n0, n1), 0.0 - 1.0, 1.0))
            let g1 = acos(clamp(0.0 - dot(n1, n2), 0.0 - 1.0, 1.0))
            let g2 = acos(clamp(0.0 - dot(n2, n3), 0.0 - 1.0, 1.0))
            let g3 = acos(clamp(0.0 - dot(n3, n0), 0.0 - 1.0, 1.0))
            return max(g0 + g1 + g2 + g3 - 6.28318530718, 0.0)
        }
        sample_spherical_rect: fn(p: vec3, pos: vec3, u_ax: vec3, v_ax: vec3, r: vec2) -> vec4 {
            let exl = length(u_ax)
            let eyl = length(v_ax)
            if exl <= 0.0000001 || eyl <= 0.0000001 { return vec4(0.0, 0.0, 0.0, 0.0 - 1.0) }
            let x = u_ax / exl
            let y = v_ax / eyl
            var z = self.cross3(x, y)
            let s0 = pos - u_ax * 0.5 - v_ax * 0.5
            let d = s0 - p
            var z0 = dot(d, z)
            if z0 > 0.0 {
                z = vec3(0.0, 0.0, 0.0) - z
                z0 = 0.0 - z0
            }
            if abs(z0) <= 0.000001 { return vec4(0.0, 0.0, 0.0, 0.0 - 1.0) }
            let x0 = dot(d, x)
            let y0 = dot(d, y)
            let x1 = x0 + exl
            let y1 = y0 + eyl
            let z0_sq = z0 * z0
            let v00 = vec3(x0, y0, z0)
            let v01 = vec3(x0, y1, z0)
            let v10 = vec3(x1, y0, z0)
            let v11 = vec3(x1, y1, z0)
            let n0 = normalize(self.cross3(v00, v10))
            let n1 = normalize(self.cross3(v10, v11))
            let n2 = normalize(self.cross3(v11, v01))
            let n3 = normalize(self.cross3(v01, v00))
            let g0 = acos(clamp(0.0 - dot(n0, n1), 0.0 - 1.0, 1.0))
            let g1 = acos(clamp(0.0 - dot(n1, n2), 0.0 - 1.0, 1.0))
            let g2 = acos(clamp(0.0 - dot(n2, n3), 0.0 - 1.0, 1.0))
            let g3 = acos(clamp(0.0 - dot(n3, n0), 0.0 - 1.0, 1.0))
            let sa = g0 + g1 + g2 + g3 - 6.28318530718
            if sa <= 0.000001 || sa != sa { return vec4(0.0, 0.0, 0.0, 0.0 - 1.0) }
            let b0 = n0.z
            let b1 = n2.z
            let b0_sq = b0 * b0
            let k = 6.28318530718 - g2 - g3
            let au = r.x * sa + k
            let sin_au = sin(au)
            let denom = if sin_au >= 0.0 { max(sin_au, 0.0000001) } else { min(sin_au, 0.0 - 0.0000001) }
            let fu = (cos(au) * b0 - b1) / denom
            var cu = 1.0 / sqrt(fu * fu + b0_sq)
            if fu < 0.0 { cu = 0.0 - cu }
            cu = clamp(cu, 0.0 - 1.0, 1.0)
            let xu = clamp((0.0 - cu * z0) / sqrt(max(1.0 - cu * cu, 0.0000001)), x0, x1)
            let d_sub = sqrt(xu * xu + z0_sq)
            let h0 = y0 / sqrt(d_sub * d_sub + y0 * y0)
            let h1 = y1 / sqrt(d_sub * d_sub + y1 * y1)
            let hv = h0 + r.y * (h1 - h0)
            let hv2 = hv * hv
            var yv = y1
            if hv2 < 0.999999 { yv = clamp((hv * d_sub) / sqrt(1.0 - hv2), y0, y1) }
            let pt = p + x * xu + y * yv + z * z0
            return vec4(pt, sa)
        }
        sample_area_light: fn(li: u32, p: vec3, r: vec2) -> PtAreaSample {
            let r0 = self.fetch_area_light(li, 0u)
            let r1 = self.fetch_area_light(li, 1u)
            let r2 = self.fetch_area_light(li, 2u)
            let r3 = self.fetch_area_light(li, 3u)
            let r4 = self.fetch_area_light(li, 4u)
            let r5 = self.fetch_area_light(li, 5u)
            let kind = u32(r0.w + 0.5)
            let flags = u32(r5.x + 0.5)
            let two_sided = (flags & 1u) != 0u
            let tmax = self.scene_scale.x * 5000000.0
            let zero = vec3(0.0, 0.0, 0.0)
            if kind == 0u {
                let sr = self.sample_spherical_rect(p, r0.xyz, r1.xyz, r2.xyz, r)
                var lp = r0.xyz + r1.xyz * (r.x - 0.5) + r2.xyz * (r.y - 0.5)
                if sr.w > 0.0 { lp = sr.xyz }
                let to_l = lp - p
                let dist = length(to_l)
                if dist <= 0.00001 { return PtAreaSample(dir: zero dist: 0.0 radiance: zero pdf: 0.0 is_delta: 0.0 valid: 0.0) }
                let dir = to_l / dist
                let raw_cos = dot(r3.xyz, zero - dir)
                let cos_l = if two_sided { abs(raw_cos) } else { raw_cos }
                if cos_l <= 0.00001 { return PtAreaSample(dir: zero dist: 0.0 radiance: zero pdf: 0.0 is_delta: 0.0 valid: 0.0) }
                let atten = self.spread_atten(cos_l, r3.w, r4.w)
                if atten <= 0.0 { return PtAreaSample(dir: zero dist: 0.0 radiance: zero pdf: 0.0 is_delta: 0.0 valid: 0.0) }
                let pdf = if sr.w > 0.0 { 1.0 / sr.w } else { (dist * dist) / max(cos_l * r1.w, 0.000000000001) }
                return PtAreaSample(dir: dir dist: dist radiance: r4.xyz * atten pdf: pdf is_delta: 0.0 valid: 1.0)
            }
            if kind == 1u {
                let rr = sqrt(r.x) * r2.w
                let phi = 6.28318530718 * r.y
                let lp = r0.xyz + self.to_world(r3.xyz, vec3(rr * cos(phi), rr * sin(phi), 0.0))
                let to_l = lp - p
                let dist = length(to_l)
                if dist <= 0.00001 { return PtAreaSample(dir: zero dist: 0.0 radiance: zero pdf: 0.0 is_delta: 0.0 valid: 0.0) }
                let dir = to_l / dist
                let raw_cos = dot(r3.xyz, zero - dir)
                let cos_l = if two_sided { abs(raw_cos) } else { raw_cos }
                if cos_l <= 0.00001 { return PtAreaSample(dir: zero dist: 0.0 radiance: zero pdf: 0.0 is_delta: 0.0 valid: 0.0) }
                let atten = self.spread_atten(cos_l, r3.w, r4.w)
                if atten <= 0.0 { return PtAreaSample(dir: zero dist: 0.0 radiance: zero pdf: 0.0 is_delta: 0.0 valid: 0.0) }
                let pdf = (dist * dist) / max(cos_l * r1.w, 0.000000000001)
                return PtAreaSample(dir: dir dist: dist radiance: r4.xyz * atten pdf: pdf is_delta: 0.0 valid: 1.0)
            }
            if kind == 2u {
                let to_c = r0.xyz - p
                let d2 = dot(to_c, to_c)
                let d = sqrt(d2)
                if d <= 0.00001 { return PtAreaSample(dir: zero dist: 0.0 radiance: zero pdf: 0.0 is_delta: 0.0 valid: 0.0) }
                if r2.w <= 0.00001 || d <= r2.w * 1.001 {
                    return PtAreaSample(dir: to_c / d dist: d radiance: r4.xyz / max(d2, 0.000001) pdf: 1.0 is_delta: 1.0 valid: 1.0)
                }
                let sin_max2 = min(r2.w * r2.w / d2, 0.999999)
                let cos_max = sqrt(max(1.0 - sin_max2, 0.0))
                let cos_t = 1.0 - r.x * (1.0 - cos_max)
                let sin_t = sqrt(max(1.0 - cos_t * cos_t, 0.0))
                let phi = 6.28318530718 * r.y
                let dir = normalize(self.to_world(to_c / d, vec3(sin_t * cos(phi), sin_t * sin(phi), cos_t)))
                let b_term = d * cos_t
                let disc = max(r2.w * r2.w - d2 * (1.0 - cos_t * cos_t), 0.0)
                let dist = max(b_term - sqrt(disc), 0.00001)
                let pdf = 1.0 / max(6.28318530718 * (1.0 - cos_max), 0.000000001)
                return PtAreaSample(dir: dir dist: dist radiance: r4.xyz pdf: pdf is_delta: 0.0 valid: 1.0)
            }
            if kind == 3u {
                var lp = r0.xyz
                if r2.w > 0.00001 {
                    let rr = sqrt(r.x) * r2.w
                    let phi = 6.28318530718 * r.y
                    lp = r0.xyz + self.to_world(r3.xyz, vec3(rr * cos(phi), rr * sin(phi), 0.0))
                }
                let to_l = lp - p
                let d2 = dot(to_l, to_l)
                let dist = sqrt(d2)
                if dist <= 0.00001 { return PtAreaSample(dir: zero dist: 0.0 radiance: zero pdf: 0.0 is_delta: 0.0 valid: 0.0) }
                let dir = to_l / dist
                let cos_spot = dot(r3.xyz, zero - dir)
                if cos_spot <= r3.w { return PtAreaSample(dir: zero dist: 0.0 radiance: zero pdf: 0.0 is_delta: 0.0 valid: 0.0) }
                let f0 = clamp((cos_spot - r3.w) / max(r4.w - r3.w, 0.0001), 0.0, 1.0)
                let falloff = f0 * f0 * (3.0 - 2.0 * f0)
                return PtAreaSample(dir: dir dist: dist radiance: r4.xyz * (falloff / max(d2, 0.000001)) pdf: 1.0 is_delta: 1.0 valid: 1.0)
            }
            let cos_max = r3.w
            let cos_t = 1.0 - r.x * (1.0 - cos_max)
            let sin_t = sqrt(max(1.0 - cos_t * cos_t, 0.0))
            let phi = 6.28318530718 * r.y
            let dir = normalize(self.to_world(r3.xyz, vec3(sin_t * cos(phi), sin_t * sin(phi), cos_t)))
            return PtAreaSample(dir: dir dist: tmax radiance: r4.xyz pdf: r4.w is_delta: 0.0 valid: 1.0)
        }
        intersect_area_lights: fn(ro: vec3, rd: vec3, tmax: f32, is_cam: f32, pdf_orig: vec3) -> PtAreaHit {
            var best = PtAreaHit(index: 0.0 t: tmax radiance: vec3(0.0, 0.0, 0.0) pdf: 0.0 hit: 0.0)
            let n_al = u32(self.n_area_lights)
            for idx in 0..n_al {
                let r5 = self.fetch_area_light(idx, 5u)
                let flags = u32(r5.x + 0.5)
                if is_cam > 0.5 && (flags & 2u) == 0u { continue }
                if is_cam < 0.5 && (flags & 4u) == 0u { continue }
                let r0 = self.fetch_area_light(idx, 0u)
                let kind = u32(r0.w + 0.5)
                let two_sided = (flags & 1u) != 0u
                if kind == 0u {
                    let r3 = self.fetch_area_light(idx, 3u)
                    let denom = dot(r3.xyz, rd)
                    if abs(denom) <= 0.000001 { continue }
                    if !two_sided && denom >= 0.0 { continue }
                    let t = dot(r0.xyz - ro, r3.xyz) / denom
                    if t <= 0.00001 || t >= best.t { continue }
                    let r1 = self.fetch_area_light(idx, 1u)
                    let r2 = self.fetch_area_light(idx, 2u)
                    let hit_p = ro + rd * t
                    let rel = hit_p - r0.xyz
                    let cu = dot(rel, r1.xyz) / dot(r1.xyz, r1.xyz)
                    let cv = dot(rel, r2.xyz) / dot(r2.xyz, r2.xyz)
                    if abs(cu) <= 0.5 && abs(cv) <= 0.5 {
                        let r4 = self.fetch_area_light(idx, 4u)
                        let cos_l = if two_sided { abs(0.0 - denom) } else { 0.0 - denom }
                        let atten = self.spread_atten(cos_l, r3.w, r4.w)
                        if atten > 0.0 {
                            let sa = self.spherical_rect_sa(pdf_orig, r0.xyz, r1.xyz, r2.xyz)
                            let dp = length(hit_p - pdf_orig)
                            let pdf = if sa > 0.000001 { 1.0 / sa } else { (dp * dp) / max(cos_l * r1.w, 0.000000000001) }
                            best = PtAreaHit(index: f32(idx) t: t radiance: r4.xyz * atten pdf: pdf hit: 1.0)
                        }
                    }
                } else if kind == 1u {
                    let r3 = self.fetch_area_light(idx, 3u)
                    let denom = dot(r3.xyz, rd)
                    if abs(denom) <= 0.000001 { continue }
                    if !two_sided && denom >= 0.0 { continue }
                    let t = dot(r0.xyz - ro, r3.xyz) / denom
                    if t <= 0.00001 || t >= best.t { continue }
                    let r2 = self.fetch_area_light(idx, 2u)
                    let hit_p = ro + rd * t
                    let rel = hit_p - r0.xyz
                    if dot(rel, rel) <= r2.w * r2.w {
                        let r1 = self.fetch_area_light(idx, 1u)
                        let r4 = self.fetch_area_light(idx, 4u)
                        let cos_l = if two_sided { abs(0.0 - denom) } else { 0.0 - denom }
                        let atten = self.spread_atten(cos_l, r3.w, r4.w)
                        if atten > 0.0 {
                            let dp = length(hit_p - pdf_orig)
                            let pdf = (dp * dp) / max(cos_l * r1.w, 0.000000000001)
                            best = PtAreaHit(index: f32(idx) t: t radiance: r4.xyz * atten pdf: pdf hit: 1.0)
                        }
                    }
                } else if kind == 2u {
                    let r2 = self.fetch_area_light(idx, 2u)
                    if r2.w <= 0.00001 { continue }
                    let oc = ro - r0.xyz
                    let b_val = dot(oc, rd)
                    let c_val = dot(oc, oc) - r2.w * r2.w
                    let disc = b_val * b_val - c_val
                    if disc <= 0.0 { continue }
                    let t = (0.0 - b_val) - sqrt(disc)
                    if t <= 0.00001 || t >= best.t { continue }
                    let r4 = self.fetch_area_light(idx, 4u)
                    let dv = pdf_orig - r0.xyz
                    let d2 = dot(dv, dv)
                    let sin_max2 = min(r2.w * r2.w / max(d2, 0.000001), 0.999999)
                    let cos_max = sqrt(max(1.0 - sin_max2, 0.0))
                    let pdf = 1.0 / max(6.28318530718 * (1.0 - cos_max), 0.000000001)
                    best = PtAreaHit(index: f32(idx) t: t radiance: r4.xyz pdf: pdf hit: 1.0)
                }
            }
            return best
        }
        area_light_prob: fn() -> f32 {
            if self.n_area_lights < 0.5 { return 0.0 }
            let env_active = self.env_on > 0.5 || self.uniform_sky > 0.0 || self.sky_strength > 0.0
            if !env_active { return 1.0 }
            return 0.8
        }
        eval_distant_lights: fn(rd: vec3, is_cam: f32, no_mis: f32, prev_pt: vec3, prev_ng: vec3, prev_pdf: f32) -> vec3 {
            var sum = vec3(0.0, 0.0, 0.0)
            let n_al = u32(self.n_area_lights)
            let p_al = self.area_light_prob()
            for idx in 0..n_al {
                let r0 = self.fetch_area_light(idx, 0u)
                if u32(r0.w + 0.5) != 4u { continue }
                let r5 = self.fetch_area_light(idx, 5u)
                let flags = u32(r5.x + 0.5)
                if is_cam > 0.5 && (flags & 2u) == 0u { continue }
                if is_cam < 0.5 && (flags & 4u) == 0u { continue }
                let r3 = self.fetch_area_light(idx, 3u)
                if dot(rd, r3.xyz) >= r3.w {
                    let r4 = self.fetch_area_light(idx, 4u)
                    var w = 1.0
                    if no_mis < 0.5 {
                        let pl = p_al * self.pdf_light_tree(prev_pt, prev_ng, idx) * r4.w
                        w = prev_pdf * prev_pdf / (prev_pdf * prev_pdf + pl * pl)
                    }
                    sum = sum + r4.xyz * w
                }
            }
            return sum
        }
        sun_sample: fn(r: vec2) -> vec3 {
            let ct = 1.0 - r.x * (1.0 - self.sun_dir.w)
            let st = sqrt(max(1.0 - ct * ct, 0.0))
            let phi = 6.28318530718 * r.y
            return self.to_world(self.sun_dir.xyz, vec3(st * cos(phi), st * sin(phi), ct))
        }
        aperture: fn(r: vec2) -> vec2 {
            let blades = self.lens.z
            if blades < 2.5 {
                let rr = sqrt(r.x)
                let phi = 6.28318530718 * r.y
                return vec2(rr * cos(phi), rr * sin(phi))
            }
            let seg = floor(r.x * blades)
            let fu = r.x * blades - seg
            let a0 = 6.28318530718 * seg / blades
            let a1 = 6.28318530718 * (seg + 1.0) / blades
            let p0 = vec2(cos(a0), sin(a0))
            let p1 = vec2(cos(a1), sin(a1))
            let su = sqrt(r.y)
            return p0 * (su * (1.0 - fu)) + p1 * (su * fu)
        }
        fetch_env: fn(index: u32) -> vec4 {
            return self.env_tex.sample_nearest(self.tx(index, self.env_inv))
        }
        env_to_map: fn(d: vec3) -> vec3 {
            return vec3(dot(self.env_row0.xyz, d), dot(self.env_row1.xyz, d), dot(self.env_row2.xyz, d))
        }
        env_texel: fn(d: vec3) -> vec2 {
            let u = 0.5 + atan2(d.x, -d.z) / 6.28318530718
            let v = acos(clamp(d.y, -1.0, 1.0)) / 3.14159265359
            return clamp(floor(vec2(u, v) * self.env_size), vec2(0.0, 0.0), self.env_size - vec2(1.0, 1.0))
        }
        env_radiance: fn(d_world: vec3) -> vec3 {
            let d = self.env_to_map(d_world)
            let u = 0.5 + atan2(d.x, 0.0 - d.z) / 6.28318530718
            let v = acos(clamp(d.y, 0.0 - 1.0, 1.0)) / 3.14159265359
            let wf = self.env_size.x
            let hf = self.env_size.y
            let w = u32(wf)
            let fx = u * wf - 0.5
            let fy = v * hf - 0.5
            let i0f = floor(fx)
            let j0f = floor(fy)
            let tx = clamp(fx - i0f, 0.0, 1.0)
            let ty = clamp(fy - j0f, 0.0, 1.0)
            let ix0f = i0f - floor(i0f / wf) * wf
            let ix0 = u32(clamp(ix0f, 0.0, wf - 1.0))
            var ix1 = ix0 + 1u
            if ix1 >= w { ix1 = 0u }
            let iy0 = u32(clamp(j0f, 0.0, hf - 1.0))
            let iy1 = u32(clamp(j0f + 1.0, 0.0, hf - 1.0))
            let c00 = self.fetch_env(iy0 * w + ix0).xyz
            let c10 = self.fetch_env(iy0 * w + ix1).xyz
            let c01 = self.fetch_env(iy1 * w + ix0).xyz
            let c11 = self.fetch_env(iy1 * w + ix1).xyz
            let top = mix(c00, c10, tx)
            let bot = mix(c01, c11, tx)
            return mix(top, bot, ty) * self.env_strength
        }
        env_solid_angle_pdf: fn(probability: f32, sin_theta: f32) -> f32 {
            if sin_theta <= 0.0 { return 0.0 }
            return probability * self.env_size.x * self.env_size.y / (2.0 * 3.14159265359 * 3.14159265359 * sin_theta)
        }
        env_pdf: fn(d_world: vec3) -> f32 {
            let d = self.env_to_map(d_world)
            let ij = self.env_texel(d)
            let i = u32(ij.x)
            let j = u32(ij.y)
            let width = u32(self.env_size.x)
            let marginal = width * u32(self.env_size.y)
            let index = j * width + i
            var row_prev = 0.0
            var col_prev = 0.0
            if j > 0u { row_prev = self.fetch_env(marginal + j - 1u).x }
            if i > 0u { col_prev = self.fetch_env(index - 1u).w }
            let probability = (self.fetch_env(marginal + j).x - row_prev) * (self.fetch_env(index).w - col_prev)
            return self.env_solid_angle_pdf(probability, sqrt(max(0.0, 1.0 - d.y * d.y)))
        }
        env_sample: fn(r: vec2) -> vec4 {
            let width = u32(self.env_size.x)
            let height = u32(self.env_size.y)
            let marginal = width * height
            var lo = 0u
            var hi = height
            for search in 0..24 {
                if lo >= hi { break }
                let mid = (lo + hi) >> 1u
                if r.x < self.fetch_env(marginal + mid).x { hi = mid } else { lo = mid + 1u }
            }
            let j = min(lo, height - 1u)
            var row_prev = 0.0
            if j > 0u { row_prev = self.fetch_env(marginal + j - 1u).x }
            let row_pdf = self.fetch_env(marginal + j).x - row_prev
            var v_off = 0.0
            if row_pdf > 0.0 { v_off = clamp((r.x - row_prev) / row_pdf, 0.0, 0.99999994) }
            lo = 0u
            hi = width
            for search in 0..24 {
                if lo >= hi { break }
                let mid = (lo + hi) >> 1u
                if r.y < self.fetch_env(j * width + mid).w { hi = mid } else { lo = mid + 1u }
            }
            let i = min(lo, width - 1u)
            let index = j * width + i
            var col_prev = 0.0
            if i > 0u { col_prev = self.fetch_env(index - 1u).w }
            let col_pdf = self.fetch_env(index).w - col_prev
            var u_off = 0.0
            if col_pdf > 0.0 { u_off = clamp((r.y - col_prev) / col_pdf, 0.0, 0.99999994) }
            let u = (f32(i) + u_off) / self.env_size.x
            let v = (f32(j) + v_off) / self.env_size.y
            let theta = 3.14159265359 * v
            let phi = 6.28318530718 * (u - 0.5)
            let sin_theta = sin(theta)
            let d = vec3(sin_theta * sin(phi), cos(theta), (0.0 - sin_theta) * cos(phi))
            let world = self.env_row0.xyz * d.x + self.env_row1.xyz * d.y + self.env_row2.xyz * d.z
            return vec4(world, self.env_solid_angle_pdf(row_pdf * col_pdf, sin_theta))
        }
        environment: fn(rd: vec3) -> vec3 {
            if self.env_on > 0.5 { return self.env_radiance(rd) }
            return self.sky(rd)
        }
        sky_pdf: fn(rd: vec3) -> f32 {
            if self.env_on > 0.5 { return self.env_pdf(rd) }
            let z = dot(rd, self.world_up.xyz)
            if z <= 0.0 { return 0.0 }
            return 0.07957747155 + 0.03978873577 / sqrt(max(z, 0.000001))
        }
        environment_distribution: fn(p: vec3, normal: vec3) -> u32 {
            let d = u32(self.env_grid_dim)
            let rel = (p - self.env_min) * self.env_inv_extent
            let x = min(u32(clamp(rel.x, 0.0, 0.99999994) * self.env_grid_dim), d - 1u)
            let y = min(u32(clamp(rel.y, 0.0, 0.99999994) * self.env_grid_dim), d - 1u)
            let z = min(u32(clamp(rel.z, 0.0, 0.99999994) * self.env_grid_dim), d - 1u)
            var axis = 0u
            if abs(normal.x) >= abs(normal.y) && abs(normal.x) >= abs(normal.z) {
                if normal.x < 0.0 { axis = 1u }
            } else if abs(normal.y) >= abs(normal.z) {
                axis = 2u
                if normal.y < 0.0 { axis = 3u }
            } else {
                axis = 4u
                if normal.z < 0.0 { axis = 5u }
            }
            return ((z * d + y) * d + x) * 6u + axis
        }
        guided_environment_sample: fn(p: vec3, normal: vec3, r: vec2) -> vec4 {
            let offset = u32(self.n_lights) + self.environment_distribution(p, normal) * 128u
            var lo = 0u
            var hi = 128u
            for search in 0..24 {
                if lo >= hi { break }
                let mid = (lo + hi) >> 1u
                if r.x < self.fetch_light(offset + mid).w { hi = mid } else { lo = mid + 1u }
            }
            let direction_bin = min(lo, 127u)
            let rec = self.fetch_light(offset + direction_bin)
            var previous = 0.0
            if direction_bin > 0u { previous = self.fetch_light(offset + direction_bin - 1u).w }
            let local_u = clamp((r.x - previous) / max(rec.z, 0.00000001), 0.0, 0.99999994)
            let bin = u32(rec.x)
            let theta_bin = bin >> 4u
            let phi_bin = bin & 15u
            let cos_theta = (f32(theta_bin) + local_u) * 0.125
            let sin_theta = sqrt(max(1.0 - cos_theta * cos_theta, 0.0))
            let phi = 6.28318530718 * (f32(phi_bin) + r.y) * 0.0625
            let ld = self.to_world(self.world_up.xyz, vec3(sin_theta * cos(phi), sin_theta * sin(phi), cos_theta))
            return vec4(ld, rec.z / max(rec.y, 0.000000000001))
        }
        environment_sample: fn(p: vec3, normal: vec3, r: vec2) -> vec4 {
            if self.env_on > 0.5 { return self.env_sample(r) }
            if self.env_grid_dim > 0.5 {
                return self.guided_environment_sample(p, normal, r)
            }
            let x = clamp(r.x, 0.0, 0.99999994)
            let z = if x < 0.5 { pow(x * 2.0, 2.0) } else { (x - 0.5) * 2.0 }
            let rr = sqrt(max(1.0 - z * z, 0.0))
            let phi = 6.28318530718 * r.y
            let ld = self.to_world(self.world_up.xyz, vec3(rr * cos(phi), rr * sin(phi), z))
            return vec4(ld, self.sky_pdf(ld))
        }
        escape: fn(rd: vec3, prev_pdf: f32, delta: f32) -> vec3 {
            // Brute mode is the BSDF-only oracle: no NEE runs, so nothing
            // may be suppressed here (CPU twin agrees).
            if self.brute > 0.5 { return self.environment(rd) + self.visible_sun(rd) }
            var l = self.environment(rd)
            if delta > 0.5 { l = l + self.visible_sun(rd) }
            if delta > 0.5 { return l }
            if self.env_on < 0.5 && self.env_grid_dim > 0.5 {
                if dot(rd, self.world_up.xyz) < 0.0 { return l }
                return vec3(0.0, 0.0, 0.0)
            }
            let p_env = 1.0 - self.area_light_prob()
            if p_env <= 0.0 { return l }
            let pe = self.sky_pdf(rd) * p_env
            return l * (prev_pdf * prev_pdf / (prev_pdf * prev_pdf + pe * pe))
        }
        // Straight NEE ignores bending, counts every solid interface, and
        // applies absorption only on back-side arrivals (CPU shadow twin).
        shadow: fn(p: vec3, ng: vec3, rd: vec3, tmax: f32, skip: f32, far_sheet: bool, target: f32) -> vec4 {
            return self.attenuate(self.shadow_walk(p, ng, rd, tmax, skip, far_sheet, target, false), p, rd, tmax)
        }
        // Visibility from a point inside the medium, which lies on no surface.
        medium_shadow: fn(x: vec3, rd: vec3, tmax: f32, target: f32) -> vec4 {
            return self.attenuate(self.shadow_walk(x, rd, rd, tmax, -1.0, false, target, true), x, rd, tmax)
        }
        // The medium's transmittance over the whole shadow segment, applied once.
        attenuate: fn(vis: vec4, p: vec3, rd: vec3, tmax: f32) -> vec4 {
            if self.volume_enabled() > 0.5 && self.vol_lo.w > 0.0 {
                let seg = self.medium_slab(p, rd, tmax)
                if seg.y > seg.x {
                    return vec4(vis.xyz * exp((0.0 - self.vol_lo.w) * (seg.y - seg.x)), vis.w)
                }
            }
            return vis
        }
        shadow_walk: fn(p_in: vec3, ng_in: vec3, rd: vec3, tmax_in: f32, skip_in: f32, far_sheet: bool, target: f32, medium: bool) -> vec4 {
            var p = p_in
            var ng = ng_in
            var skip = skip_in
            var tmax = tmax_in
            var tr = vec3(1.0, 1.0, 1.0)
            // A medium point has no source surface, so no self-occlusion skin.
            var travelled = if medium { self.shadow_skin } else { 0.0 }
            var previous_glass_material = -1.0
            var previous_glass_normal = vec3(0.0, 0.0, 0.0)
            if self.frost_lobe() > 0.5 && far_sheet && skip_in >= 0.0 {
                let ti = u32(skip_in)
                let t0 = self.fetch_tri(ti * 3u)
                let t1 = self.fetch_tri(ti * 3u + 1u)
                let t2 = self.fetch_tri(ti * 3u + 2u)
                previous_glass_material = t0.w
                previous_glass_normal = normalize(self.cross3(t1.xyz - t0.xyz, t2.xyz - t0.xyz))
            }
            // One final fixed iteration verifies escape after eight glass hits.
            let max_layers = 9u
            for layer in 0..max_layers {
                // A front-facing certain blocker ends the ray at once. Exact: the walk below ends
                // dark at it in every order. The margins keep the skin, the near band and the
                // light's own end (tmax shrinks by a ray error a hop) as the walk has them.
                var block = vec2(max(self.scene_scale.x * 0.00005, self.shadow_skin - travelled) + 32.0 * self.ray_error(p), tmax)
                if tmax < self.scene_scale.x * 2500000.0 {
                    block.y = tmax - 32.0 * max(self.ray_error(p), self.ray_error(p + rd * tmax))
                }
                let h = self.shadow_leg(p, ng, rd, tmax, skip, block, medium && layer == 0)
                if h.y < -2.5 { return vec4(0.0, 0.0, 0.0, 0.0) }
                if h.y < -1.5 { return vec4(0.0, 0.0, 0.0, -1.0) }
                if h.y < 0.0 { return vec4(tr, 0.0) }
                // The sampled light's own triangle is the target, never a blocker.
                if h.y == target { return vec4(tr, 0.0) }
                if layer == 8u { return vec4(0.0, 0.0, 0.0, 0.0) }
                let ti = u32(h.y)
                let t0 = self.fetch_tri(ti * 3u)
                let t1 = self.fetch_tri(ti * 3u + 1u)
                let t2 = self.fetch_tri(ti * 3u + 2u)
                let m2 = self.fetch_mat_row(u32(t0.w), 2u)
                let m4 = self.fetch_mat_row(u32(t0.w), 4u)
                let m6 = self.fetch_mat_row(u32(t0.w), 10u)
                let solid = m4.w > 0.5 && m2.y > 0.0
                // Self-occlusion skin: a blocker within `shadow_skin` of the
                // ORIGINAL surface is a stacked construction layer of the same
                // assembly (mm separations), not a shadow caster — step past
                // it. `travelled` is the distance from that surface, glass hops
                // included, so the skin never reaches past a layer of glass.
                let masked = self.fetch_mat_row(u32(t0.w), 7u).x >= 0.0
                if !solid && !masked && travelled + h.x < self.shadow_skin {
                    travelled = travelled + h.x
                    ng = normalize(self.cross3(t1.xyz - t0.xyz, t2.xyz - t0.xyz))
                    let w0s = 1.0 - h.z - h.w
                    p = t0.xyz * w0s + t1.xyz * h.z + t2.xyz * h.w
                    skip = h.y
                    if tmax < self.scene_scale.x * 2500000.0 {
                        tmax = tmax - h.x - self.ray_error(p)
                        if tmax <= 0.0 { return vec4(tr, 0.0) }
                    }
                    continue
                }
                let m0 = self.fetch_mat_row(u32(t0.w), 0u)
                let material_class = self.material_class(m2)
                if material_class < 0.5 && m6.z >= 1.0 { return vec4(0.0, 0.0, 0.0, 0.0) }
                if material_class < 0.5 {
                    ng = normalize(self.cross3(t1.xyz - t0.xyz, t2.xyz - t0.xyz))
                    let w0a = 1.0 - h.z - h.w
                    p = t0.xyz * w0a + t1.xyz * h.z + t2.xyz * h.w
                    skip = h.y
                    travelled = travelled + h.x
                    tr = tr * (1.0 - clamp(m6.z, 0.0, 1.0))
                    if tr.x + tr.y + tr.z <= 0.0 { return vec4(0.0, 0.0, 0.0, 0.0) }
                    if tmax < self.scene_scale.x * 2500000.0 {
                        tmax = tmax - h.x - self.ray_error(p)
                        if tmax <= 0.0 { return vec4(tr, 0.0) }
                    }
                    continue
                }
                let w0 = 1.0 - h.z - h.w
                let rm = self.rough_metal(u32(t0.w), self.tri_uv(ti, h.z, h.w))
                // The conductor share of the surface is opaque.
                let transmitting = m2.y * (1.0 - rm.y)
                ng = normalize(self.cross3(t1.xyz - t0.xyz, t2.xyz - t0.xyz))
                let paired_back_face = previous_glass_material == t0.w && h.x < self.scene_scale.x * 0.0001 && dot(previous_glass_normal, ng) < -0.9
                let segment_start = p
                p = t0.xyz * w0 + t1.xyz * h.z + t2.xyz * h.w
                skip = h.y
                travelled = travelled + h.x
                if paired_back_face {
                    previous_glass_material = -1.0
                    if tmax < self.scene_scale.x * 2500000.0 {
                        tmax = tmax - h.x - self.ray_error(p)
                        if tmax <= 0.0 { return vec4(tr, 0.0) }
                    }
                    continue
                }
                if solid {
                    let front = dot(ng, rd) < 0.0
                    let eta = if front { 1.0 / m2.x } else { m2.x }
                    if !front {
                        tr = tr * self.medium_transmittance(m4.xyz, length(p - segment_start))
                    }
                    let tr_rough = self.fetch_mat_row(u32(t0.w), 16u).z
                    // A rough boundary driven by the surface map blocks a straight shadow.
                    if tr_rough < 0.0 && rm.x > 0.0 && m2.x != 1.0 { return vec4(0.0, 0.0, 0.0, 0.0) }
                    var rough_atten = 1.0
                    if tr_rough > 0.005 {
                        let rs = clamp((tr_rough - 0.005) / 0.5, 0.0, 1.0)
                        rough_atten = 1.0 - 0.5 * rs * rs * (3.0 - 2.0 * rs)
                    }
                    tr = tr * (transmitting * rough_atten * (1.0 - self.solid_fresnel(abs(dot(ng, -rd)), eta)))
                    previous_glass_material = -1.0
                } else {
                    var tint = m0.xyz
                    if m2.z > 0.0 {
                        let a0 = self.fetch_attr(ti * 4u)
                        let a1 = self.fetch_attr(ti * 4u + 1u)
                        let a2 = self.fetch_attr(ti * 4u + 2u)
                        let a3 = self.fetch_attr(ti * 4u + 3u)
                        let uv = vec2(a0.w, a1.w) * w0 + vec2(a2.w, a3.x) * h.z + vec2(a3.y, a3.z) * h.w
                        let m3 = self.fetch_mat_row(u32(t0.w), 3u)
                        let tc = self.atlas_tex.sample_nearest(m3.xy + fract(uv) * m3.zw).xyz
                        tint = tint * pow(tc, vec3(2.2, 2.2, 2.2))
                    }
                    let fr = self.fresnel_dielectric(abs(dot(ng, -rd)), m2.x)
                    var transmission = transmitting
                    if self.frost_lobe() > 0.5 {
                        transmission = transmission * (1.0 - self.thin_glass_haze(rm.x))
                    }
                    tr = tr * tint * (transmission * (1.0 - fr))
                    if self.frost_lobe() > 0.5 && tr.x == 0.0 && tr.y == 0.0 && tr.z == 0.0 { return vec4(0.0, 0.0, 0.0, 0.0) }
                    previous_glass_material = t0.w
                    previous_glass_normal = ng
                }
                if tmax < self.scene_scale.x * 2500000.0 {
                    tmax = tmax - h.x - self.ray_error(p)
                    if tmax <= 0.0 { return vec4(tr, 0.0) }
                }
            }
            return vec4(0.0, 0.0, 0.0, 0.0)
        }

        // The variant overrides these hooks. In an ordinary trace the constant
        // removes the reservoir and leaves only the base radiance and count.
        route_groups: fn() -> f32 { return 0.0 }
        // Only frost variants retain rough-sheet transport.
        frost_lobe: fn() -> f32 { return 0.0 }
        write_group: fn(entry: vec4) {}
        group_term: fn(term: vec3, id: f32) -> vec4 { return vec4(term, id) }
        merge_group: fn(a: vec4, b: vec4, r: f32) -> vec4 { return a }
        // Only volume variants carry the medium.
        volume_enabled: fn() -> f32 { return 0.0 }

        // ---- one path ----
        radiance: fn(px: u32, py: u32, pseed: u32, sidx: u32) -> PtLightSample {
            let j = self.sobol2(sidx, pseed, 0u)
            var ro = self.cam_pos
            var rd = vec3(0.0, 0.0, 1.0)
            var hit = vec4(0.0, -1.0, 0.0, 0.0)
            if self.use_gbuffer > 0.5 {
                let ndc = vec2((f32(px) + 0.5 + self.jitter.x) * self.cam_inv.x * 2.0 - 1.0, 1.0 - (f32(py) + 0.5 + self.jitter.y) * self.cam_inv.y * 2.0)
                if self.ortho.x > 0.0 {
                    ro = ro + self.cam_right * (ndc.x * self.ortho.x) + self.cam_up * (ndc.y * self.ortho.y)
                    rd = self.cam_fwd
                } else {
                    rd = normalize(self.cam_fwd + self.cam_right * (ndc.x * self.cam_tan.x) + self.cam_up * (ndc.y * self.cam_tan.y))
                }
                let g = self.gbuf_tex.sample_nearest((vec2(f32(px), f32(py)) + vec2(0.5, 0.5)) * self.inv_res)
                hit = vec4(g.w, g.x, g.y, g.z)
            } else {
                let ndc = vec2((f32(px) + j.x) * self.cam_inv.x * 2.0 - 1.0, 1.0 - (f32(py) + j.y) * self.cam_inv.y * 2.0)
                var dir = normalize(self.cam_fwd + self.cam_right * (ndc.x * self.cam_tan.x) + self.cam_up * (ndc.y * self.cam_tan.y))
                if self.ortho.x > 0.0 {
                    ro = ro + self.cam_right * (ndc.x * self.ortho.x) + self.cam_up * (ndc.y * self.ortho.y)
                    dir = self.cam_fwd
                }
                if self.lens.x > 0.0 && self.ortho.x <= 0.0 {
                    let lr = self.sobol2(sidx, pseed, 1u)
                    let ap = self.aperture(lr) * self.lens.x
                    let fp = ro + dir * (self.lens.y / max(dot(dir, self.cam_fwd), 0.001))
                    ro = ro + self.cam_right * ap.x + self.cam_up * ap.y
                    dir = normalize(fp - ro)
                }
                rd = dir
                hit = self.trace(ro, rd, self.scene_scale.x * 5000000.0, 0.0, 0.0, -1.0, vec2(1.0, -1.0))
            }
            if self.debug_mode > 2.5 && self.debug_mode < 3.5 {
                let r = self.sobol2(sidx, pseed, 3u)
                return PtLightSample.new(vec3(r.x, r.y, self.rand(pseed, sidx, 7u)))
            }
            if self.debug_mode > 6.5 && self.debug_mode < 7.5 {
                return PtLightSample.new(vec3(hit.y, hit.z, hit.w))
            }
            if self.debug_mode > 8.5 && self.debug_mode < 9.5 {
                return PtLightSample.new(self.escape(rd, 0.0, 1.0))
            }
            if self.debug_mode > 0.5 && self.debug_mode < 2.5 {
                if hit.y < 0.0 { return PtLightSample.new(vec3(0.0, 0.0, 0.0)) }
                if self.debug_mode < 1.5 {
                    let tii = u32(hit.y)
                    let a0 = self.fetch_attr(tii * 4u)
                    let a1 = self.fetch_attr(tii * 4u + 1u)
                    let a2 = self.fetch_attr(tii * 4u + 2u)
                    let w0 = 1.0 - hit.z - hit.w
                    let nn = normalize(a0.xyz * w0 + a1.xyz * hit.z + a2.xyz * hit.w)
                    return PtLightSample.new(nn * 0.5 + vec3(0.5, 0.5, 0.5))
                }
                let mid = u32(self.fetch_tri(u32(hit.y) * 3u).w)
                return PtLightSample.new(self.fetch_mat_row(mid, 0u).xyz)
            }
            // Primary parity with the raster pane (CPU twin agrees): the
            // camera ray passes through one-sided backfaces exactly as
            // fixed-function backface culling does. Bounce rays keep
            // flip-shading below.
            // Single-hop continuations only (CPU twin agrees): the
            // spurious-neighbour ladder is material-blind and could step
            // past a paired two-sided glazing backface the raster keeps.
            // A stack deeper than eight falls through to flip-shading.
            for ps in 0..8 {
                if hit.y < 0.0 { break }
                let skt = u32(hit.y)
                let sk0 = self.fetch_tri(skt * 3u)
                let sk1 = self.fetch_tri(skt * 3u + 1u)
                let sk2 = self.fetch_tri(skt * 3u + 2u)
                let skn = self.cross3(sk1.xyz - sk0.xyz, sk2.xyz - sk0.xyz)
                if dot(skn, rd) < 0.0 { break }
                let skm = self.fetch_mat_row(u32(sk0.w), 2u)
                let skm4 = self.fetch_mat_row(u32(sk0.w), 4u)
                if skm.w > 0.5 || (skm4.w > 0.5 && skm.y > 0.0) { break }
                let skw = 1.0 - hit.z - hit.w
                let skp = sk0.xyz * skw + sk1.xyz * hit.z + sk2.xyz * hit.w
                let sko = self.offset_ray(skp, normalize(skn), rd)
                hit = self.trace(sko, rd, self.scene_scale.x * 5000000.0, 0.0, 0.0, f32(skt), vec2(1.0, -1.0))
            }
            var tp = vec3(1.0, 1.0, 1.0)
            var lsum = vec3(0.0, 0.0, 0.0)
            var far = vec4(0.0, 0.0, 0.0, 0.0)
            var prev_pdf = 0.0
            var prev_pt = ro
            var prev_ng = vec3(0.0, 0.0, 0.0)
            var delta = 1.0
            // Distance from the last scattering vertex to the ray origin through windows,
            // so an emitter hit weighs its MIS from that vertex, as its NEE did.
            var carry = 0.0
            var ndiff = 0.0
            var nglossy = 0.0
            var ntrans = 0.0
            var nb = min(u32(self.max_bounces), 32u)
            if self.debug_mode > 7.5 && self.debug_mode < 8.5 { nb = 1u }
            // The leaf-sheet vertex the current ray scattered at, kept through straight panes.
            var has_split = 0.0
            var split_point = vec3(0.0, 0.0, 0.0)
            for b in 0..32 {
                if b >= nb { break }
                if hit.y < -1.5 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                if self.debug_mode > 5.5 && f32(b) == self.dbg_b {
                    return PtLightSample.new(vec3(hit.y + 1000.0, hit.x, tp.x))
                }
                let lim_hit = if b <= 1u { self.clamp_direct } else { self.clamp_indirect }
                let lim_nee = if b == 0u { self.clamp_direct } else { self.clamp_indirect }
                var lhit = PtAreaHit(index: 0.0 t: 0.0 radiance: vec3(0.0, 0.0, 0.0) pdf: 0.0 hit: 0.0)
                if self.n_area_lights > 0.5 {
                    let t_geo = if hit.y >= 0.0 { hit.x } else { self.scene_scale.x * 5000000.0 }
                    let is_cam = if b == 0u { 1.0 } else { 0.0 }
                    let pdf_orig = if carry > 0.0 { prev_pt } else { ro }
                    lhit = self.intersect_area_lights(ro, rd, t_geo, is_cam, pdf_orig)
                }
                if self.volume_enabled() > 0.5 && self.vol_lo.w > 0.0 {
                    // The segment ends at the surface point; a miss leaves the box long before 1e30.
                    var length_to_hit = 1000000000000000000000000000000.0
                    if lhit.hit > 0.5 {
                        length_to_hit = lhit.t
                    } else if hit.y >= 0.0 {
                        let vi = u32(hit.y)
                        let v0 = self.fetch_tri(vi * 3u).xyz
                        let v1 = self.fetch_tri(vi * 3u + 1u).xyz
                        let v2 = self.fetch_tri(vi * 3u + 2u).xyz
                        length_to_hit = length(v0 * (1.0 - hit.z - hit.w) + v1 * hit.z + v2 * hit.w - ro)
                    }
                    let seg = self.medium_slab(ro, rd, length_to_hit)
                    if seg.y > seg.x {
                        let ell = seg.y - seg.x
                        let tau = self.vol_lo.w * ell
                        let transmittance = exp(0.0 - tau)
                        var scatter = 1.0 - transmittance
                        if tau < 0.001 { scatter = tau * (1.0 - tau * (0.5 - tau / 6.0)) }
                        let before = tp
                        tp = tp * transmittance
                        let albedo_v = self.vol_albedo.xyz
                        let flight = self.sobol2(sidx, pseed, 264u + b * 4u)
                        // The segments that scatter least take their next event at their odds
                        // (CPU twin agrees: MEDIUM_NEE_GAIN), one family of light a time.
                        let keep = min(scatter * 16.0, 1.0)
                        if scatter > 0.0 && albedo_v.x + albedo_v.y + albedo_v.z > 0.0 && flight.y < keep {
                            let x = min(flight.x, 0.99999994) * scatter
                            var distance = 0.0 - log(1.0 - x)
                            if x < 0.001 { distance = x * (1.0 + x * (0.5 + x / 3.0)) }
                            let point = ro + rd * (seg.x + clamp(distance / self.vol_lo.w, 0.0, ell))
                            let lit = self.medium_direct(point, rd, before * albedo_v, scatter / keep, flight.y / keep, pseed, sidx, b, lsum, far)
                            if self.finite3(lit.base) < 0.5 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                            lsum = lit.base
                            far = lit.far
                        }
                    }
                }
                if lhit.hit > 0.5 {
                    var w_al = 1.0
                    if delta < 0.5 && self.brute < 0.5 && b > 0u {
                        let pl = self.area_light_prob() * self.pdf_light_tree(prev_pt, prev_ng, u32(lhit.index + 0.5)) * lhit.pdf
                        w_al = prev_pdf * prev_pdf / (prev_pdf * prev_pdf + pl * pl)
                    }
                    lsum = lsum + self.clamp_contrib(tp * lhit.radiance * w_al, lim_hit)
                    break
                }
                if hit.y < 0.0 {
                    var esc = self.escape(rd, prev_pdf, delta)
                    if self.has_distant_lights > 0.5 {
                        let is_cam = if b == 0u { 1.0 } else { 0.0 }
                        let no_mis = if delta > 0.5 || self.brute > 0.5 || b == 0u { 1.0 } else { 0.0 }
                        esc = esc + self.eval_distant_lights(rd, is_cam, no_mis, prev_pt, prev_ng, prev_pdf)
                    }
                    lsum = lsum + self.clamp_contrib(tp * esc, lim_hit)
                    break
                }
                let ti = u32(hit.y)
                let t0 = self.fetch_tri(ti * 3u)
                let t1 = self.fetch_tri(ti * 3u + 1u)
                let t2 = self.fetch_tri(ti * 3u + 2u)
                let w0 = 1.0 - hit.z - hit.w
                let p = t0.xyz * w0 + t1.xyz * hit.z + t2.xyz * hit.w
                let e1 = t1.xyz - t0.xyz
                let e2 = t2.xyz - t0.xyz
                let gn = self.cross3(e1, e2)
                var ng = normalize(gn)
                let a0 = self.fetch_attr(ti * 4u)
                let a1 = self.fetch_attr(ti * 4u + 1u)
                let a2 = self.fetch_attr(ti * 4u + 2u)
                let a3 = self.fetch_attr(ti * 4u + 3u)
                var ns = normalize(a0.xyz * w0 + a1.xyz * hit.z + a2.xyz * hit.w)
                let uv = vec2(a0.w, a1.w) * w0 + vec2(a2.w, a3.x) * hit.z + vec2(a3.y, a3.z) * hit.w
                let mi = u32(t0.w)
                let m0 = self.fetch_mat_row(mi, 0u)
                let m1 = self.fetch_mat_row(mi, 1u)
                let m2 = self.fetch_mat_row(mi, 2u)
                let m4 = self.fetch_mat_row(mi, 4u)
                let m5 = self.fetch_mat_row(mi, 9u)
                let m6 = self.fetch_mat_row(mi, 10u)
                let m7 = self.fetch_mat_row(mi, 11u)
                let m8 = self.fetch_mat_row(mi, 12u)
                let m9 = self.fetch_mat_row(mi, 13u)
                let m10 = self.fetch_mat_row(mi, 14u)
                let m13 = self.fetch_mat_row(mi, 16u)
                var front = 1.0
                if dot(ng, rd) >= 0.0 { front = 0.0 }
                if m4.w > 0.5 && m2.y > 0.0 && front < 0.5 {
                    tp = tp * self.medium_transmittance(m4.xyz, length(p - ro))
                }
                if front < 0.5 {
                    // One-sided backfaces shade with the flipped normal
                    // instead of terminating black (CPU twin agrees);
                    // emission stays front-gated below.
                    ng = -ng
                }
                if dot(ns, ng) < 0.0 { ns = -ns }
                if dot(ns, ng) < 0.05 { ns = ng }
                if m6.z < 1.0 {
                    let u_alpha = self.rand(pseed, sidx, 256u + b)
                    if u_alpha >= m6.z {
                        ro = p
                        carry = carry + hit.x
                        hit = self.spawn_trace(p, ng, rd, self.scene_scale.x * 5000000.0, f32(ti), vec2(1.0, -1.0))
                        continue
                    }
                }
                var albedo = m0.xyz
                if m2.z > 0.0 {
                    let m3 = self.fetch_mat_row(mi, 3u)
                    var tc = self.atlas_tex.sample_nearest(m3.xy + fract(uv) * m3.zw).xyz
                    // Minification: a nearest fetch on a texture tiled tens
                    // to hundreds of times under one pixel is a per-sample
                    // texel lottery — spatial salt-and-pepper that never
                    // converges pixel-to-pixel and shimmers as samples land.
                    // Blend toward the image's linear mean (the atlas
                    // corner texel) as the pixel footprint crosses texels:
                    // the same value the estimator converges to, at zero
                    // variance. Magnification is untouched.
                    if self.pixel_world > 0.0 {
                        let duv1 = vec2(a2.w, a3.x) - vec2(a0.w, a1.w)
                        let duv2 = vec2(a3.y, a3.z) - vec2(a0.w, a1.w)
                        let uv_area = abs(duv1.x * duv2.y - duv1.y * duv2.x)
                        // Anisotropy matters: a grazing view compresses one
                        // texture axis under a pixel long before the area
                        // metric notices (that is the moire on the roof).
                        // Take the worst of the area metric and the two
                        // edge densities, and stretch the footprint by the
                        // incidence angle.
                        let d_area = sqrt(uv_area / max(length(gn), self.scene_scale.y * 0.000000000000000025))
                        let d1 = length(duv1) / max(length(e1), self.scene_scale.x * 0.000000005)
                        let d2 = length(duv2) / max(length(e2), self.scene_scale.x * 0.000000005)
                        let density = max(d_area, max(d1, d2))
                        var footprint_m = self.pixel_world * hit.x
                        if self.ortho.x > 0.0 { footprint_m = self.pixel_world }
                        footprint_m = footprint_m / max(abs(dot(rd, ng)), 0.1)
                        let texels = density * footprint_m * (m3.z / self.atlas_inv.x)
                        let blend = clamp((texels - 2.0) * 0.071428575, 0.0, 1.0)
                        if blend > 0.0 {
                            let mean = self.atlas_tex.sample_nearest(m3.xy - self.atlas_inv).xyz
                            tc = mix(tc, mean, blend)
                        }
                    }
                    albedo = albedo * pow(tc, vec3(2.2, 2.2, 2.2))
                }
                let rm = self.rough_metal(mi, uv)
                let haze_rough = rm.x
                var metal = rm.y
                let rough = max(haze_rough, 0.03)
                let emission = m1.xyz
                let ior = m2.x
                var trans = m2.y
                var solid = m4.w > 0.5 && m2.y > 0.0
                var through = 0.0
                if m4.w <= 0.5 { through = self.fetch_mat_row(mi, 7u).w }
                if emission.x + emission.y + emission.z > 0.0 && (front > 0.5 || m2.w > 0.5) {
                    var w = 1.0
                    if delta < 0.5 && self.brute < 0.5 {
                        let area = length(gn) * 0.5
                        let raw_n = gn / max(length(gn), self.scene_scale.y * 0.00000000000000000000000025)
                        let cosl = if m2.w > 0.5 { abs(dot(raw_n, -rd)) } else { max(dot(raw_n, -rd), 0.0) }
                        let lum = 0.2126 * emission.x + 0.7152 * emission.y + 0.0722 * emission.z
                        let select_pdf = max(lum * area, 0.0) * self.inv_light_power
                        var d = carry + hit.x
                        if has_split > 0.5 { d = length(p - split_point) }
                        let pl = d * d * select_pdf / max(cosl * area, self.scene_scale.y * 0.000000000025)
                        if has_split < 0.5 {
                            w = prev_pdf * prev_pdf / (prev_pdf * prev_pdf + pl * pl)
                        } else if cosl > 0.0001 {
                            w = self.mis(prev_pdf, pl)
                        }
                    }
                    let term = self.clamp_contrib(tp * emission * w, lim_hit)
                    if self.route_groups() > 0.5 && t2.w > 0.0 {
                        far = self.merge_group(far, self.group_term(term, t2.w), self.rand(pseed, sidx, 128u + b * 2u))
                        if self.finite3(far.xyz) < 0.5 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                    } else {
                        lsum = lsum + term
                    }
                }
                let dim = 2u + b * 5u
                let r_lobe = self.sobol2(sidx, pseed, dim)
                let r_bsdf = self.sobol2(sidx, pseed, dim + 1u)
                let r_env = self.sobol2(sidx, pseed, dim + 2u)
                let r_light = self.sobol2(sidx, pseed, dim + 3u)
                let r_misc = self.sobol2(sidx, pseed, dim + 4u)
                var v = -rd
                // Shadow catcher on primary hit: modulate backdrop by real direct shadow ratio.
                if b == 0u && m13.x > 0.5 {
                    var lit = vec3(0.0, 0.0, 0.0)
                    var unocc = vec3(0.0, 0.0, 0.0)
                    if self.sun_on > 0.5 {
                        let ld_s = self.sun_sample(r_light)
                        let nl_s = dot(ng, ld_s)
                        if nl_s > 0.0 {
                            let omega = 6.28318530718 * (1.0 - self.sun_dir.w)
                            let e = self.sun_radiance.xyz * (omega * nl_s * 0.31830988618)
                            unocc = unocc + e
                            let sh = self.shadow(p, ng, ld_s, self.scene_scale.x * 5000000.0, f32(ti), false, -1.0)
                            if sh.w < 0.0 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                            lit = lit + e * sh.xyz
                        }
                    }
                    let env_sc = self.environment_sample(p, ng, r_env)
                    let nl_e = dot(ng, env_sc.xyz)
                    if env_sc.w > 0.0 && nl_e > 0.0 {
                        let e = self.environment(env_sc.xyz) * (nl_e * 0.31830988618 / env_sc.w)
                        unocc = unocc + e
                        let sh = self.shadow(p, ng, env_sc.xyz, self.scene_scale.x * 5000000.0, f32(ti), false, -1.0)
                        if sh.w < 0.0 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                        lit = lit + e * sh.xyz
                    }
                    if self.n_area_lights > 0.5 {
                        let r_al = self.sobol2(sidx, pseed, 200u + b * 2u)
                        let u_tree = self.sobol2(sidx, pseed, 201u + b * 2u).x
                        let tr_pick = self.sample_light_tree(p, ng, u_tree)
                        let als = self.sample_area_light(u32(tr_pick.x + 0.5), p, r_al)
                        if als.valid > 0.5 {
                            let nl_a = dot(ng, als.dir)
                            let tot_pdf = tr_pick.y * als.pdf
                            if nl_a > 0.0 && tot_pdf > 0.0 {
                                let e = als.radiance * (nl_a * 0.31830988618 / tot_pdf)
                                unocc = unocc + e
                                var tmax_a = self.scene_scale.x * 5000000.0
                                if als.dist < self.scene_scale.x * 2500000.0 {
                                    tmax_a = max(als.dist - self.ray_error(p + als.dir * als.dist), 0.00001)
                                }
                                let sh = self.shadow(p, ng, als.dir, tmax_a, f32(ti), false, -1.0)
                                if sh.w < 0.0 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                                lit = lit + e * sh.xyz
                            }
                        }
                    }
                    let lum_lit = 0.2126 * lit.x + 0.7152 * lit.y + 0.0722 * lit.z
                    let lum_un = 0.2126 * unocc.x + 0.7152 * unocc.y + 0.0722 * unocc.z
                    let ratio = if lum_un > 0.00001 { clamp(lum_lit / lum_un, 0.0, 1.0) } else { 1.0 }
                    lsum = lsum + tp * self.environment(rd) * ratio
                    break
                }
                // Partly metallic glass: one coin picks the opaque conductor or the dielectric.
                if trans > 0.0 && metal > 0.0 {
                    if self.sobol2(sidx, pseed, 162u + b).x < metal {
                        metal = 1.0
                        trans = 0.0
                        through = 0.0
                        solid = false
                    } else {
                        metal = 0.0
                    }
                }
                let rough_solid = solid && m13.z < 0.0 && haze_rough > 0.0 && ior != 1.0
                var mapped = false
                if !solid || rough_solid || m13.z > 0.005 {
                    let bumped = self.mapped_normal(ti, mi, uv, ng, ns, v)
                    if bumped.w > 0.5 {
                        ns = bumped.xyz
                        mapped = true
                    }
                }
                // A sheet with both transmissions takes one of them.
                if trans > 0.0 && through > 0.0 {
                    if self.sobol2(sidx, pseed, 162u + b).y < trans {
                        trans = 1.0
                        through = 0.0
                    } else {
                        trans = 0.0
                    }
                }
                var material_class = 0.0
                if trans > 0.0 { material_class = 1.0 }
                if rough_solid {
                    // GGX microfacet dielectric; no next event through it.
                    var n = ng
                    if mapped { n = ns }
                    let eta = if front > 0.5 { 1.0 / ior } else { ior }
                    let a2 = (haze_rough * haze_rough) * (haze_rough * haze_rough)
                    let k = sqrt((1.0 - r_bsdf.x) + a2 * r_bsdf.x)
                    let ct = sqrt(1.0 - r_bsdf.x) / k
                    let st = haze_rough * haze_rough * sqrt(r_bsdf.x) / k
                    let phi = 6.28318530718 * r_bsdf.y
                    let m = self.to_world(n, vec3(st * cos(phi), st * sin(phi), ct))
                    if dot(v, m) <= 0.0 { break }
                    let c = clamp(dot(v, m), 0.0, 1.0)
                    let reflected = r_lobe.x < self.solid_fresnel(c, eta)
                    var ld = m * (2.0 * c) - v
                    var side = 1.0
                    if !reflected {
                        let cost = sqrt(max(1.0 - eta * eta * (1.0 - c * c), 0.0))
                        ld = normalize(rd * eta + m * (eta * c - cost))
                        side = -1.0
                    }
                    if dot(n, ld) * side <= 0.0 || dot(ng, ld) * side <= 0.0 || dot(m, ld) * side <= 0.0 { break }
                    let nv_m = abs(dot(n, v))
                    let nl_m = abs(dot(n, ld))
                    let denominator = nv_m * dot(n, m)
                    if denominator <= 0.0 { break }
                    let g1v = 2.0 * nv_m / (nv_m + sqrt(a2 + (1.0 - a2) * nv_m * nv_m))
                    let g1l = 2.0 * nl_m / (nl_m + sqrt(a2 + (1.0 - a2) * nl_m * nl_m))
                    var weight = g1v * g1l * c / denominator
                    if reflected {
                        nglossy = nglossy + 1.0
                        if nglossy > self.max_glossy { break }
                    } else {
                        ntrans = ntrans + 1.0
                        if ntrans > self.max_transmission { break }
                        weight = weight * (trans * eta * eta)
                    }
                    prev_pt = p
                    prev_ng = ng
                    tp = tp * weight
                    delta = 1.0
                    carry = 0.0
                    has_split = 0.0
                    rd = ld
                    ro = p
                    hit = self.spawn_trace(p, ng, rd, self.scene_scale.x * 5000000.0, f32(ti), vec2(1.0, -1.0))
                    continue
                }
                if solid {
                    let tr_rough = m13.z
                    if tr_rough <= 0.005 {
                        let event = self.solid_interface(rd, normalize(gn), ior, r_lobe.x)
                        if event.w > 0.5 {
                            nglossy = nglossy + 1.0
                            if nglossy > self.max_glossy { break }
                            delta = 1.0
                        } else {
                            ntrans = ntrans + 1.0
                            if ntrans > self.max_transmission { break }
                            tp = tp * trans
                        }
                        has_split = 0.0
                        rd = event.xyz
                        ro = p
                        prev_pt = p
                        prev_ng = ng
                        carry = 0.0
                        hit = self.spawn_trace(p, ng, rd, self.scene_scale.x * 5000000.0, f32(ti), vec2(1.0, -1.0))
                        continue
                    }
                    // Rough solid dielectric microfacet BSDF/BTDF (Walter 2007 + VNDF).
                    let eta = if front > 0.5 { 1.0 / ior } else { ior }
                    let g_al = self.aniso_alphas(tr_rough, m6.x, 0.005)
                    let gt = self.frame_tangent(ns, m6.y)
                    let v_loc = self.to_local_rot(ns, gt, v)
                    if self.brute < 0.5 && v_loc.z > 0.00001 {
                        if self.sun_on > 0.5 {
                            let ld_g = self.sun_sample(r_light)
                            let l_loc = self.to_local_rot(ns, gt, ld_g)
                            if dot(ng, ld_g) > 0.0 && l_loc.z > 0.00001 {
                                let fg = self.eval_rough_dielectric(v_loc, l_loc, eta, g_al.x, g_al.y, trans) * l_loc.z
                                if fg > 0.0 {
                                    let sh = self.shadow(p, ng, ld_g, self.scene_scale.x * 5000000.0, f32(ti), false, -1.0)
                                    if sh.w < 0.0 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                                    if sh.x + sh.y + sh.z > 0.0 {
                                        let omega = 6.28318530718 * (1.0 - self.sun_dir.w)
                                        lsum = lsum + self.clamp_contrib(tp * self.sun_radiance.xyz * sh.xyz * (omega * fg), lim_nee)
                                    }
                                }
                            }
                        }
                        let p_al_g = self.area_light_prob()
                        let u_nee_g = self.rand(pseed, sidx, 288u + b)
                        if p_al_g > 0.0 && u_nee_g < p_al_g {
                            let r_al = self.sobol2(sidx, pseed, 200u + b * 2u)
                            let u_tree = self.sobol2(sidx, pseed, 201u + b * 2u).x
                            let tr_pick = self.sample_light_tree(p, ng, u_tree)
                            let li_a = u32(tr_pick.x + 0.5)
                            let als = self.sample_area_light(li_a, p, r_al)
                            if als.valid > 0.5 {
                                let l_loc = self.to_local_rot(ns, gt, als.dir)
                                let tot_pdf = p_al_g * tr_pick.y * als.pdf
                                if dot(ng, als.dir) > 0.0 && l_loc.z > 0.00001 && tot_pdf > 0.0 {
                                    let fg = self.eval_rough_dielectric(v_loc, l_loc, eta, g_al.x, g_al.y, trans) * l_loc.z
                                    if fg > 0.0 {
                                        var tmax_a = self.scene_scale.x * 5000000.0
                                        if als.dist < self.scene_scale.x * 2500000.0 {
                                            tmax_a = max(als.dist - self.ray_error(p + als.dir * als.dist), 0.00001)
                                        }
                                        let sh = self.shadow(p, ng, als.dir, tmax_a, f32(ti), false, -1.0)
                                        if sh.w < 0.0 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                                        if sh.x + sh.y + sh.z > 0.0 {
                                            let r5_a = self.fetch_area_light(li_a, 5u)
                                            let vis_glossy = (u32(r5_a.x + 0.5) & 4u) != 0u
                                            var wg = 1.0
                                            if als.is_delta < 0.5 && vis_glossy {
                                                let pb_g = self.pdf_rough_dielectric(v_loc, l_loc, eta, g_al.x, g_al.y)
                                                wg = tot_pdf * tot_pdf / (tot_pdf * tot_pdf + pb_g * pb_g)
                                            }
                                            lsum = lsum + self.clamp_contrib(tp * als.radiance * sh.xyz * (fg / tot_pdf * wg), lim_nee)
                                        }
                                    }
                                }
                            }
                        } else if p_al_g < 0.9999 {
                            let p_env_g = 1.0 - p_al_g
                            let env_g = self.environment_sample(p, ng, r_env)
                            let ld_g = env_g.xyz
                            let pe_g = env_g.w * p_env_g
                            let l_loc = self.to_local_rot(ns, gt, ld_g)
                            if dot(ng, ld_g) > 0.0 && l_loc.z > 0.00001 && pe_g > 0.0 {
                                let fg = self.eval_rough_dielectric(v_loc, l_loc, eta, g_al.x, g_al.y, trans) * l_loc.z
                                if fg > 0.0 {
                                    let sh = self.shadow(p, ng, ld_g, self.scene_scale.x * 5000000.0, f32(ti), false, -1.0)
                                    if sh.w < 0.0 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                                    if sh.x + sh.y + sh.z > 0.0 {
                                        let pb_g = self.pdf_rough_dielectric(v_loc, l_loc, eta, g_al.x, g_al.y)
                                        var wg = 1.0
                                        if self.env_on > 0.5 || self.env_grid_dim < 0.5 { wg = pe_g * pe_g / (pe_g * pe_g + pb_g * pb_g) }
                                        lsum = lsum + self.clamp_contrib(tp * self.environment(ld_g) * sh.xyz * (fg / pe_g * wg), lim_nee)
                                    }
                                }
                            }
                        }
                    }
                    if v_loc.z <= 0.00001 { break }
                    let hg = self.sample_ggx_vndf(v_loc, g_al.x, g_al.y, r_bsdf)
                    let vh = dot(v_loc, hg)
                    if vh <= 0.000001 { break }
                    let fr_g = self.solid_fresnel(vh, eta)
                    let sint2 = eta * eta * (1.0 - vh * vh)
                    let g1_v = max(self.ggx_g1(v_loc, g_al.x, g_al.y), 0.000001)
                    var l_loc_g = vec3(0.0, 0.0, 0.0)
                    var g_wt = 0.0
                    var g_pdf = 0.0
                    var g_refl = 0.0
                    if fr_g >= 1.0 || sint2 >= 1.0 || r_lobe.x < fr_g {
                        l_loc_g = hg * (2.0 * vh) - v_loc
                        if l_loc_g.z <= 0.00001 { break }
                        let g2 = self.ggx_g2(v_loc, l_loc_g, g_al.x, g_al.y)
                        g_wt = clamp(g2 / g1_v, 0.0, 1.0)
                        g_pdf = max(fr_g, 0.00001) * self.pdf_ggx_vndf_reflect(v_loc, hg, g_al.x, g_al.y)
                        g_refl = 1.0
                    } else {
                        let cos_t = sqrt(max(1.0 - sint2, 0.0))
                        let l_raw = (vec3(0.0, 0.0, 0.0) - v_loc) * eta + hg * (eta * vh - cos_t)
                        if length(l_raw) <= 0.000001 { break }
                        l_loc_g = normalize(l_raw)
                        if l_loc_g.z >= (0.0 - 0.00001) { break }
                        let lh = dot(l_loc_g, hg)
                        if lh >= (0.0 - 0.000001) { break }
                        let g2 = self.ggx_g2(v_loc, vec3(l_loc_g.x, l_loc_g.y, 0.0 - l_loc_g.z), g_al.x, g_al.y)
                        let d_v = g1_v * vh * self.ggx_d_aniso(hg, g_al.x, g_al.y) / v_loc.z
                        let denom = eta * vh + lh
                        g_wt = trans * clamp(g2 / g1_v, 0.0, 1.0)
                        g_pdf = max(1.0 - fr_g, 0.00001) * d_v * (0.0 - lh) / max(denom * denom, 0.00000001)
                    }
                    if g_pdf <= 0.0 || g_wt <= 0.0 { break }
                    if g_refl > 0.5 {
                        nglossy = nglossy + 1.0
                        if nglossy > self.max_glossy { break }
                    } else {
                        ntrans = ntrans + 1.0
                        if ntrans > self.max_transmission { break }
                    }
                    tp = tp * g_wt
                    prev_pdf = g_pdf
                    prev_pt = p
                    prev_ng = ng
                    delta = if g_refl > 0.5 { 0.0 } else { 1.0 }
                    if b >= 2u {
                        let q = min(max(max(tp.x, tp.y), tp.z), 0.95)
                        if r_misc.y >= q { break }
                        tp = tp / q
                    }
                    rd = normalize(self.to_world_rot(ns, gt, l_loc_g))
                    ro = p
                    carry = 0.0
                    has_split = 0.0
                    hit = self.spawn_trace(p, ng, rd, self.scene_scale.x * 5000000.0, f32(ti), vec2(1.0, -1.0))
                    continue
                }
                var rx = r_lobe.x
                var far_sheet = false
                var ms_on = 1.0
                var eff_albedo = albedo
                var eff_spec_level = m5.w
                var eff_spec_tint = m5.xyz
                var eff_coat_w = m7.w
                var eff_sheen_w = m8.z
                var eff_sss_w = 0.0
                if m9.w > 0.0 && (m10.x > 0.0 || m10.y > 0.0 || m10.z > 0.0) {
                    eff_sss_w = m9.w
                }
                if material_class > 0.5 {
                    let haze = if self.frost_lobe() > 0.5 { self.thin_glass_haze(haze_rough) } else { 0.0 }
                    let fr = self.fresnel_dielectric(abs(dot(ng, v)), ior)
                    if self.frost_lobe() < 0.5 || r_lobe.y >= haze {
                        ro = p
                        if r_lobe.x < fr {
                            nglossy = nglossy + 1.0
                            if nglossy > self.max_glossy { break }
                            rd = rd - ng * (2.0 * dot(rd, ng))
                            delta = 1.0
                            prev_pt = p
                            prev_ng = ng
                            carry = 0.0
                            has_split = 0.0
                            hit = self.spawn_trace(p, ng, rd, self.scene_scale.x * 5000000.0, f32(ti), vec2(1.0, -1.0))
                        } else {
                            ntrans = ntrans + 1.0
                            if ntrans > self.max_transmission { break }
                            tp = tp * albedo * trans
                            carry = carry + hit.x
                            hit = self.thin_transmission_trace(p, ng, rd, ti)
                        }
                        continue
                    }
                    if self.frost_lobe() > 0.5 {
                        eff_coat_w = 0.0
                        eff_sheen_w = 0.0
                        eff_sss_w = 0.0
                        if r_lobe.x < fr {
                            metal = 1.0
                            eff_albedo = vec3(1.0, 1.0, 1.0)
                            eff_spec_tint = vec3(1.0, 1.0, 1.0)
                            ms_on = 0.0
                        } else {
                            metal = 0.0
                            eff_spec_level = 0.0
                            if (r_lobe.x - fr) / (1.0 - fr) < trans {
                                v = v - ng * (2.0 * dot(v, ng))
                                ng = -ng
                                ns = -ns
                                if dot(ns, v) <= 0.0 { ns = ng }
                                far_sheet = true
                            }
                        }
                        rx = r_lobe.y / haze
                    }
                }
                let fd_leaf = (ior - 1.0) / (ior + 1.0)
                let f0 = mix(vec3(fd_leaf * fd_leaf, fd_leaf * fd_leaf, fd_leaf * fd_leaf), albedo, metal)
                let kd = albedo * (1.0 - metal)
                let alpha = rough * rough
                var ps = 0.0
                let leaf_on = through > 0.0 && trans <= 0.0
                var leaf_n = ns
                var kt = vec3(0.0, 0.0, 0.0)
                if leaf_on {
                    if dot(ns, v) <= 0.0 { leaf_n = ng }
                    kt = self.fetch_mat_row(mi, 8u).xyz * (1.0 - metal)
                    ps = self.spec_prob(f0, kd * (1.0 - through) + kt * through, max(dot(leaf_n, v), 0.0001))
                }
                // The last bounce has no continuation to share the estimate with.
                let last = b + 1u >= nb
                let alphas = self.aniso_alphas(rough, m6.x, 0.03)
                let coat_r = clamp(m8.x, 0.03, 1.0)
                let p_base = vec4(eff_albedo, metal)
                let p_spec = vec4(eff_spec_tint, eff_spec_level)
                let p_rough = vec4(alphas.x, alphas.y, ior, ms_on)
                let p_coat = vec4(m7.xyz, eff_coat_w)
                let p_cs = vec4(coat_r * coat_r, m8.y, eff_sheen_w, clamp(m8.w, 0.07, 1.0))
                let p_ss = vec4(m9.xyz, eff_sss_w)
                let aniso_rot = m6.y
                // Next events: uniform solar disc plus the smooth sky.
                if self.brute < 0.5 {
                    if self.sun_on > 0.5 {
                        let ld = self.sun_sample(r_light)
                        var n_nee = ns
                        if dot(ng, ld) > 0.0 && dot(ns, ld) <= 0.0 { n_nee = ng }
                        let nl = dot(n_nee, ld)
                        var f = vec3(0.0, 0.0, 0.0)
                        var c = 0.0
                        var take = nl > 0.0 && dot(ng, ld) > 0.0
                        if leaf_on {
                            let ev = self.leaf_eval(ld, leaf_n, ng, v, kd, kt, f0, alpha, through, ps)
                            take = ev.pb > 0.0
                            f = ev.f
                            c = ev.c
                        }
                        if take {
                            let sh = self.shadow(p, ng, ld, self.scene_scale.x * 5000000.0, f32(ti), far_sheet, -1.0)
                            if sh.w < 0.0 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                            if sh.x + sh.y + sh.z > 0.0 {
                                let omega = 6.28318530718 * (1.0 - self.sun_dir.w)
                                let e = self.sun_radiance.xyz * omega
                                if !leaf_on {
                                    let tn = self.frame_tangent(n_nee, aniso_rot)
                                    let vl = self.to_local_rot(n_nee, tn, v)
                                    let ll = self.to_local_rot(n_nee, tn, ld)
                                    f = self.principled_eval(vl, ll, p_base, p_spec, p_rough, p_coat, p_cs, p_ss)
                                    c = nl * self.shading_correction(ng, n_nee, v, ld)
                                }
                                lsum = lsum + self.clamp_contrib(tp * f * e * sh.xyz * c, lim_nee)
                            }
                        }
                    }
                    let p_al_p = self.area_light_prob()
                    let u_nee_p = self.rand(pseed, sidx, 288u + b)
                    if p_al_p > 0.0 && u_nee_p < p_al_p {
                        let r_al = self.sobol2(sidx, pseed, 200u + b * 2u)
                        let u_tree = self.sobol2(sidx, pseed, 201u + b * 2u).x
                        let tr_pick = self.sample_light_tree(p, ng, u_tree)
                        let li_a = u32(tr_pick.x + 0.5)
                        let als = self.sample_area_light(li_a, p, r_al)
                        if als.valid > 0.5 {
                            let ld_a = als.dir
                            var n_nee_a = ns
                            if dot(ng, ld_a) > 0.0 && dot(ns, ld_a) <= 0.0 { n_nee_a = ng }
                            let nl_a = dot(n_nee_a, ld_a)
                            let tot_pdf = p_al_p * tr_pick.y * als.pdf
                            var ev = PtLeafEval.new(vec3(0.0, 0.0, 0.0), 0.0, 0.0)
                            var take = nl_a > 0.0 && dot(ng, ld_a) > 0.0
                            if leaf_on {
                                ev = self.leaf_eval(ld_a, leaf_n, ng, v, kd, kt, f0, alpha, through, ps)
                                take = ev.pb > 0.0
                            }
                            if take && tot_pdf > 0.0 {
                                var tmax_a = self.scene_scale.x * 5000000.0
                                if als.dist < self.scene_scale.x * 2500000.0 {
                                    tmax_a = max(als.dist - self.ray_error(p + ld_a * als.dist), 0.00001)
                                }
                                let sh = self.shadow(p, ng, ld_a, tmax_a, f32(ti), far_sheet, -1.0)
                                if sh.w < 0.0 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                                if sh.x + sh.y + sh.z > 0.0 {
                                    var f = ev.f
                                    var c = ev.c
                                    var pb = ev.pb
                                    if !leaf_on {
                                        let tn = self.frame_tangent(n_nee_a, aniso_rot)
                                        let vl = self.to_local_rot(n_nee_a, tn, v)
                                        let ll = self.to_local_rot(n_nee_a, tn, ld_a)
                                        f = self.principled_eval(vl, ll, p_base, p_spec, p_rough, p_coat, p_cs, p_ss)
                                        pb = self.principled_pdf(vl, ll, p_base, p_spec, p_rough, p_coat, p_cs, p_ss)
                                        c = nl_a * self.shading_correction(ng, n_nee_a, v, ld_a)
                                    }
                                    let r5_a = self.fetch_area_light(li_a, 5u)
                                    let vis_glossy = (u32(r5_a.x + 0.5) & 4u) != 0u
                                    var w_a = 1.0
                                    if als.is_delta < 0.5 && vis_glossy && !(leaf_on && last) {
                                        w_a = self.mis(tot_pdf, pb)
                                    }
                                    lsum = lsum + self.clamp_contrib(tp * f * als.radiance * sh.xyz * (c / tot_pdf * w_a), lim_nee)
                                }
                            }
                        }
                    } else if p_al_p < 0.9999 {
                        let p_env_p = 1.0 - p_al_p
                        let env = self.environment_sample(p, ng, r_env)
                        let ld = env.xyz
                        let pe = env.w * p_env_p
                        var n_nee = ns
                        if dot(ng, ld) > 0.0 && dot(ns, ld) <= 0.0 { n_nee = ng }
                        let nl = dot(n_nee, ld)
                        var ev = PtLeafEval.new(vec3(0.0, 0.0, 0.0), 0.0, 0.0)
                        var take = nl > 0.0 && dot(ng, ld) > 0.0
                        if leaf_on {
                            ev = self.leaf_eval(ld, leaf_n, ng, v, kd, kt, f0, alpha, through, ps)
                            take = ev.pb > 0.0 && pe > 0.0
                        }
                        if take {
                            let sh = self.shadow(p, ng, ld, self.scene_scale.x * 5000000.0, f32(ti), far_sheet, -1.0)
                            if sh.w < 0.0 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                            if pe > 0.0 && sh.x + sh.y + sh.z > 0.0 {
                                var f = ev.f
                                var c = ev.c
                                var pb = ev.pb
                                if !leaf_on {
                                    let tn = self.frame_tangent(n_nee, aniso_rot)
                                    let vl = self.to_local_rot(n_nee, tn, v)
                                    let ll = self.to_local_rot(n_nee, tn, ld)
                                    f = self.principled_eval(vl, ll, p_base, p_spec, p_rough, p_coat, p_cs, p_ss)
                                    pb = self.principled_pdf(vl, ll, p_base, p_spec, p_rough, p_coat, p_cs, p_ss)
                                    c = nl * self.shading_correction(ng, n_nee, v, ld)
                                }
                                var w = 1.0
                                if self.env_on > 0.5 || self.env_grid_dim < 0.5 {
                                    if !leaf_on {
                                        w = pe * pe / (pe * pe + pb * pb)
                                    } else if !last {
                                        w = self.mis(pe, pb)
                                    }
                                }
                                lsum = lsum + self.clamp_contrib(tp * f * self.environment(ld) * sh.xyz * (c / pe * w), lim_nee)
                            }
                        }
                    }
                }
                // next event: an emissive triangle
                if self.n_lights > 0.5 && self.inv_light_power > 0.0 && self.brute < 0.5 {
                    let li = self.select_light(r_misc.x)
                    let lrec = self.fetch_light(li)
                    let lt = u32(lrec.x)
                    let l0 = self.fetch_tri(lt * 3u)
                    let l1 = self.fetch_tri(lt * 3u + 1u)
                    let l2 = self.fetch_tri(lt * 3u + 2u)
                    let su = sqrt(r_light.x)
                    let bw1 = su * (1.0 - r_light.y)
                    let bw2 = su * r_light.y
                    let lp = l0.xyz * (1.0 - su) + l1.xyz * bw1 + l2.xyz * bw2
                    let lnrm = normalize(self.cross3(l1.xyz - l0.xyz, l2.xyz - l0.xyz))
                    let nominal = normalize(lp - p)
                    let origin = self.offset_ray(p, ng, nominal)
                    var ld = lp - origin
                    var dist = length(ld)
                    ld = ld / dist
                    // A leaf sheet's density is measured between the physical points.
                    if leaf_on {
                        dist = length(lp - p)
                        ld = nominal
                    }
                    var n_nee = ns
                    if dot(ng, ld) > 0.0 && dot(ns, ld) <= 0.0 { n_nee = ng }
                    let nl = dot(n_nee, ld)
                    let lm2 = self.fetch_mat_row(u32(l0.w), 2u)
                    let cosl = if lm2.w > 0.5 { abs(dot(lnrm, -ld)) } else { max(dot(lnrm, -ld), 0.0) }
                    var ev = PtLeafEval.new(vec3(0.0, 0.0, 0.0), 0.0, 0.0)
                    var take = nl > 0.0 && dot(ng, ld) > 0.0
                    if leaf_on {
                        ev = self.leaf_eval(ld, leaf_n, ng, v, kd, kt, f0, alpha, through, ps)
                        take = ev.pb > 0.0
                    }
                    if take {
                        take = lrec.z > 0.0 && cosl > 0.0001 && dist > self.ray_error(p) + self.ray_error(lp)
                    }
                    if take && self.vol_albedo.w > 0.5 { take = self.covers(lt, bw1, bw2) }
                    if take {
                        let sh = self.shadow(p, ng, ld, dist - self.ray_error(lp), f32(ti), far_sheet, f32(lt))
                        if sh.w < 0.0 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                        if sh.x + sh.y + sh.z > 0.0 {
                            let lm = self.fetch_mat_row(u32(l0.w), 1u).xyz
                            var pl = 0.0
                            var w = 1.0
                            var f = ev.f
                            var c = ev.c
                            if leaf_on {
                                pl = dist * dist * lrec.z / max(cosl * lrec.y, self.scene_scale.y * 0.000000000025)
                                if !last { w = self.mis(pl, ev.pb) }
                            } else {
                                pl = dist * dist * lrec.z / max(cosl * lrec.y, self.scene_scale.y * 0.00000000000025)
                                let tn = self.frame_tangent(n_nee, aniso_rot)
                                let vl = self.to_local_rot(n_nee, tn, v)
                                let ll = self.to_local_rot(n_nee, tn, ld)
                                f = self.principled_eval(vl, ll, p_base, p_spec, p_rough, p_coat, p_cs, p_ss)
                                let pb = self.principled_pdf(vl, ll, p_base, p_spec, p_rough, p_coat, p_cs, p_ss)
                                w = pl * pl / (pl * pl + pb * pb)
                                c = nl * self.shading_correction(ng, n_nee, v, ld)
                            }
                            let term = self.clamp_contrib(tp * f * lm * sh.xyz * (c / pl * w), lim_nee)
                            if self.route_groups() > 0.5 && l2.w > 0.0 {
                                far = self.merge_group(far, self.group_term(term, l2.w), self.rand(pseed, sidx, 129u + b * 2u))
                                if self.finite3(far.xyz) < 0.5 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                            } else {
                                lsum = lsum + term
                            }
                        }
                    }
                }
                // continue the path
                if leaf_on {
                    let drawn = self.leaf_sample(r_lobe.x, r_bsdf, leaf_n, v, alpha, through, ps)
                    if drawn.w > 0.5 {
                        ndiff = ndiff + 1.0
                    } else {
                        nglossy = nglossy + 1.0
                        if nglossy > self.max_glossy { break }
                    }
                    let ev = self.leaf_eval(drawn.xyz, leaf_n, ng, v, kd, kt, f0, alpha, through, ps)
                    var below = 0.0
                    if dot(leaf_n, drawn.xyz) < 0.0 { below = 1.0 }
                    var far_side = 0.0
                    if drawn.w > 1.5 { far_side = 1.0 }
                    if ev.pb <= 0.0 || below != far_side { break }
                    tp = tp * ev.f * (ev.c / ev.pb)
                    prev_pdf = ev.pb
                    prev_pt = p
                    prev_ng = ng
                    delta = 0.0
                    if ndiff > self.max_diffuse { break }
                    if b >= 2u {
                        let q = min(max(max(tp.x, tp.y), tp.z), 0.95)
                        if r_misc.y >= q { break }
                        tp = tp / q
                    }
                    rd = drawn.xyz
                    ro = p
                    carry = 0.0
                    has_split = 1.0
                    split_point = p
                    hit = self.spawn_trace(p, ng, rd, self.scene_scale.x * 5000000.0, f32(ti), vec2(1.0, -1.0))
                    continue
                }
                var sample_n = ns
                var st = self.frame_tangent(sample_n, aniso_rot)
                var v_loc = self.to_local_rot(sample_n, st, v)
                var pr = self.principled_probs(v_loc.z, p_base, p_spec, p_rough, p_coat, p_cs, p_ss)
                // Random-walk volumetric subsurface scattering branch.
                if rx < pr.w {
                    let nv_c = clamp(v_loc.z, 0.0, 1.0)
                    let one = vec3(1.0, 1.0, 1.0)
                    let fd = (ior - 1.0) / (ior + 1.0)
                    let f0d = clamp(p_spec.xyz * clamp(fd * fd * 2.0 * p_spec.w, 0.0, 1.0), vec3(0.0, 0.0, 0.0), one)
                    var entry_w = (one - self.fresnel_schlick(f0d, nv_c)) * ((1.0 - metal) * eff_sss_w)
                    if eff_coat_w > 0.0 {
                        let fc = (p_cs.y - 1.0) / (p_cs.y + 1.0)
                        let f0c = clamp(fc * fc, 0.0, 1.0)
                        let fc_v = f0c + (1.0 - f0c) * pow(1.0 - nv_c, 5.0)
                        entry_w = entry_w * mix(one, p_coat.xyz, eff_coat_w) * (1.0 - eff_coat_w * fc_v)
                    }
                    if eff_sheen_w > 0.0 {
                        let e_v = self.sheen_albedo(nv_c, p_cs.w)
                        let tp_sh = max(max(p_ss.x, p_ss.y), p_ss.z)
                        entry_w = entry_w * clamp(1.0 - eff_sheen_w * tp_sh * e_v, 0.0, 1.0)
                    }
                    entry_w = entry_w / max(pr.w, 0.00001)
                    let sigma_t = vec3(1.0 / max(m10.x, 0.00001), 1.0 / max(m10.y, 0.00001), 1.0 / max(m10.z, 0.00001))
                    let alpha_s = self.sss_alpha(eff_albedo)
                    let in_n = -ng
                    var cur_p = self.offset_ray(p, in_n, in_n)
                    let sss_base = 320u + b * 162u
                    let u_in = vec2(self.rand(pseed, sidx, sss_base), self.rand(pseed, sidx, sss_base + 1u))
                    var cur_d = self.sample_cos(in_n, u_in)
                    var skip_in = f32(ti)
                    var tp_sss = one
                    var has_exit = 0.0
                    var ep = p
                    var en = ng
                    var eti = f32(ti)
                    let sss_steps = 32u
                    for step in 0..sss_steps {
                        let hbase = sss_base + 2u + step * 5u
                        let u_ch = self.rand(pseed, sidx, hbase)
                        let u_dist = self.rand(pseed, sidx, hbase + 1u)
                        let u_ph = vec2(self.rand(pseed, sidx, hbase + 2u), self.rand(pseed, sidx, hbase + 3u))
                        let sum_c = tp_sss.x + tp_sss.y + tp_sss.z
                        if sum_c <= 0.000001 { break }
                        let p0 = tp_sss.x / sum_c
                        let p1 = tp_sss.y / sum_c
                        let p2 = tp_sss.z / sum_c
                        var sig = sigma_t.z
                        if u_ch < p0 { sig = sigma_t.x } else if u_ch < p0 + p1 { sig = sigma_t.y }
                        let dist = (0.0 - log(max(1.0 - u_dist, 0.000001))) / sig
                        let h_in = self.trace(cur_p, cur_d, dist, 0.0, 0.0, skip_in, vec2(1.0, -1.0))
                        if h_in.y < -1.5 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                        if h_in.y >= 0.0 {
                            let tr_s = exp((vec3(0.0, 0.0, 0.0) - sigma_t) * h_in.x)
                            let pdf_s = max(p0 * tr_s.x + p1 * tr_s.y + p2 * tr_s.z, 0.000001)
                            tp_sss = tp_sss * tr_s / pdf_s
                            let hit_ti = u32(h_in.y)
                            let et0 = self.fetch_tri(hit_ti * 3u)
                            let et1 = self.fetch_tri(hit_ti * 3u + 1u)
                            let et2 = self.fetch_tri(hit_ti * 3u + 2u)
                            let ew0 = 1.0 - h_in.z - h_in.w
                            ep = et0.xyz * ew0 + et1.xyz * h_in.z + et2.xyz * h_in.w
                            en = normalize(self.cross3(et1.xyz - et0.xyz, et2.xyz - et0.xyz))
                            if dot(en, cur_d) < 0.0 { en = -en }
                            eti = h_in.y
                            has_exit = 1.0
                            break
                        }
                        let tr_v = exp((vec3(0.0, 0.0, 0.0) - sigma_t) * dist)
                        let pdf_v = max(p0 * sigma_t.x * tr_v.x + p1 * sigma_t.y * tr_v.y + p2 * sigma_t.z * tr_v.z, 0.000001)
                        tp_sss = tp_sss * (alpha_s * sigma_t * tr_v) / pdf_v
                        cur_p = cur_p + cur_d * dist
                        cur_d = normalize(self.sample_hg(cur_d, m10.w, u_ph))
                        skip_in = -1.0
                        if step >= 4u {
                            let q = min(max(max(tp_sss.x, tp_sss.y), tp_sss.z), 0.95)
                            if self.rand(pseed, sidx, hbase + 4u) >= q { break }
                            tp_sss = tp_sss / q
                        }
                    }
                    if has_exit < 0.5 { break }
                    tp = tp * entry_w * tp_sss
                    if self.brute < 0.5 {
                        if self.sun_on > 0.5 {
                            let ld_e = self.sun_sample(r_light)
                            let nl_e = dot(en, ld_e)
                            if nl_e > 0.0 {
                                let sh = self.shadow(ep, en, ld_e, self.scene_scale.x * 5000000.0, eti, false, -1.0)
                                if sh.w < 0.0 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                                if sh.x + sh.y + sh.z > 0.0 {
                                    let omega = 6.28318530718 * (1.0 - self.sun_dir.w)
                                    lsum = lsum + self.clamp_contrib(tp * self.sun_radiance.xyz * sh.xyz * (omega * nl_e * 0.31830988618), lim_nee)
                                }
                            }
                        }
                        let p_al_s = self.area_light_prob()
                        let u_nee_s = self.rand(pseed, sidx, 288u + b)
                        if p_al_s > 0.0 && u_nee_s < p_al_s {
                            let r_al = self.sobol2(sidx, pseed, 200u + b * 2u)
                            let u_tree = self.sobol2(sidx, pseed, 201u + b * 2u).x
                            let tr_pick = self.sample_light_tree(ep, en, u_tree)
                            let li_a = u32(tr_pick.x + 0.5)
                            let als = self.sample_area_light(li_a, ep, r_al)
                            if als.valid > 0.5 {
                                let nl_e = dot(en, als.dir)
                                let tot_pdf = p_al_s * tr_pick.y * als.pdf
                                if nl_e > 0.0 && tot_pdf > 0.0 {
                                    var tmax_a = self.scene_scale.x * 5000000.0
                                    if als.dist < self.scene_scale.x * 2500000.0 {
                                        tmax_a = max(als.dist - self.ray_error(ep + als.dir * als.dist), 0.00001)
                                    }
                                    let sh = self.shadow(ep, en, als.dir, tmax_a, eti, false, -1.0)
                                    if sh.w < 0.0 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                                    if sh.x + sh.y + sh.z > 0.0 {
                                        let pb_e = nl_e * 0.31830988618
                                        let r5_a = self.fetch_area_light(li_a, 5u)
                                        let vis_glossy = (u32(r5_a.x + 0.5) & 4u) != 0u
                                        var wg = 1.0
                                        if als.is_delta < 0.5 && vis_glossy {
                                            wg = tot_pdf * tot_pdf / (tot_pdf * tot_pdf + pb_e * pb_e)
                                        }
                                        lsum = lsum + self.clamp_contrib(tp * als.radiance * sh.xyz * (pb_e / tot_pdf * wg), lim_nee)
                                    }
                                }
                            }
                        } else if p_al_s < 0.9999 {
                            let p_env_s = 1.0 - p_al_s
                            let env_e = self.environment_sample(ep, en, r_env)
                            let nl_e = dot(en, env_e.xyz)
                            let pe_e = env_e.w * p_env_s
                            if pe_e > 0.0 && nl_e > 0.0 {
                                let sh = self.shadow(ep, en, env_e.xyz, self.scene_scale.x * 5000000.0, eti, false, -1.0)
                                if sh.w < 0.0 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                                if sh.x + sh.y + sh.z > 0.0 {
                                    let pb_e = nl_e * 0.31830988618
                                    var wg = 1.0
                                    if self.env_on > 0.5 || self.env_grid_dim < 0.5 { wg = pe_e * pe_e / (pe_e * pe_e + pb_e * pb_e) }
                                    lsum = lsum + self.clamp_contrib(tp * self.environment(env_e.xyz) * sh.xyz * (pb_e / pe_e * wg), lim_nee)
                                }
                            }
                        }
                    }
                    let ld_out = self.sample_cos(en, r_bsdf)
                    let nl_out = dot(en, ld_out)
                    if nl_out <= 0.0 { break }
                    prev_pdf = nl_out * 0.31830988618
                    prev_pt = ep
                    prev_ng = en
                    delta = 0.0
                    ndiff = ndiff + 1.0
                    if ndiff > self.max_diffuse { break }
                    if b >= 2u {
                        let q = min(max(max(tp.x, tp.y), tp.z), 0.95)
                        if r_misc.y >= q { break }
                        tp = tp / q
                    }
                    rd = ld_out
                    ro = ep
                    has_split = 0.0
                    carry = 0.0
                    hit = self.spawn_trace(ep, en, rd, self.scene_scale.x * 5000000.0, eti, vec2(1.0, -1.0))
                    continue
                }
                var l_loc = vec3(0.0, 0.0, 1.0)
                var sampled_diffuse = 0.0
                if rx < pr.w + pr.x {
                    let hc = self.sample_ggx_vndf(v_loc, p_cs.x, p_cs.x, r_bsdf)
                    l_loc = hc * (2.0 * dot(v_loc, hc)) - v_loc
                } else if rx < pr.w + pr.x + pr.y {
                    let hs = self.sample_ggx_vndf(v_loc, p_rough.x, p_rough.y, r_bsdf)
                    l_loc = hs * (2.0 * dot(v_loc, hs)) - v_loc
                } else {
                    let rr = sqrt(r_bsdf.x)
                    let phi = 6.28318530718 * r_bsdf.y
                    l_loc = vec3(rr * cos(phi), rr * sin(phi), sqrt(max(1.0 - r_bsdf.x, 0.0)))
                    sampled_diffuse = 1.0
                }
                var ld = normalize(self.to_world_rot(sample_n, st, l_loc))
                if dot(ng, ld) <= 0.0 {
                    sample_n = ng
                    st = self.frame_tangent(sample_n, aniso_rot)
                    v_loc = self.to_local_rot(sample_n, st, v)
                    pr = self.principled_probs(v_loc.z, p_base, p_spec, p_rough, p_coat, p_cs, p_ss)
                    if rx < pr.w { break }
                    if rx < pr.w + pr.x {
                        let hc = self.sample_ggx_vndf(v_loc, p_cs.x, p_cs.x, r_bsdf)
                        l_loc = hc * (2.0 * dot(v_loc, hc)) - v_loc
                        sampled_diffuse = 0.0
                    } else if rx < pr.w + pr.x + pr.y {
                        let hs = self.sample_ggx_vndf(v_loc, p_rough.x, p_rough.y, r_bsdf)
                        l_loc = hs * (2.0 * dot(v_loc, hs)) - v_loc
                        sampled_diffuse = 0.0
                    } else {
                        let rr = sqrt(r_bsdf.x)
                        let phi = 6.28318530718 * r_bsdf.y
                        l_loc = vec3(rr * cos(phi), rr * sin(phi), sqrt(max(1.0 - r_bsdf.x, 0.0)))
                        sampled_diffuse = 1.0
                    }
                    ld = normalize(self.to_world_rot(sample_n, st, l_loc))
                }
                // Every rough-sheet event consumes one diffuse depth.
                if self.frost_lobe() > 0.5 && material_class > 0.5 {
                    ndiff = ndiff + 1.0
                } else {
                    ndiff = ndiff + sampled_diffuse
                    if sampled_diffuse < 0.5 {
                        nglossy = nglossy + 1.0
                        if nglossy > self.max_glossy { break }
                    }
                }
                let nl = dot(sample_n, ld)
                if nl <= 0.0 || dot(ng, ld) <= 0.0 { break }
                let f = self.principled_eval(v_loc, l_loc, p_base, p_spec, p_rough, p_coat, p_cs, p_ss)
                let pb = self.principled_pdf(v_loc, l_loc, p_base, p_spec, p_rough, p_coat, p_cs, p_ss)
                if pb <= 0.0 { break }
                let corr = self.shading_correction(ng, sample_n, v, ld)
                tp = tp * f * (nl * corr / pb)
                prev_pdf = pb
                prev_pt = p
                prev_ng = ng
                delta = 0.0
                if ndiff > self.max_diffuse { break }
                if b >= 2u {
                    let q = min(max(max(tp.x, tp.y), tp.z), 0.95)
                    if r_misc.y >= q { break }
                    tp = tp / q
                }
                rd = ld
                ro = p
                carry = 0.0
                has_split = 0.0
                if self.frost_lobe() > 0.5 && far_sheet {
                    hit = self.thin_transmission_trace(p, ng, rd, ti)
                } else {
                    hit = self.spawn_trace(p, ng, rd, self.scene_scale.x * 5000000.0, f32(ti), vec2(1.0, -1.0))
                }
            }
            let peak = max(max(lsum.x, lsum.y), lsum.z)
            if self.preview_clamp > 0.0 && peak > self.preview_clamp { lsum = lsum * (self.preview_clamp / peak) }
            var result = PtLightSample.new(lsum)
            result.far = far
            return result
        }

        pixel: fn() {
            // The fragment's own pass-space position (dpi 1): each fragment
            // traces exactly the pixel it covers, independent of how the
            // tile quads were batched or aligned. `tile` only keeps the
            // draw calls apart (uniforms that differ are never batched).
            if self.route_groups() > 0.5 { self.write_group(vec4(0.0, 0.0, 0.0, -1.0)) }
            let pix = floor(self.world.xy)
            let px = u32(pix.x)
            let py = u32(pix.y)
            let auv = (pix + vec2(0.5, 0.5)) * self.inv_res
            var prev = self.accum_tex.sample_nearest(auv)
            if self.reset > 0.5 { prev = vec4(0.0, 0.0, 0.0, 0.0) }
            let n = prev.w
            if self.adaptive_min > 0.0 && n >= self.adaptive_min {
                let m = self.moment_tex.sample_nearest(auv)
                let vr = max(m.y - m.x * m.x, 0.0) / max(n, 1.0)
                if vr < self.adaptive_thresh * (m.x * m.x + 0.001) { return prev }
            }
            let pseed = self.hash2(self.hash2(px, py * 40503u), u32(self.seed))
            var acc = prev.xyz
            var cnt = n
            var samples = 0.0
            var far = vec4(0.0, 0.0, 0.0, 0.0)
            var rejected = 0.0
            var attempt = n
            if self.reset < 0.5 { attempt = attempt + self.rejected_tex.sample_nearest(auv).x }
            for s in 0..1 {
                let sample_index = u32(attempt)
                let split = self.radiance(px, py, pseed, sample_index)
                var l = split.base
                var next_far = far
                if self.route_groups() > 0.5 {
                    next_far = self.merge_group(far, split.far, self.rand(pseed, sample_index, 192u))
                }
                attempt = attempt + 1.0
                if self.finite3(l) > 0.5 && (self.route_groups() < 0.5 || self.finite3(next_far.xyz) > 0.5) {
                    // Preview-only relative clamp (CPU preview twin agrees):
                    // once a pixel has a mean, no single sample may exceed
                    // five times it. The absolute clamp alone leaves a dark
                    // pixel's late outlier hundreds of times its mean — a
                    // white dot that takes hundreds of frames to fade (the
                    // measured non-converging speckle in shadowed areas).
                    // Commonly-lit pixels relax the limit geometrically and
                    // converge; a pixel lit ONLY by a rare path (arrival
                    // probability well under one in five) can settle at the
                    // clamp floor instead of its true mean — an accepted
                    // preview bias. F12/final keeps the unbiased estimator
                    // (preview_clamp off).
                    if self.preview_clamp > 0.0 && cnt >= 8.0 {
                        let mean_peak = max(max(acc.x, acc.y), acc.z) / max(cnt, 1.0)
                        let limit = max(mean_peak * 5.0, 0.05)
                        let pk = max(max(l.x, l.y), l.z)
                        if pk > limit { l = l * (limit / pk) }
                    }
                    far = next_far
                    samples = samples + 1.0
                    cnt = cnt + 1.0
                    acc = acc + l
                } else {
                    rejected = rejected + 1.0
                }
            }
            // Each entry belongs to this dispatch, including base-only samples.
            if self.route_groups() > 0.5 && samples > 0.0 {
                self.write_group(vec4(far.xyz / samples, far.w))
            }
            if rejected > 0.0 { return vec4(acc, (0.0 - cnt) - 1.0) }
            return vec4(acc, cnt)
        }
    }
    mod.draw.PtCopy = mod.std.set_type_default() do #(DrawCopy::script_shader(vm)){
        ..mod.draw.DrawQuad
        color_format: @Rgba32F
        alpha_blend: false
        src_tex: texture_2d(float)
        reset: uniform(0.0)
        vertex: fn() {
            let clipped = self.geom.pos * self.rect_size + self.rect_pos
            self.pos = self.geom.pos
            self.world = vec4(clipped.x, clipped.y, self.draw_depth, 1.0)
            return self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
        }
        pixel: fn() {
            if self.reset > 0.5 { return vec4(0.0, 0.0, 0.0, 0.0) }
            return self.src_tex.sample_nearest(self.pos)
        }
    }

    // Every draw in the trace pass writes both attachments, including the
    // full-frame base copy. This layout also works with coupled write masks.
    mod.draw.PtCopyGroups = mod.draw.PtCopy{
        fb1: fragment_output(1, vec4f)
        fragment: fn() {
            self.fb0 = self.pixel()
            self.fb1 = vec4(0.0, 0.0, 0.0, -1.0)
        }
    }

    mod.draw.PtGroupGather = mod.std.set_type_default() do #(DrawGroupGather::script_shader(vm)){
        ..mod.draw.DrawQuad
        color_format: @Rgba32F
        alpha_blend: false
        atlas_tex: texture_2d(float)
        entry_tex: texture_2d(float)
        atlas_size: uniform(vec2f)
        tile_size: uniform(vec2f)
        native_inv: uniform(vec2f)
        cols: uniform(1.0)
        footprint: uniform(1.0)
        pixel: fn() {
            let at = floor(self.rect_pos + self.pos * self.rect_size)
            let cell = self.group_id - 1.0
            let row = floor(cell / self.cols)
            let local = at - vec2(cell - row * self.cols, row) * self.tile_size
            let old = self.atlas_tex.sample_nearest((at + vec2(0.5)) / self.atlas_size)
            let first = floor(local * self.footprint)
            let side = u32(max(self.footprint, 1.0))
            // A complete footprint adds one at every rung. One coarse pixel
            // can cover it all; native pixels each cover 1 / scale² of it.
            let weight = 1.0 / max(1.0, self.footprint * self.footprint)
            var sum = vec3(0.0)
            var w = 0.0
            for y in 0..side {
                for x in 0..side {
                    let q = first + vec2(f32(x), f32(y))
                    if q.x >= self.rung_rect.x && q.y >= self.rung_rect.y && q.x < self.rung_rect.z && q.y < self.rung_rect.w {
                        let e = self.entry_tex.sample_nearest((q + vec2(0.5)) * self.native_inv)
                        if e.w >= 0.0 {
                            w += weight
                            if e.w == self.group_id { sum += e.xyz * weight }
                        }
                    }
                }
            }
            if w == 0.0 { return old }
            return vec4((old.xyz * old.w + sum) / (old.w + w), old.w + w)
        }
    }
    mod.draw.PtGroupAtlasCopy = mod.draw.PtGroupGather{
        pixel: fn() {
            let at = floor(self.rect_pos + self.pos * self.rect_size)
            return self.atlas_tex.sample_nearest((at + vec2(0.5)) / self.atlas_size)
        }
    }
    mod.draw.PtGroupFar = mod.std.set_type_default() do #(DrawGroupFar::script_shader(vm)){
        ..mod.draw.DrawQuad
        color_format: @Rgba16F
        alpha_blend: false
        atlas_tex: texture_2d(float)
        gains_tex: texture_2d(float)
        grid: uniform(vec2f)
        gain_size: uniform(vec2f)
        group_count: uniform(0.0)
        pixel: fn() {
            var sum = vec3(0.0)
            var has_samples = 0.0
            let count = u32(self.group_count)
            let cols = u32(self.grid.x)
            let rows = u32(self.grid.y)
            for row in 0..rows {
                for col in 0..cols {
                    let k = row * cols + col
                    if k >= count { break }
                    let tile = self.atlas_tex.sample_nearest((vec2(f32(col), f32(row)) + self.pos) / self.grid)
                    let g = vec2(f32(k % u32(self.gain_size.x)), f32(k / u32(self.gain_size.x)))
                    let gain = self.gains_tex.sample_nearest((g + vec2(0.5)) / self.gain_size).xyz
                    sum += tile.xyz * gain
                    if tile.w > 0.0 { has_samples = 1.0 }
                }
            }
            return vec4(sum, has_samples)
        }
    }

    // A scene-edit hold is a display-space copy, independent of accumulation.
    mod.draw.PtHold = mod.std.set_type_default() do #(DrawHold::script_shader(vm)){
        ..mod.draw.DrawQuad
        alpha_blend: false
        src_tex: texture_2d(float)
        pixel: fn() { return self.src_tex.sample_nearest(self.pos) }
    }

    // The display's linear memory. Chooses, per native pixel, the current
    // rung's accumulated linear mean (bilinearly upsampled while coarse) or
    // last frame's carried linear value, in LINEAR radiance. The tonemap
    // then exposes the whole frame with ONE metered exposure — held and
    // fresh pixels alike — so a changing meter can never bake mismatched
    // brightness into held tiles. (The old design held POST-tonemap sRGB
    // pixels: during the early frames of a restart the 4x4 meter has too few
    // valid probes and swings, and every held tile kept the exposure it was
    // stamped with — the lingering dark/flat blocks after quick successive
    // restarts.)
    mod.draw.PtCarry = mod.std.set_type_default() do #(DrawCarry::script_shader(vm)){
        ..mod.draw.DrawQuad
        color_format: @Rgba32F
        alpha_blend: false
        src_tex: texture_2d(float)
        hold_tex: texture_2d(float)
        rej_tex: texture_2d(float)
        inv_res: uniform(vec2f)
        src_res: uniform(vec2f)
        coarse: uniform(0.0)
        hold_on: uniform(0.0)
        src_is_mean: uniform(0.0)
        vertex: fn() {
            let clipped = self.geom.pos * self.rect_size + self.rect_pos
            self.pos = self.geom.pos
            self.world = vec4(clipped.x, clipped.y, self.draw_depth, 1.0)
            return self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
        }
        // Bilinear over the coarse rung's per-texel means; a texel the sweep
        // has not reached carries no weight, so holes never bleed black in.
        coarse_mean: fn(p: vec2) -> vec4 {
            let f = p * self.src_res - vec2(0.5, 0.5)
            let i0 = floor(f)
            let fr = f - i0
            var sum = vec3(0.0, 0.0, 0.0)
            var wsum = 0.0
            var centre_ok = 0.0
            for j in 0..2 {
                for i in 0..2 {
                    let t = clamp(i0 + vec2(f32(i), f32(j)), vec2(0.0, 0.0), self.src_res - vec2(1.0, 1.0))
                    let c = self.src_tex.sample_nearest((t + vec2(0.5, 0.5)) * self.inv_res)
                    if c.w >= 0.5 {
                        let wx = if f32(i) > 0.5 { fr.x } else { 1.0 - fr.x }
                        let wy = if f32(j) > 0.5 { fr.y } else { 1.0 - fr.y }
                        let wgt = wx * wy + 0.0001
                        var linear = c.xyz
                        if self.src_is_mean < 0.5 { linear = c.xyz / max(c.w, 1.0) }
                        sum = sum + linear * wgt
                        wsum = wsum + wgt
                        centre_ok = 1.0
                    }
                }
            }
            if centre_ok < 0.5 || wsum <= 0.0 { return vec4(0.0, 0.0, 0.0, 0.0) }
            return vec4(sum / wsum, 1.0)
        }
        pixel: fn() {
            if self.coarse > 0.5 {
                let c = self.coarse_mean(self.pos)
                if c.w >= 0.5 { return c }
            } else {
                let c = self.src_tex.sample_nearest(self.pos)
                if c.w >= 0.5 {
                    var linear = c.xyz
                    if self.src_is_mean < 0.5 { linear = c.xyz / max(c.w, 1.0) }
                    return vec4(linear, 1.0)
                }
            }
            if self.hold_on > 0.5 {
                // A native pixel whose every attempted sample was rejected
                // (NaN or traversal overflow) would otherwise hold stale
                // coarse content forever; past eight rejected attempts the
                // hold drops and the raster shows through instead.
                var chronic = 0.0
                if self.coarse < 0.5 {
                    if self.rej_tex.sample_nearest(self.pos).x >= 8.0 {
                        let cur = self.src_tex.sample_nearest(self.pos)
                        if cur.w < 0.5 { chronic = 1.0 }
                    }
                }
                if chronic < 0.5 {
                    let held = self.hold_tex.sample_nearest(self.pos)
                    if held.w > 0.5 { return held }
                }
            }
            return vec4(0.0, 0.0, 0.0, 0.0)
        }
    }

    mod.draw.PtResolve = mod.std.set_type_default() do #(DrawResolve::script_shader(vm)){
        ..mod.draw.DrawQuad
        color_format: @Rgba32F
        alpha_blend: false
        src_tex: texture_2d(float)
        vertex: fn() {
            let clipped = self.geom.pos * self.rect_size + self.rect_pos
            self.pos = self.geom.pos
            self.world = vec4(clipped.x, clipped.y, self.draw_depth, 1.0)
            return self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
        }
        pixel: fn() {
            let c = self.src_tex.sample_nearest(self.pos)
            if c.w < 0.0 { return vec4(c.xyz, (0.0 - c.w) - 1.0) }
            return c
        }
    }

    mod.draw.PtReject = mod.std.set_type_default() do #(DrawReject::script_shader(vm)){
        ..mod.draw.DrawQuad
        color_format: @Rgba32F
        alpha_blend: false
        src_tex: texture_2d(float)
        prev_tex: texture_2d(float)
        reset: uniform(0.0)
        vertex: fn() {
            let clipped = self.geom.pos * self.rect_size + self.rect_pos
            self.pos = self.geom.pos
            self.world = vec4(clipped.x, clipped.y, self.draw_depth, 1.0)
            return self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
        }
        pixel: fn() {
            var n = self.prev_tex.sample_nearest(self.pos).x
            if self.reset > 0.5 { n = 0.0 }
            let c = self.src_tex.sample_nearest(self.pos)
            if c.w < 0.0 { n = n + 1.0 }
            return vec4(n, 0.0, 0.0, 1.0)
        }
    }

    mod.draw.PtMoments = mod.std.set_type_default() do #(DrawMoments::script_shader(vm)){
        ..mod.draw.DrawQuad
        color_format: @Rgba32F
        alpha_blend: false
        prev_tex: texture_2d(float)
        cur_tex: texture_2d(float)
        mom_tex: texture_2d(float)
        reset: uniform(0.0)
        vertex: fn() {
            let clipped = self.geom.pos * self.rect_size + self.rect_pos
            self.pos = self.geom.pos
            self.world = vec4(clipped.x, clipped.y, self.draw_depth, 1.0)
            return self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
        }
        pixel: fn() {
            var prev = self.prev_tex.sample_nearest(self.pos)
            let cur = self.cur_tex.sample_nearest(self.pos)
            var m = self.mom_tex.sample_nearest(self.pos)
            if self.reset > 0.5 {
                prev = vec4(0.0, 0.0, 0.0, 0.0)
                m = vec4(0.0, 0.0, 0.0, 0.0)
            }
            if cur.w > prev.w {
                let dn = cur.w - prev.w
                let s = (cur.xyz - prev.xyz) / dn
                let l = dot(s, vec3(0.2126, 0.7152, 0.0722))
                let n = m.z + 1.0
                m = vec4(m.x + (l - m.x) / n, m.y + (l * l - m.y) / n, n, 0.0)
            }
            return m
        }
    }

    // PtTrace with correctly rounded division, roots and vector forms: a sample is the CPU
    // twin's to the bit. It traces about 11% fewer paths per second, so only
    // `RenderSettings::exact` (the parity selftest, a host's Exact setting) draws it.
    mod.draw.PtTraceExact = mod.draw.PtTrace{precise_math: true}
    mod.draw.PtTraceFrost = mod.draw.PtTrace{frost_lobe: fn() -> f32 { return 1.0 }}
    mod.draw.PtTraceFrostExact = mod.draw.PtTraceFrost{precise_math: true}

    mod.draw.PtTraceGroups = mod.draw.PtTrace{
        fb1: fragment_output(1, vec4f)
        route_groups: fn() -> f32 { return 1.0 }
        write_group: fn(entry: vec4) { self.fb1 = entry }
        // Clamp in reference space before reservoir weighting: clamping the
        // survivor would discard the energy its inverse probability restores.
        group_term: fn(term: vec3, id: f32) -> vec4 {
            if self.finite3(term) < 0.5 { return vec4(1000000000000000000000000000000.0, 0.0, 0.0, id) }
            let peak = max(max(term.x, term.y), term.z)
            if self.preview_clamp > 0.0 && peak > self.preview_clamp {
                return vec4(term * (self.preview_clamp / peak), id)
            }
            return vec4(term, id)
        }

        // One representative group, with every group's expectation preserved.
        // Separate hash dimensions leave the path's Sobol samples untouched.
        merge_group: fn(a: vec4, b: vec4, r: f32) -> vec4 {
            if self.finite3(a.xyz) < 0.5 || self.finite3(b.xyz) < 0.5 {
                return vec4(1000000000000000000000000000000.0, 0.0, 0.0, 0.0)
            }
            if b.w == 0.0 { return a }
            if a.w == 0.0 { return b }
            if a.w == b.w { return vec4(a.xyz + b.xyz, a.w) }
            let wa = max(max(max(a.x, a.y), a.z), 0.00000000000000000001)
            let wb = max(max(max(b.x, b.y), b.z), 0.00000000000000000001)
            let pa = wa / (wa + wb)
            let pb = wb / (wa + wb)
            if r < pb { return vec4(b.xyz / pb, b.w) }
            return vec4(a.xyz / pa, a.w)
        }

    }
    mod.draw.PtTraceGroupsExact = mod.draw.PtTraceGroups{precise_math: true}
    mod.draw.PtTraceGroupsFrost = mod.draw.PtTraceGroups{frost_lobe: fn() -> f32 { return 1.0 }}
    mod.draw.PtTraceGroupsFrostExact = mod.draw.PtTraceGroupsFrost{precise_math: true}

    // The same eight carrying the medium.
    mod.draw.PtTraceVolume = mod.draw.PtTrace{
        volume_enabled: fn() -> f32 { return 1.0 }
        shadow_leg: fn(p: vec3, ng: vec3, rd: vec3, tmax: f32, skip: f32, block: vec2, from_point: bool) -> vec4 {
            // A medium point lies on no surface: no offset, no neighbour ladder.
            if from_point { return self.trace(p, rd, tmax, 0.0, 0.0, -1.0, block) }
            return self.spawn_trace(p, ng, rd, tmax, skip, block)
        }

        // Single scattering at one point from one family of light, each active one at even odds:
        // the emitters (when any), the sky, the sun (when on). `u` picks the family, and the
        // emitter with what is left of it; `share` scales `tint` for the segment's odds. `base`
        // returns the path's radiance with it added, 1e30 for a truncated walk.
        medium_direct: fn(point: vec3, rd: vec3, tint: vec3, share: f32, u: f32, pseed: u32, sidx: u32, b: u32, base_in: vec3, far_in: vec4) -> PtLightSample {
            var lsum = base_in
            var far = far_in
            let lights = self.n_lights > 0.5 && self.inv_light_power > 0.0
            var families = 1.0
            if lights { families = families + 1.0 }
            if self.sun_on > 0.5 { families = families + 1.0 }
            let pick = u * families
            let slot = min(floor(pick), families - 1.0)
            var family = slot
            if !lights { family = slot + 1.0 }
            let weight = tint * (share * families)
            var ld = vec3(0.0, 0.0, 1.0)
            var radiance = vec3(0.0, 0.0, 0.0)
            var pdf = 1.0
            var tmax = self.scene_scale.x * 5000000.0
            var target = -1.0
            var group = 0.0
            var valid = false
            if family < 0.5 {
                let li = self.select_light(pick - slot)
                let lrec = self.fetch_light(li)
                let lt = u32(lrec.x)
                let l0 = self.fetch_tri(lt * 3u)
                let l1 = self.fetch_tri(lt * 3u + 1u)
                let l2 = self.fetch_tri(lt * 3u + 2u)
                let r = self.sobol2(sidx, pseed, 265u + b * 4u)
                let su = sqrt(r.x)
                let bw1 = su * (1.0 - r.y)
                let bw2 = su * r.y
                let lp = l0.xyz * (1.0 - su) + l1.xyz * bw1 + l2.xyz * bw2
                let lnrm = normalize(self.cross3(l1.xyz - l0.xyz, l2.xyz - l0.xyz))
                let dist = length(lp - point)
                ld = normalize(lp - point)
                let lm2 = self.fetch_mat_row(u32(l0.w), 2u)
                let cosl = if lm2.w > 0.5 { abs(dot(lnrm, -ld)) } else { max(dot(lnrm, -ld), 0.0) }
                if lrec.z > 0.0 && cosl > 0.0001 && dist > self.ray_error(point) + self.ray_error(lp) {
                    valid = self.vol_albedo.w <= 0.5 || self.covers(lt, bw1, bw2)
                    radiance = self.fetch_mat_row(u32(l0.w), 1u).xyz
                    pdf = dist * dist * lrec.z / max(cosl * lrec.y, self.scene_scale.y * 0.00000000000025)
                    tmax = dist - self.ray_error(lp)
                    target = f32(lt)
                    group = l2.w
                }
            } else if family < 1.5 {
                let r = self.sobol2(sidx, pseed, 266u + b * 4u)
                if self.env_on > 0.5 {
                    let e = self.env_sample(r)
                    ld = e.xyz
                    pdf = e.w
                } else {
                    let z = 1.0 - 2.0 * r.x
                    let rr = sqrt(max(1.0 - z * z, 0.0))
                    let phi = 6.28318530718 * r.y
                    ld = self.to_world(self.world_up.xyz, vec3(rr * cos(phi), rr * sin(phi), z))
                    pdf = 0.07957747155
                }
                if pdf > 0.0 {
                    valid = true
                    radiance = self.environment(ld)
                }
            } else {
                ld = self.sun_sample(self.sobol2(sidx, pseed, 267u + b * 4u))
                let omega = 6.28318530718 * (1.0 - self.sun_dir.w)
                radiance = self.sun_radiance.xyz * omega
                valid = true
            }
            if valid {
                let sh = self.medium_shadow(point, ld, tmax, target)
                if sh.w < 0.0 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                var scale = self.henyey_greenstein(dot(rd, ld), self.vol_hi.w)
                if family < 1.5 { scale = scale / pdf }
                let term = weight * radiance * sh.xyz * scale
                if self.route_groups() > 0.5 && group > 0.0 {
                    far = self.merge_group(far, self.group_term(term, group), self.rand(pseed, sidx, 224u + b))
                    if self.finite3(far.xyz) < 0.5 { return PtLightSample.new(vec3(1000000000000000000000000000000.0, 0.0, 0.0)) }
                } else {
                    lsum = lsum + term
                }
            }
            var result = PtLightSample.new(lsum)
            result.far = far
            return result
        }
    }
    mod.draw.PtTraceVolumeExact = mod.draw.PtTraceVolume{precise_math: true}
    mod.draw.PtTraceVolumeFrost = mod.draw.PtTraceVolume{frost_lobe: fn() -> f32 { return 1.0 }}
    mod.draw.PtTraceVolumeFrostExact = mod.draw.PtTraceVolumeFrost{precise_math: true}
    mod.draw.PtTraceVolumeGroups = mod.draw.PtTraceGroups{
        volume_enabled: fn() -> f32 { return 1.0 }
        shadow_leg: mod.draw.PtTraceVolume.shadow_leg
        medium_direct: mod.draw.PtTraceVolume.medium_direct
    }
    mod.draw.PtTraceVolumeGroupsExact = mod.draw.PtTraceVolumeGroups{precise_math: true}
    mod.draw.PtTraceVolumeGroupsFrost = mod.draw.PtTraceVolumeGroups{frost_lobe: fn() -> f32 { return 1.0 }}
    mod.draw.PtTraceVolumeGroupsFrostExact = mod.draw.PtTraceVolumeGroupsFrost{precise_math: true}

    // The hybrid G-buffer of a masked scene: the raster drops the holes the rays pass through.
    mod.draw.PtGbufMasked = mod.draw.PtGbuf{
        tri_tex: texture_2d(float)
        attr_tex: texture_2d(float)
        mat_tex: texture_2d(float)
        atlas_tex: texture_2d(float)
        tri_inv: uniform(vec2f)
        attr_inv: uniform(vec2f)
        mat_inv: uniform(vec2f)
        tx: mod.draw.PtTrace.tx
        fetch_tri: mod.draw.PtTrace.fetch_tri
        fetch_attr: mod.draw.PtTrace.fetch_attr
        fetch_mat: mod.draw.PtTrace.fetch_mat
        tri_uv: mod.draw.PtTrace.tri_uv
        covers: mod.draw.PtTrace.covers
        fragment: fn() {
            let tri = floor(self.v_bary.w + 0.5)
            if !self.covers(u32(tri), self.v_bary.y, self.v_bary.z) { discard() }
            self.fb0 = vec4(tri, self.v_bary.y, self.v_bary.z, self.v_depth)
        }
    }

    mod.draw.PtGuide = mod.std.set_type_default() do #(DrawGuide::script_shader(vm)){
        // Inherit the exact traversal/offset/material helpers used by transport.
        ..mod.draw.PtTrace
        fb1: fragment_output(1, vec4f)
        fragment: fn() {
            var out0 = vec4(0.0, 0.0, 0.0, -1.0)
            var out1 = vec4(1.0, 1.0, 1.0, 0.0)
            let g = self.gbuf_tex.sample_nearest(self.pos)
            if g.x >= 0.0 {
                let ndc = vec2((self.world.x + self.jitter.x) * self.inv_res.x * 2.0 - 1.0, 1.0 - (self.world.y + self.jitter.y) * self.inv_res.y * 2.0)
                var rd = normalize(self.cam_fwd + self.cam_right * (ndc.x * self.cam_tan.x) + self.cam_up * (ndc.y * self.cam_tan.y))
                if self.ortho.x > 0.0 { rd = self.cam_fwd }
                let hit = self.guide_hit(vec4(g.w, g.x, g.y, g.z), rd)
                if hit.y >= 0.0 {
                    let ti = u32(hit.y)
                    let t0 = self.fetch_tri(ti * 3u)
                    let t1 = self.fetch_tri(ti * 3u + 1u)
                    let t2 = self.fetch_tri(ti * 3u + 2u)
                    let a0 = self.fetch_attr(ti * 4u)
                    let a1 = self.fetch_attr(ti * 4u + 1u)
                    let a2 = self.fetch_attr(ti * 4u + 2u)
                    let a3 = self.fetch_attr(ti * 4u + 3u)
                    let w0 = 1.0 - hit.z - hit.w
                    let e1 = t1.xyz - t0.xyz
                    let e2 = t2.xyz - t0.xyz
                    let gn = self.cross3(e1, e2)
                    var ng = normalize(gn)
                    if dot(ng, rd) >= 0.0 { ng = vec3(0.0, 0.0, 0.0) - ng }
                    var ns = normalize(a0.xyz * w0 + a1.xyz * hit.z + a2.xyz * hit.w)
                    if dot(ns, ng) < 0.0 { ns = vec3(0.0, 0.0, 0.0) - ns }
                    if dot(ns, ng) < 0.05 { ns = ng }
                    let uv = vec2(a0.w, a1.w) * w0 + vec2(a2.w, a3.x) * hit.z + vec2(a3.y, a3.z) * hit.w
                    let mi = u32(t0.w)
                    let m0 = self.fetch_mat_row(mi, 0u)
                    let m1 = self.fetch_mat_row(mi, 1u)
                    let m2 = self.fetch_mat_row(mi, 2u)
                    let m13 = self.fetch_mat_row(mi, 16u)
                    let bumped = self.mapped_normal(ti, mi, uv, ng, ns, -rd)
                    if bumped.w > 0.5 { ns = bumped.xyz }
                    var albedo = m0.xyz
                    if m2.z > 0.0 {
                        let m3 = self.fetch_mat_row(mi, 3u)
                        let tc = self.atlas_tex.sample_nearest(m3.xy + fract(uv) * m3.zw).xyz
                        albedo = albedo * pow(tc, vec3(2.2, 2.2, 2.2))
                    }
                    var depth = g.w
                    if hit.y != g.x {
                        let p = t0.xyz * w0 + t1.xyz * hit.z + t2.xyz * hit.w
                        depth = dot(p - self.cam_pos, self.cam_fwd)
                    }
                    out0 = vec4(ns, depth)
                    if (m1.x + m1.y + m1.z) <= 0.0 && m13.x < 0.5 {
                        out1 = vec4(clamp(albedo, vec3(0.0, 0.0, 0.0), vec3(1.0, 1.0, 1.0)), 1.0)
                    }
                }
            }
            self.fb0 = out0
            self.fb1 = out1
        }
    }

    mod.draw.PtAtrous = mod.std.set_type_default() do #(DrawAtrous::script_shader(vm)){
        ..mod.draw.DrawQuad
        color_format: @Rgba32F
        alpha_blend: false
        src_tex: texture_2d(float)
        guide_tex: texture_2d(float)
        mom_tex: texture_2d(float)
        albedo_tex: texture_2d(float)
        inv_res: uniform(vec2f)
        step: uniform(1.0)
        sigma_l: uniform(4.0)
        geom_weight: uniform(1.0)
        scene_scale: uniform(0.0)
        // x = 1 on pass 0 (normalize by sample count + demodulate by albedo AOV),
        // y = 1 on final pass (remodulate filtered irradiance by albedo AOV).
        pass_flags: uniform(vec2f)
        // Absolute luminance sigma (radiance units), fading as 1/sqrt(N):
        // at one sample per pixel the moment variance is identically zero
        // and the edge-stopping weight otherwise refuses to smooth at all —
        // which is exactly the salt-and-pepper the coarse rungs must not
        // show. Converged pixels leave the variance term in charge.
        sigma_floor: uniform(0.0)
        vertex: fn() {
            let clipped = self.geom.pos * self.rect_size + self.rect_pos
            self.pos = self.geom.pos
            self.world = vec4(clipped.x, clipped.y, self.draw_depth, 1.0)
            return self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
        }
        bspline: fn(i: u32) -> f32 {
            if i == 2u { return 0.375 }
            if i == 1u || i == 3u { return 0.25 }
            return 0.0625
        }
        demod_floor: fn(a: vec3) -> vec3 {
            return max(a, vec3(0.04, 0.04, 0.04))
        }
        pixel: fn() {
            // Pass-space pixel coordinates, so the quad can cover only the
            // coarse rung's sub-rect and still address the right texels.
            let uv = self.world.xy * self.inv_res
            let c = self.src_tex.sample_nearest(uv)
            let g = self.guide_tex.sample_nearest(uv)
            let alb = self.albedo_tex.sample_nearest(uv)
            let n = max(c.w, 1.0)
            let demod_c = self.geom_weight > 0.5 && alb.w > 0.5
            let alb_c = self.demod_floor(alb.xyz)
            var cc = c.xyz
            if self.pass_flags.x > 0.5 {
                cc = c.xyz / n
                if demod_c { cc = cc / alb_c }
            }
            // 3x3 Gaussian variance pre-filter prevents noisy single-pixel
            // variance estimates from freezing speckled pixels.
            var var_sum = 0.0
            var var_w = 0.0
            for vy in 0..3 {
                for vx in 0..3 {
                    let voff = vec2(f32(vx) - 1.0, f32(vy) - 1.0) * self.inv_res
                    let mq = self.mom_tex.sample_nearest(uv + voff)
                    let wx = if vx == 1u { 0.5 } else { 0.25 }
                    let wy = if vy == 1u { 0.5 } else { 0.25 }
                    let wv = wx * wy
                    var_sum = var_sum + max(mq.y - mq.x * mq.x, 0.0) * wv
                    var_w = var_w + wv
                }
            }
            var sd = sqrt((var_sum / max(var_w, 0.0001)) / n)
            if demod_c {
                let la = max(dot(alb_c, vec3(0.2126, 0.7152, 0.0722)), 0.04)
                sd = sd / la
            }
            let lc = dot(cc, vec3(0.2126, 0.7152, 0.0722))
            let inv_l = 1.0 / (self.sigma_l * sd + self.sigma_floor / sqrt(n) + 0.0005)
            var sum = cc
            var wsum = 1.0
            var nb = vec3(0.0, 0.0, 0.0)
            var nbw = 0.0
            for j in 0..5 {
                for i in 0..5 {
                    if i == 2u && j == 2u { continue }
                    let off = vec2(f32(i) - 2.0, f32(j) - 2.0) * (self.step * self.inv_res)
                    let q = self.src_tex.sample_nearest(uv + off)
                    let gq = self.guide_tex.sample_nearest(uv + off)
                    if q.w < 0.5 { continue }
                    let aq = self.albedo_tex.sample_nearest(uv + off)
                    var qc = q.xyz
                    if self.pass_flags.x > 0.5 {
                        qc = q.xyz / max(q.w, 1.0)
                        if self.geom_weight > 0.5 && aq.w > 0.5 {
                            qc = qc / self.demod_floor(aq.xyz)
                        }
                    }
                    let lq = dot(qc, vec3(0.2126, 0.7152, 0.0722))
                    var w = self.bspline(i) * self.bspline(j)
                    if self.geom_weight > 0.5 {
                        if (alb.w > 0.5) != (aq.w > 0.5) {
                            w = 0.0
                        } else if g.w < 0.0 {
                            if gq.w >= 0.0 { w = 0.0 }
                        } else {
                            if gq.w < 0.0 { w = 0.0 }
                            let wn = pow(max(dot(g.xyz, gq.xyz), 0.0), 32.0)
                            let wz = exp((0.0 - abs(g.w - gq.w)) / (abs(g.w) * 0.03 * self.step + self.scene_scale * 0.0000005))
                            w = w * wn * wz
                        }
                    }
                    // The plain (edge-aware, luminance-blind) neighbourhood:
                    // the firefly test below needs a mean the outlier itself
                    // cannot veto through the luminance edge-stopper.
                    nb = nb + qc * w
                    nbw = nbw + w
                    w = w * exp((0.0 - abs(lq - lc)) * inv_l)
                    sum = sum + qc * w
                    wsum = wsum + w
                }
            }
            var res = sum / wsum
            if self.pass_flags.x > 0.5 && nbw > 0.5 {
                let nbm = nb / nbw
                let nbl = dot(nbm, vec3(0.2126, 0.7152, 0.0722))
                if lc > 4.0 * nbl + 0.02 {
                    res = nbm
                }
            }
            if self.pass_flags.y > 0.5 && demod_c {
                res = res * alb_c
            }
            return vec4(res, c.w)
        }
    }

    mod.draw.PtTonemap = mod.std.set_type_default() do #(DrawTonemap::script_shader(vm)){
        ..mod.draw.DrawQuad,
        ..mod.draw.ToneCurves,
        src_tex: texture_2d(float)
        mom_tex: texture_2d(float)
        gbuf_tex: texture_2d(float)
        attr_tex: texture_2d(float)
        tri_tex: texture_2d(float)
        mat_tex: texture_2d(float)
        hold_tex: texture_2d(float)
        far_tex: texture_2d(float)
        guide_tex: texture_2d(float)
        albedo_tex: texture_2d(float)
        far_size: uniform(vec2f)
        far_scale: uniform(0.0)
        guide_on: uniform(0.0)
        far_light: fn() -> vec3 {
            let native = self.pos / self.inv_res
            let grid = native / self.far_scale - vec2(0.5)
            let f = fract(grid)
            var guide = vec4(0.0)
            if self.guide_on > 0.5 { guide = self.guide_tex.sample_nearest(self.pos) }
            var sum = vec3(0.0)
            var weights = 0.0
            // The guide can reject all four taps: a wall seen edge-on, a small
            // part at another depth, detail seen through a window. Such a pixel
            // takes the taps' plain bilinear blend; it never drops the light.
            var plain = vec3(0.0)
            var plain_weights = 0.0
            for y in 0..2 {
                for x in 0..2 {
                    let cell = clamp(floor(grid) + vec2(f32(x), f32(y)), vec2(0.0), self.far_size - vec2(1.0))
                    let light = self.far_tex.sample_nearest((cell + vec2(0.5)) / self.far_size)
                    if light.w > 0.0 {
                        let bilinear = mix(1.0 - f.x, f.x, f32(x)) * mix(1.0 - f.y, f.y, f32(y))
                        var w = bilinear
                        if self.guide_on > 0.5 {
                            let lo = cell * self.far_scale
                            let hi = min(lo + vec2(self.far_scale), vec2(1.0) / self.inv_res)
                            let g = self.guide_tex.sample_nearest((lo + hi) * 0.5 * self.inv_res)
                            if (g.w < 0.0) != (guide.w < 0.0) { w = 0.0 }
                            if g.w >= 0.0 && guide.w >= 0.0 {
                                let wn = max(dot(g.xyz, guide.xyz), 0.0)
                                w *= wn * wn * exp(-abs(g.w - guide.w) / max(abs(guide.w) * 0.02, 0.000001))
                            }
                        }
                        sum += light.xyz * w
                        weights += w
                        plain += light.xyz * bilinear
                        plain_weights += bilinear
                    }
                }
            }
            if weights > 0.0 { return sum / weights }
            if plain_weights > 0.0 { return plain / plain_weights }
            return vec3(0.0)
        }
        inv_res: uniform(vec2f)
        exposure: uniform(1.0)
        // The host's white balance on the linear light, before the exposure.
        white_balance: uniform(vec3(1.0, 1.0, 1.0))
        // x = 1: the shared AgX look at the exposure as given (y its contrast,
        // z its saturation); x = 0: metered ACES (`DisplayCurve`).
        display_curve: uniform(vec4(0.0, 1.0, 1.0, 0.0))
        sky_display: uniform(0.0)
        view_mode: uniform(0.0)
        attr_inv: uniform(vec2f)
        tri_inv: uniform(vec2f)
        mat_inv: uniform(vec2f)
        light_dir: uniform(vec3f)
        gbuf_on: uniform(0.0)
        src_is_mean: uniform(0.0)
        untraced_transparent: uniform(0.0)
        // Resolution ladder: the accumulation of the current rung occupies
        // the top-left `src_res` texels of the native-size buffer. `coarse`
        // is on below native; the display then bilinearly upsamples per-texel
        // means. `hold_on` keeps last frame's finished display pixels under
        // any pixel the current rung has not reached yet, so a rung replaces
        // the previous picture tile by tile with no flash back to the raster.
        src_res: uniform(vec2f)
        coarse: uniform(0.0)
        hold_on: uniform(0.0)
        tx: fn(i: u32, inv: vec2) -> vec2 {
            return (vec2(f32(i & 2047u), f32(i >> 11u)) + vec2(0.5, 0.5)) * inv
        }
        // A pixel no tile has reached yet shows the lit G-buffer (albedo x
        // a hemisphere lambert), never black — the preview reads as the
        // model from its first frame and the tiles replace it as they land.
        fallback: fn() -> vec3 {
            if self.gbuf_on < 0.5 { return vec3(0.07, 0.07, 0.08) }
            let g = self.gbuf_tex.sample_nearest(self.pos)
            if g.x < 0.0 { return vec3(0.16, 0.18, 0.22) }
            let ti = u32(g.x)
            let a0 = self.attr_tex.sample_nearest(self.tx(ti * 4u, self.attr_inv))
            let a1 = self.attr_tex.sample_nearest(self.tx(ti * 4u + 1u, self.attr_inv))
            let a2 = self.attr_tex.sample_nearest(self.tx(ti * 4u + 2u, self.attr_inv))
            let w0 = 1.0 - g.y - g.z
            let n = normalize(a0.xyz * w0 + a1.xyz * g.y + a2.xyz * g.z)
            let mi = u32(self.tri_tex.sample_nearest(self.tx(ti * 3u, self.tri_inv)).w)
            let albedo = self.mat_tex.sample_nearest(self.tx(mi * u32(#(crate::pack::MATERIAL_ROWS as f32)), self.mat_inv)).xyz
            let l = abs(dot(n, self.light_dir))
            return albedo * (0.35 + 0.65 * l)
        }
        vertex: fn() {
            let clipped = self.geom.pos * self.rect_size + self.rect_pos
            self.pos = self.geom.pos
            self.world = vec4(clipped.x, clipped.y, self.draw_depth, 1.0)
            return self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
        }
        // Over-range colour keeps its hue. The curve per channel drives every
        // channel of a far over-range saturated colour toward 1, so a bright
        // crimson emitter shows magenta and a bright orange one yellow. Past
        // the display range the peak channel takes the curve and the others
        // keep their ratio to it; in range the per-channel curve is unchanged.
        aces_kept: fn(x: vec3) -> vec3 {
            let per_channel = self.aces(x)
            let peak = max(max(x.x, x.y), x.z)
            if peak <= 1.0 { return per_channel }
            let kept = x * (self.aces(vec3(peak, peak, peak)).x / peak)
            return mix(per_channel, kept, smoothstep(1.0, 2.0, peak))
        }
        // Linear light to the display (sRGB-encoded): the host's white
        // balance and `exposure`, then its curve. The AgX look is the one a
        // realtime picture of the same scene goes through, so the two meet.
        to_display: fn(linear: vec3, exposure: float) -> vec3 {
            let x = linear * self.white_balance * exposure
            if self.display_curve.x > 0.5 {
                return self.agx_look_fit(x, self.display_curve.y, self.display_curve.z)
            }
            return pow(self.aces_kept(x), vec3(0.4545454, 0.4545454, 0.4545454))
        }
        // A fixed 4x4 log-average meter is robust to a bright doorway or a
        // few fireflies and costs no readback. It only lifts dark frames:
        // calibrated daylight at EV 0 is never dimmed. The 16x ceiling maps
        // a 0.005-radiance room to a visible mid-shadow while retaining the
        // existing exposure control as a creative offset.
        metered_exposure: fn() -> f32 {
            // A host that states its display transform states its exposure.
            if self.display_curve.x > 0.5 { return self.exposure }
            var sum_log = 0.0
            var valid = 0.0
            for y in 0..4 {
                for x in 0..4 {
                    let uv = vec2((f32(x) + 0.5) * 0.25, (f32(y) + 0.5) * 0.25)
                    let c = self.hold_tex.sample_nearest(uv)
                    if c.w >= 0.5 {
                        let luminance = max(dot(c.xyz, vec3(0.2126, 0.7152, 0.0722)), 0.0001)
                        sum_log = sum_log + log(luminance)
                        valid = valid + 1.0
                    }
                }
            }
            if valid < 8.0 { return self.exposure }
            let log_average = exp(sum_log / valid)
            return self.exposure * clamp(0.08 / log_average, 1.0, 16.0)
        }
        // Bilinear over the coarse rung's per-texel MEANS; a texel the sweep
        // has not reached carries no weight, so holes never bleed black in.
        coarse_mean: fn(p: vec2) -> vec4 {
            let f = p * self.src_res - vec2(0.5, 0.5)
            let i0 = floor(f)
            let fr = f - i0
            var sum = vec3(0.0, 0.0, 0.0)
            var wsum = 0.0
            var centre_ok = 0.0
            for j in 0..2 {
                for i in 0..2 {
                    let t = clamp(i0 + vec2(f32(i), f32(j)), vec2(0.0, 0.0), self.src_res - vec2(1.0, 1.0))
                    let c = self.src_tex.sample_nearest((t + vec2(0.5, 0.5)) * self.inv_res)
                    if c.w >= 0.5 {
                        let wx = if f32(i) > 0.5 { fr.x } else { 1.0 - fr.x }
                        let wy = if f32(j) > 0.5 { fr.y } else { 1.0 - fr.y }
                        let wgt = wx * wy + 0.0001
                        sum = sum + (c.xyz / max(c.w, 1.0)) * wgt
                        wsum = wsum + wgt
                        centre_ok = 1.0
                    }
                }
            }
            if centre_ok < 0.5 || wsum <= 0.0 { return vec4(0.0, 0.0, 0.0, 0.0) }
            return vec4(sum / wsum, 1.0)
        }
        pixel: fn() {
            if self.view_mode > 0.5 && self.view_mode < 4.5 {
                let duv = self.pos * (self.src_res * self.inv_res)
                if self.view_mode < 1.5 {
                    let c = self.src_tex.sample_nearest(duv)
                    let s = clamp(c.w / 256.0, 0.0, 1.0)
                    return vec4(s, 1.0 - abs(s - 0.5) * 2.0, 1.0 - s, 1.0)
                }
                if self.view_mode < 2.5 {
                    let c = self.src_tex.sample_nearest(duv)
                    let m = self.mom_tex.sample_nearest(duv)
                    let vr = sqrt(max(m.y - m.x * m.x, 0.0) / max(c.w, 1.0)) / (abs(m.x) + 0.05)
                    let s = clamp(vr * 4.0, 0.0, 1.0)
                    return vec4(s, s, s, 1.0)
                }
                if self.view_mode < 3.5 {
                    let g = self.guide_tex.sample_nearest(self.pos)
                    if g.w < 0.0 { return vec4(0.08, 0.09, 0.11, 1.0) }
                    let a = self.albedo_tex.sample_nearest(self.pos)
                    let srgb = pow(clamp(a.xyz, vec3(0.0, 0.0, 0.0), vec3(1.0, 1.0, 1.0)), vec3(0.4545454, 0.4545454, 0.4545454))
                    return vec4(srgb, 1.0)
                }
                let g = self.guide_tex.sample_nearest(self.pos)
                if g.w < 0.0 { return vec4(0.08, 0.09, 0.11, 1.0) }
                return vec4(g.xyz * 0.5 + vec3(0.5, 0.5, 0.5), 1.0)
            }
            // The carried LINEAR display (PtCarry): the current rung where
            // it has data, last frame's carried value elsewhere. One metered
            // exposure below applies to all of it alike — held pixels can
            // never keep a stale exposure.
            let c = self.hold_tex.sample_nearest(self.pos)
            if c.w < 0.5 {
                // Interactive hosts composite the trace OVER their own
                // realtime frame: an untraced pixel is transparent so the
                // raster shows until a tile lands. F12/track keep the lit
                // G-buffer fallback (they draw on a flat editor background).
                if self.untraced_transparent > 0.5 { return vec4(0.0, 0.0, 0.0, 0.0) }
                return vec4(self.to_display(self.fallback(), self.exposure), 1.0)
            }
            var linear = c.xyz
            if self.far_scale > 0.0 { linear += self.far_light() }
            // The engine sky already owns its display transform. A primary
            // miss therefore passes through unchanged; surfaces retain the
            // tracer's exposure and output curve.
            if self.sky_display > 0.5 {
                let g = self.gbuf_tex.sample_nearest(self.pos)
                if g.x < 0.0 {
                    return vec4(clamp(linear, vec3(0.0, 0.0, 0.0), vec3(1.0, 1.0, 1.0)), 1.0)
                }
            }
            return vec4(self.to_display(linear, self.metered_exposure()), 1.0)
        }
    }

    mod.draw.PtView = mod.std.set_type_default() do #(DrawView::script_shader(vm)){
        ..mod.draw.DrawQuad
        view_tex: texture_2d(float)
        pixel: fn() {
            return self.view_tex.sample(self.pos)
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawGbuf {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub view_proj: Mat4f,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawTrace {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawCopy {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawGroupGather {
    #[deref] pub draw_super: DrawQuad,
    #[live] pub rung_rect: Vec4f,
    #[live] pub group_id: f32,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawGroupFar {
    #[deref] pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawHold {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawResolve {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawCarry {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawReject {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawMoments {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawGuide {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawAtrous {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawTonemap {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawView {
    #[deref]
    pub draw_super: DrawQuad,
}

/// What the settings panel edits. Any change restarts accumulation.
/// How the tone map puts the traced light on the display.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DisplayCurve {
    /// ACES, a colour past white keeping its hue, under a log-average meter that lifts a dark
    /// frame up to 16x above `exposure` and never dims one: for a host that leaves the
    /// exposure to the tracer.
    MeteredAces,
    /// The shared AgX look (`mod.draw.ToneCurves`' `agx_look_fit`) at `exposure` as given, with
    /// no meter: `contrast` is its slope about mid-grey and `saturation` its punch (1 = the
    /// stock look). For a host whose realtime picture goes through that look: given the
    /// realtime picture's exposure and white balance too, the traced picture of the same scene
    /// and light shows as the realtime one would.
    AgxLook { contrast: f32, saturation: f32 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenderSettings {
    /// Stop after this many samples per pixel (0 = never).
    pub target_spp: u32,
    pub max_bounces: u32,
    pub max_diffuse: u32,
    pub max_glossy: u32,
    pub max_transmission: u32,
    /// Hue-preserving peak radiance clamp on direct lighting (`0` = disabled).
    pub clamp_direct: f32,
    /// Hue-preserving peak radiance clamp on indirect lighting (`0` = disabled).
    pub clamp_indirect: f32,
    /// Explicit biased firefly suppression for interactive previews. `None`
    /// is the unbiased reference/final estimator.
    pub preview_clamp: Option<f32>,
    pub exposure: f32,
    /// The white balance on the linear light before the exposure (1, 1, 1: as traced).
    /// Display-only, like `exposure` and `curve`.
    pub white_balance: [f32; 3],
    /// The curve that puts the exposed light on the display.
    pub curve: DisplayCurve,
    pub denoise: bool,
    pub denoise_sigma: f32,
    /// Adaptive sampling: pixels stop after `adaptive_min` samples once
    /// their relative variance drops below `adaptive_thresh`. 0 = off.
    pub adaptive_min: u32,
    pub adaptive_thresh: f32,
    /// The most GPU time a trace step may take (seconds) while nothing else in the window moves:
    /// how long a first acted frame may wait behind a step. Infinite: no bound, the steps grow to
    /// `TILES_PER_FRAME_MAX`.
    pub frame_budget: f64,
    /// Something else in the window moves this frame (the person acts, an animation runs): a
    /// trace step stays within the frame's slack (the display interval less the window frame's
    /// GPU time and `SLICE_MARGIN_MS`), so the frames they watch come on time.
    pub interactive: bool,
    /// 0 beauty (denoised when denoise is on), 1 spp heatmap, 2 relative noise,
    /// 3 albedo AOV, 4 normal AOV, 5 raw undenoised beauty.
    pub view_mode: u32,
    /// 0 normal, 1 shading normals, 2 albedo (primary hit only).
    pub debug_mode: u32,
    /// Diagnostic: BSDF-sampling-only transport (no NEE, no MIS).
    pub brute: bool,
    /// Diagnostic: with debug_mode 6, return (hit tri, t, tp.x) entering this bounce.
    pub dbg_b: f32,
    /// Rasterize the primary hit (pinhole only; forced off with bokeh).
    pub hybrid_primary: bool,
    /// Traversal step bound per ray (nodes visited); the CPU twin uses the
    /// same bound so a capped ray is capped on both sides.
    pub max_steps: u32,
    /// Shadow-ray self-occlusion skin in scene units: next-event rays ignore
    /// blockers closer than this to the surface they leave (stacked
    /// nearly coincident construction layers otherwise black each other out).
    /// Negative = automatic ([`crate::pack::PackedScene::auto_shadow_skin`]);
    /// 0 disables the skin (unbiased reference).
    pub shadow_skin: f32,
    /// Untraced pixels come out transparent (alpha 0) instead of the lit
    /// G-buffer fallback, so a host can composite the accumulation over its
    /// own realtime frame. Display-only; does not invalidate samples.
    pub untraced_transparent: bool,
    /// The resolution ladder: the first pass covers the WHOLE frame at a
    /// coarse fraction of native (upscaled for display), then each rung
    /// doubles the resolution — full frame per rung — until native, and only
    /// then samples accumulate. A complete traced picture lands within the
    /// first few budgeted dispatches instead of a spiral of tiles crawling
    /// across an empty frame. Off = native-only (headless/F12/parity runs).
    pub progressive: bool,
    /// Trace with `mod.draw.PtTraceExact`: correctly rounded arithmetic, so every sample is
    /// the CPU twin's to the bit, at about 11% of the throughput (1080p, 16 spp: 0.96
    /// against 1.07-1.10 Mpaths/s). Off = the fast trace, whose samples differ from the
    /// twin's by rounding.
    pub exact: bool,
}

impl Default for RenderSettings {
    fn default() -> Self {
        Self {
            target_spp: 1024,
            max_bounces: 8,
            max_diffuse: 4,
            max_glossy: 16,
            max_transmission: 16,
            clamp_direct: 0.0,
            clamp_indirect: 0.0,
            preview_clamp: None,
            exposure: 1.0,
            white_balance: [1.0; 3],
            curve: DisplayCurve::MeteredAces,
            denoise: false,
            denoise_sigma: 4.0,
            // Off: a finite target_spp must mean that many samples in every
            // pixel. Adaptive stopping froze easy sunlit walls at ~64 spp
            // while the host spp counter kept climbing.
            adaptive_min: 0,
            adaptive_thresh: 0.0004,
            frame_budget: f64::INFINITY,
            interactive: false,
            view_mode: 0,
            debug_mode: 0,
            brute: false,
            dbg_b: -1.0,
            // The reference path uses per-pixel scrambled primary jitter.
            // Hybrid raster primaries remain an explicit preview option.
            hybrid_primary: false,
            max_steps: crate::bvh::MAX_STEPS,
            shadow_skin: -1.0,
            untraced_transparent: false,
            progressive: false,
            exact: false,
        }
    }
}

/// The copies `set_prepared` hands to the GPU, made wherever the caller likes.
pub struct PreparedUpload {
    /// Triangle, attribute, BVH, material and light data, in that order.
    data: [crate::pack::DataTex; 5],
    atlas: Option<crate::scene::Image>,
    indices: Vec<u32>,
    vertices: Vec<f32>,
}

impl PreparedUpload {
    pub fn new(packed: &PackedScene) -> Self {
        Self {
            data: [&packed.tri, &packed.attr, &packed.bvh, &packed.mat, &packed.light].map(Clone::clone),
            atlas: packed.atlas.clone(),
            indices: packed.raster_indices.clone(),
            vertices: packed.raster_verts.clone(),
        }
    }
}

/// One complete linear frame (`RayTracer::painted_frame`).
#[derive(Clone)]
pub struct PaintedFrame {
    pub texture: Texture,
    pub width: usize,
    pub height: usize,
    pub spp: f32,
    pub done: bool,
    pub rung_shift: u32,
    /// Increases with every newly painted frame.
    pub serial: u64,
}

/// Live numbers for the status bar / report.
#[derive(Clone, Debug, Default)]
pub struct RenderStats {
    pub width: usize,
    pub height: usize,
    /// Average samples issued per pixel. With adaptive off and a complete
    /// tile sweep, this equals the per-pixel accumulation count (`accum.w`).
    pub spp: f32,
    pub elapsed: f64,
    pub samples_total: f64,
    pub samples_per_sec: f64,
    pub frames: u32,
    /// Tile edge in pixels and tiles queued last frame.
    pub tile_edge: u32,
    pub tiles: u32,
    /// Resolution-ladder rung: 0 = native, k = tracing at native >> k.
    pub rung_shift: u32,
    pub last_frame_ms: f64,
    /// Latest completed trace command buffer and its hard target. Zero GPU
    /// samples means the backend has not reported one yet.
    pub gpu_time_ms: f64,
    pub gpu_budget_ms: f64,
    pub gpu_samples: u64,
    /// Trace steps that overran their slice.
    pub late_slices: u64,
    /// The tile count the steps climb at, and the median and p90 of its last completion times
    /// (ms; 0 while none).
    pub step_tiles: u32,
    pub step_median_ms: f64,
    pub step_p90_ms: f64,
    /// The trace pass's longest completion time since the restart (ms), and how many reported.
    pub step_max_ms: f64,
    pub steps_timed: u64,
    pub tri_count: usize,
    pub bvh_nodes: usize,
    pub bvh_depth: u32,
    pub done: bool,
    pub light_groups: u32,
    pub tile_scale: u32,
    pub gain_uploads: u64,
}

/// The group footprint grows with the square root of the group count.
fn group_scale(n: usize) -> u32 {
    if n == 0 { return 0; }
    ((n as f64).sqrt().ceil() as u32).next_power_of_two().max(4)
}

struct GroupTargets {
    tile: (usize, usize),
    grid: (usize, usize),
    atlas: [Texture; 2],
    atlas_ping: usize,
    /// Previous gather footprints in atlas texels, relative to each group's origin.
    last_rects: Vec<Rect>,
    far: Texture,
}

impl GroupTargets {
    fn new(cx: &mut Cx, size: (usize, usize), count: usize, scale: usize) -> Self {
        let tile = (size.0.div_ceil(scale), size.1.div_ceil(scale));
        let cols = (count as f64).sqrt().ceil() as usize;
        let grid = (cols, count.div_ceil(cols));
        let atlas = std::array::from_fn(|_| Texture::new_with_format(cx, TextureFormat::RenderRGBAf32 {
            size: TextureSize::Fixed { width: tile.0 * grid.0, height: tile.1 * grid.1 }, initial: true,
        }));
        let far = Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 {
            size: TextureSize::Fixed { width: tile.0, height: tile.1 }, initial: true,
        });
        Self { tile, grid, atlas, atlas_ping: 0, last_rects: Vec::new(), far }
    }
}

struct Stage {
    pass: DrawPass,
    draw_list: DrawList,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct GpuBudgetUpdate {
    tiles: u32,
    next_edge: u32,
    under_budget: u32,
}

/// The tile edge within [TILE_MIN, TILE_MAX]. Light groups pass their tile scale (at least 8) so
/// every traced tile is whole atlas footprints; ungrouped scenes pass 1 and keep the plain clamp.
fn aligned_edge(edge: u32, alignment: u32) -> u32 {
    if alignment <= 1 {
        return edge.clamp(TILE_MIN, TILE_MAX);
    }
    let lo = TILE_MIN.next_multiple_of(alignment);
    let hi = (TILE_MAX / alignment * alignment).max(lo);
    (edge / alignment * alignment).clamp(lo, hi)
}

/// What trace steps take on the GPU, at each tile edge the sweeps took (`EdgeTimes`): an edge
/// taken again resumes at the count its steps climbed to, and its times say what one tile costs
/// there (`sweep_edge`).
#[derive(Default)]
struct StepTimes {
    edges: Vec<EdgeTimes>,
}

/// What trace steps take on the GPU at one tile edge, by tile count: the last `COST_WINDOW`
/// completion times (ms) of the steps of each count in `STEP_COUNTS`, and the count the steps
/// climb at. A step's time is mostly that of its slowest tile, which depends on which tiles it
/// holds more than on how many (over a glass lid: one 128 px tile a median 6.6 ms, six to twelve
/// about 15 ms), so the times are read per count, not fitted. The steps take the largest count
/// whose time fits the slice: a count goes up when its p90 fits (the tail is the cost: one late
/// reading should not shrink the step) and down when its median does not. Since a step's tiles
/// run side by side, its time grows slower than its count: going up, the count goes straight to
/// the largest one that the p90 scaled by the count bounds within the slice, so a sweep's first
/// steps take a few frames to reach their size, not a few readings per count. An edge not read
/// before starts from one tile.
#[derive(Default)]
struct EdgeTimes {
    /// The tile edge (px) the times were read at.
    edge: u32,
    by_count: [VecDeque<f64>; STEP_COUNTS.len()],
    /// The count the steps climb at (an index into `STEP_COUNTS`).
    level: usize,
    /// Readings at this count before the count above is tried again: a count that went down
    /// stays down for `COST_WINDOW` readings.
    hold: u32,
}

impl StepTimes {
    fn at(&self, edge: u32) -> Option<&EdgeTimes> {
        self.edges.iter().find(|t| t.edge == edge)
    }

    /// A step's completion time at its tile `edge`, and the slice of the frame it is read on. A
    /// reading at the count in use may move the count up.
    fn add(&mut self, tiles: u32, edge: u32, ms: f64, slice_ms: f64) {
        let at = match self.edges.iter().position(|t| t.edge == edge) {
            Some(at) => at,
            None => {
                self.edges.push(EdgeTimes { edge, ..EdgeTimes::default() });
                self.edges.len() - 1
            }
        };
        self.edges[at].add(tiles, ms, slice_ms);
    }

    /// The next step's tiles at the sweep's `edge` for a frame of `slice_ms` (`EdgeTimes::plan`);
    /// one at an edge not read yet.
    fn plan(&mut self, edge: u32, slice_ms: f64) -> u32 {
        self.edges.iter_mut().find(|t| t.edge == edge).map_or(1, |t| t.plan(slice_ms))
    }

    /// One tile's own median time at `edge`, once one-tile steps reported there, and how many did.
    fn one_tile_ms(&self, edge: u32) -> Option<(f64, usize)> {
        let times = &self.at(edge)?.by_count[0];
        (!times.is_empty()).then(|| (quantile(times, 0.5), times.len()))
    }

    /// The most one tile takes at `edge`, as far as its steps tell: the least median of the
    /// counts read at least three times there (a step takes as long as its slowest tile, at least).
    fn one_tile_bound_ms(&self, edge: u32) -> Option<f64> {
        self.at(edge)?.by_count.iter().filter(|t| t.len() >= 3).map(|t| quantile(t, 0.5)).min_by(f64::total_cmp)
    }

    /// The count in use at `edge`, and the median and p90 of its times (zeros before any).
    fn in_use(&self, edge: u32) -> (u32, f64, f64) {
        let Some(t) = self.at(edge) else { return (1, 0.0, 0.0) };
        let times = &t.by_count[t.level];
        let (median, p90) = if times.is_empty() { (0.0, 0.0) } else { (quantile(times, 0.5), quantile(times, 0.9)) };
        (STEP_COUNTS[t.level], median, p90)
    }
}

impl EdgeTimes {
    fn add(&mut self, tiles: u32, ms: f64, slice_ms: f64) {
        let Some(at) = STEP_COUNTS.iter().position(|&k| k == tiles) else { return };
        let times = &mut self.by_count[at];
        times.push_back(ms);
        if times.len() > COST_WINDOW {
            times.pop_front();
        }
        if at != self.level {
            return;
        }
        self.hold = self.hold.saturating_sub(1);
        if self.hold == 0 && self.level + 1 < STEP_COUNTS.len() && times.len() >= 3 {
            let (p90, k) = (quantile(times, 0.9), STEP_COUNTS[at] as f64);
            if p90 <= slice_ms {
                let bounded = STEP_COUNTS.iter().rposition(|&n| n as f64 / k * p90 <= slice_ms).unwrap_or(at);
                self.level = bounded.max(at + 1);
            }
        }
    }

    /// The count in use for a frame of `slice_ms`, after going down past every count whose median
    /// does not fit. One tile always runs.
    fn plan(&mut self, slice_ms: f64) -> u32 {
        while self.level > 0 && self.by_count[self.level].len() >= 3 && quantile(&self.by_count[self.level], 0.5) > slice_ms {
            self.level -= 1;
            self.hold = COST_WINDOW as u32;
        }
        STEP_COUNTS[self.level]
    }
}

/// The value at quantile `q` of `values` (the nearest rank; `values` not empty).
fn quantile(values: &VecDeque<f64>, q: f64) -> f64 {
    let mut v: Vec<f64> = values.iter().copied().collect();
    v.sort_by(f64::total_cmp);
    v[((v.len() as f64 * q).ceil() as usize).clamp(1, v.len()) - 1]
}

/// The smallest tile edge (px) the sweeps take once trace steps report their times
/// (`sweep_edge`). A step carries a fixed cost beside its tiles (the whole frame carried over, per
/// light group: about 10 ms on a device with twenty), so a smaller edge only adds steps a sample:
/// the drum machine's shot fell to 16 px tiles, 82 steps a sample, half a sample a second.
const EDGE_HOLD: u32 = 64;

/// The coming sweep's tile edge, from the step times at the edge in use (`times`). A larger tile
/// carries more paths for little more time, so a sweep's tiles are as large as one tile's time
/// allows. One tile that takes more than a display interval (`interval_ms`; its own median of at
/// least three, read when the steps are down to one tile, as while the person acts) halves the
/// edge, never under `EDGE_HOLD`, and the edge stays under that one for the scene (`ceiling`). A
/// step of any count whose median is under half an interval doubles it: one tile takes no longer
/// than the step. An edge under `EDGE_HOLD` goes straight to it.
fn sweep_edge(times: &StepTimes, edge: u32, interval_ms: f64, ceiling: &mut u32, alignment: u32) -> u32 {
    let hold = aligned_edge(EDGE_HOLD, alignment);
    if edge < hold {
        return hold;
    }
    if let Some((_, readings)) = times.one_tile_ms(edge).filter(|&(a, _)| a > interval_ms && edge > hold) {
        if readings < 3 {
            return edge;
        }
        *ceiling = (*ceiling).min(edge);
        return aligned_edge(edge / 2, alignment).max(hold);
    }
    let up = aligned_edge(edge.saturating_mul(2), alignment);
    if up < *ceiling && times.one_tile_bound_ms(edge).is_some_and(|bound| bound <= interval_ms / 2.0) {
        up
    } else {
        edge
    }
}

/// Ladder adjustment for a frame on which the trace pass has not reported a
/// completion time since the last restart. `timing_ever` = the backend HAS
/// reported for this tracer before (Metal): hold the earned ladder and wait —
/// the host repaint interval proves nothing about GPU cost. On a backend
/// that never reports, the interval is the only clock, and it only means
/// something on a frame that actually traced (`dispatched`): an idle frame
/// (paused, done, host skip) must leave the earned ladder alone — resetting
/// there is what collapsed the tile after "done", so raising the sample
/// limit restarted the spiral at a tiny tile instead of continuing.
fn adapt_without_timing(
    tiles: u32,
    next_edge: u32,
    under_budget: u32,
    timing_ever: bool,
    dispatch_frames: u32,
    dispatched: bool,
    dt_ms: f64,
    budget_ms: f64,
    alignment: u32,
) -> GpuBudgetUpdate {
    let mut out = GpuBudgetUpdate {
        tiles: tiles.clamp(1, TILES_PER_FRAME_MAX),
        next_edge: aligned_edge(next_edge, alignment),
        under_budget,
    };
    if timing_ever || !dispatched {
        return out;
    }
    if dispatch_frames < 30 {
        // Bring-up: one conservative startup tile until the backend either
        // reports once or proves it never will. Do not infer headroom from
        // a fast CPU repaint.
        out.tiles = 1;
        out.next_edge = aligned_edge(out.next_edge.min(TILE_START), alignment);
        out.under_budget = 0;
        return out;
    }
    if dt_ms > (budget_ms.max(4.0) * 1.25).max(40.0) {
        // A late host frame is the only overrun signal left; halve. The
        // 40 ms floor keeps a host that deliberately ticks its accumulation
        // at ~30 Hz (the interactive pane) from reading its own tick as an
        // overrun.
        out.next_edge = aligned_edge(out.next_edge / 2, alignment);
        out.tiles = (out.tiles / 2).max(1);
        out.under_budget = 0;
        return out;
    }
    out.under_budget = out.under_budget.saturating_add(1);
    if out.under_budget >= 2 {
        out.under_budget = 0;
        if out.next_edge < TILE_MAX {
            out.next_edge = aligned_edge(out.next_edge * 3 / 2 / 8 * 8, alignment);
        } else if out.tiles < TILES_PER_FRAME_MAX {
            out.tiles = (out.tiles * 3 / 2).max(out.tiles + 1).min(TILES_PER_FRAME_MAX);
        }
    }
    out
}

/// `vol_lo` (box low, density), `vol_hi` (box high, anisotropy) and `vol_albedo` (albedo,
/// whether the pack is coverage-masked).
fn volume_uniforms(packed: &PackedScene) -> ([f32; 4], [f32; 4], [f32; 4]) {
    let masks = if packed.has_masks { 1.0 } else { 0.0 };
    match packed.volume.and_then(|v| v.bounds.map(|bounds| (v, bounds))) {
        Some((v, (lo, hi))) => (
            [lo.x, lo.y, lo.z, v.density],
            [hi.x, hi.y, hi.z, v.anisotropy],
            [v.albedo[0], v.albedo[1], v.albedo[2], masks],
        ),
        None => ([0.0; 4], [0.0; 4], [0.0, 0.0, 0.0, masks]),
    }
}

fn should_dispatch_trace(done: bool, paused: bool, skip_trace: bool, has_sweep: bool) -> bool {
    !done && !paused && !skip_trace && has_sweep
}

fn reached_sample_limit(target_spp: u32, spp: f32) -> bool {
    target_spp > 0 && spp >= target_spp as f32
}

/// The hold decision has no GPU state. A repeated restart keeps the original
/// picture; a completed startup sweep switches presentation to the new trace.
#[derive(Default)]
struct PresentationHold {
    holding: bool,
}

impl PresentationHold {
    fn restart(&mut self, hold: bool, has_picture: bool) -> bool {
        let capture = hold && has_picture && !self.holding;
        self.holding = hold && (self.holding || has_picture);
        capture
    }

    fn advance(&mut self, samples: f32, threshold: f32) -> bool {
        if self.holding && samples >= threshold {
            self.holding = false;
            return true;
        }
        false
    }
}

struct HeldPicture {
    texture: Texture,
    size: (usize, usize),
    source: Option<Texture>,
    stage: Stage,
    recorded: Option<u64>,
}

/// Everything the renderer keeps between frames.
pub struct RayTracer {
    packed: Option<Arc<PackedScene>>,
    group_targets: Option<GroupTargets>,
    gains_tex: Texture,
    gain_indices: std::collections::HashMap<u32, usize>,
    gain_values: Vec<f32>,
    gains_dirty: bool,
    // Recording and paint are distinct. Hosts can measure when a gain upload reached a view.
    recorded_gains: u64,
    presented_gains: u64,
    sky: SkyUniforms,
    environment: Option<(Arc<EnvironmentLight>, EnvironmentFrame)>,
    lights_source: Option<Vec<crate::lights::Light>>,
    lights_override: Option<crate::lights::PackedLights>,
    camera: crate::scene::Camera,
    tex_tri: Texture,
    tex_attr: Texture,
    tex_bvh: Texture,
    tex_mat: Texture,
    tex_light: Texture,
    tex_atlas: Texture,
    tex_env: Texture,
    tex_area_lights: Texture,
    tex_light_tree: Texture,
    raster_geom: Option<Geometry>,
    size: (usize, usize),
    target_size: (usize, usize),
    accum: Vec<Texture>,
    /// Linear display memory (see `PtCarry`): native-res ping-pong of the
    /// carried linear mean the tonemap exposes.
    display_linear: Vec<Texture>,
    display_ping: usize,
    /// Transient trace output; negative alpha marks one rejected sample.
    trace_scratch: Option<Texture>,
    /// This dispatch's mean reference light and dense id, or alpha -1 when skipped.
    far_entry: Option<Texture>,
    /// Per-pixel rejected-sample counters, ping-ponged with accumulation.
    rejected: Vec<Texture>,
    moments: Vec<Texture>,
    atrous: Vec<Texture>,
    gbuf: Option<Texture>,
    gbuf_depth: Option<Texture>,
    guide: Option<Texture>,
    albedo_guide: Option<Texture>,
    /// Tonemapped BGRA8 display targets, ping-ponged: last frame's finished
    /// image is the tonemap's per-pixel hold while the next rung sweeps.
    view: Vec<Texture>,
    /// Index of the view texture written LAST (what `view_texture` returns).
    view_ping: usize,
    presentation: PresentationHold,
    held_picture: Option<HeldPicture>,
    stages: Vec<Stage>,
    /// Repaint id and stages of the recording awaiting a whole paint.
    /// A draw call is not a paint: the ping-pong buffers must hold its writes
    /// before the next step reads them.
    recorded: Option<(u64, [bool; 15])>,
    /// The last whole-painted linear frame (`painted_frame`).
    painted: Option<PaintedFrame>,
    painted_serial: u64,
    /// When that recording was made, and when a wait for its paint was last logged.
    recorded_time: f64,
    wait_logged: f64,
    draw_gbuf: DrawGbuf,
    draw_copy: DrawCopy,
    draw_hold: DrawHold,
    draw_resolve: DrawResolve,
    draw_carry: DrawCarry,
    draw_reject: DrawReject,
    draw_trace: DrawTrace,
    /// Lazy variants: bits 3/2/1/0 select volume/groups/exact/frost; slot 0 uses `draw_trace`.
    draw_trace_variants: [Option<DrawTrace>; 16],
    /// The hybrid raster of a masked scene, made when one is first drawn.
    draw_gbuf_masked: Option<DrawGbuf>,
    /// The device cannot hold or trace this pack; only the raster fallback shows.
    trace_unsupported: bool,
    group_draws: Option<(DrawCopy, DrawGroupGather, DrawGroupGather, DrawGroupFar)>,
    draw_moments: DrawMoments,
    draw_guide: DrawGuide,
    draw_atrous: DrawAtrous,
    draw_tonemap: DrawTonemap,
    pub draw_view: DrawView,
    pub settings: RenderSettings,
    pub stats: RenderStats,
    ping: usize,
    frame: u32,
    seed: u32,
    /// Tile scheduler: edge (px), sweep cursor, and work issued per frame.
    tile_edge: u32,
    /// The edge the NEXT sweep will use (controller output).
    next_edge: u32,
    /// The smallest edge whose one tile took more than a display interval in this scene: the
    /// edge stays under it (`sweep_edge`).
    edge_ceiling: u32,
    /// The sweep: tiles in spiral order from the view centre outward
    /// (ring by Chebyshev distance, then by angle), rebuilt when the edge
    /// or the target size changes between sweeps; `sweep_index` walks it.
    sweep_order: Vec<(u32, u32)>,
    sweep_index: usize,
    sweep_key: (u32, usize, usize),
    tiles_per_frame: u32,
    /// Resolution ladder (progressive only): the trace covers the whole
    /// frame at `native >> rung_shift`, halving the shift each time a sweep
    /// completes, until 0 = native, where samples accumulate.
    rung_shift: u32,
    /// The sweep wrapped last frame; the next frame may advance the rung.
    sweep_wrapped: bool,
    /// Paused by the host (user stop, or the window lost focus): frames
    /// present the accumulation as it stands and trace nothing, and
    /// `wants_frame` stops asking for redraws once the last recording paints.
    paused: bool,
    /// A host change the last recording does not show yet (display settings,
    /// pause, framing): a finished or paused render records once more for it.
    display_stale: bool,
    /// `guide` matches the current view. A restart or a new view-projection
    /// clears it; the next frame without a restart recomputes the guide.
    guide_valid: bool,
    /// Skip tracing on this frame only (the host's interactive duty cycle);
    /// the post stages still run so the picture stays on screen.
    skip_trace: bool,
    paths_last_frame: f64,
    /// This sweep's trace steps, those that overran their slice, and the longest of them against
    /// its slice (ms): logged once a sweep.
    sweep_steps: u32,
    sweep_late: u32,
    sweep_late_ms: (f64, f64),
    /// The submission serial that holds the last recording, read once it painted, and when:
    /// one recording is on the GPU at a time.
    on_gpu: Option<(u64, f64)>,
    gpu_under_budget: u32,
    /// The backend has reported at least one completion time for the trace
    /// pass of THIS tracer. Once true, the host-interval fallback never
    /// touches the ladder again — a missing sample only means the buffer is
    /// still in flight (or the tracer sat idle), never that timing broke.
    timing_ever: bool,
    /// Frames that actually dispatched trace tiles since the scene was set
    /// (idle present frames don't count). Gates the no-timing bring-up.
    dispatch_frames: u32,
    /// The trace steps' times at the sweep's edge (`StepTimes`, `sweep_edge`).
    step_times: StepTimes,
    paths_done: f64,
    start_time: f64,
    last_time: f64,
    restart: bool,
    /// Explicit parent for the last stage (a host viewport's own pass); None
    /// = whatever pass is current at draw time.
    parent_pass: Option<DrawPassId>,
    /// Exact view-projection for the G-buffer raster (framing parity with a
    /// host's own rasterizer); None = built from the camera.
    view_proj_override: Option<Mat4f>,
    capture_pending: Vec<CaptureKind>,
    capture_tags: Vec<(TextureId, CaptureKind, f32, f64)>,
    capture_result: Vec<Capture>,
}

/// Which image to read back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureKind {
    /// The tonemapped BGRA8 view (4 bytes/px).
    View,
    /// The raw accumulation, RGBA32F (16 bytes/px): linear RGB sum + count.
    Accum,
    /// The denoised RGBA32F image (only when denoise is on).
    Denoised,
    /// RGBA32F diagnostic image; R is the rejected-sample count per pixel.
    Diagnostics,
    /// Gain-weighted linear group light at tile resolution (RGBA16F). Alpha is
    /// one for a footprint with samples, including when all gains are zero.
    LightGroups,
    /// Auxiliary surface albedo AOV (RGBA32F: linear RGB + demodulation mask).
    AlbedoAov,
    /// Auxiliary world-space shading normal + camera-forward depth AOV (RGBA32F).
    NormalDepthAov,
}

#[derive(Clone, Debug)]
pub struct Capture {
    pub kind: CaptureKind,
    pub width: usize,
    pub height: usize,
    pub bytes: Vec<u8>,
    /// Stats at the time the capture was requested.
    pub spp: f32,
    pub elapsed: f64,
}

/// Picture-level measurements printed by the track renderer.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DisplayMetrics {
    /// Rec. 709 luminance of the tonemapped image, in 0..1 display units.
    pub mean_luminance: f32,
    /// Fraction whose display luminance is greater than 8/255.
    pub above_eight_fraction: f32,
    /// Fraction more than four times the mean of its 9x9 neighbourhood.
    pub firefly_ratio: f32,
}

impl Capture {
    /// Decode the native RGBA32F or RGBA16F capture into linear floats.
    pub fn as_f32(&self) -> Vec<f32> {
        if self.kind == CaptureKind::LightGroups {
            return self.bytes.chunks_exact(2).map(|b| makepad_script::pod_heap::f16_to_f32(
                u16::from_le_bytes([b[0], b[1]]))).collect();
        }
        self.bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
    }

    pub fn rejected_samples(&self) -> u64 {
        if self.kind != CaptureKind::Diagnostics {
            return 0;
        }
        self.as_f32().chunks_exact(4).map(|p| p[0].max(0.0) as u64).sum()
    }

    pub fn display_metrics(&self) -> Option<DisplayMetrics> {
        if self.kind != CaptureKind::View
            || self.width == 0
            || self.height == 0
            || self.bytes.len() < self.width * self.height * 4
        {
            return None;
        }
        let luminance: Vec<f32> = self
            .bytes
            .chunks_exact(4)
            .take(self.width * self.height)
            .map(|pixel| {
                // Captured view bytes are BGRA8.
                (0.2126 * pixel[2] as f32 + 0.7152 * pixel[1] as f32 + 0.0722 * pixel[0] as f32)
                    / 255.0
            })
            .collect();
        let pixels = luminance.len();
        let mean_luminance = luminance.iter().sum::<f32>() / pixels as f32;
        let above_eight_fraction = luminance
            .iter()
            .filter(|&&value| value > 8.0 / 255.0)
            .count() as f32
            / pixels as f32;

        let stride = self.width + 1;
        let mut integral = vec![0.0f64; stride * (self.height + 1)];
        for y in 0..self.height {
            let mut row = 0.0f64;
            for x in 0..self.width {
                row += luminance[y * self.width + x] as f64;
                integral[(y + 1) * stride + x + 1] = integral[y * stride + x + 1] + row;
            }
        }
        let mut fireflies = 0usize;
        for y in 0..self.height {
            for x in 0..self.width {
                let x0 = x.saturating_sub(4);
                let y0 = y.saturating_sub(4);
                let x1 = (x + 5).min(self.width);
                let y1 = (y + 5).min(self.height);
                let sum = integral[y1 * stride + x1] - integral[y0 * stride + x1]
                    - integral[y1 * stride + x0]
                    + integral[y0 * stride + x0];
                let local_mean = sum / ((x1 - x0) * (y1 - y0)) as f64;
                if luminance[y * self.width + x] as f64 > 4.0 * local_mean {
                    fireflies += 1;
                }
            }
        }
        Some(DisplayMetrics {
            mean_luminance,
            above_eight_fraction,
            firefly_ratio: fireflies as f32 / pixels as f32,
        })
    }
}

const METER_KEY: f32 = 0.08;
const METER_MAX: f32 = 16.0;

/// CPU mirror of the tonemap shader's fixed-grid meter, used by parity tests.
pub fn metered_exposure_from_rgb(image: &[[f32; 3]], width: usize, height: usize, exposure: f32) -> f32 {
    if width == 0 || height == 0 || image.len() < width * height {
        return exposure;
    }
    let mut sum_log = 0.0f32;
    for grid_y in 0..4 {
        for grid_x in 0..4 {
            let x = ((grid_x * 2 + 1) * width / 8).min(width - 1);
            let y = ((grid_y * 2 + 1) * height / 8).min(height - 1);
            let pixel = image[y * width + x];
            let luminance = (0.2126 * pixel[0] + 0.7152 * pixel[1] + 0.0722 * pixel[2]).max(0.0001);
            sum_log += luminance.ln();
        }
    }
    exposure * (METER_KEY / (sum_log / 16.0).exp()).clamp(1.0, METER_MAX)
}

/// CPU mirror of the display curve.
pub fn tonemap_rgb(pixel: [f32; 3], exposure: f32) -> [f32; 3] {
    pixel.map(|linear| {
        let x = linear * exposure;
        let mapped = (x * (2.51 * x + 0.03) / (x * (2.43 * x + 0.59) + 0.14)).clamp(0.0, 1.0);
        mapped.powf(1.0 / 2.2)
    })
}

impl RayTracer {
    pub fn new(vm: &mut ScriptVm) -> Self {
        let draw_gbuf = DrawGbuf::script_new_with_default(vm);
        let draw_copy = DrawCopy::script_new_with_default(vm);
        let draw_hold = DrawHold::script_new_with_default(vm);
        let draw_resolve = DrawResolve::script_new_with_default(vm);
        let draw_carry = DrawCarry::script_new_with_default(vm);
        let draw_reject = DrawReject::script_new_with_default(vm);
        let draw_trace = DrawTrace::script_new_with_default(vm);
        let draw_moments = DrawMoments::script_new_with_default(vm);
        let draw_guide = DrawGuide::script_new_with_default(vm);
        let draw_atrous = DrawAtrous::script_new_with_default(vm);
        let draw_tonemap = DrawTonemap::script_new_with_default(vm);
        let draw_view = DrawView::script_new_with_default(vm);
        let cx = vm.cx_mut();
        let empty = |cx: &mut Cx| {
            Texture::new_with_format(
                cx,
                TextureFormat::VecRGBAf32 { width: 1, height: 1, data: Some(vec![0.0; 4]), updated: TextureUpdated::Full },
            )
        };
        let atlas = Texture::new_with_format(
            cx,
            TextureFormat::VecBGRAu8_32 { width: 1, height: 1, data: Some(vec![0xffff_ffff]), updated: TextureUpdated::Full },
        );
        let mut me = Self {
            packed: None,
            group_targets: None,
            gains_tex: empty(cx),
            gain_indices: Default::default(),
            gain_values: Vec::new(),
            gains_dirty: false,
            recorded_gains: 0,
            presented_gains: 0,
            sky: SkyUniforms::uniform_white(1.0),
            environment: None,
            lights_source: None,
            lights_override: None,
            camera: Default::default(),
            tex_tri: empty(cx),
            tex_attr: empty(cx),
            tex_bvh: empty(cx),
            tex_mat: empty(cx),
            tex_light: empty(cx),
            tex_atlas: atlas,
            tex_env: empty(cx),
            tex_area_lights: empty(cx),
            tex_light_tree: empty(cx),
            raster_geom: None,
            size: (0, 0),
            target_size: (0, 0),
            accum: Vec::new(),
            display_linear: Vec::new(),
            display_ping: 0,
            trace_scratch: None,
            far_entry: None,
            rejected: Vec::new(),
            moments: Vec::new(),
            atrous: Vec::new(),
            gbuf: None,
            gbuf_depth: None,
            guide: None,
            albedo_guide: None,
            view: Vec::new(),
            view_ping: 0,
            presentation: PresentationHold::default(),
            held_picture: None,
            stages: Vec::new(),
            recorded: None,
            painted: None,
            painted_serial: 0,
            recorded_time: 0.0,
            wait_logged: 0.0,
            draw_gbuf,
            draw_copy,
            draw_hold,
            draw_resolve,
            draw_carry,
            draw_reject,
            draw_trace,
            draw_trace_variants: Default::default(),
            draw_gbuf_masked: None,
            trace_unsupported: false,
            group_draws: None,
            draw_moments,
            draw_guide,
            draw_atrous,
            draw_tonemap,
            draw_view,
            settings: RenderSettings::default(),
            stats: RenderStats::default(),
            ping: 0,
            frame: 0,
            seed: 1,
            tile_edge: TILE_START,
            next_edge: TILE_START,
            sweep_order: Vec::new(),
            sweep_index: 0,
            sweep_key: (0, 0, 0),
            tiles_per_frame: 1,
            rung_shift: 0,
            sweep_wrapped: false,
            paused: false,
            display_stale: false,
            guide_valid: false,
            skip_trace: false,
            paths_last_frame: 0.0,
            sweep_steps: 0,
            sweep_late: 0,
            sweep_late_ms: (0.0, 0.0),
            on_gpu: None,
            gpu_under_budget: 0,
            timing_ever: false,
            dispatch_frames: 0,
            step_times: StepTimes::default(),
            edge_ceiling: u32::MAX,
            paths_done: 0.0,
            start_time: 0.0,
            last_time: 0.0,
            restart: true,
            parent_pass: None,
            view_proj_override: None,
            capture_pending: Vec::new(),
            capture_tags: Vec::new(),
            capture_result: Vec::new(),
        };
        me.restart = true;
        me
    }

    /// The last trace step's slice (ms) and the next sweep's tile edge.
    pub fn draw_budget(&self) -> (f64, u32) {
        (self.stats.gpu_budget_ms, self.next_edge)
    }

    /// Convenience for callers without a worker; packing runs on the calling thread.
    pub fn set_scene(&mut self, cx: &mut Cx, scene: &SceneInput) {
        let limit = cx.gpu_info().max_texture_size;
        self.set_packed(cx, Arc::new(PackedScene::pack_with_limit(scene, limit)), false);
        self.set_camera(scene.camera.clone());
        self.set_sun(&scene.sun, scene.up);
    }

    /// Upload a worker-produced pack, retaining its immutable geometry by Arc.
    /// Camera and environment remain the host's. With `hold`, keep the shown
    /// picture until the first complete sweep of the new accumulation.
    pub fn set_packed(&mut self, cx: &mut Cx, packed: Arc<PackedScene>, hold: bool) {
        let upload = PreparedUpload::new(&packed);
        self.set_prepared(cx, packed, upload, hold);
    }

    /// `set_packed` with the texture and geometry copies already made, so a worker can
    /// pay for them: this only moves the buffers into place.
    pub fn set_prepared(&mut self, cx: &mut Cx, packed: Arc<PackedScene>, upload: PreparedUpload, hold: bool) {
        self.hold_picture(cx, hold);
        // a backend that reports its times starts at the edge the law holds to (`EDGE_HOLD`)
        let start = if self.timing_ever { EDGE_HOLD } else { TILE_START };
        self.tile_edge = start;
        self.next_edge = start;
        self.edge_ceiling = u32::MAX;
        self.tiles_per_frame = 1;
        self.gpu_under_budget = 0;
        self.dispatch_frames = 0;
        self.step_times = StepTimes::default();
        let gpu = cx.gpu_info();
        let unsupported = if !gpu.float_color_targets {
            Some("the device has no float render targets")
        } else if !packed.fits_textures(gpu.max_texture_size) {
            Some("the scene's data textures exceed the device's texture size")
        } else {
            None
        };
        if let Some(reason) = unsupported {
            if !self.trace_unsupported {
                log!("raytrace: not tracing, {reason}");
            }
        }
        self.trace_unsupported = unsupported.is_some();
        let textures = [&self.tex_tri, &self.tex_attr, &self.tex_bvh, &self.tex_mat, &self.tex_light];
        for (tex, dt) in textures.into_iter().zip(upload.data) {
            *tex.get_format(cx) = TextureFormat::VecRGBAf32 {
                width: dt.width,
                height: dt.height,
                data: Some(dt.data),
                updated: TextureUpdated::Full,
            };
        }
        self.lights_override = self.lights_source.as_ref().map(|lights| {
            crate::lights::PackedLights::build(lights, packed.origin, packed.scene_scale)
        });
        self.upload_lights(cx, self.lights_override.as_ref().unwrap_or(&packed.area_lights));
        if let Some(atlas) = upload.atlas {
            *self.tex_atlas.get_format(cx) = TextureFormat::VecBGRAu8_32 {
                width: atlas.width,
                height: atlas.height,
                data: Some(atlas.data),
                updated: TextureUpdated::Full,
            };
        }
        let geom = self.raster_geom.get_or_insert_with(|| Geometry::new(cx));
        geom.update(cx, upload.indices, upload.vertices);
        self.stats.tri_count = packed.tri_count;
        self.stats.bvh_nodes = packed.accel.nodes.len();
        self.stats.bvh_depth = packed.accel.max_depth;
        let n = packed.light_groups.len();
        self.stats.light_groups = n as u32;
        self.stats.tile_scale = group_scale(n);
        if n != 0 { log!("raytrace light groups={} tile scale={}", n, self.stats.tile_scale); }
        self.gain_indices = packed.light_groups.iter().enumerate().map(|(i, &id)| (id, i)).collect();
        self.group_targets = None;
        self.gains_dirty = n != 0;
        let width = n.clamp(1, DATA_W);
        let height = n.max(1).div_ceil(width);
        self.gain_values = vec![0.0; width * height * 4];
        *self.gains_tex.get_format(cx) = TextureFormat::VecRGBAf32 {
            width, height, data: Some(self.gain_values.clone()), updated: TextureUpdated::Full,
        };
        self.packed = Some(packed);
        self.restart = true;
    }

    /// Change the RGB gains of named groups in this pack. Omitted groups keep
    /// their gains. A new pack starts with all gains zero.
    pub fn set_light_group_gains(&mut self, cx: &mut Cx, gains: &[(u32, [f32; 3])]) {
        let mut changed = false;
        for &(id, rgb) in gains {
            if let Some(&index) = self.gain_indices.get(&id) {
                let row = &mut self.gain_values[index * 4..index * 4 + 3];
                if row != rgb.as_slice() {
                    row.copy_from_slice(&rgb);
                    changed = true;
                }
            }
        }
        if changed {
            let TextureFormat::VecRGBAf32 { data: Some(data), updated, .. } = self.gains_tex.get_format(cx)
                else { unreachable!("the group gain texture always has CPU data") };
            if *data == self.gain_values { return; }
            data.copy_from_slice(&self.gain_values);
            *updated = TextureUpdated::Full;
            self.stats.gain_uploads += 1;
            self.gains_dirty = true;
        }
    }

    /// Gain upload used by the last recorded far sum.
    pub fn recorded_gain_upload(&self) -> u64 {
        self.recorded_gains
    }

    /// Latest gain upload included in a completed view, including a paint
    /// completed since the last call to draw.
    pub fn presented_gain_upload(&self, cx: &Cx) -> u64 {
        if !self.holding() && self.recorded.is_some_and(|(repaint, active)| self.painted(cx, repaint, &active)) {
            self.recorded_gains
        } else { self.presented_gains }
    }

    fn hold_picture(&mut self, cx: &mut Cx, hold: bool) {
        // The most recently recorded view may still owe a paint. Its other
        // ping is the picture the pane actually presented before that draw.
        let unpainted = self.recorded.is_some_and(|(repaint, active)| !self.painted(cx, repaint, &active));
        let has_picture = !self.view.is_empty() && self.frame > u32::from(unpainted);
        if self.presentation.restart(hold, has_picture) {
            self.view_ping ^= usize::from(unpainted);
            let source = self.view[self.view_ping].clone();
            // The next tonemap writes the other ping, keeping this source
            // intact even if the first recording replays before a new draw.
            self.held_picture = Some(HeldPicture {
                texture: Texture::new_with_format(cx, TextureFormat::RenderBGRAu8 {
                    size: TextureSize::Fixed { width: self.size.0, height: self.size.1 }, initial: true,
                }),
                size: self.size,
                source: Some(source),
                stage: Stage { pass: DrawPass::new_with_name(cx, "raytrace hold"), draw_list: DrawList::new(cx) },
                recorded: None,
            });
        } else if !self.presentation.holding {
            self.release_held_picture(cx);
        }
    }

    fn release_held_picture(&mut self, cx: &mut Cx) {
        if let Some(held) = self.held_picture.take() {
            held.stage.pass.detach(cx);
            held.stage.pass.clear_color_textures(cx);
        }
        self.draw_hold.draw_super.draw_vars.empty_texture(0);
    }

    /// Override the environment (the furnace test uses a uniform sky).
    /// Restarts only when it actually changed — hosts call this every frame.
    pub fn set_sky(&mut self, sky: SkyUniforms) {
        if self.sky != sky {
            self.sky = sky;
            self.restart = true;
        }
    }

    /// Set a map that replaces the analytic sky and sun, or clear it.
    /// Reuses the upload for the same Arc and restarts only on a light or frame change.
    pub fn set_environment(&mut self, cx: &mut Cx, env: Option<(Arc<EnvironmentLight>, EnvironmentFrame)>) {
        let same_light = match (&self.environment, &env) {
            (Some((old, _)), Some((new, _))) => Arc::ptr_eq(old, new),
            (None, None) => true,
            _ => false,
        };
        let same_frame = self.environment.as_ref().map(|(_, frame)| frame)
            == env.as_ref().map(|(_, frame)| frame);
        if same_light && same_frame {
            return;
        }
        if !same_light {
            if let Some((light, _)) = &env {
                let data = light.data_texture();
                *self.tex_env.get_format(cx) = TextureFormat::VecRGBAf32 {
                    width: data.width,
                    height: data.height,
                    data: Some(data.data),
                    updated: TextureUpdated::Full,
                };
            }
        }
        self.environment = env;
        self.restart = true;
    }

    fn upload_lights(&self, cx: &mut Cx, lights: &crate::lights::PackedLights) {
        for (tex, dt) in [(&self.tex_area_lights, &lights.light_tex), (&self.tex_light_tree, &lights.tree_tex)] {
            *tex.get_format(cx) = TextureFormat::VecRGBAf32 {
                width: dt.width,
                height: dt.height,
                data: Some(dt.data.clone()),
                updated: TextureUpdated::Full,
            };
        }
    }

    /// Replace the scene's analytical studio lights without repacking geometry or BVH.
    /// Restarts accumulation only when the light list actually changes.
    pub fn set_lights(&mut self, cx: &mut Cx, lights: &[crate::lights::Light]) {
        if self.lights_source.as_deref() == Some(lights) {
            return;
        }
        self.lights_source = Some(lights.to_vec());
        if let Some(packed) = &self.packed {
            let built = crate::lights::PackedLights::build(lights, packed.origin, packed.scene_scale);
            self.upload_lights(cx, &built);
            self.lights_override = Some(built);
        }
        self.restart = true;
    }

    pub fn set_camera(&mut self, camera: crate::scene::Camera) {
        if self.camera != camera {
            self.camera = camera;
            self.restart = true;
        }
    }

    pub fn camera(&self) -> &crate::scene::Camera {
        &self.camera
    }

    pub fn sky(&self) -> &SkyUniforms {
        &self.sky
    }

    pub fn set_sun(&mut self, sun: &crate::scene::Sun, up: Vec3f) {
        self.set_sky(sky_uniforms(sun, up));
    }

    pub fn set_settings(&mut self, s: RenderSettings) {
        // View/debug modes and exposure/denoise don't invalidate the samples.
        let invalidates = s.max_bounces != self.settings.max_bounces
            || s.max_steps != self.settings.max_steps
            || s.brute != self.settings.brute
            || s.dbg_b != self.settings.dbg_b
            || s.max_diffuse != self.settings.max_diffuse
            || s.max_glossy != self.settings.max_glossy
            || s.max_transmission != self.settings.max_transmission
            || s.clamp_direct != self.settings.clamp_direct
            || s.clamp_indirect != self.settings.clamp_indirect
            || s.preview_clamp != self.settings.preview_clamp
            || s.debug_mode != self.settings.debug_mode
            || s.hybrid_primary != self.settings.hybrid_primary
            || s.adaptive_min != self.settings.adaptive_min
            || s.adaptive_thresh != self.settings.adaptive_thresh
            || s.shadow_skin != self.settings.shadow_skin
            || s.progressive != self.settings.progressive
            || s.exact != self.settings.exact;
        if invalidates {
            self.restart = true;
        }
        self.display_stale |= s != self.settings;
        self.settings = s;
    }

    /// Render at this many pixels (the widget's rect × scale, or the final
    /// image size). Changing it restarts.
    pub fn set_size(&mut self, w: usize, h: usize) {
        let w = w.max(4);
        let h = h.max(4);
        if self.target_size != (w, h) {
            self.target_size = (w, h);
            self.restart = true;
        }
    }

    pub fn restart(&mut self) {
        self.restart = true;
    }

    /// Tiles in the current sweep permutation (0 before the first draw).
    pub fn sweep_len(&self) -> u32 {
        self.sweep_order.len() as u32
    }

    /// Parent the pass chain under `pass` (the host viewport's offscreen
    /// pass) so the result is ready when that pass samples it.
    pub fn set_parent_pass(&mut self, pass: Option<DrawPassId>) {
        self.display_stale |= pass != self.parent_pass;
        self.parent_pass = pass;
    }

    /// Use exactly this view-projection for the primary-hit raster (the
    /// host's own camera math, for pixel-for-pixel framing parity). The ray
    /// generator derives the same frustum from the camera's fov/aspect.
    pub fn set_view_projection(&mut self, vp: Option<Mat4f>) {
        if vp != self.view_proj_override {
            self.display_stale = true;
            self.guide_valid = false;
        }
        self.view_proj_override = vp;
    }

    /// A held restart still presents the picture from before it.
    pub fn holding(&self) -> bool {
        self.presentation.holding
    }

    /// Original uploaded scene, including its reference emission.
    pub fn packed(&self) -> Option<&PackedScene> {
        self.packed.as_deref()
    }

    /// The tonemapped BGRA8 target (valid after the first draw).
    pub fn view_texture(&self) -> Option<&Texture> {
        if let Some(held) = &self.held_picture {
            // Keep sampling the original until the copy has actually painted.
            return Some(held.source.as_ref().unwrap_or(&held.texture));
        }
        self.view.get(self.view_ping)
    }

    /// The carried linear mean the tonemap exposes (RGBA32F, native size), for hosts that
    /// composite in linear light; `None` before the first draw.
    pub fn linear_texture(&self) -> Option<&Texture> {
        self.display_linear.get(self.display_ping)
    }

    /// The newest carried linear frame that has painted whole, for a host that composites
    /// in linear light. `linear_texture` names the ping just recorded, which may not be painted
    /// yet; this one is. `None` after a restart until the first complete sweep paints.
    pub fn painted_frame(&self) -> Option<&PaintedFrame> {
        if self.restart { None } else { self.painted.as_ref() }
    }

    /// The device cannot hold or trace the current pack.
    pub fn trace_unsupported(&self) -> bool {
        self.trace_unsupported
    }

    /// Ask for the next frame's bytes of `kind` (they arrive via `take_captures`).
    pub fn request_capture(&mut self, kind: CaptureKind) {
        if !self.capture_pending.contains(&kind) {
            self.capture_pending.push(kind);
        }
    }

    pub fn take_captures(&mut self) -> Vec<Capture> {
        std::mem::take(&mut self.capture_result)
    }

    /// Camera ray for a pixel of the current target (click-to-focus).
    pub fn pixel_ray(&self, x: f32, y: f32) -> (Vec3f, Vec3f) {
        let (right, up, fwd) = self.camera.basis();
        let (w, h) = self.target_size;
        let aspect = w as f32 / h.max(1) as f32;
        let tan_y = (self.camera.fov_y * 0.5).tan();
        let ndc = vec2f(x / w as f32 * 2.0 - 1.0, 1.0 - y / h as f32 * 2.0);
        if let Some(hh) = self.camera.ortho_height {
            let ro = self.camera.pos + right * (ndc.x * hh * 0.5 * aspect) + up * (ndc.y * hh * 0.5);
            return (ro, fwd);
        }
        let rd = (fwd + right * (ndc.x * tan_y * aspect) + up * (ndc.y * tan_y)).normalize();
        (self.camera.pos, rd)
    }

    /// Distance to the first surface under a target pixel, if any.
    pub fn focus_distance_at(&self, x: f32, y: f32) -> Option<f32> {
        let packed = self.packed.as_ref()?;
        let (ro, rd) = self.pixel_ray(x, y);
        let (ro, tmax) = (ro - packed.origin, packed.scene_scale * 5.0e27);
        let hit = if packed.has_masks {
            packed.accel.trace_skip_accept(ro, rd, 0.0, tmax, -1, |tri, u, v| packed.covers(tri, u, v))
        } else {
            packed.accel.trace(ro, rd, tmax, false)
        };
        if hit.is_hit() {
            Some(hit.t * rd.dot(self.camera.basis().2))
        } else {
            None
        }
    }

    fn ensure_targets(&mut self, cx: &mut Cx) {
        let groups = self.packed.as_ref().is_some_and(|p| !p.light_groups.is_empty());
        if groups && (self.size != self.target_size || self.group_targets.is_none()) {
            self.group_targets = Some(GroupTargets::new(cx, self.target_size, self.stats.light_groups as usize, self.stats.tile_scale as usize));
        } else if !groups {
            self.group_targets = None;
        }
        if groups && (self.size != self.target_size || self.far_entry.is_none()) {
            let (width, height) = self.target_size;
            // Each traced pixel replaces its entry; no clear or ping-pong.
            self.far_entry = Some(Texture::new_with_format(cx, TextureFormat::RenderRGBAf32 {
                size: TextureSize::Fixed { width, height }, initial: false,
            }));
        } else if !groups {
            self.far_entry = None;
        }
        if self.size == self.target_size && !self.accum.is_empty() {
            return;
        }
        self.size = self.target_size;
        // captures of the targets replaced here never come back
        self.capture_tags.clear();
        let (w, h) = self.size;
        let f32_tex = |cx: &mut Cx| {
            Texture::new_with_format(
                cx,
                TextureFormat::RenderRGBAf32 { size: TextureSize::Fixed { width: w, height: h }, initial: true },
            )
        };
        self.accum = vec![f32_tex(cx), f32_tex(cx)];
        self.display_linear = vec![f32_tex(cx), f32_tex(cx)];
        self.display_ping = 0;
        self.trace_scratch = Some(f32_tex(cx));
        self.rejected = vec![f32_tex(cx), f32_tex(cx)];
        self.moments = vec![f32_tex(cx), f32_tex(cx)];
        // One target per wavelet pass: a texture two passes of one recording write keeps the
        // earlier one owed a paint (its picture is the later writer's), so the chain never
        // paints whole and the paint wait above never lets the next step record.
        self.atrous = vec![f32_tex(cx), f32_tex(cx), f32_tex(cx), f32_tex(cx)];
        self.gbuf = Some(f32_tex(cx));
        self.guide = Some(f32_tex(cx));
        self.albedo_guide = Some(f32_tex(cx));
        self.gbuf_depth = Some(Texture::new_with_format(
            cx,
            TextureFormat::DepthD32 { size: TextureSize::Fixed { width: w, height: h }, initial: true },
        ));
        let bgra = |cx: &mut Cx| {
            Texture::new_with_format(
                cx,
                TextureFormat::RenderBGRAu8 { size: TextureSize::Fixed { width: w, height: h }, initial: true },
            )
        };
        self.view = vec![bgra(cx), bgra(cx)];
        self.view_ping = 0;
        const STAGE_NAMES: [&str; 15] = [
            "raytrace gbuffer",
            "raytrace trace",
            "raytrace group atlas 0",
            "raytrace group atlas 1",
            "raytrace resolve",
            "raytrace reject",
            "raytrace moments",
            "raytrace guide",
            "raytrace atrous 0",
            "raytrace atrous 1",
            "raytrace atrous 2",
            "raytrace atrous 3",
            "raytrace group sum",
            "raytrace carry",
            "raytrace tonemap",
        ];
        while self.stages.len() < STAGE_NAMES.len() {
            let name = STAGE_NAMES[self.stages.len()];
            self.stages.push(Stage {
                pass: DrawPass::new_with_name(cx, name),
                draw_list: DrawList::new(cx),
            });
        }
        // The window's frame goes out before a step of the trace runs: it shows an
        // earlier step and paints again once this one is done.
        for stage in &self.stages {
            stage.pass.set_background(cx, true);
        }
        // Stage 1 contains the full-frame carry plus every trace tile. Its
        // command-buffer duration is the feedback signal for the tile budget.
        self.stages[1].pass.set_gpu_timing_enabled(cx, true);
        self.restart = true;
    }

    fn view_proj(&self, jitter: Vec2f) -> Mat4f {
        let (w, h) = self.size;
        let aspect = w as f32 / h.max(1) as f32;
        // Called only with a packed scene by draw(); no fixed-size fallback.
        let packed = self.packed.as_ref().unwrap();
        let (lo, hi) = packed.bounds;
        let diag = packed.scene_scale;
        let dist = (self.camera.pos - (lo + hi) * 0.5).length();
        let far = (dist + diag) * 2.0;
        let near = (far * 1.0e-5).max(diag * 5.0e-5);
        let mut proj = match self.camera.ortho_height {
            Some(hh) => ortho_matrix(hh * 0.5 * aspect, hh * 0.5, near, far),
            None => Mat4f::perspective(self.camera.fov_y.to_degrees(), aspect, near, far),
        };
        // Sub-pixel jitter in NDC (the trace shader applies the same offset).
        proj.v[8] += jitter.x * 2.0 / w as f32;
        proj.v[9] += jitter.y * -2.0 / h as f32;
        let view = Mat4f::look_at(self.camera.pos, self.camera.target, self.camera.up);
        Mat4f::mul(&proj, &view)
    }

    /// Every stage of the recording made at `repaint` painted whole once, complete on the GPU.
    /// A stage painted again since (every pass paints again for an evicted buffer or a ready
    /// pipeline) writes the same picture: it reads the ping its step reads.
    fn painted(&self, cx: &Cx, repaint: u64, active: &[bool; 15]) -> bool {
        self.stages.iter().zip(active).all(|(st, &on)| !on || st.pass.painted_whole_once_since(cx, repaint))
    }

    fn attach_stage(cx: &mut Cx2d, stages: &[Stage], active: &[bool; 15], stage: usize, parent: Option<DrawPassId>) {
        let pass = &stages[stage].pass;
        let chain_parent = (stage + 1..active.len()).find(|&i| active[i]).map(|i| stages[i].pass.draw_pass_id());
        match chain_parent.or(parent) {
            Some(parent_id) => pass.set_pass_parent(cx.cx, parent_id),
            None => cx.make_child_pass(pass),
        }
    }

    /// Run one frame of the pipeline. Call from the widget's `draw_walk`;
    /// afterwards `view_texture()` holds the tonemapped image.
    /// Keep the last recording attached until every stage painted whole:
    /// another draw call must not read ping-pong buffers before those writes.
    pub fn draw(&mut self, cx: &mut Cx2d) {
        self.draw_frame(cx, false);
    }

    /// Draw a sample already scheduled by the host and compose the latest
    /// gains with it. A stream of gain changes must not starve those samples.
    pub fn draw_scheduled_sample(&mut self, cx: &mut Cx2d) {
        self.draw_frame(cx, true);
    }

    fn draw_frame(&mut self, cx: &mut Cx2d, scheduled_sample: bool) {
        if self.packed.is_none() || self.target_size.0 == 0 {
            return;
        }
        self.ensure_targets(cx.cx);
        if let Some(held) = &mut self.held_picture {
            if held.recorded.is_some_and(|repaint| held.stage.pass.painted_whole_once_since(cx.cx, repaint)) {
                // Once is enough: the held stage is kept attached and paints again, into the same picture.
                held.stage.pass.detach(cx.cx);
                held.source = None;
            }
            if let Some(source) = &held.source {
                // Execute before any stage can overwrite the source view ping.
                held.stage.pass.set_pass_parent(cx.cx, self.stages[0].pass.draw_pass_id());
                if held.recorded.is_none() {
                    let size = dvec2(held.size.0 as f64, held.size.1 as f64);
                    held.stage.pass.set_size(cx, size);
                    held.stage.pass.set_color_texture(cx, &held.texture, zero_clear());
                    cx.begin_pass(&held.stage.pass, Some(1.0));
                    held.stage.draw_list.begin_always(cx);
                    cx.begin_root_turtle(size, Layout::flow_overlay());
                    self.draw_hold.draw_super.draw_vars.set_texture(0, source);
                    self.draw_hold.draw_abs(cx, Rect { pos: dvec2(0.0, 0.0), size });
                    cx.end_pass_sized_turtle();
                    held.stage.draw_list.end(cx);
                    cx.end_pass(&held.stage.pass);
                    held.recorded = Some(cx.cx.repaint_id());
                }
            }
        }
        // Replacing targets also sets restart, so their old recording cannot
        // gate the first step at the new size.
        if self.restart {
            self.recorded = None;
            self.on_gpu = None;
        } else if let Some((repaint, active)) = self.recorded {
            let painted = self.painted(cx.cx, repaint, &active);
            if !painted {
                // Each step's paint lands within a frame or two: a wait of a second means the
                // stages do not paint at all, and says which and how.
                let (now, waited) = (cx.time(), cx.time() - self.recorded_time);
                if waited >= 1.0 && now - self.wait_logged >= 10.0 {
                    self.wait_logged = now;
                    if let Some(i) = (0..active.len()).find(|&i| active[i] && !self.stages[i].pass.painted_whole_once_since(cx.cx, repaint)) {
                        let pass = &cx.cx.passes[self.stages[i].pass.draw_pass_id()];
                        let how = if pass.painted_serial < repaint { "not painted whole since" } else { "painted, not complete on the GPU" };
                        log!("raytrace: a trace step has waited {waited:.1} s for its paint: stage {i} {how} (dirty {})", pass.paint_dirty);
                    }
                }
            }
            // One recording is on the GPU at a time. A beat stays in flight until its background
            // passes complete, so a recording made once the last one painted could queue a second
            // step ahead of the frame a person waits on; the next one waits for the last to
            // complete (its submission serial, read once it painted). A recording whose completion
            // never comes stops holding after a second, and says so.
            if painted && self.on_gpu.is_none() {
                self.on_gpu = Some((cx.cx.frame_submission_serial(), cx.time()));
            }
            let incomplete = self.on_gpu.filter(|&(serial, _)| self.timing_ever && cx.cx.frame_completed_serial() < serial);
            let on_gpu = incomplete.is_some_and(|(_, at)| cx.time() - at < 1.0);
            if let Some((serial, at)) = incomplete.filter(|_| painted && !on_gpu) {
                log!("raytrace: the frames up to {serial} did not complete in {:.1} s; the next step goes ahead", cx.time() - at);
            }
            if !painted || on_gpu {
                for (i, &on) in active.iter().enumerate() {
                    if on { Self::attach_stage(cx, &self.stages, &active, i, self.parent_pass); }
                }
                return;
            }
            self.on_gpu = None;
            self.recorded = None;
            // A recorded sample count is not a presentable image. Release only
            // after the threshold recording paints. Before scene holds, tiles
            // replaced a raster fallback immediately, with no whole-frame gate;
            // one complete startup sweep is the first fully traced picture.
            let (w, h) = self.size;
            let shift = if self.settings.progressive { start_rung_shift(w, h) } else { 0 };
            let pixels = (((w - 1) >> shift) + 1) * (((h - 1) >> shift) + 1);
            let threshold = (pixels as f64 / (w * h) as f64) as f32;
            if active[1] && self.presentation.advance(self.stats.spp, threshold) {
                self.release_held_picture(cx.cx);
            }
            // The carried linear mean is complete here: nothing has been recorded over it yet.
            if active[1] && !self.restart && !self.holding() && self.stats.spp >= threshold {
                if let Some(texture) = self.display_linear.get(self.display_ping) {
                    self.painted_serial += 1;
                    self.painted = Some(PaintedFrame {
                        texture: texture.clone(),
                        width: self.stats.width,
                        height: self.stats.height,
                        spp: self.stats.spp,
                        done: self.stats.done,
                        rung_shift: self.stats.rung_shift,
                        serial: self.painted_serial,
                    });
                }
            }
            if !self.holding() { self.presented_gains = self.recorded_gains; }
            // Painted: the next step records now. A finished (or paused) render records only
            // for a capture or a change it does not show yet, so an idle pane stops asking for
            // frames after its last paint.
            if (self.stats.done || self.paused) && self.capture_pending.is_empty() && !self.display_stale && !self.gains_dirty {
                return;
            }
        }
        // Until the copy paints, a second restart must also write the other
        // ping: view_texture still presents this original source. Do this only
        // when recording a new frame, after examining the previous paint.
        if let Some(source) = self.held_picture.as_ref().and_then(|held| held.source.as_ref()) {
            if let Some(ping) = self.view.iter().position(|view| view.texture_id() == source.texture_id()) {
                self.view_ping = ping;
            }
        }
        let now = cx.time();
        let (w, h) = self.size;
        let s = self.settings.clone();
        let groups = !self.packed.as_ref().unwrap().light_groups.is_empty();
        let frost = self.packed.as_ref().unwrap().rough_thin_glass;
        let volume = self.packed.as_ref().unwrap().volume.is_some();
        let trace_variant = ((volume as usize) << 3) | ((groups as usize) << 2) | ((s.exact as usize) << 1) | frost as usize;
        if groups {
            if self.group_draws.is_none() {
                self.group_draws = Some(cx.cx.cx.with_vm(|vm| {
                    let value = vm.eval(script! { mod.draw.PtCopyGroups });
                    let copy = DrawCopy::script_from_value(vm, value);
                    let gather = DrawGroupGather::script_new_with_default(vm);
                    let value = vm.eval(script! { mod.draw.PtGroupAtlasCopy });
                    let atlas_copy = DrawGroupGather::script_from_value(vm, value);
                    (copy, gather, atlas_copy, DrawGroupFar::script_new_with_default(vm))
                }));
            }
        }
        if trace_variant != 0 && self.draw_trace_variants[trace_variant].is_none() {
            self.draw_trace_variants[trace_variant] = Some(cx.cx.cx.with_vm(|vm| {
                let v = match (volume, groups, s.exact, frost) {
                    (false, false, false, true) => vm.eval(script! { mod.draw.PtTraceFrost }),
                    (false, false, true, false) => vm.eval(script! { mod.draw.PtTraceExact }),
                    (false, false, true, true) => vm.eval(script! { mod.draw.PtTraceFrostExact }),
                    (false, true, false, false) => vm.eval(script! { mod.draw.PtTraceGroups }),
                    (false, true, false, true) => vm.eval(script! { mod.draw.PtTraceGroupsFrost }),
                    (false, true, true, false) => vm.eval(script! { mod.draw.PtTraceGroupsExact }),
                    (false, true, true, true) => vm.eval(script! { mod.draw.PtTraceGroupsFrostExact }),
                    (true, false, false, false) => vm.eval(script! { mod.draw.PtTraceVolume }),
                    (true, false, false, true) => vm.eval(script! { mod.draw.PtTraceVolumeFrost }),
                    (true, false, true, false) => vm.eval(script! { mod.draw.PtTraceVolumeExact }),
                    (true, false, true, true) => vm.eval(script! { mod.draw.PtTraceVolumeFrostExact }),
                    (true, true, false, false) => vm.eval(script! { mod.draw.PtTraceVolumeGroups }),
                    (true, true, false, true) => vm.eval(script! { mod.draw.PtTraceVolumeGroupsFrost }),
                    (true, true, true, false) => vm.eval(script! { mod.draw.PtTraceVolumeGroupsExact }),
                    (true, true, true, true) => vm.eval(script! { mod.draw.PtTraceVolumeGroupsFrostExact }),
                    (false, false, false, false) => unreachable!(),
                };
                DrawTrace::script_from_value(vm, v)
            }));
        }
        let has_masks = self.packed.as_ref().unwrap().has_masks;
        if has_masks && self.draw_gbuf_masked.is_none() {
            self.draw_gbuf_masked = Some(cx.cx.cx.with_vm(|vm| {
                let value = vm.eval(script! { mod.draw.PtGbufMasked });
                DrawGbuf::script_from_value(vm, value)
            }));
        }
        let (vol_lo, vol_hi, vol_albedo) = volume_uniforms(self.packed.as_ref().unwrap());
        let packed = self.packed.as_ref().unwrap();
        let alignment = if self.stats.tile_scale > 0 { self.stats.tile_scale.max(8) } else { 1 };
        let scene_scale = vec2f(packed.scene_scale, packed.scene_area);
        let lens_radius = self.camera.lens_radius();
        let use_gbuffer = s.hybrid_primary && lens_radius <= 0.0 && (s.debug_mode == 0 || s.debug_mode == 7 || s.debug_mode == 8);

        if self.restart {
            self.restart = false;
            self.painted = None;
            self.guide_valid = false;
            self.frame = 0;
            self.paths_done = 0.0;
            self.paths_last_frame = 0.0;
            self.start_time = now;
            self.last_time = now;
            self.seed = self.seed.wrapping_mul(1664525).wrapping_add(1013904223) & 0x00ff_ffff | 1;
            self.sweep_index = 0;
            self.sweep_wrapped = false;
            self.stats.step_max_ms = 0.0;
            self.stats.steps_timed = 0;
            self.rung_shift = if s.progressive { start_rung_shift(w, h) } else { 0 };
            // Without completion times a restart keeps the tile size it had earned,
            // halved; with them the law's edge stands (the step's cost outlives a
            // restart). A NEW scene starts at the conservative startup edge (set_scene
            // resets it).
            if !self.timing_ever {
                self.next_edge = aligned_edge(self.next_edge / 2, alignment);
            }
            self.tile_edge = self.next_edge;
            self.tiles_per_frame = 1;
            self.gpu_under_budget = 0;
            self.stats = RenderStats {
                tri_count: self.stats.tri_count,
                bvh_nodes: self.stats.bvh_nodes,
                bvh_depth: self.stats.bvh_depth,
                tile_scale: self.stats.tile_scale,
                light_groups: self.stats.light_groups,
                gain_uploads: self.stats.gain_uploads,
                width: w,
                height: h,
                ..Default::default()
            };
            // Clear both accumulation/moment buffers by drawing zero rows.
            self.ping = 0;
            if let Some(targets) = &mut self.group_targets {
                targets.atlas_ping = 0;
                targets.last_rects.clear();
            }
        }
        let first_frame = self.frame == 0;
        let done = reached_sample_limit(s.target_spp, self.stats.spp);
        let dt = now - self.last_time;
        self.last_time = now;
        // ---- the dispatch-budget law -------------------------------------
        // The stages are background passes: they run after the window's frame. While something
        // else in the window moves (`interactive`), a step's slice is the slack the frame leaves
        // (the display interval less the window frame's GPU time and a margin), or the host's
        // bound when that is less; otherwise the host's bound. Metal completion handlers report
        // the trace pass's GPU time; completed samples are consumed without waiting and climb the
        // step's tile count (`StepTimes`).
        // Unsupported backends keep the safe one-tile startup instead of guessing from CPU
        // frame intervals.
        let dt_ms = dt * 1000.0;
        let interval_ms = cx.cx.display_frame_interval() * 1000.0;
        let window_ms = cx.cx.window_frame_gpu_time().map_or(interval_ms, |t| t * 1000.0);
        let slack_ms = (interval_ms - window_ms - SLICE_MARGIN_MS).max(0.0);
        let bound_ms = s.frame_budget * 1000.0;
        let budget_ms = if s.interactive { slack_ms.min(bound_ms) } else { bound_ms };
        self.stats.gpu_budget_ms = budget_ms;
        // Samples carry the (tiles, edge) tag captured when their command
        // buffer was ENCODED: a pass replays on every window repaint, so
        // arrival order can never say what a duration measured.
        let gpu_samples = self.stages[1].pass.take_gpu_time_samples(cx.cx);
        for (tag, gpu_ms) in gpu_samples {
            let submitted_tiles = (tag >> 16) as u32;
            let submitted_edge = (tag & 0xffff) as u32;
            self.stats.gpu_time_ms = gpu_ms;
            self.stats.gpu_samples = self.stats.gpu_samples.saturating_add(1);
            self.timing_ever = true;
            if submitted_tiles == 0 || !(gpu_ms > 0.0) {
                continue;
            }
            // A step at an earlier sweep's edge says nothing of this one.
            if submitted_edge == self.tile_edge {
                self.step_times.add(submitted_tiles, submitted_edge, gpu_ms, budget_ms);
            }
            self.stats.step_max_ms = self.stats.step_max_ms.max(gpu_ms);
            self.stats.steps_timed += 1;
            // A step over its slice runs all the same; the frames after it are late. Counted,
            // and logged once a sweep.
            self.sweep_steps += 1;
            if gpu_ms > budget_ms {
                self.stats.late_slices += 1;
                self.sweep_late += 1;
                if gpu_ms > self.sweep_late_ms.0 {
                    self.sweep_late_ms = (gpu_ms, budget_ms);
                }
            }
        }
        if self.timing_ever {
            self.tiles_per_frame = self.step_times.plan(self.tile_edge, budget_ms);
        }
        (self.stats.step_tiles, self.stats.step_median_ms, self.stats.step_p90_ms) = self.step_times.in_use(self.tile_edge);
        self.next_edge = aligned_edge(self.next_edge, alignment);
        if self.stats.gpu_samples == 0 {
            let update = adapt_without_timing(
                self.tiles_per_frame,
                self.next_edge,
                self.gpu_under_budget,
                self.timing_ever,
                self.dispatch_frames,
                self.paths_last_frame > 0.0,
                dt_ms,
                budget_ms,
                alignment,
            );
            self.tiles_per_frame = update.tiles;
            self.next_edge = update.next_edge;
            self.gpu_under_budget = update.under_budget;
        }
        if done {
            self.gpu_under_budget = 0;
        }
        // The progressive pane is always denoised: at one sample per pixel
        // the rungs would be salt-and-pepper, and even at 100 spp the raw
        // estimator still shows clamped NEE spikes as lone white pixels.
        // The wavelet weights tighten as variance falls (the sigma floor
        // fades as 1/sqrt N), so a converged pane converges to the raw
        // mean plus the first-pass firefly rule. F12/track keep the
        // explicit switch and the unbiased estimator.
        let denoise = (s.denoise || s.progressive) && s.debug_mode == 0;
        let aov_capture = self.capture_pending.contains(&CaptureKind::AlbedoAov)
            || self.capture_pending.contains(&CaptureKind::NormalDepthAov);
        let need_guide = denoise || s.view_mode == 3 || s.view_mode == 4 || aov_capture;
        let gains_only = !first_frame && self.gains_dirty && !scheduled_sample;
        let dispatching = should_dispatch_trace(done, self.paused, self.skip_trace || self.trace_unsupported || gains_only, true);
        // A gain update on an idle pane reuses the last filtered base and guide.
        let present_only = groups && !first_frame && !dispatching && self.gains_dirty
            && !self.capture_pending.iter().any(|k| !matches!(k, CaptureKind::View | CaptureKind::LightGroups));
        // A settled view records its guide without advancing the trace sweep.
        let guide_frame = need_guide && (!self.guide_valid || aov_capture) && !first_frame && !present_only;
        let dispatching = dispatching && !guide_frame;
        // ---- the resolution ladder ---------------------------------------
        // The first pass after a restart covers the WHOLE frame at
        // `native >> rung_shift` and each completed sweep halves the shift:
        // a complete (coarse, upscaled) picture lands within the first few
        // budgeted dispatches, then sharpens rung by rung to native, where
        // samples accumulate. The accumulation is cleared at every rung
        // boundary — two resolutions never mix in one buffer — while the
        // display's hold keeps the previous rung's picture under every pixel
        // the new sweep has not reached yet.
        let mut rung_clear = false;
        if dispatching && std::mem::take(&mut self.sweep_wrapped) && self.rung_shift > 0 {
            self.rung_shift -= 1;
            rung_clear = true;
            self.paths_done = 0.0;
        }
        let shift = self.rung_shift;
        let (rw, rh) = (((w - 1) >> shift) + 1, ((h - 1) >> shift) + 1);
        let use_gbuffer = use_gbuffer && shift == 0;
        // The edge in use changes ONLY at the start of a sweep: the sweep is
        // a fixed permutation of tiles, and a mid-sweep resize would cover
        // some pixels twice and others never (measured: 2.0 / 0.5 per cell).
        if self.sweep_index == 0 {
            // The edge in use is the law's (`sweep_edge`, or the no-timing ladder). An edge taken
            // before resumes at the count its steps climbed to; a new one starts with one tile.
            if self.timing_ever {
                self.next_edge = sweep_edge(&self.step_times, self.tile_edge, interval_ms, &mut self.edge_ceiling, alignment);
            }
            if aligned_edge(self.next_edge, alignment) != self.tile_edge && self.timing_ever {
                self.tiles_per_frame = self.step_times.plan(aligned_edge(self.next_edge, alignment), budget_ms);
            }
            self.tile_edge = aligned_edge(self.next_edge, alignment);
            let key = (self.tile_edge, rw, rh);
            if self.sweep_key != key || self.sweep_order.is_empty() {
                self.sweep_order = spiral_order(rw as u32, rh as u32, self.tile_edge);
                self.sweep_key = key;
            }
        }
        let edge = self.tile_edge;
        // The step's tiles at this sweep's edge: the no-timing ladder plans at the next sweep's
        // edge, so a step planned at another edge keeps its paths; a one-tile step stays one
        // tile (it reads the fixed time). With completion times the two edges are one.
        let planned = self.tiles_per_frame as u64 * (self.next_edge as u64).pow(2);
        let tiles_this_frame = if self.tiles_per_frame <= 1 {
            1
        } else {
            ((planned / (edge as u64).pow(2).max(1)) as u32).clamp(1, TILES_PER_FRAME_MAX)
        };
        let mut tiles: Vec<(u32, u32, u32, u32)> = Vec::new();
        if dispatching && !self.sweep_order.is_empty() {
            for _ in 0..tiles_this_frame {
                let (tx, ty) = self.sweep_order[self.sweep_index];
                let x0 = tx * edge;
                let y0 = ty * edge;
                tiles.push((x0, y0, edge.min(rw as u32 - x0), edge.min(rh as u32 - y0)));
                self.sweep_index += 1;
                if self.sweep_index >= self.sweep_order.len() {
                    // A sweep ended: the next one may use a new edge — and
                    // the ladder may climb a rung next frame.
                    self.sweep_index = 0;
                    self.sweep_wrapped = true;
                    if self.sweep_late > 0 {
                        let (ms, slice) = self.sweep_late_ms;
                        log!("raytrace: {} of {} trace steps overran their slice in the last sweep, the longest {ms:.1} ms of {slice:.1} ms", self.sweep_late, self.sweep_steps);
                    }
                    (self.sweep_steps, self.sweep_late, self.sweep_late_ms) = (0, 0, (0.0, 0.0));
                    break;
                }
            }
        }

        let clear_accum = first_frame || rung_clear;
        let prev = self.ping;
        let cur = if present_only { prev } else { prev ^ 1 };
        let (right, up, fwd) = self.camera.basis();
        let aspect = w as f32 / h as f32;
        let tan_y = (self.camera.fov_y * 0.5).tan();
        let ortho = match self.camera.ortho_height {
            Some(hh) => vec2f(hh * 0.5 * aspect, hh * 0.5),
            None => vec2f(0.0, 0.0),
        };
        // Frame jitter for the raster (a low-discrepancy point of the frame).
        let (jx, jy) = frame_jitter(self.frame);
        let jitter = if use_gbuffer && !guide_frame { vec2f(jx, jy) } else { vec2f(0.0, 0.0) };
        let inv_res = vec2f(1.0 / w as f32, 1.0 / h as f32);
        let sky = self.sky;
        let env_on = self.environment.is_some();
        let (env_size, env_inv, env_frame) = self.environment.as_ref().map(|(light, frame)| {
            let map = light.map();
            let rows = (map.width * map.height + map.height + DATA_W - 1) / DATA_W;
            (vec2f(map.width as f32, map.height as f32), vec2f(1.0 / DATA_W as f32, 1.0 / rows as f32), *frame)
        }).unwrap_or((vec2f(1.0, 1.0), vec2f(1.0, 1.0), EnvironmentFrame::default()));
        let env_rows = env_frame.world_to_map;
        let (packed_inv, n_nodes) = {
            let p = self.packed.as_ref().unwrap();
            (
                (
                    p.tri.inv(),
                    p.attr.inv(),
                    p.bvh.inv(),
                    p.mat.inv(),
                    p.light.inv(),
                    p.n_lights as f32,
                    p.origin,
                    if env_on { 0.0 } else { p.env_grid_dim as f32 },
                    p.env_min,
                    p.env_inv_extent,
                ),
                p.accel.nodes.len() as f32,
            )
        };

        // The raster runs while the frame still has untraced pixels (the
        // fallback), for hybrid primaries, and for the denoiser's guides.
        let gbuf_drawn = use_gbuffer || need_guide || (self.stats.spp < 1.0 && s.debug_mode == 0);
        if !denoise {
            self.capture_pending.retain(|k| *k != CaptureKind::Denoised);
        }
        let group_count = self.stats.light_groups as usize;
        let reset_atlas = groups && first_frame;
        let gather = groups && !tiles.is_empty();
        // Stage 2 owns atlas 0 and stage 3 owns atlas 1. At restart the
        // first clears the source and the second clears and seeds its peer.
        let atlas_cur = self.group_targets.as_ref().map_or(0, |t| t.atlas_ping ^ 1);
        let sum_far = groups && (reset_atlas || gather || self.gains_dirty || self.capture_pending.contains(&CaptureKind::LightGroups));
        if !groups { self.capture_pending.retain(|k| *k != CaptureKind::LightGroups); }
        // Keep each pass attached to its own output even when a gain update
        // skips the base passes. Capture and repaint both track the producer.
        let base = !present_only;
        let filter = base && denoise;
        let mut active = [base, base, reset_atlas, reset_atlas, base, base, base, guide_frame,
            filter, filter, filter, filter, sum_far, true, true];
        if gather { active[2 + atlas_cur] = true; }
        for (st, &on) in self.stages.iter().zip(&active) {
            if !on { st.pass.withdraw(cx.cx); }
        }
        let mut active_stages = (0..active.len()).filter(|&i| active[i]);

        macro_rules! run_stage {
            ($target:expr, $depth:expr, $clear:expr, $draw:expr) => {{
                run_stage!($target, $depth, $clear, None::<&Texture>, $draw);
            }};
            ($target:expr, $depth:expr, $clear:expr, $far:expr, $draw:expr) => {{
                run_stage!($target, $depth, $clear, $far, dvec2(w as f64, h as f64), $draw);
            }};
            ($target:expr, $depth:expr, $clear:expr, $far:expr, $size:expr, $draw:expr) => {{
                let size = $size;
                let stage = active_stages.next().unwrap();
                Self::attach_stage(cx, &self.stages, &active, stage, self.parent_pass);
                {
                    let st = &mut self.stages[stage];
                    st.pass.set_size(cx, size);
                    st.pass.clear_color_textures(cx.cx);
                    st.pass.set_color_texture(cx, $target, $clear);
                    if let Some(far) = $far {
                        st.pass.add_color_texture(cx.cx, far, DrawPassClearColor::InitWith(Vec4f::default()));
                    }
                    if let Some(d) = $depth {
                        st.pass.set_depth_texture(cx, d, DrawPassClearDepth::ClearWith(1.0));
                    } else {
                        st.pass.clear_depth_texture(cx.cx);
                    }
                    cx.begin_pass(&st.pass, Some(1.0));
                    st.pass.set_size(cx, size);
                    st.pass.set_dpi_factor(cx, 1.0);
                    st.draw_list.begin_always(cx);
                }
                let pass_size = cx.current_pass_size();
                cx.begin_root_turtle(pass_size, Layout::flow_overlay());
                $draw(cx, Rect { pos: dvec2(0.0, 0.0), size });
                cx.end_pass_sized_turtle();
                {
                    let st = &mut self.stages[stage];
                    st.draw_list.end(cx);
                    cx.end_pass(&st.pass);
                }
            }};
        }

        let mut tonemap_src = if denoise && present_only && s.view_mode != 5 {
            self.atrous[3].clone()
        } else { self.accum[cur].clone() };
        // 1. G-buffer raster.
        if !present_only {
            let clear_g = DrawPassClearColor::ClearWith(vec4(-1.0, 0.0, 0.0, 0.0));
            let gbuf = self.gbuf.clone().unwrap();
            let depth = self.gbuf_depth.clone().unwrap();
            let vp = match self.view_proj_override {
                Some(m) => {
                    let mut m = m;
                    m.v[8] += jitter.x * 2.0 / w as f32;
                    m.v[9] += jitter.y * -2.0 / h as f32;
                    m
                }
                None => self.view_proj(jitter),
            };
            let geom_id = self.raster_geom.as_ref().unwrap().geometry_id();
            let draw_gbuf = if has_masks {
                let draw = self.draw_gbuf_masked.as_mut().unwrap();
                let dv = &mut draw.draw_vars;
                dv.set_texture(0, &self.tex_tri);
                dv.set_texture(1, &self.tex_attr);
                dv.set_texture(2, &self.tex_mat);
                dv.set_texture(3, &self.tex_atlas);
                dv.set_uniform(cx.cx, id!(tri_inv), &[packed_inv.0.x, packed_inv.0.y]);
                dv.set_uniform(cx.cx, id!(attr_inv), &[packed_inv.1.x, packed_inv.1.y]);
                dv.set_uniform(cx.cx, id!(mat_inv), &[packed_inv.3.x, packed_inv.3.y]);
                draw
            } else {
                &mut self.draw_gbuf
            };
            draw_gbuf.view_proj = vp;
            draw_gbuf.draw_vars.geometry_id = Some(geom_id);
            run_stage!(&gbuf, Some(&depth), clear_g, |cx: &mut Cx2d, _r| {
                if gbuf_drawn {
                    cx.new_draw_call(&mut draw_gbuf.draw_vars);
                    if draw_gbuf.draw_vars.can_instance() {
                        let area = cx.add_instance(&mut draw_gbuf.draw_vars);
                        draw_gbuf.draw_vars.area = cx.update_area_refs(draw_gbuf.draw_vars.area, area);
                    }
                }
            });
        }

        // 2. Trace.
        if !present_only {
            let target = self.trace_scratch.clone().unwrap();
            let src = self.accum[prev].clone();
            let mom = self.moments[prev].clone();
            let rejected = self.rejected[prev].clone();
            let gbuf = self.gbuf.clone().unwrap();
            let far = self.far_entry.clone();
            let draw_trace = if trace_variant == 0 {
                &mut self.draw_trace
            } else {
                self.draw_trace_variants[trace_variant].as_mut().unwrap()
            };
            let dv = &mut draw_trace.draw_super.draw_vars;
            dv.set_texture(0, &self.tex_tri);
            dv.set_texture(1, &self.tex_attr);
            dv.set_texture(2, &self.tex_bvh);
            dv.set_texture(3, &self.tex_mat);
            dv.set_texture(4, &self.tex_light);
            dv.set_texture(5, &self.tex_atlas);
            dv.set_texture(6, &src);
            dv.set_texture(7, &gbuf);
            dv.set_texture(8, &mom);
            dv.set_texture(9, &rejected);
            dv.set_texture(10, &self.tex_env);
            dv.set_texture(11, &self.tex_area_lights);
            dv.set_texture(12, &self.tex_light_tree);
            let c = &*cx.cx;
            let area_lights_packed = self.lights_override.as_ref()
                .unwrap_or(&self.packed.as_ref().unwrap().area_lights);
            let al_inv = area_lights_packed.light_tex.inv();
            let lt_inv = area_lights_packed.tree_tex.inv();
            let has_distant = area_lights_packed.lights.iter().any(|l| l.kind == crate::lights::LIGHT_KIND_DISTANT);
            dv.set_uniform(c, id!(area_light_inv), &[al_inv.x, al_inv.y]);
            dv.set_uniform(c, id!(light_tree_inv), &[lt_inv.x, lt_inv.y]);
            dv.set_uniform(c, id!(n_area_lights), &[area_lights_packed.lights.len() as f32]);
            dv.set_uniform(c, id!(has_distant_lights), &[if has_distant { 1.0 } else { 0.0 }]);
            dv.set_uniform(c, id!(env_on), &[if env_on { 1.0 } else { 0.0 }]);
            dv.set_uniform(c, id!(env_inv), &[env_inv.x, env_inv.y]);
            dv.set_uniform(c, id!(env_size), &[env_size.x, env_size.y]);
            dv.set_uniform(c, id!(env_row0), &[env_rows[0].x, env_rows[0].y, env_rows[0].z, 0.0]);
            dv.set_uniform(c, id!(env_row1), &[env_rows[1].x, env_rows[1].y, env_rows[1].z, 0.0]);
            dv.set_uniform(c, id!(env_row2), &[env_rows[2].x, env_rows[2].y, env_rows[2].z, 0.0]);
            dv.set_uniform(c, id!(env_strength), &[env_frame.strength]);
            dv.set_uniform(c, id!(res), &[w as f32, h as f32]);
            dv.set_uniform(c, id!(inv_res), &[inv_res.x, inv_res.y]);
            dv.set_uniform(c, id!(cam_inv), &[1.0 / rw as f32, 1.0 / rh as f32]);
            dv.set_uniform(c, id!(tri_inv), &[packed_inv.0.x, packed_inv.0.y]);
            dv.set_uniform(c, id!(attr_inv), &[packed_inv.1.x, packed_inv.1.y]);
            dv.set_uniform(c, id!(bvh_inv), &[packed_inv.2.x, packed_inv.2.y]);
            dv.set_uniform(c, id!(mat_inv), &[packed_inv.3.x, packed_inv.3.y]);
            dv.set_uniform(c, id!(light_inv), &[packed_inv.4.x, packed_inv.4.y]);
            dv.set_uniform(c, id!(jitter), &[jitter.x, jitter.y]);
            dv.set_uniform(c, id!(seed), &[self.seed as f32]);
            dv.set_uniform(c, id!(max_steps), &[s.max_steps.clamp(64, crate::bvh::MAX_STEPS) as f32]);
            dv.set_uniform(c, id!(reset), &[if clear_accum { 1.0 } else { 0.0 }]);
            dv.set_uniform(c, id!(ortho), &[ortho.x, ortho.y]);
            dv.set_uniform(c, id!(use_gbuffer), &[if use_gbuffer { 1.0 } else { 0.0 }]);
            dv.set_uniform(c, id!(n_lights), &[packed_inv.5]);
            dv.set_uniform(c, id!(inv_light_power), &[self.packed.as_ref().unwrap().inv_light_power]);
            dv.set_uniform(c, id!(env_grid_dim), &[packed_inv.7]);
            dv.set_uniform(c, id!(env_min), &[packed_inv.8.x, packed_inv.8.y, packed_inv.8.z]);
            dv.set_uniform(c, id!(env_inv_extent), &[packed_inv.9.x, packed_inv.9.y, packed_inv.9.z]);
            dv.set_uniform(c, id!(n_nodes), &[n_nodes]);
            dv.set_uniform(c, id!(max_bounces), &[s.max_bounces.min(32) as f32]);
            dv.set_uniform(c, id!(max_diffuse), &[s.max_diffuse as f32]);
            dv.set_uniform(c, id!(max_glossy), &[s.max_glossy as f32]);
            dv.set_uniform(c, id!(max_transmission), &[s.max_transmission as f32]);
            dv.set_uniform(c, id!(clamp_direct), &[s.clamp_direct.max(0.0)]);
            dv.set_uniform(c, id!(clamp_indirect), &[s.clamp_indirect.max(0.0)]);
            // Coarse rungs are 1-sample transient pictures: one NEE spike is
            // a full-white block for a whole rung, so they get a tighter
            // clamp. Native keeps the caller's estimator choice.
            let clamp_eff = if shift > 0 {
                s.preview_clamp.unwrap_or(4.0).min(4.0)
            } else {
                s.preview_clamp.unwrap_or(0.0)
            };
            dv.set_uniform(c, id!(preview_clamp), &[clamp_eff]);
            let skin = if s.shadow_skin < 0.0 {
                self.packed.as_ref().map(|p| p.auto_shadow_skin()).unwrap_or(0.0)
            } else {
                s.shadow_skin
            };
            dv.set_uniform(c, id!(shadow_skin), &[skin]);
            dv.set_uniform(c, id!(scene_scale), &[scene_scale.x, scene_scale.y]);
            let (aw, ah) = self
                .packed
                .as_ref()
                .and_then(|p| p.atlas.as_ref())
                .map(|a| (a.width as f32, a.height as f32))
                .unwrap_or((1.0, 1.0));
            dv.set_uniform(c, id!(atlas_inv), &[1.0 / aw, 1.0 / ah]);
            // One pixel of the current rung: scene units per unit ray
            // length (perspective), or scene units (ortho).
            let pixel_world = match self.camera.ortho_height {
                Some(hh) => hh / rh as f32,
                None => 2.0 * tan_y / rh as f32,
            };
            dv.set_uniform(c, id!(pixel_world), &[pixel_world]);
            dv.set_uniform(c, id!(adaptive_min), &[s.adaptive_min as f32]);
            dv.set_uniform(c, id!(adaptive_thresh), &[s.adaptive_thresh]);
            let local_cam = self.camera.pos - packed_inv.6;
            dv.set_uniform(c, id!(cam_pos), &[local_cam.x, local_cam.y, local_cam.z]);
            dv.set_uniform(c, id!(cam_right), &[right.x, right.y, right.z]);
            dv.set_uniform(c, id!(cam_up), &[up.x, up.y, up.z]);
            dv.set_uniform(c, id!(cam_fwd), &[fwd.x, fwd.y, fwd.z]);
            dv.set_uniform(c, id!(cam_tan), &[tan_y * aspect, tan_y]);
            dv.set_uniform(c, id!(lens), &[lens_radius, self.camera.focus_dist, self.camera.blades as f32, 0.0]);
            dv.set_uniform(c, id!(sun_dir), &[sky.sun_dir.x, sky.sun_dir.y, sky.sun_dir.z, sky.sun_dir.w]);
            dv.set_uniform(c, id!(sun_radiance), &[sky.sun_radiance.x, sky.sun_radiance.y, sky.sun_radiance.z, 0.0]);
            let sun_pdf = 1.0 / (std::f32::consts::TAU * (1.0 - sky.sun_dir.w));
            dv.set_uniform(c, id!(sun_pdf), &[sun_pdf]);
            dv.set_uniform(c, id!(sun_on), &[if !env_on && sky.up.w > 0.5 && sky.sun_radiance.x > 0.0 { 1.0 } else { 0.0 }]);
            dv.set_uniform(c, id!(env_sun_prob), &[sky.sun_sample_probability()]);
            dv.set_uniform(c, id!(pz_y), &[sky.pz_y.x, sky.pz_y.y, sky.pz_y.z, sky.pz_y.w]);
            dv.set_uniform(c, id!(pz_x), &[sky.pz_x.x, sky.pz_x.y, sky.pz_x.z, sky.pz_x.w]);
            dv.set_uniform(c, id!(pz_yc), &[sky.pz_yc.x, sky.pz_yc.y, sky.pz_yc.z, sky.pz_yc.w]);
            dv.set_uniform(c, id!(pz_e), &[sky.pz_e.x, sky.pz_e.y, sky.pz_e.z, sky.pz_e.w]);
            dv.set_uniform(c, id!(pz_f0), &[sky.pz_f0.x, sky.pz_f0.y, sky.pz_f0.z, sky.pz_f0.w]);
            dv.set_uniform(c, id!(zenith), &[sky.zenith.x, sky.zenith.y, sky.zenith.z, sky.zenith.w]);
            dv.set_uniform(c, id!(sun_model), &[sky.sun_model.x, sky.sun_model.y, sky.sun_model.z, sky.sun_model.w]);
            dv.set_uniform(c, id!(world_up), &[sky.up.x, sky.up.y, sky.up.z, sky.up.w]);
            dv.set_uniform(c, id!(star_r0), &[sky.star_r0.x, sky.star_r0.y, sky.star_r0.z, 0.0]);
            dv.set_uniform(c, id!(star_r1), &[sky.star_r1.x, sky.star_r1.y, sky.star_r1.z, 0.0]);
            dv.set_uniform(c, id!(star_r2), &[sky.star_r2.x, sky.star_r2.y, sky.star_r2.z, 0.0]);
            dv.set_uniform(c, id!(sky_strength), &[sky.sky_strength]);
            dv.set_uniform(c, id!(uniform_sky), &[sky.uniform_value]);
            dv.set_uniform(c, id!(debug_mode), &[s.debug_mode as f32]);
            dv.set_uniform(c, id!(brute), &[if s.brute { 1.0 } else { 0.0 }]);
            dv.set_uniform(c, id!(dbg_b), &[s.dbg_b]);
            dv.set_uniform(c, id!(vol_lo), &vol_lo);
            dv.set_uniform(c, id!(vol_hi), &vol_hi);
            dv.set_uniform(c, id!(vol_albedo), &vol_albedo);
            let draw_copy = if groups { &mut self.group_draws.as_mut().unwrap().0 } else { &mut self.draw_copy };
            draw_copy.draw_super.draw_vars.set_texture(0, &src);
            draw_copy.draw_super.draw_vars.set_uniform(c, id!(reset), &[if clear_accum { 1.0 } else { 0.0 }]);
            let tiles_ref = &tiles;
            run_stage!(&target, None::<&Texture>, zero_clear(), far.as_ref(), |cx: &mut Cx2d, r| {
                // The whole frame carries over (one fetch per pixel)...
                // The grouped copy marks all far entries empty before the tiles draw.
                draw_copy.draw_abs(cx, r);
                // ...and each tile is its OWN draw call (`draw_call_always`)
                // covering only its rect: the per-draw GPU time is the tile's.
                for &(x0, y0, tw, th) in tiles_ref.iter() {
                    draw_trace.draw_super.draw_vars.set_uniform(cx.cx.cx, id!(tile), &[x0 as f32, y0 as f32, tw as f32, th as f32]);
                    draw_trace.draw_abs(cx, Rect { pos: dvec2(x0 as f64, y0 as f64), size: dvec2(tw as f64, th as f64) });
                }
            });
            // Label the pass content for the timing samples this frame's
            // command buffer (and any repaint replays of it) will report.
            self.stages[1]
                .pass
                .set_gpu_time_tag(cx.cx, ((tiles.len() as u64) << 16) | edge as u64);
        }

        if reset_atlas || gather {
            let targets = self.group_targets.as_mut().unwrap();
            let (tw, th) = targets.tile;
            let (cols, rows) = targets.grid;
            let atlas_size = dvec2((tw * cols) as f64, (th * rows) as f64);
            let prev = &targets.atlas[atlas_cur ^ 1];
            let cur = &targets.atlas[atlas_cur];
            if reset_atlas {
                run_stage!(prev, None::<&Texture>, zero_clear(), None::<&Texture>, atlas_size, |_cx: &mut Cx2d, _r| {});
            }
            let scale = self.stats.tile_scale;
            let rung = 1u32 << shift;
            let draw_groups = |cx: &mut Cx2d, draw: &mut DrawGroupGather, rect: Rect| {
                for k in 0..group_count {
                    draw.group_id = (k + 1) as f32;
                    draw.draw_abs(cx, rect.translate(dvec2(((k % cols) * tw) as f64, ((k / cols) * th) as f64)));
                }
            };
            let (_, draw_gather, draw_copy, _) = self.group_draws.as_mut().unwrap();
            let dv = &mut draw_copy.draw_super.draw_vars;
            dv.set_texture(0, prev);
            dv.set_uniform(cx.cx, id!(atlas_size), &[atlas_size.x as f32, atlas_size.y as f32]);
            let dv = &mut draw_gather.draw_super.draw_vars;
            dv.set_texture(0, prev);
            dv.set_texture(1, self.far_entry.as_ref().unwrap());
            dv.set_uniform(cx.cx, id!(atlas_size), &[atlas_size.x as f32, atlas_size.y as f32]);
            dv.set_uniform(cx.cx, id!(tile_size), &[tw as f32, th as f32]);
            dv.set_uniform(cx.cx, id!(cols), &[cols as f32]);
            dv.set_uniform(cx.cx, id!(native_inv), &[inv_res.x, inv_res.y]);
            dv.set_uniform(cx.cx, id!(footprint), &[scale as f32 / rung as f32]);
            let clear = if reset_atlas { zero_clear() } else { DrawPassClearColor::InitWith(Vec4f::default()) };
            let last_rects = &mut targets.last_rects;
            run_stage!(cur, None::<&Texture>, clear, None::<&Texture>, atlas_size, |cx: &mut Cx2d, _r| {
                // Only the previous dispatch's footprints are missing on this
                // ping. Copy them first so a current gather wins any overlap.
                if !last_rects.is_empty() {
                    draw_copy.begin_many_instances(cx);
                    for &rect in last_rects.iter() { draw_groups(cx, draw_copy, rect); }
                    draw_copy.end_many_instances(cx);
                    last_rects.clear();
                }
                if gather {
                    draw_gather.begin_many_instances(cx);
                    for &(x, y, width, height) in &tiles {
                        let x0 = x * rung / scale;
                        let y0 = y * rung / scale;
                        let x1 = ((x + width) * rung).div_ceil(scale).min(tw as u32);
                        let y1 = ((y + height) * rung).div_ceil(scale).min(th as u32);
                        let rect = Rect {
                            pos: dvec2(x0 as f64, y0 as f64),
                            size: dvec2((x1 - x0) as f64, (y1 - y0) as f64),
                        };
                        draw_gather.rung_rect = vec4f(x as f32, y as f32, (x + width) as f32, (y + height) as f32);
                        draw_groups(cx, draw_gather, rect);
                        last_rects.push(rect);
                    }
                    draw_gather.end_many_instances(cx);
                }
            });
            // A replay uses the retained draws. The paint gate above keeps
            // their source intact until this recording has painted whole.
            if gather { targets.atlas_ping = atlas_cur; }
        }

        // 3. Resolve the transient rejection sentinel to clean (sum, N).
        if !present_only {
            let target = self.accum[cur].clone();
            let scratch = self.trace_scratch.as_ref().unwrap().clone();
            let dv = &mut self.draw_resolve.draw_super.draw_vars;
            dv.set_texture(0, &scratch);
            let draw_resolve = &mut self.draw_resolve;
            run_stage!(&target, None::<&Texture>, zero_clear(), |cx: &mut Cx2d, r| draw_resolve.draw_abs(cx, r));
            if self.capture_pending.contains(&CaptureKind::Accum) {
                self.capture_pending.retain(|k| *k != CaptureKind::Accum);
                cx.cx.request_render_texture_capture(&target);
                self.tag_capture(&target, CaptureKind::Accum, now);
            }
        }

        // 4. Persistent per-pixel rejected-sample diagnostic counter.
        if !present_only {
            let target = self.rejected[cur].clone();
            let scratch = self.trace_scratch.as_ref().unwrap().clone();
            let dv = &mut self.draw_reject.draw_super.draw_vars;
            dv.set_texture(0, &scratch);
            dv.set_texture(1, &self.rejected[prev]);
            dv.set_uniform(cx.cx, id!(reset), &[if clear_accum { 1.0 } else { 0.0 }]);
            let draw_reject = &mut self.draw_reject;
            run_stage!(&target, None::<&Texture>, zero_clear(), |cx: &mut Cx2d, r| draw_reject.draw_abs(cx, r));
            if self.capture_pending.contains(&CaptureKind::Diagnostics) {
                self.capture_pending.retain(|k| *k != CaptureKind::Diagnostics);
                cx.cx.request_render_texture_capture(&target);
                self.tag_capture(&target, CaptureKind::Diagnostics, now);
            }
        }

        // 5. Moments.
        if !present_only {
            let target = self.moments[cur].clone();
            let dv = &mut self.draw_moments.draw_super.draw_vars;
            dv.set_texture(0, &self.accum[prev]);
            dv.set_texture(1, &self.accum[cur]);
            dv.set_texture(2, &self.moments[prev]);
            dv.set_uniform(cx.cx, id!(reset), &[if clear_accum { 1.0 } else { 0.0 }]);
            let draw_moments = &mut self.draw_moments;
            run_stage!(&target, None::<&Texture>, zero_clear(), |cx: &mut Cx2d, r| draw_moments.draw_abs(cx, r));
        }

        // 4a. Auxiliary AOV Guide (normal/depth + albedo MRT).
        let guide = self.guide.clone().unwrap();
        let albedo_guide = self.albedo_guide.clone().unwrap();
        if guide_frame {
            let dv = &mut self.draw_guide.draw_super.draw_vars;
            // PtGuide inherits PtTrace's texture slots and transport helpers.
            dv.set_texture(0, &self.tex_tri);
            dv.set_texture(1, &self.tex_attr);
            dv.set_texture(2, &self.tex_bvh);
            dv.set_texture(3, &self.tex_mat);
            dv.set_texture(4, &self.tex_light);
            dv.set_texture(5, &self.tex_atlas);
            dv.set_texture(6, &self.accum[cur]);
            dv.set_texture(7, self.gbuf.as_ref().unwrap());
            dv.set_texture(8, &self.moments[cur]);
            dv.set_texture(9, &self.rejected[cur]);
            dv.set_texture(10, &self.tex_env);
            dv.set_texture(11, &self.tex_area_lights);
            dv.set_texture(12, &self.tex_light_tree);
            dv.set_uniform(cx.cx, id!(env_on), &[if env_on { 1.0 } else { 0.0 }]);
            dv.set_uniform(cx.cx, id!(env_inv), &[env_inv.x, env_inv.y]);
            dv.set_uniform(cx.cx, id!(env_size), &[env_size.x, env_size.y]);
            dv.set_uniform(cx.cx, id!(env_row0), &[env_rows[0].x, env_rows[0].y, env_rows[0].z, 0.0]);
            dv.set_uniform(cx.cx, id!(env_row1), &[env_rows[1].x, env_rows[1].y, env_rows[1].z, 0.0]);
            dv.set_uniform(cx.cx, id!(env_row2), &[env_rows[2].x, env_rows[2].y, env_rows[2].z, 0.0]);
            dv.set_uniform(cx.cx, id!(env_strength), &[env_frame.strength]);
            dv.set_uniform(cx.cx, id!(sun_on), &[0.0]);
            dv.set_uniform(cx.cx, id!(env_grid_dim), &[0.0]);
            dv.set_uniform(cx.cx, id!(tri_inv), &[packed_inv.0.x, packed_inv.0.y]);
            dv.set_uniform(cx.cx, id!(attr_inv), &[packed_inv.1.x, packed_inv.1.y]);
            dv.set_uniform(cx.cx, id!(bvh_inv), &[packed_inv.2.x, packed_inv.2.y]);
            dv.set_uniform(cx.cx, id!(mat_inv), &[packed_inv.3.x, packed_inv.3.y]);
            dv.set_uniform(cx.cx, id!(n_nodes), &[n_nodes]);
            dv.set_uniform(cx.cx, id!(max_steps), &[s.max_steps.clamp(64, crate::bvh::MAX_STEPS) as f32]);
            dv.set_uniform(cx.cx, id!(scene_scale), &[scene_scale.x, scene_scale.y]);
            dv.set_uniform(cx.cx, id!(inv_res), &[inv_res.x, inv_res.y]);
            dv.set_uniform(cx.cx, id!(jitter), &[jitter.x, jitter.y]);
            dv.set_uniform(cx.cx, id!(ortho), &[ortho.x, ortho.y]);
            let local_cam = self.camera.pos - packed_inv.6;
            dv.set_uniform(cx.cx, id!(cam_pos), &[local_cam.x, local_cam.y, local_cam.z]);
            dv.set_uniform(cx.cx, id!(cam_right), &[right.x, right.y, right.z]);
            dv.set_uniform(cx.cx, id!(cam_up), &[up.x, up.y, up.z]);
            dv.set_uniform(cx.cx, id!(cam_fwd), &[fwd.x, fwd.y, fwd.z]);
            dv.set_uniform(cx.cx, id!(cam_tan), &[tan_y * aspect, tan_y]);
            // The guide walks surfaces only: coverage, no medium.
            dv.set_uniform(cx.cx, id!(vol_albedo), &[0.0, 0.0, 0.0, vol_albedo[3]]);
            let draw_guide = &mut self.draw_guide;
            run_stage!(&guide, None::<&Texture>, zero_clear(), Some(&albedo_guide), |cx: &mut Cx2d, r| draw_guide.draw_abs(cx, r));
            self.guide_valid = true;
            if self.capture_pending.contains(&CaptureKind::NormalDepthAov) {
                self.capture_pending.retain(|k| *k != CaptureKind::NormalDepthAov);
                cx.cx.request_render_texture_capture(&guide);
                self.tag_capture(&guide, CaptureKind::NormalDepthAov, now);
            }
            if self.capture_pending.contains(&CaptureKind::AlbedoAov) {
                self.capture_pending.retain(|k| *k != CaptureKind::AlbedoAov);
                cx.cx.request_render_texture_capture(&albedo_guide);
                self.tag_capture(&albedo_guide, CaptureKind::AlbedoAov, now);
            }
        }

        // 4b. Denoise: 4 albedo-demodulated à-trous wavelet iterations.
        if denoise && !present_only {
            let mut src = self.accum[cur].clone();
            // At a coarse rung the image lives in the top-left sub-rect;
            // the wavelet quads cover only that (world-space addressing in
            // the shader), the geometry guide is native-res so it sits out,
            // and the absolute sigma floor does the smoothing that a
            // zero-variance 1-spp buffer otherwise refuses.
            let atrous_rect = Rect {
                pos: dvec2(0.0, 0.0),
                size: dvec2(rw as f64, rh as f64),
            };
            for it in 0..4 {
                let dst = self.atrous[it].clone();
                let dv = &mut self.draw_atrous.draw_super.draw_vars;
                dv.set_texture(0, &src);
                dv.set_texture(1, &guide);
                dv.set_texture(2, &self.moments[cur]);
                dv.set_texture(3, &albedo_guide);
                dv.set_uniform(cx.cx, id!(inv_res), &[inv_res.x, inv_res.y]);
                dv.set_uniform(cx.cx, id!(step), &[(1u32 << it) as f32]);
                dv.set_uniform(cx.cx, id!(sigma_l), &[s.denoise_sigma]);
                dv.set_uniform(cx.cx, id!(scene_scale), &[scene_scale.x]);
                dv.set_uniform(cx.cx, id!(pass_flags), &[if it == 0 { 1.0 } else { 0.0 }, if it == 3 { 1.0 } else { 0.0 }]);
                dv.set_uniform(
                    cx.cx,
                    id!(geom_weight),
                    &[if lens_radius > 0.0 || shift > 0 || !self.guide_valid { 0.0 } else { 1.0 }],
                );
                let sigma_floor = if s.progressive {
                    0.35 / s.exposure.clamp(0.05, 4.0)
                } else {
                    0.0
                };
                dv.set_uniform(
                    cx.cx,
                    id!(sigma_floor),
                    &[sigma_floor],
                );
                let draw_atrous = &mut self.draw_atrous;
                run_stage!(&dst, None::<&Texture>, zero_clear(), |cx: &mut Cx2d, _r| {
                    draw_atrous.draw_abs(cx, atrous_rect)
                });
                src = dst;
            }
            if self.capture_pending.contains(&CaptureKind::Denoised) {
                self.capture_pending.retain(|k| *k != CaptureKind::Denoised);
                cx.cx.request_render_texture_capture(&src);
                self.tag_capture(&src, CaptureKind::Denoised, now);
            }
            if s.view_mode != 5 {
                tonemap_src = src;
            }
        }

        if sum_far {
            let targets = self.group_targets.as_ref().unwrap();
            let far = targets.far.clone();
            let draw = &mut self.group_draws.as_mut().unwrap().3;
            let dv = &mut draw.draw_super.draw_vars;
            dv.set_texture(0, &targets.atlas[targets.atlas_ping]);
            dv.set_texture(1, &self.gains_tex);
            let width = group_count.min(DATA_W);
            dv.set_uniform(cx.cx, id!(grid), &[targets.grid.0 as f32, targets.grid.1 as f32]);
            dv.set_uniform(cx.cx, id!(gain_size), &[width as f32, group_count.div_ceil(width) as f32]);
            dv.set_uniform(cx.cx, id!(group_count), &[group_count as f32]);
            let size = dvec2(targets.tile.0 as f64, targets.tile.1 as f64);
            run_stage!(&far, None::<&Texture>, zero_clear(), None::<&Texture>, size,
                |cx: &mut Cx2d, r| draw.draw_abs(cx, r));
            if self.capture_pending.contains(&CaptureKind::LightGroups) {
                self.capture_pending.retain(|kind| *kind != CaptureKind::LightGroups);
                cx.cx.request_render_texture_capture(&far);
                self.tag_capture(&far, CaptureKind::LightGroups, now);
            }
        }

        // 5. Carry: fold the current rung's linear means over last frame's
        // carried linear display, in LINEAR radiance (see `PtCarry`). The
        // hold drops on the restart frame: the previous carry still shows
        // the OLD camera — untraced pixels must fall through to the raster.
        let carried = {
            let display_prev = self.display_ping;
            let display_cur = display_prev ^ 1;
            let target = self.display_linear[display_cur].clone();
            let hold = self.display_linear[display_prev].clone();
            let dv = &mut self.draw_carry.draw_super.draw_vars;
            dv.set_texture(0, &tonemap_src);
            dv.set_texture(1, &hold);
            dv.set_texture(2, &self.rejected[cur]);
            dv.set_uniform(cx.cx, id!(inv_res), &[inv_res.x, inv_res.y]);
            dv.set_uniform(cx.cx, id!(src_res), &[rw as f32, rh as f32]);
            dv.set_uniform(cx.cx, id!(coarse), &[if shift > 0 { 1.0 } else { 0.0 }]);
            dv.set_uniform(
                cx.cx,
                id!(hold_on),
                &[if s.progressive && !first_frame { 1.0 } else { 0.0 }],
            );
            let show_denoised = denoise && s.view_mode != 5;
            dv.set_uniform(cx.cx, id!(src_is_mean), &[if show_denoised { 1.0 } else { 0.0 }]);
            let draw_carry = &mut self.draw_carry;
            run_stage!(&target, None::<&Texture>, zero_clear(), |cx: &mut Cx2d, r| draw_carry.draw_abs(cx, r));
            self.display_ping = display_cur;
            target
        };

        // 6. Tonemap → view target (+ capture): ONE metered exposure over
        // the whole carried linear frame — held and fresh pixels alike.
        {
            let view_prev = self.view_ping;
            let view_cur = view_prev ^ 1;
            let view = self.view[view_cur].clone();
            let dv = &mut self.draw_tonemap.draw_super.draw_vars;
            dv.set_texture(0, &tonemap_src);
            dv.set_texture(1, &self.moments[cur]);
            dv.set_texture(2, self.gbuf.as_ref().unwrap());
            dv.set_texture(3, &self.tex_attr);
            dv.set_texture(4, &self.tex_tri);
            dv.set_texture(5, &self.tex_mat);
            dv.set_texture(6, &carried);
            let (far, tile_size) = self.group_targets.as_ref().map_or((&self.gains_tex, (1, 1)), |t| (&t.far, t.tile));
            dv.set_texture(7, far);
            dv.set_texture(8, &guide);
            dv.set_texture(9, &albedo_guide);
            dv.set_uniform(cx.cx, id!(far_size), &[tile_size.0 as f32, tile_size.1 as f32]);
            dv.set_uniform(cx.cx, id!(far_scale), &[self.stats.tile_scale as f32]);
            dv.set_uniform(cx.cx, id!(guide_on), &[if denoise && self.guide_valid { 1.0 } else { 0.0 }]);
            dv.set_uniform(cx.cx, id!(inv_res), &[inv_res.x, inv_res.y]);
            dv.set_uniform(cx.cx, id!(src_res), &[rw as f32, rh as f32]);
            dv.set_uniform(cx.cx, id!(coarse), &[if shift > 0 { 1.0 } else { 0.0 }]);
            dv.set_uniform(cx.cx, id!(exposure), &[s.exposure]);
            dv.set_uniform(cx.cx, id!(white_balance), &s.white_balance);
            let curve = match s.curve {
                DisplayCurve::MeteredAces => [0.0, 1.0, 1.0, 0.0],
                DisplayCurve::AgxLook { contrast, saturation } => [1.0, contrast, saturation, 0.0],
            };
            dv.set_uniform(cx.cx, id!(display_curve), &curve);
            dv.set_uniform(cx.cx, id!(sky_display), &[if !env_on && sky.uniform_value <= 0.0 && sky.sky_strength > 0.0 { 1.0 } else { 0.0 }]);
            dv.set_uniform(cx.cx, id!(view_mode), &[s.view_mode as f32]);
            dv.set_uniform(cx.cx, id!(attr_inv), &[packed_inv.1.x, packed_inv.1.y]);
            dv.set_uniform(cx.cx, id!(tri_inv), &[packed_inv.0.x, packed_inv.0.y]);
            dv.set_uniform(cx.cx, id!(mat_inv), &[packed_inv.3.x, packed_inv.3.y]);
            let ld = if sky.up.w > 0.5 { vec3f(sky.sun_dir.x, sky.sun_dir.y, sky.sun_dir.z) } else { vec3f(sky.up.x, sky.up.y, sky.up.z) };
            dv.set_uniform(cx.cx, id!(light_dir), &[ld.x, ld.y, ld.z]);
            dv.set_uniform(cx.cx, id!(gbuf_on), &[if gbuf_drawn { 1.0 } else { 0.0 }]);
            let show_denoised = denoise && s.view_mode != 5;
            dv.set_uniform(cx.cx, id!(src_is_mean), &[if show_denoised { 1.0 } else { 0.0 }]);
            dv.set_uniform(cx.cx, id!(untraced_transparent), &[if s.untraced_transparent { 1.0 } else { 0.0 }]);
            let draw_tonemap = &mut self.draw_tonemap;
            run_stage!(&view, None::<&Texture>, zero_clear(), |cx: &mut Cx2d, r| draw_tonemap.draw_abs(cx, r));
            self.view_ping = view_cur;
            if self.capture_pending.contains(&CaptureKind::View) {
                self.capture_pending.retain(|k| *k != CaptureKind::View);
                cx.cx.request_render_texture_capture(&view);
                self.tag_capture(&view, CaptureKind::View, now);
            }
        }
        debug_assert!(active_stages.next().is_none());

        self.recorded = Some((cx.cx.repaint_id(), active));
        self.recorded_time = now;
        self.recorded_gains = self.stats.gain_uploads;
        self.gains_dirty = false;
        self.display_stale = false;
        if present_only {
            self.stats.tiles = 0;
            self.paths_last_frame = 0.0;
            return;
        }
        // Bookkeeping.
        self.ping = cur;
        let paths_now: f64 = tiles.iter().map(|t| (t.2 * t.3) as f64).sum();
        if paths_now > 0.0 {
            self.dispatch_frames = self.dispatch_frames.saturating_add(1);
        }
        self.paths_last_frame = paths_now;
        self.paths_done += paths_now;
        self.stats.samples_total = self.paths_done;
        self.frame += 1;
        self.stats.frames = self.frame;
        self.stats.spp = (self.paths_done / (w * h) as f64) as f32;
        self.stats.elapsed = now - self.start_time;
        self.stats.samples_per_sec = if self.stats.elapsed > 0.0 { self.stats.samples_total / self.stats.elapsed } else { 0.0 };
        self.stats.tile_edge = edge;
        self.stats.tiles = tiles.len() as u32;
        self.stats.rung_shift = shift;
        self.stats.last_frame_ms = dt_ms;
        self.stats.done = done;
    }

    /// Tag a capture asked of `texture`. The platform folds a request into one still in flight
    /// for the same texture, and a capture whose copy fails never comes back: the texture's
    /// older tag goes, so it cannot label a later capture.
    fn tag_capture(&mut self, texture: &Texture, kind: CaptureKind, now: f64) {
        let id = texture.texture_id();
        self.capture_tags.retain(|(tagged, ..)| *tagged != id);
        self.capture_tags.push((id, kind, self.stats.spp, now - self.start_time));
    }

    /// Poll finished captures; call once per frame from `handle_event`.
    pub fn poll_capture(&mut self, cx: &mut Cx) {
        for (t, w, h, bytes) in cx.take_render_texture_captures() {
            if let Some(at) = self.capture_tags.iter().position(|(tid, ..)| *tid == t) {
                let (_, kind, spp, elapsed) = self.capture_tags.remove(at);
                self.capture_result.push(Capture { kind, width: w, height: h, bytes, spp, elapsed });
            }
        }
    }

    /// The per-render RNG seed (the CPU twin needs it for bit parity).
    pub fn seed(&self) -> u32 {
        self.seed
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.display_stale |= paused != self.paused;
        self.paused = paused;
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    pub fn set_skip_trace(&mut self, skip: bool) {
        self.skip_trace = skip;
    }

    /// Keep drawing while the image is converging.
    pub fn wants_frame(&self) -> bool {
        if self.recorded.is_some() {
            return true;
        }
        if self.gains_dirty { return true; }
        if self.paused {
            return false;
        }
        if self.trace_unsupported {
            return self.restart || !self.capture_pending.is_empty();
        }
        !self.stats.done || self.restart || !self.capture_pending.is_empty()
    }
}

/// Smallest / startup / largest tile edge in pixels. Start conservatively at
/// 32; measured overruns may shrink to 8 so a slow GPU is not pinned there.
pub const TILE_MIN: u32 = 8;
pub const TILE_START: u32 = 32;
pub const TILE_MAX: u32 = 128;
/// Most tiles one frame queues (each its own draw).
pub const TILES_PER_FRAME_MAX: u32 = 32;
/// A trace step's slack is the display interval less the window frame's GPU time and this margin
/// (ms): what the next window frame needs to find the GPU free.
pub const SLICE_MARGIN_MS: f64 = 2.0;
/// The tile counts a trace step climbs through (`StepTimes`).
const STEP_COUNTS: [u32; 6] = [1, 2, 4, 8, 16, TILES_PER_FRAME_MAX];
/// Completion times `StepTimes` keeps for each count.
const COST_WINDOW: usize = 8;
/// Tiles in the first Chebyshev ring (centre + 8 neighbours). The interactive
/// host uses this as a present-gate threshold; the scheduler still restarts
/// at one tile per frame.
pub const FIRST_RING_TILES: u32 = 9;

/// The coarsest rung of the resolution ladder for a `w`×`h` target: the
/// deepest shift (≤ 3, i.e. 1/8) that keeps both coarse dimensions ≥ 96 px —
/// enough pixels that the upscaled first picture reads as the scene, few
/// enough that one or two budgeted dispatches cover the whole frame.
pub fn start_rung_shift(w: usize, h: usize) -> u32 {
    let mut s = 0u32;
    while s < 3 && (w >> (s + 1)) >= 96 && (h >> (s + 1)) >= 96 {
        s += 1;
    }
    s
}

/// The sub-pixel jitter the G-buffer raster uses on frame `frame` (the CPU
/// twin reproduces the primary hit with it).
pub fn frame_jitter(frame: u32) -> (f32, f32) {
    let (jx, jy) = crate::rng::sobol_2d(frame, 0x5eed, 9);
    (jx - 0.5, jy - 0.5)
}

/// The tile visiting order of one sweep: a spiral out from the tile under
/// the view centre — rings by Chebyshev distance, each ring clockwise from
/// its top — so the subject converges first. Deterministic.
pub fn spiral_order(w: u32, h: u32, edge: u32) -> Vec<(u32, u32)> {
    let tiles_x = ((w + edge - 1) / edge).max(1);
    let tiles_y = ((h + edge - 1) / edge).max(1);
    let cx = (tiles_x as i64 - 1) / 2;
    let cy = (tiles_y as i64 - 1) / 2;
    let mut tiles: Vec<(i64, f64, u32, u32)> = Vec::with_capacity((tiles_x * tiles_y) as usize);
    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            let dx = tx as i64 - cx;
            let dy = ty as i64 - cy;
            let ring = dx.abs().max(dy.abs());
            // Angle from "up", clockwise, in [0, 2π): the ring's walk order.
            let ang = (dx as f64).atan2(-(dy as f64));
            let ang = if ang < 0.0 { ang + std::f64::consts::TAU } else { ang };
            tiles.push((ring, ang, tx, ty));
        }
    }
    tiles.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal)));
    tiles.into_iter().map(|t| (t.2, t.3)).collect()
}

fn zero_clear() -> DrawPassClearColor {
    DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0))
}

/// Orthographic projection, symmetric about the axis, with depth from 0 at `near` to 1 at
/// `far`: the clip range the GPU backends keep. A GL-style [-1, 1] depth would clip the
/// nearer half of the view.
fn ortho_matrix(half_w: f32, half_h: f32, near: f32, far: f32) -> Mat4f {
    let mut m = Mat4f::identity();
    m.v[0] = 1.0 / half_w;
    m.v[5] = 1.0 / half_h;
    m.v[10] = 1.0 / (near - far);
    m.v[14] = near / (near - far);
    m
}

#[cfg(test)]
mod sweep_tests {
    use super::{
        adapt_without_timing, reached_sample_limit, sweep_edge, StepTimes, COST_WINDOW, EDGE_HOLD, TILES_PER_FRAME_MAX, TILE_MAX, should_dispatch_trace, spiral_order, Capture, CaptureKind, RenderSettings, metered_exposure_from_rgb, tonemap_rgb,
    };

    #[test]
    fn scene_hold_keeps_the_presented_source_until_the_startup_sweep() {
        let mut hold = super::PresentationHold::default();
        assert!(!hold.restart(true, false), "first scene has no picture to capture");
        assert!(!hold.holding, "first scene presents normally");
        assert!(hold.restart(true, true), "first held restart captures the shown picture once");
        assert!(!hold.advance(0.01, 0.0625), "partial startup sweep keeps the old picture");
        assert!(hold.holding, "presentation still selects the held source");
        assert!(!hold.restart(true, true), "second restart preserves the original copy");
        assert!(!hold.advance(0.0, 0.0625), "second restart begins a fresh hidden accumulation");
        assert!(!hold.advance(0.0624, 0.0625), "old source survives just below the threshold");
        assert!(hold.advance(0.0625, 0.0625), "threshold releases the held target");
        assert!(!hold.holding, "presentation selects the new accumulation at the threshold");
        assert!(!hold.advance(1.0, 0.0625), "release occurs only once");
        assert!(hold.restart(true, true), "a later edit captures its own shown picture");
        assert!(!hold.restart(false, true), "an unheld edit requests no copy");
        assert!(!hold.holding, "without hold the original immediate presentation remains");
    }

    #[test]
    fn a_step_climbs_to_the_largest_count_its_times_fit_and_a_sweep_to_the_largest_tile() {
        let e = TILE_MAX;
        let mut times = StepTimes::default();
        assert_eq!(times.plan(e, 50.0), 1, "nothing read: one tile");
        // Three readings at a count whose p90 fits the slice: the next count.
        for ms in [5.0, 6.0, 7.0] {
            times.add(1, e, ms, 20.0);
        }
        assert_eq!(times.plan(e, 20.0), 2, "one tile's p90, 7 ms, bounds two tiles within 20 ms (14 ms), not four (28 ms)");
        for ms in [8.0, 9.0, 40.0] {
            times.add(2, e, ms, 50.0);
        }
        assert_eq!(times.plan(e, 50.0), 4, "a late reading under the slice still climbs, to the next count at least");
        for ms in [30.0, 45.0, 60.0] {
            times.add(4, e, ms, 50.0);
        }
        assert_eq!(times.plan(e, 50.0), 4, "a p90 over the slice holds the count; its median fits");
        // The person acts: the slice is the slack, and the count goes down at once past every
        // count whose median does not fit.
        assert_eq!(times.plan(e, 14.0), 2, "two tiles' median, 9 ms, fits 14 ms");
        assert_eq!(times.plan(e, 5.0), 1, "nothing fits 5 ms: one tile, which always runs");
        // A count that went down waits COST_WINDOW readings before the one above is tried.
        for _ in 0..COST_WINDOW - 1 {
            times.add(1, e, 5.0, 50.0);
        }
        assert_eq!(times.plan(e, 50.0), 1, "held");
        times.add(1, e, 5.0, 50.0);
        assert_eq!(times.plan(e, 50.0), 8, "the hold is over: one tile's 5 ms bounds eight within 50 ms, past two and four");
        // A sweep's first steps: three one-tile readings take the count to the bound at once.
        let mut first = StepTimes::default();
        for ms in [1.2, 1.4, 1.5] {
            first.add(1, e, ms, 50.0);
        }
        assert_eq!(first.plan(e, 50.0), TILES_PER_FRAME_MAX, "one tile at 1.5 ms bounds the most tiles a step takes within 50 ms");
        // With no bound the first three readings take the count to the most tiles a step takes.
        let mut free = StepTimes::default();
        for _ in 0..3 {
            assert_eq!(free.plan(e, f64::INFINITY), 1);
            free.add(1, e, 30.0, f64::INFINITY);
        }
        assert_eq!(free.plan(e, f64::INFINITY), TILES_PER_FRAME_MAX, "unbounded: the cap");
        assert_eq!(free.plan(e / 2, f64::INFINITY), 1, "times at another edge say nothing of this one: one tile");
        free.add(1, e / 2, 3.0, f64::INFINITY);
        assert_eq!(free.plan(e / 2, f64::INFINITY), 1, "the new edge climbs from one tile");
        assert_eq!(free.plan(e, f64::INFINITY), TILES_PER_FRAME_MAX, "the edge read before keeps its count");
        // The sweep's edge, from the step times at it against a 16.7 ms interval.
        let mut ceiling = u32::MAX;
        let at = |edge: u32, tiles: u32, ms: f64, n: usize, ceiling: &mut u32| {
            let mut times = StepTimes::default();
            for _ in 0..n {
                times.add(tiles, edge, ms, 0.0);
            }
            sweep_edge(&times, edge, 16.7, ceiling, 1)
        };
        assert_eq!(at(32, 1, 4.0, 1, &mut ceiling), EDGE_HOLD, "under the hold: straight to it");
        assert_eq!(at(64, 1, 4.0, 3, &mut ceiling), 128, "a tile under half an interval: the edge doubles");
        assert_eq!(at(64, 8, 6.0, 3, &mut ceiling), 128, "so does a step of eight: one tile takes no longer");
        assert_eq!(at(64, 1, 12.0, 3, &mut ceiling), 64, "a step's fixed cost over half an interval: it stays");
        assert_eq!(at(64, 1, 4.0, 2, &mut ceiling), 64, "fewer than three readings say nothing");
        assert_eq!(at(128, 1, 30.0, 1, &mut ceiling), 128, "one slow reading alone does not halve it");
        assert_eq!(at(64, 1, 30.0, 3, &mut ceiling), 64, "over an interval at the hold: it stays");
        assert_eq!(at(128, 1, 30.0, 3, &mut ceiling), 64, "over an interval above it: it halves");
        assert_eq!(at(64, 1, 4.0, 3, &mut ceiling), 64, "and stays under the edge that took too long");
        let mut open = u32::MAX;
        assert_eq!(at(TILE_MAX, 1, 1.0, 3, &mut open), TILE_MAX, "never past the largest");
        assert_eq!(sweep_edge(&StepTimes::default(), 64, 16.7, &mut open, 1), 64, "nothing read: it stays");
    }

    #[test]
    fn idle_frames_keep_the_earned_tile_ladder() {
        // A converged ("done") pane draws present-only frames: no dispatch,
        // no fresh timing sample. Raising the sample limit must continue at
        // the earned tile size and count — never restart the spiral with a
        // tiny tile because the pane sat idle for a while.
        for timing_ever in [false, true] {
            let out = adapt_without_timing(8, 64, 1, timing_ever, 500, false, 200.0, 4.0, 1);
            assert_eq!((out.tiles, out.next_edge, out.under_budget), (8, 64, 1), "timing_ever {timing_ever}");
        }
    }

    #[test]
    fn a_backend_that_reported_once_never_falls_back_to_the_host_interval() {
        // Metal has reported before: a frame without a fresh sample only
        // means the buffer is still in flight. Even a huge host interval on
        // a dispatching frame must not shrink the earned ladder.
        let out = adapt_without_timing(8, 64, 0, true, 500, true, 200.0, 4.0, 1);
        assert_eq!((out.tiles, out.next_edge), (8, 64));
    }

    #[test]
    fn no_timing_backend_brings_up_conservatively_then_uses_the_interval() {
        // Bring-up: one startup tile until the backend proves it never
        // reports (30 dispatched frames).
        let out = adapt_without_timing(8, 128, 2, false, 2, true, 8.0, 4.0, 1);
        assert_eq!((out.tiles, out.next_edge, out.under_budget), (1, 32, 0));
        // Established no-timing backend: a late host frame halves (the
        // late threshold has a 40 ms floor so a ~30 Hz accumulation tick
        // is not read as an overrun)...
        let late = adapt_without_timing(8, 64, 0, false, 60, true, 60.0, 4.0, 1);
        assert_eq!((late.tiles, late.next_edge), (4, 32));
        let ticked = adapt_without_timing(8, 64, 0, false, 60, true, 33.0, 4.0, 1);
        assert_eq!((ticked.tiles, ticked.next_edge), (8, 64));
        // ...and two consecutive on-time traced frames grow, edge first.
        let g1 = adapt_without_timing(4, 32, 0, false, 60, true, 4.0, 4.0, 1);
        assert_eq!(g1.under_budget, 1);
        let g2 = adapt_without_timing(g1.tiles, g1.next_edge, g1.under_budget, false, 60, true, 4.0, 4.0, 1);
        assert_eq!(g2.next_edge, 48);
        assert_eq!(g2.under_budget, 0);
    }

    #[test]
    fn pause_skip_done_and_limit_gate_trace_dispatch() {
        assert!(should_dispatch_trace(false, false, false, true));
        assert!(!should_dispatch_trace(true, false, false, true));
        assert!(!should_dispatch_trace(false, true, false, true));
        assert!(!should_dispatch_trace(false, false, true, true));
        assert!(!should_dispatch_trace(false, false, false, false));

        assert!(reached_sample_limit(64, 64.0));
        assert!(!reached_sample_limit(64, 63.999));
        assert!(!reached_sample_limit(0, f32::MAX));
    }

    #[test]
    fn spiral_visits_every_tile_once_centre_first() {
        let order = spiral_order(617, 744, 112);
        let (tx, ty) = ((617 + 111) / 112, (744 + 111) / 112);
        assert_eq!(order.len(), (tx * ty) as usize);
        let mut seen = std::collections::HashSet::new();
        for t in &order {
            assert!(seen.insert(*t), "tile visited twice: {t:?}");
        }
        // The first tile is the centre one; rings never go backwards.
        assert_eq!(order[0], ((tx - 1) / 2, (ty - 1) / 2));
        let (cx, cy) = (((tx - 1) / 2) as i64, ((ty - 1) / 2) as i64);
        let mut last = 0;
        for (x, y) in &order {
            let ring = (*x as i64 - cx).abs().max((*y as i64 - cy).abs());
            assert!(ring >= last);
            last = ring;
        }
    }

    #[test]
    fn first_ring_tiles_are_centre_plus_eight_neighbours() {
        let order = spiral_order(640, 640, 32);
        assert!(order.len() > super::FIRST_RING_TILES as usize);
        let (cx, cy) = (order[0].0 as i64, order[0].1 as i64);
        assert_eq!((cx, cy), ((640 / 32 - 1) as i64 / 2, (640 / 32 - 1) as i64 / 2));
        for (i, (x, y)) in order.iter().take(super::FIRST_RING_TILES as usize).enumerate() {
            let ring = (*x as i64 - cx).abs().max((*y as i64 - cy).abs());
            if i == 0 {
                assert_eq!(ring, 0, "first tile must be the centre");
            } else {
                assert_eq!(ring, 1, "tiles 1..=8 must be the first Chebyshev ring, got {ring} at {i}");
            }
        }
        // Tile 9 (0-based) starts ring 2.
        let (x, y) = order[super::FIRST_RING_TILES as usize];
        let ring = (x as i64 - cx).abs().max((y as i64 - cy).abs());
        assert!(ring >= 2);
    }

    #[test]
    fn the_ladder_starts_coarse_and_scales_with_the_pane() {
        // Big pane: 1/8 first — a complete traced frame within a dispatch
        // or two. Small panes start finer; tiny ones go straight to native.
        assert_eq!(super::start_rung_shift(1234, 1488), 3);
        assert_eq!(super::start_rung_shift(960, 540), 2);
        assert_eq!(super::start_rung_shift(300, 200), 1);
        assert_eq!(super::start_rung_shift(150, 150), 0);
    }

    #[test]
    fn diagnostic_capture_sums_rejected_samples() {
        let floats = [2.0f32, 0.0, 0.0, 1.0, 3.0, 0.0, 0.0, 1.0];
        let c = Capture {
            kind: CaptureKind::Diagnostics,
            width: 2,
            height: 1,
            bytes: floats.into_iter().flat_map(f32::to_le_bytes).collect(),
            spp: 4.0,
            elapsed: 0.0,
        };
        assert_eq!(c.rejected_samples(), 5);
    }

    #[test]
    fn metered_exposure_makes_five_milliradiance_visible() {
        let image = vec![[0.005; 3]; 16 * 16];
        let exposure = metered_exposure_from_rgb(&image, 16, 16, 1.0);
        let display = tonemap_rgb(image[0], exposure);
        let mean = (display[0] + display[1] + display[2]) / 3.0;
        assert_eq!(exposure, 16.0);
        assert!(mean > 80.0 / 255.0, "metered display mean {mean}");
    }

    #[test]
    fn view_capture_reports_picture_metrics() {
        let mut bytes = vec![0u8; 9 * 9 * 4];
        for pixel in bytes.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
        bytes[(4 * 9 + 4) * 4..(4 * 9 + 4) * 4 + 4].copy_from_slice(&[255; 4]);
        let capture = Capture {
            kind: CaptureKind::View,
            width: 9,
            height: 9,
            bytes,
            spp: 256.0,
            elapsed: 0.0,
        };
        let metrics = capture.display_metrics().unwrap();
        assert!((metrics.mean_luminance - 1.0 / 81.0).abs() < 1.0e-6);
        assert!((metrics.above_eight_fraction - 1.0 / 81.0).abs() < 1.0e-6);
        assert!((metrics.firefly_ratio - 1.0 / 81.0).abs() < 1.0e-6);
    }

    #[test]
    fn reference_defaults_are_unbiased_and_per_pixel_jittered() {
        let s = RenderSettings::default();
        assert_eq!(s.preview_clamp, None);
        assert!(!s.hybrid_primary);
        assert_eq!(s.exposure, 1.0);
        assert_eq!(s.max_bounces, 8);
        assert_eq!(s.adaptive_min, 0);
    }

    #[test]
    fn full_sweep_covers_every_pixel_once() {
        let (w, h, edge) = (617u32, 744u32, 112u32);
        let order = spiral_order(w, h, edge);
        let mut counts = vec![0u32; (w * h) as usize];
        for (tx, ty) in order {
            let x0 = tx * edge;
            let y0 = ty * edge;
            let tw = edge.min(w - x0);
            let th = edge.min(h - y0);
            for y in y0..y0 + th {
                for x in x0..x0 + tw {
                    counts[(y * w + x) as usize] += 1;
                }
            }
        }
        assert!(counts.iter().all(|&c| c == 1), "after one sweep some pixels have {:?}", counts.iter().copied().filter(|c| *c != 1).take(8).collect::<Vec<_>>());
    }

    #[test]
    fn albedo_demodulated_atrous_preserves_checkerboard_while_smoothing_noise() {
        // CPU mirror of PtAtrous's 4-pass albedo-demodulated edge-avoiding wavelet filter.
        let (w, h) = (32usize, 32usize);
        let n_px = w * h;
        let bspline = |i: usize| -> f32 {
            match i { 2 => 0.375, 1 | 3 => 0.25, _ => 0.0625 }
        };
        let demod_floor = |a: [f32; 3]| -> [f32; 3] {
            [a[0].max(0.04), a[1].max(0.04), a[2].max(0.04)]
        };
        // Smooth illumination = 1.0 + noisy per-pixel perturbation, modulated by sharp 2px checkerboard albedo (0.1 vs 0.9).
        let mut albedo = vec![[0.0f32; 4]; n_px];
        let mut guide = vec![[0.0f32, 1.0, 0.0, 5.0]; n_px];
        let mut noisy = vec![[0.0f32; 3]; n_px];
        let mut truth = vec![[0.0f32; 3]; n_px];
        for y in 0..h {
            for x in 0..w {
                let idx = y * w + x;
                let a = if ((x / 2) + (y / 2)) % 2 == 0 { 0.9 } else { 0.1 };
                albedo[idx] = [a, a, a, 1.0];
                let hval = crate::rng::u32_to_unit(crate::rng::hash2(x as u32, y as u32 * 997 + 13)) * 2.0 - 1.0;
                let illum = (1.0 + 0.35 * hval).max(0.1);
                noisy[idx] = [a * illum; 3];
                truth[idx] = [a; 3];
                guide[idx] = [0.0, 1.0, 0.0, 5.0];
            }
        }
        let mut cur: Vec<[f32; 3]> = noisy.iter().enumerate().map(|(i, c)| {
            let af = demod_floor([albedo[i][0], albedo[i][1], albedo[i][2]]);
            [c[0] / af[0], c[1] / af[1], c[2] / af[2]]
        }).collect();
        for pass in 0..4usize {
            let step = (1usize << pass) as isize;
            let mut next = cur.clone();
            for y in 0..h {
                for x in 0..w {
                    let idx = y * w + x;
                    let cc = cur[idx];
                    let lc = 0.2126 * cc[0] + 0.7152 * cc[1] + 0.0722 * cc[2];
                    let mut sum = cc;
                    let mut wsum = 1.0f32;
                    let inv_l = 1.0 / (4.0 * 0.25 + 0.0005);
                    for j in 0..5usize {
                        for i in 0..5usize {
                            if i == 2 && j == 2 { continue; }
                            let nx = (x as isize + (i as isize - 2) * step).clamp(0, w as isize - 1) as usize;
                            let ny = (y as isize + (j as isize - 2) * step).clamp(0, h as isize - 1) as usize;
                            let q = cur[ny * w + nx];
                            let lq = 0.2126 * q[0] + 0.7152 * q[1] + 0.0722 * q[2];
                            let wgt = bspline(i) * bspline(j) * (-(lq - lc).abs() * inv_l).exp();
                            for k in 0..3 { sum[k] += q[k] * wgt; }
                            wsum += wgt;
                        }
                    }
                    next[idx] = [sum[0] / wsum, sum[1] / wsum, sum[2] / wsum];
                }
            }
            cur = next;
        }
        let denoised: Vec<[f32; 3]> = cur.iter().enumerate().map(|(i, c)| {
            let af = demod_floor([albedo[i][0], albedo[i][1], albedo[i][2]]);
            [c[0] * af[0], c[1] * af[1], c[2] * af[2]]
        }).collect();
        let rmse = |img: &[[f32; 3]]| -> f32 {
            let mse: f32 = img.iter().zip(&truth).map(|(a, b)| (a[0] - b[0]).powi(2)).sum::<f32>() / n_px as f32;
            mse.sqrt()
        };
        let rmse_noisy = rmse(&noisy);
        let rmse_denoised = rmse(&denoised);
        assert!(
            rmse_denoised < rmse_noisy * 0.35,
            "albedo-demodulated denoiser must slash noise while preserving checkerboard edges: noisy={rmse_noisy}, denoised={rmse_denoised}"
        );
        // Check bright vs dark checkerboard contrast stays crisp (> 0.75 of ideal 0.80 difference).
        let mut bright_sum = 0.0f32;
        let mut dark_sum = 0.0f32;
        for i in 0..n_px {
            if albedo[i][0] > 0.5 { bright_sum += denoised[i][0]; } else { dark_sum += denoised[i][0]; }
        }
        let contrast = (bright_sum - dark_sum) / (n_px as f32 * 0.5);
        assert!(contrast > 0.75, "checkerboard contrast must survive denoising cleanly: {contrast}");
    }
}

// Keep the packing constants honest against the shader's literals.
const _: () = assert!(DATA_W == 2048 && DATA_SHIFT == 11);
const _: () = assert!(crate::pack::MAX_SHADOW_GLASS_HITS == 8);

#[cfg(test)]
mod shader_tests {
    use makepad_draw::makepad_platform::makepad_script::{
        shader_backend::ShaderBackend,
        shader_compile::{compile_shader, ShaderCompileOptions},
    };
    use makepad_draw::*;

    /// Every trace template, and every other program sharing their code, lowers for WebGL2
    /// within the platform's loop budget. Variants are otherwise compiled only when drawn.
    #[test]
    fn every_template_compiles_for_webgl2() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            makepad_draw::makepad_platform::script::script_mod(vm);
            makepad_draw::script_mod(vm);
            crate::script_mod(vm);
            macro_rules! check {
                ($($name:ident)*) => {$(
                    let program = vm.eval(script! { mod.draw.$name }).as_object().expect(stringify!($name));
                    let opts = ShaderCompileOptions::new(ShaderBackend::Glsl, false, false, true, false);
                    let compiled = compile_shader(vm, program, &opts);
                    let view = compiled.view();
                    assert!(!view.has_errors, "{}: {}", stringify!($name), view.error_report);
                    assert!(!view.glsl_fragment.is_empty(), "{}: no fragment stage", stringify!($name));
                )*};
            }
            check!(PtTrace PtTraceExact PtTraceFrost PtTraceFrostExact);
            check!(PtTraceGroups PtTraceGroupsExact PtTraceGroupsFrost PtTraceGroupsFrostExact);
            check!(PtTraceVolume PtTraceVolumeExact PtTraceVolumeFrost PtTraceVolumeFrostExact);
            check!(PtTraceVolumeGroups PtTraceVolumeGroupsExact PtTraceVolumeGroupsFrost PtTraceVolumeGroupsFrostExact);
            check!(PtGbuf PtGbufMasked PtGuide PtCopy PtCopyGroups PtCarry PtResolve PtReject PtMoments PtTonemap);
        });
    }
}
