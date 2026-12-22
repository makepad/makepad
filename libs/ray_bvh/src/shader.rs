//! The GPU twins: Splash functions a fragment shader takes in with `..mod.draw.<name>`.
//!
//! A host supplies the texel fetches, so the data may sit in a texture, an array layer or a buffer:
//!
//! * `RayBvhTriangles`: `fetch_bvh(i: u32) -> vec4` and `fetch_tri(i: u32) -> vec4`.
//! * `RayBvhBoxes`: `fetch_bvh(i: u32) -> vec4` and `fetch_box(i: u32) -> vec4`.
//! * `RayBvhCoplanar`: `fetch_bvh`, `fetch_tri` (3 a triangle: `v0`, `v1` with the original index
//!   in w, `v2`), `fetch_attr` (4 a triangle, the last one's w the coplanar code), the uniforms
//!   `n_nodes`, `max_steps` and `scene_scale` (x: the bounds diagonal), and the functions
//!   `has_masks() -> bool`, `covers(tri: u32, u: f32, v: f32) -> bool`, `ray_error(p: vec3) -> f32`
//!   and `cross3(a: vec3, b: vec3) -> vec3`.
//!
//! The real-time pair takes the first texel's node and primitive with each call, so many meshes
//! share one atlas. Indices in a hit count from that first primitive.

use makepad_draw::*;

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw

    // The path tracer's walk: coplanar priorities, any hit, a near limit, a triangle to skip,
    // coverage masks and early shadow blockers. Twin of `coplanar::Bvh`.
    mod.draw.RayBvhCoplanar = {
        hit_tie_eps: fn(t: f32) -> f32 {
            return self.scene_scale.x * 0.00001 + abs(t) * 0.000002
        }

        // ---- BVH2 traversal with Woop watertight triangle tests ----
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
            let masked = self.has_masks()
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
                                if masked && t > tmin && t <= tmax && !self.covers(ti, v / det, w / det) { continue }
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
    }

    // What both real-time walks share.
    mod.draw.RayBvhNodes = {
        // Zero components are nudged only here: the ray itself stays as it is.
        ray_inverse: fn(rd: vec3) -> vec3 {
            var safe_rd = rd
            if abs(safe_rd.x) < 0.000000001 { safe_rd.x = if safe_rd.x < 0.0 { -0.000000001 } else { 0.000000001 } }
            if abs(safe_rd.y) < 0.000000001 { safe_rd.y = if safe_rd.y < 0.0 { -0.000000001 } else { 0.000000001 } }
            if abs(safe_rd.z) < 0.000000001 { safe_rd.z = if safe_rd.z < 0.0 { -0.000000001 } else { 0.000000001 } }
            return vec3(1.0, 1.0, 1.0) / safe_rd
        }
        meets_node: fn(n0: vec4, n1: vec4, ro: vec3, inv: vec3, limit: f32) -> bool {
            let t0 = (n0.xyz - ro) * inv
            let t1 = (n1.xyz - ro) * inv
            let lo = min(t0, t1)
            let hi = max(t0, t1)
            let near = max(max(lo.x, lo.y), max(lo.z, 0.0))
            var far = min(min(hi.x, hi.y), min(hi.z, limit))
            if far >= 0.0 { far = far * 1.00000072 }
            return near <= far
        }
        // The node after this one. It is always a later one, so unloaded data ends the walk too.
        next_node: fn(i: u32, n0: vec4, n1: vec4, meets: bool) -> u32 {
            if meets || n0.w < 0.0 { return i + 1u }
            return max(i + 1u, u32(n1.w))
        }
    }

    // Lit meshes. Twin of `realtime::TriBvh`.
    mod.draw.RayBvhTriangles = {
        ..mod.draw.RayBvhNodes
        // The nearest triangle at 0 < t <= tmax as (t, triangle, u, v); triangle -1: none.
        trace_triangles: fn(ro: vec3, rd: vec3, tmax: f32, first_node: u32, node_count: u32, first_tri: u32) -> vec4 {
            let inv = self.ray_inverse(rd)
            let ad = abs(rd)
            var mx = vec3(1.0, 0.0, 0.0)
            var my = vec3(0.0, 1.0, 0.0)
            var mz = vec3(0.0, 0.0, 1.0)
            if ad.z < ad.x || ad.z < ad.y {
                if ad.x >= ad.y {
                    mx = vec3(0.0, 1.0, 0.0)
                    my = vec3(0.0, 0.0, 1.0)
                    mz = vec3(1.0, 0.0, 0.0)
                } else {
                    mx = vec3(0.0, 0.0, 1.0)
                    my = vec3(1.0, 0.0, 0.0)
                    mz = vec3(0.0, 1.0, 0.0)
                }
            }
            let dz = dot(rd, mz)
            let sx = dot(rd, mx) / dz
            let sy = dot(rd, my) / dz
            let sz = 1.0 / dz
            var hit = vec4(tmax, -1.0, 0.0, 0.0)
            var i = 0u
            loop {
                if i >= node_count { break }
                let at = (first_node + i) * 2u
                let n0 = self.fetch_bvh(at)
                let n1 = self.fetch_bvh(at + 1u)
                let meets = self.meets_node(n0, n1, ro, inv, hit.x)
                if meets && n0.w < 0.0 {
                    let first = u32(n1.w)
                    let count = min(u32(0.0 - n0.w), 8u)
                    for k in 0..count {
                        let tri = first + k
                        let texel = (first_tri + tri) * 4u
                        let va = self.fetch_tri(texel).xyz - ro
                        let vb = self.fetch_tri(texel + 1u).xyz - ro
                        let vc = self.fetch_tri(texel + 2u).xyz - ro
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
                        let det = u + v + w
                        let outside = (u < 0.0 || v < 0.0 || w < 0.0) && (u > 0.0 || v > 0.0 || w > 0.0)
                        if !outside && det != 0.0 {
                            let t = (u * sz * az + v * sz * bz + w * sz * cz) / det
                            if t > 0.0 && (t < hit.x || (t == hit.x && hit.y < 0.0)) {
                                hit = vec4(t, f32(tri), v / det, w / det)
                            }
                        }
                    }
                }
                i = self.next_node(i, n0, n1, meets)
            }
            return hit
        }
        // (daylight, lamps, material) of a hit.
        triangle_light: fn(hit: vec4, first_tri: u32) -> vec3 {
            let texel = (first_tri + u32(hit.y)) * 4u
            let lamps = self.fetch_tri(texel + 3u)
            let a = 1.0 - hit.z - hit.w
            let daylight = self.fetch_tri(texel).w * a + self.fetch_tri(texel + 1u).w * hit.z + self.fetch_tri(texel + 2u).w * hit.w
            return vec3(daylight, lamps.x * a + lamps.y * hit.z + lamps.z * hit.w, lamps.w)
        }
    }

    // Oriented boxes. Twin of `realtime::BoxBvh`.
    mod.draw.RayBvhBoxes = {
        ..mod.draw.RayBvhNodes
        // `d` in the frame whose first two axes are given.
        box_frame: fn(d: vec3, axis_x: vec3, axis_y: vec3) -> vec3 {
            let axis_z = vec3(
                axis_x.y * axis_y.z - axis_x.z * axis_y.y,
                axis_x.z * axis_y.x - axis_x.x * axis_y.z,
                axis_x.x * axis_y.y - axis_x.y * axis_y.x
            )
            return vec3(dot(d, axis_x), dot(d, axis_y), dot(d, axis_z))
        }
        // The nearest box entered from outside at 0 <= t <= tmax as (t, box, face, 0); box -1:
        // none. Faces: 0 is -x, 1 is +x, 2 is -y, 3 is +y, 4 is -z, 5 is +z of the box.
        trace_boxes: fn(ro: vec3, rd: vec3, tmax: f32, first_node: u32, node_count: u32, first_box: u32) -> vec4 {
            let inv = self.ray_inverse(rd)
            var hit = vec4(tmax, -1.0, 0.0, 0.0)
            var i = 0u
            loop {
                if i >= node_count { break }
                let at = (first_node + i) * 2u
                let n0 = self.fetch_bvh(at)
                let n1 = self.fetch_bvh(at + 1u)
                let meets = self.meets_node(n0, n1, ro, inv, hit.x)
                if meets && n0.w < 0.0 {
                    let first = u32(n1.w)
                    let count = min(u32(0.0 - n0.w), 8u)
                    for k in 0..count {
                        let index = first + k
                        let texel = (first_box + index) * 3u
                        let b0 = self.fetch_box(texel)
                        let b1 = self.fetch_box(texel + 1u)
                        let b2 = self.fetch_box(texel + 2u)
                        let half = vec3(b0.w, b1.w, b2.w)
                        let o = self.box_frame(ro - b0.xyz, b1.xyz, b2.xyz)
                        let binv = self.ray_inverse(self.box_frame(rd, b1.xyz, b2.xyz))
                        let t0 = (vec3(0.0, 0.0, 0.0) - half - o) * binv
                        let t1 = (half - o) * binv
                        let lo = min(t0, t1)
                        let hi = max(t0, t1)
                        let near = max(max(lo.x, lo.y), lo.z)
                        let far = min(min(hi.x, hi.y), hi.z)
                        if near >= 0.0 && near <= far && (near < hit.x || (near == hit.x && hit.y < 0.0)) {
                            var face = 4.0
                            var side = binv.z
                            if near == lo.x {
                                face = 0.0
                                side = binv.x
                            } else if near == lo.y {
                                face = 2.0
                                side = binv.y
                            }
                            if side < 0.0 { face = face + 1.0 }
                            hit = vec4(near, f32(index), face, 0.0)
                        }
                    }
                }
                i = self.next_node(i, n0, n1, meets)
            }
            return hit
        }
        // A world point in the frame of a hit's box, in world units from its centre.
        box_point: fn(p: vec3, hit: vec4, first_box: u32) -> vec3 {
            let texel = (first_box + u32(hit.y)) * 3u
            return self.box_frame(p - self.fetch_box(texel).xyz, self.fetch_box(texel + 1u).xyz, self.fetch_box(texel + 2u).xyz)
        }
    }
}

/// Register the walks as `mod.draw.RayBvh*`, once per VM however many hosts ask.
pub fn register(vm: &mut ScriptVm) {
    let draw = vm.value(vm.modules(), LiveId::from_str("draw")).as_object();
    let have = draw.is_some_and(|d| {
        let v = vm.value(d, LiveId::from_str("RayBvhNodes"));
        !v.is_nil() && !v.is_err()
    });
    if !have {
        script_mod(vm);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_draw::makepad_platform::makepad_script::{
        shader_backend::ShaderBackend,
        shader_compile::{compile_shader, ShaderCompileOptions},
    };

    /// Each walk in a small host lowers for every backend without a warning, and the source it
    /// ends as holds the walk.
    #[test]
    fn every_walk_compiles_for_every_backend() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            makepad_draw::makepad_platform::script::script_mod(vm);
            makepad_draw::script_mod(vm);
            register(vm);
            register(vm);
            let triangles = vm.eval(script! {
                use mod.pod.*
                use mod.math.*
                use mod.shader.*
                mod.draw.DrawQuad{
                    ..mod.draw.RayBvhTriangles
                    data: texture_2d(float)
                    fetch_bvh: fn(i: u32) -> vec4 { return self.data.sample_nearest(vec2(f32(i & 2047u), f32(i >> 11u)) * 0.001) }
                    fetch_tri: fn(i: u32) -> vec4 { return self.data.sample_nearest(vec2(f32(i & 2047u), f32(i >> 11u)) * 0.001) }
                    pixel: fn() {
                        let hit = self.trace_triangles(vec3(self.pos.x, self.pos.y, 0.0), vec3(0.0, 0.1, 1.0), 100.0, 8u, 64u, 16u)
                        if hit.y < 0.0 { return vec4(0.0, 0.0, 0.0, 1.0) }
                        return vec4(self.triangle_light(hit, 16u), 1.0)
                    }
                }
            });
            let boxes = vm.eval(script! {
                use mod.pod.*
                use mod.math.*
                use mod.shader.*
                mod.draw.DrawQuad{
                    ..mod.draw.RayBvhBoxes
                    data: texture_2d(float)
                    fetch_bvh: fn(i: u32) -> vec4 { return self.data.sample_nearest(vec2(f32(i & 2047u), f32(i >> 11u)) * 0.001) }
                    fetch_box: fn(i: u32) -> vec4 { return self.data.sample_nearest(vec2(f32(i & 2047u), f32(i >> 11u)) * 0.001) }
                    pixel: fn() {
                        let ro = vec3(self.pos.x, self.pos.y, 0.0)
                        let rd = vec3(0.0, 0.1, 1.0)
                        let hit = self.trace_boxes(ro, rd, 100.0, 8u, 64u, 16u)
                        if hit.y < 0.0 { return vec4(0.0, 0.0, 0.0, 1.0) }
                        return vec4(self.box_point(ro + rd * hit.x, hit, 16u), hit.z)
                    }
                }
            });
            let coplanar = vm.eval(script! {
                use mod.pod.*
                use mod.math.*
                use mod.shader.*
                mod.draw.DrawQuad{
                    ..mod.draw.RayBvhCoplanar
                    data: texture_2d(float)
                    n_nodes: uniform(0.0)
                    max_steps: uniform(2048.0)
                    scene_scale: uniform(vec2f)
                    fetch_bvh: fn(i: u32) -> vec4 { return self.data.sample_nearest(vec2(f32(i & 2047u), f32(i >> 11u)) * 0.001) }
                    fetch_tri: fn(i: u32) -> vec4 { return self.data.sample_nearest(vec2(f32(i & 2047u), f32(i >> 11u)) * 0.001) }
                    fetch_attr: fn(i: u32) -> vec4 { return self.data.sample_nearest(vec2(f32(i & 2047u), f32(i >> 11u)) * 0.001) }
                    has_masks: fn() -> bool { return self.max_steps > 100.0 }
                    covers: fn(tri: u32, u: f32, v: f32) -> bool { return u + v < 0.9 }
                    ray_error: fn(p: vec3) -> f32 { return self.scene_scale.x * 0.000000005 }
                    cross3: fn(a: vec3, b: vec3) -> vec3 { return cross(a, b) }
                    pixel: fn() {
                        return self.trace(vec3(self.pos.x, self.pos.y, 0.0), vec3(0.0, 0.1, 1.0), 100.0, 0.0, 0.0, -1.0, vec2(1.0, -1.0))
                    }
                }
            });
            for (name, program, walk) in [("triangles", triangles, "trace_triangles"), ("boxes", boxes, "trace_boxes"), ("coplanar", coplanar, "trace")] {
                let program = program.as_object().unwrap_or_else(|| panic!("{name}: no program"));
                for (target, backend, vulkan, webgl2) in [
                    ("Metal", ShaderBackend::Metal, false, false),
                    ("HLSL", ShaderBackend::Hlsl, false, false),
                    ("WGSL", ShaderBackend::Wgsl, true, false),
                    ("WebGL2", ShaderBackend::Glsl, false, true),
                    ("SPIR-V", ShaderBackend::Glsl, true, false),
                ] {
                    let compiled = compile_shader(vm, program, &ShaderCompileOptions::new(backend, false, vulkan, webgl2, false));
                    let view = compiled.view();
                    assert!(!view.has_errors && view.error_report.is_empty(), "{name}, {target}: {}", view.error_report);
                    if vulkan && backend == ShaderBackend::Glsl {
                        let spirv = view.spirv.expect("a SPIR-V result").view();
                        assert!(spirv.error.is_none(), "{name}, {target}: {:?}", spirv.error);
                        assert!(spirv.stages[0].fragment.len() > 500, "{name}, {target}: no walk");
                    } else {
                        let source = if webgl2 { view.glsl_fragment } else { view.combined };
                        assert!(source.contains(walk), "{name}, {target}: no {walk} in {source}");
                    }
                }
            }
            assert!(vm.take_errors().is_empty());
        });
    }
}
