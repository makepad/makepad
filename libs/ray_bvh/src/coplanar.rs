//! The path tracer's variant: coplanar triangles resolved by facing and priority, near limits, a
//! triangle to skip, coverage tests, early shadow blockers, and a step limit that is reported.
//! Its GPU twin is `mod.draw.RayBvhCoplanar`: the same order, the same intersection.

use crate::{
    ray::{RayPrep, Tri},
    tree::{node_texels, Aabb, FlatNode, Tree},
};
use makepad_draw::*;

/// Hard bound on nodes visited per ray, on the GPU and here. A ray that
/// reaches this cap is marked invalid rather than silently reported as a
/// miss. The integrator rejects that sample, so the safety bound cannot
/// introduce missing geometry or light leaks.
///
/// Sized from measurement, not hope: building models stack coincident
/// construction layers, which the SAH cannot separate, so grazing rays
/// along a roof line legitimately visit over a thousand nodes (woodside,
/// 50k tris, default camera: p50 373, p99 1163, max 1729 visited nodes).
/// At 1024 nearly 3% of primary rays truncated — a permanent black hole in
/// the valley of the roof and behind every window. 2048 covers the measured
/// maximum with headroom and stays a bounded, watchdog-safe loop.
pub const MAX_STEPS: u32 = 2048;

#[derive(Clone, Debug, Default)]
pub struct Bvh {
    pub nodes: Vec<FlatNode>,
    /// NEW triangle index → ORIGINAL triangle index.
    pub tri_order: Vec<u32>,
    /// Triangles in NEW order.
    pub tris: Vec<Tri>,
    /// Render-only coplanar priority in NEW/BVH order.
    pub priorities: Vec<u16>,
    /// Coplanar conflict group in NEW/BVH order; zero disables tie-breaking.
    pub coplanar_groups: Vec<u32>,
    /// Scene bounds diagonal; packing supplies its already-computed value.
    pub scene_scale: f32,
    pub max_depth: u32,
    pub leaf_tris: u32,
}

/// A ray hit: `t`, the NEW triangle index, barycentrics (u, v) of v1/v2.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    pub t: f32,
    pub tri: i32,
    pub u: f32,
    pub v: f32,
    /// The traversal safety bound was exhausted. This is not a miss.
    pub truncated: bool,
}

impl Hit {
    /// `tri` of a shadow ray that met a certain blocker (`Bvh::trace_shadow`).
    pub const BLOCKED: i32 = -3;
    pub fn miss(tmax: f32) -> Self {
        Self { t: tmax, tri: -1, u: 0.0, v: 0.0, truncated: false }
    }
    pub fn is_hit(&self) -> bool {
        self.tri >= 0
    }
    pub fn blocked(&self) -> bool {
        self.tri == Self::BLOCKED
    }
}

/// A shadow ray's early end: the first front-facing triangle marked in `certain` (BVH order) met
/// inside `min..=max` and inside the triangle by a margin m ends the walk as `Hit::BLOCKED` (the
/// GPU twin's `block`). A later hop's origin sits up to 32 ray errors aside, which moves the hit
/// by that over the cosine: m covers it, along the ray and across the triangle (tested times the
/// cosine, so a ray in the triangle's plane never ends early).
#[derive(Clone, Copy, Debug)]
pub struct ShadowBlock<'a> {
    pub min: f32,
    pub max: f32,
    pub certain: &'a [bool],
}

/// What a walk returns: the closest hit, the first hit found, or the closest unless a certain
/// blocker ends it.
#[derive(Clone, Copy)]
enum Walk<'a> {
    Closest,
    Any,
    Shadow(&'a ShadowBlock<'a>),
}

/// How far a spawned ray's origin may sit from its surface point (the GPU twin's `ray_error`).
pub fn ray_error(p: Vec3f, scene_scale: f32) -> f32 {
    // Relative reconstruction bound (16 f32 ulps at the largest component)
    // plus a scene-relative floor for geometry near the rebased origin.
    scene_scale * 5.0e-9 + p.x.abs().max(p.y.abs()).max(p.z.abs()) * 1.907_348_6e-6
}

/// Whether a shadow ray from `ro` along `rd` meets `tri` at `(t, u, v)` inside `block` and inside
/// the triangle by the margin a later hop's displaced origin needs (see `ShadowBlock`).
fn certainly_blocks(tri: &Tri, ro: Vec3f, rd: Vec3f, (t, u, v): (f32, f32, f32), block: &ShadowBlock, scene_scale: f32) -> bool {
    let cr = Vec3f::cross(tri.v1 - tri.v0, tri.v2 - tri.v0);
    let c = cr.dot(rd).abs();
    let e = 32.0 * ray_error(ro, scene_scale).max(ray_error(ro + rd * t, scene_scale));
    let ea = e * cr.length();
    (t - block.min) * c >= ea
        && (block.max - t) * c >= ea
        && (1.0 - u - v) * c > e * (tri.v1 - tri.v2).length()
        && u * c > e * (tri.v2 - tri.v0).length()
        && v * c > e * (tri.v0 - tri.v1).length()
}

/// Scene-relative coplanar tolerance plus a relative f32 distance term.
/// Calibrated to the building fixtures at a 200-unit diagonal; priority
/// remains restricted to triangles in the same measured conflict group.
#[inline]
pub fn hit_tie_epsilon(t: f32, scene_scale: f32) -> f32 {
    scene_scale * 1.0e-5 + t.abs() * 2.0e-6
}

#[inline]
fn candidate_wins(
    t: f32,
    front: bool,
    priority: u16,
    group: u32,
    original: u32,
    hit: &Hit,
    hit_front: bool,
    hit_priority: u16,
    hit_group: u32,
    hit_original: u32,
    scene_scale: f32,
) -> bool {
    if !hit.is_hit() {
        return true;
    }
    let prioritized = group != 0 && group == hit_group;
    if prioritized && (t - hit.t).abs() <= hit_tie_epsilon(t.max(hit.t), scene_scale) {
        // Facing outranks priority inside a coplanar tie: stacked
        // construction layers carry priorities for the EXPOSED side, and a
        // face turned away from the viewer is never the exposed one.
        // Measured on the woodside roof: framing boards are front/back pairs
        // 0.1..0.4 mm apart in a metre-scale scene; priority-first deterministically picked the
        // farther back face on alternating pixels — the black stripe of the
        // pair of stripes the roof drew.
        if front != hit_front {
            return front;
        }
        if priority != hit_priority {
            return priority > hit_priority;
        }
        if t != hit.t {
            return t < hit.t;
        }
        return original < hit_original;
    }
    t < hit.t || (t == hit.t && original < hit_original)
}

impl Bvh {
    /// Build over `tris` (original order).
    pub fn build(tris: &[Tri]) -> Bvh {
        Self::build_with_coplanar(tris, &[], &[])
    }

    /// Build with one render-only coplanar priority per original triangle.
    pub fn build_with_priorities(tris: &[Tri], priorities: &[u16]) -> Bvh {
        let groups: Vec<u32> = priorities
            .iter()
            .map(|&priority| if priority == 0 { 0 } else { 1 })
            .collect();
        Self::build_with_coplanar(tris, priorities, &groups)
    }

    /// Build with render-only priority and measured conflict group per
    /// original triangle. Priority comparisons are only valid within a group.
    pub fn build_with_coplanar(tris: &[Tri], priorities: &[u16], groups: &[u32]) -> Bvh {
        Self::build_with_scene_scale(tris, priorities, groups, None)
    }

    /// `build_with_coplanar` with the scene bounds diagonal the caller already measured.
    pub fn build_with_scene_scale(
        tris: &[Tri], priorities: &[u16], groups: &[u32], scene_scale: Option<f32>,
    ) -> Bvh {
        let n = tris.len();
        if n == 0 {
            return Bvh { scene_scale: scene_scale.unwrap_or(0.0), ..Default::default() };
        }
        let boxes: Vec<Aabb> = tris
            .iter()
            .map(|t| {
                let mut b = Aabb::empty();
                b.grow(t.v0);
                b.grow(t.v1);
                b.grow(t.v2);
                b
            })
            .collect();
        let Tree { nodes, order, bounds, max_depth } = Tree::build(&boxes);
        let scene_scale = scene_scale.unwrap_or_else(|| (bounds.max - bounds.min).length());
        let tris_new: Vec<Tri> = order.iter().map(|&i| tris[i as usize].clone()).collect();
        let priorities_new: Vec<u16> = order
            .iter()
            .map(|&i| priorities.get(i as usize).copied().unwrap_or(0))
            .collect();
        let groups_new: Vec<u32> = order
            .iter()
            .map(|&i| groups.get(i as usize).copied().unwrap_or(0))
            .collect();
        let leaf_tris = nodes
            .iter()
            .filter(|nd| nd.code < 0.0)
            .map(|nd| (-nd.code) as u32)
            .sum();
        Bvh {
            nodes,
            tri_order: order,
            tris: tris_new,
            priorities: priorities_new,
            coplanar_groups: groups_new,
            scene_scale,
            max_depth,
            leaf_tris,
        }
    }

    /// Pack the nodes into texels (2 per node, 4 floats each).
    pub fn texels(&self) -> Vec<f32> {
        node_texels(&self.nodes)
    }

    /// Closest hit (`any_hit = false`) or first hit found (`any_hit = true`).
    pub fn trace(&self, ro: Vec3f, rd: Vec3f, tmax: f32, any_hit: bool) -> Hit {
        self.trace_from(ro, rd, 0.0, tmax, any_hit)
    }

    /// `trace` with a near limit: hits closer than `tmin` are ignored, which
    /// is how secondary rays step off coincident or self faces (legacy BIM
    /// meshes overlap and are unwelded). The exact loop the shader runs,
    /// including its `MAX_STEPS` bound.
    pub fn trace_from(&self, ro: Vec3f, rd: Vec3f, tmin: f32, tmax: f32, any_hit: bool) -> Hit {
        self.trace_skip(ro, rd, tmin, tmax, any_hit, -1)
    }

    /// Like `trace_from`, but the BVH-order triangle `skip` (≥ 0) is never
    /// returned. Secondary and shadow rays pass the originating triangle so
    /// a t≈0 self-hit cannot win the watertight tie-break over a neighbour.
    pub fn trace_skip(
        &self,
        ro: Vec3f,
        rd: Vec3f,
        tmin: f32,
        tmax: f32,
        any_hit: bool,
        skip: i32,
    ) -> Hit {
        self.trace_from_limit(ro, rd, tmin, tmax, if any_hit { Walk::Any } else { Walk::Closest }, MAX_STEPS, skip, |_, _, _| true).0
    }

    /// The closest hit among the candidates `accept(tri, u, v)` takes. A rejected
    /// candidate leaves the walk as though the ray had missed it.
    pub fn trace_skip_accept(&self, ro: Vec3f, rd: Vec3f, tmin: f32, tmax: f32, skip: i32, accept: impl Fn(u32, f32, f32) -> bool) -> Hit {
        self.trace_from_limit(ro, rd, tmin, tmax, Walk::Closest, MAX_STEPS, skip, accept).0
    }

    /// Whether a triangle `pick` takes (BVH order) has a bounding box meeting the box `lo..=hi`.
    pub fn any_tri_in_box(&self, lo: Vec3f, hi: Vec3f, pick: impl Fn(usize) -> bool) -> bool {
        let meets = |min: [f32; 3], max: [f32; 3]| {
            min[0] <= hi.x && max[0] >= lo.x && min[1] <= hi.y && max[1] >= lo.y && min[2] <= hi.z && max[2] >= lo.z
        };
        let mut i = 0;
        while i < self.nodes.len() {
            let nd = &self.nodes[i];
            if meets(nd.min, nd.max) {
                if nd.code < 0.0 {
                    let first = nd.skip as usize;
                    for k in first..first + (-nd.code) as usize {
                        let t = &self.tris[k];
                        let min = [t.v0.x.min(t.v1.x).min(t.v2.x), t.v0.y.min(t.v1.y).min(t.v2.y), t.v0.z.min(t.v1.z).min(t.v2.z)];
                        let max = [t.v0.x.max(t.v1.x).max(t.v2.x), t.v0.y.max(t.v1.y).max(t.v2.y), t.v0.z.max(t.v1.z).max(t.v2.z)];
                        if pick(k) && meets(min, max) {
                            return true;
                        }
                    }
                }
                i += 1;
            } else {
                i = if nd.code < 0.0 { i + 1 } else { nd.skip as usize };
            }
        }
        false
    }

    /// The closest hit, unless a certain blocker of `block` is met first: then `Hit::BLOCKED`.
    pub fn trace_shadow(&self, ro: Vec3f, rd: Vec3f, tmin: f32, tmax: f32, skip: i32, block: &ShadowBlock) -> Hit {
        self.trace_from_limit(ro, rd, tmin, tmax, Walk::Shadow(block), MAX_STEPS, skip, |_, _, _| true).0
    }

    /// `trace_shadow` over the candidates `accept` takes.
    pub fn trace_shadow_accept(&self, ro: Vec3f, rd: Vec3f, tmin: f32, tmax: f32, skip: i32, block: &ShadowBlock, accept: impl Fn(u32, f32, f32) -> bool) -> Hit {
        self.trace_from_limit(ro, rd, tmin, tmax, Walk::Shadow(block), MAX_STEPS, skip, accept).0
    }

    fn trace_from_limit(
        &self,
        ro: Vec3f,
        rd: Vec3f,
        tmin: f32,
        tmax: f32,
        walk: Walk,
        max_steps: u32,
        skip: i32,
        accept: impl Fn(u32, f32, f32) -> bool,
    ) -> (Hit, u32) {
        let any_hit = matches!(walk, Walk::Any);
        let block = if let Walk::Shadow(block) = walk { Some(block) } else { None };
        let mut hit = Hit::miss(tmax);
        let count = self.nodes.len() as u32;
        if count == 0 {
            return (hit, 0);
        }
        let ray = RayPrep::new(ro, rd);
        let mut i = 0u32;
        let mut steps = 0u32;
        let mut hit_front = false;
        let mut hit_priority = 0u16;
        let mut hit_group = 0u32;
        let mut hit_original = u32::MAX;
        while i < count && steps < max_steps {
            steps += 1;
            let nd = &self.nodes[i as usize];
            let hit_limit = if !any_hit && hit.is_hit() && hit_group != 0 {
                (hit.t + hit_tie_epsilon(hit.t, self.scene_scale)).min(tmax)
            } else {
                hit.t
            };
            if ray.meets_node(nd, tmin, hit_limit) {
                if nd.code < 0.0 {
                    let first = nd.skip as u32;
                    let cnt = (-nd.code) as u32;
                    for k in first..first + cnt {
                        if skip >= 0 && k as i32 == skip {
                            continue;
                        }
                        let priority = self.priorities.get(k as usize).copied().unwrap_or(0);
                        let group = self.coplanar_groups.get(k as usize).copied().unwrap_or(0);
                        let tri_limit = if !any_hit && hit.is_hit() && group != 0 && group == hit_group {
                            (hit.t + hit_tie_epsilon(hit.t, self.scene_scale)).min(tmax)
                        } else {
                            hit.t
                        };
                        let certain = block.filter(|b| b.certain.get(k as usize).copied().unwrap_or(false));
                        let limit = certain.map_or(tri_limit, |b| tri_limit.max(b.max));
                        if let Some((t, u, v, front)) = ray.intersect(&self.tris[k as usize], limit) {
                            if t <= tmin || t > tmax || !accept(k, u, v) {
                                continue;
                            }
                            if certain.is_some_and(|b| {
                                front && t >= b.min && t <= b.max && certainly_blocks(&self.tris[k as usize], ro, rd, (t, u, v), b, self.scene_scale)
                            }) {
                                return (Hit { t, tri: Hit::BLOCKED, u: 0.0, v: 0.0, truncated: false }, steps);
                            }
                            if t > tri_limit {
                                continue;
                            }
                            let original = self.tri_order[k as usize];
                            if candidate_wins(
                                t,
                                front,
                                priority,
                                group,
                                original,
                                &hit,
                                hit_front,
                                hit_priority,
                                hit_group,
                                hit_original,
                                self.scene_scale,
                            ) {
                                hit = Hit { t, tri: k as i32, u, v, truncated: false };
                                hit_front = front;
                                hit_priority = priority;
                                hit_group = group;
                                hit_original = original;
                            }
                            if any_hit {
                                return (hit, steps);
                            }
                        }
                    }
                }
                i += 1;
            } else {
                i = if nd.code < 0.0 { i + 1 } else { nd.skip as u32 };
            }
        }
        if i < count {
            hit.truncated = true;
        }
        (hit, steps)
    }

    /// Diagnostics: `trace` with a caller-supplied step cap, reporting the
    /// nodes actually visited. Lets a harness histogram traversal cost on a
    /// real model instead of guessing at `MAX_STEPS`.
    pub fn trace_counted(&self, ro: Vec3f, rd: Vec3f, tmax: f32, max_steps: u32) -> (Hit, u32) {
        self.trace_from_limit(ro, rd, 0.0, tmax, Walk::Closest, max_steps, -1, |_, _, _| true)
    }

    /// Brute force over every triangle (the oracle for the traversal test).
    pub fn trace_brute(&self, ro: Vec3f, rd: Vec3f, tmax: f32) -> Hit {
        let ray = RayPrep::new(ro, rd);
        let mut hit = Hit::miss(tmax);
        let mut hit_front = false;
        let mut hit_priority = 0u16;
        let mut hit_group = 0u32;
        let mut hit_original = u32::MAX;
        for (i, tri) in self.tris.iter().enumerate() {
            let priority = self.priorities.get(i).copied().unwrap_or(0);
            let group = self.coplanar_groups.get(i).copied().unwrap_or(0);
            let limit = if hit.is_hit() && group != 0 && group == hit_group {
                (hit.t + hit_tie_epsilon(hit.t, self.scene_scale)).min(tmax)
            } else {
                hit.t
            };
            if let Some((t, u, v, front)) = ray.intersect(tri, limit) {
                let original = self.tri_order[i];
                if candidate_wins(
                    t,
                    front,
                    priority,
                    group,
                    original,
                    &hit,
                    hit_front,
                    hit_priority,
                    hit_group,
                    hit_original,
                    self.scene_scale,
                ) {
                    hit = Hit { t, tri: i as i32, u, v, truncated: false };
                    hit_front = front;
                    hit_priority = priority;
                    hit_group = group;
                    hit_original = original;
                }
            }
        }
        hit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::leaf_code;

    fn lcg(seed: &mut u32) -> f32 {
        *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (*seed >> 8) as f32 / 16777216.0
    }

    fn random_tris(n: usize, seed: u32) -> Vec<Tri> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                let c = vec3f(lcg(&mut s) * 10.0 - 5.0, lcg(&mut s) * 10.0 - 5.0, lcg(&mut s) * 10.0 - 5.0);
                let r = |s: &mut u32| vec3f(lcg(s) - 0.5, lcg(s) - 0.5, lcg(s) - 0.5) * 0.8;
                Tri { v0: c + r(&mut s), v1: c + r(&mut s), v2: c + r(&mut s) }
            })
            .collect()
    }

    #[test]
    fn traversal_matches_brute_force_on_random_triangles() {
        let tris = random_tris(3000, 7);
        let bvh = Bvh::build(&tris);
        assert_eq!(bvh.leaf_tris as usize, tris.len(), "every triangle lands in exactly one leaf");
        assert!(bvh.max_depth < 40, "depth {}", bvh.max_depth);
        // Skip links are self-consistent: every skip lands after the node.
        for (i, nd) in bvh.nodes.iter().enumerate() {
            if nd.code >= 0.0 {
                assert!(nd.skip as usize > i && nd.skip as usize <= bvh.nodes.len());
            }
        }
        let mut s = 99u32;
        let mut hits = 0;
        for _ in 0..2000 {
            let ro = vec3f(lcg(&mut s) * 16.0 - 8.0, lcg(&mut s) * 16.0 - 8.0, lcg(&mut s) * 16.0 - 8.0);
            let rd = vec3f(lcg(&mut s) - 0.5, lcg(&mut s) - 0.5, lcg(&mut s) - 0.5).normalize();
            let a = bvh.trace(ro, rd, 1.0e30, false);
            let b = bvh.trace_brute(ro, rd, 1.0e30);
            assert_eq!(a.tri, b.tri, "closest triangle differs: {a:?} vs {b:?}");
            if a.is_hit() {
                hits += 1;
                assert!((a.t - b.t).abs() < 1.0e-5);
            }
            // any-hit: hit iff brute force hits
            let c = bvh.trace(ro, rd, 1.0e30, true);
            assert_eq!(c.is_hit(), b.is_hit());
        }
        assert!(hits > 200, "the random scene should be hit often ({hits})");
    }

    #[test]
    fn leaf_codes_round_trip() {
        for count in 1..=8u32 {
            assert_eq!((-leaf_code(count)) as u32, count);
        }
        // A leaf start remains exact well beyond the old packed-code limit.
        for first in [0u32, 1, 17, 100_000, 10_000_000, (1 << 24) - 1] {
            assert_eq!(first as f32 as u32, first);
        }
    }

    #[test]
    fn traversal_limit_is_reported_not_silently_missed() {
        let bvh = Bvh::build(&random_tris(3000, 19));
        let (h, _steps) = bvh.trace_from_limit(
            vec3f(0.0, 0.0, 20.0),
            vec3f(0.0, 0.0, -1.0),
            0.0,
            1.0e30,
            Walk::Closest,
            1,
            -1, |_, _, _| true);
        assert!(h.truncated, "a capped traversal must be diagnosed");
    }

    #[test]
    fn axis_aligned_quad_is_watertight_across_its_diagonal() {
        // Two triangles sharing a diagonal: rays through the shared edge must
        // hit exactly one of them (never fall through the crack).
        let tris = vec![
            Tri { v0: vec3f(0.0, 0.0, 0.0), v1: vec3f(1.0, 0.0, 0.0), v2: vec3f(1.0, 1.0, 0.0) },
            Tri { v0: vec3f(0.0, 0.0, 0.0), v1: vec3f(1.0, 1.0, 0.0), v2: vec3f(0.0, 1.0, 0.0) },
        ];
        let bvh = Bvh::build(&tris);
        for i in 1..200 {
            let x = i as f32 / 200.0;
            let h = bvh.trace(vec3f(x, x, 1.0), vec3f(0.0, 0.0, -1.0), 10.0, false);
            assert!(h.is_hit(), "fell through the diagonal at {x}");
            let h = bvh.trace(vec3f(x + 1.0e-7, x, 1.0), vec3f(0.001, 0.0, -1.0).normalize(), 10.0, false);
            assert!(h.is_hit(), "fell through the diagonal at {x} (oblique)");
        }
    }

    #[test]
    fn coincident_faces_choose_lowest_original_triangle_id() {
        let tri = Tri {
            v0: vec3f(-1.0, -1.0, 0.0),
            v1: vec3f(1.0, -1.0, 0.0),
            v2: vec3f(0.0, 1.0, 0.0),
        };
        let bvh = Bvh::build(&[tri.clone(), tri.clone(), tri]);
        let h = bvh.trace(vec3f(0.0, 0.0, 1.0), vec3f(0.0, 0.0, -1.0), 10.0, false);
        assert!(h.is_hit());
        assert_eq!(bvh.tri_order[h.tri as usize], 0);
    }

    #[test]
    fn coincident_faces_choose_render_priority_not_triangle_id() {
        let tri = Tri {
            v0: vec3f(-1.0, -1.0, 0.0),
            v1: vec3f(1.0, -1.0, 0.0),
            v2: vec3f(0.0, 1.0, 0.0),
        };
        let bvh = Bvh::build_with_priorities(&[tri.clone(), tri], &[1, 9]);
        let h = bvh.trace(vec3f(0.0, 0.0, 1.0), vec3f(0.0, 0.0, -1.0), 10.0, false);
        assert!(h.is_hit());
        assert_eq!(bvh.tri_order[h.tri as usize], 1);
    }

    #[test]
    fn priority_wins_inside_epsilon_but_not_over_real_distance() {
        let make = |z| Tri {
            v0: vec3f(-1.0, -1.0, z),
            v1: vec3f(1.0, -1.0, z),
            v2: vec3f(0.0, 1.0, z),
        };
        let scale = Bvh::build(&[make(0.0)]).scene_scale;
        let epsilon = hit_tie_epsilon(1.0, scale);
        let near_tie = Bvh::build_with_priorities(&[make(0.0), make(-0.5 * epsilon)], &[1, 9]);
        let ray = (vec3f(0.0, 0.0, 1.0), vec3f(0.0, 0.0, -1.0));
        let h = near_tie.trace(ray.0, ray.1, 10.0, false);
        assert_eq!(near_tie.tri_order[h.tri as usize], 1, "priority must resolve a half-window tie");

        let separated = Bvh::build_with_priorities(&[make(0.0), make(-5.0 * epsilon)], &[1, 9]);
        let h = separated.trace(ray.0, ray.1, 10.0, false);
        assert_eq!(separated.tri_order[h.tri as usize], 0, "nearest geometry wins beyond epsilon");
    }

    #[test]
    fn facing_beats_priority_inside_a_tie() {
        // A backfacing board bottom a quarter-window CLOSER, with HIGHER priority,
        // still loses to the viewer-facing top inside the coplanar tie: the
        // exposed side of a stacked assembly is the one facing the ray.
        let front = Tri {
            v0: vec3f(-1.0, -1.0, 0.0),
            v1: vec3f(1.0, -1.0, 0.0),
            v2: vec3f(0.0, 1.0, 0.0),
        };
        let gap = 0.25 * hit_tie_epsilon(1.0, Bvh::build(&[front.clone()]).scene_scale);
        let back = Tri {
            v0: vec3f(-1.0, -1.0, gap),
            v1: vec3f(0.0, 1.0, gap),
            v2: vec3f(1.0, -1.0, gap),
        };
        let bvh = Bvh::build_with_coplanar(&[front, back], &[1, 9], &[7, 7]);
        let h = bvh.trace(vec3f(0.0, 0.0, 1.0), vec3f(0.0, 0.0, -1.0), 10.0, false);
        assert_eq!(
            bvh.tri_order[h.tri as usize],
            0,
            "the viewer-facing face must win the tie over a closer, higher-priority backface"
        );
        // Seen from BELOW the same pair flips: what faced away now faces the
        // ray and wins, regardless of priority order.
        let h = bvh.trace(vec3f(0.0, 0.0, -1.0), vec3f(0.0, 0.0, 1.0), 10.0, false);
        assert_eq!(bvh.tri_order[h.tri as usize], 1);
    }

    #[test]
    fn intersect_facing_matches_geometric_normal_for_all_axes() {
        // front == (dot(ng, rd) < 0) for every dominant axis and ray sign,
        // for both windings. This is the CPU statement of the GPU's
        // det * sz > 0 (the identical product).
        let tris = [
            // z-dominant-normal triangle
            Tri { v0: vec3f(0.0, 0.0, 0.0), v1: vec3f(1.0, 0.0, 0.0), v2: vec3f(0.0, 1.0, 0.0) },
            // x-dominant
            Tri { v0: vec3f(0.0, 0.0, 0.0), v1: vec3f(0.0, 1.0, 0.0), v2: vec3f(0.0, 0.0, 1.0) },
            // y-dominant
            Tri { v0: vec3f(0.0, 0.0, 0.0), v1: vec3f(0.0, 0.0, 1.0), v2: vec3f(1.0, 0.0, 0.0) },
        ];
        let dirs = [
            vec3f(0.1, 0.2, -1.0),
            vec3f(0.1, 0.2, 1.0),
            vec3f(-1.0, 0.1, 0.2),
            vec3f(1.0, 0.1, 0.2),
            vec3f(0.2, -1.0, 0.1),
            vec3f(0.2, 1.0, 0.1),
        ];
        for tri in &tris {
            let flipped = Tri { v0: tri.v0, v1: tri.v2, v2: tri.v1 };
            for t in [tri, &flipped] {
                let ng = Vec3f::cross(t.v1 - t.v0, t.v2 - t.v0);
                let centre = (t.v0 + t.v1 + t.v2) / 3.0;
                for rd in &dirs {
                    let rd = rd.normalize();
                    let ro = centre - rd * 5.0;
                    let ray = RayPrep::new(ro, rd);
                    let Some((_, _, _, front)) = ray.intersect(t, 100.0) else {
                        panic!("ray through the centroid must hit");
                    };
                    assert_eq!(
                        front,
                        ng.dot(rd) < 0.0,
                        "facing mismatch for ng {ng:?} rd {rd:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn priority_never_crosses_coplanar_groups() {
        let make = |z| Tri {
            v0: vec3f(-1.0, -1.0, z),
            v1: vec3f(1.0, -1.0, z),
            v2: vec3f(0.0, 1.0, z),
        };
        let gap = 0.5 * hit_tie_epsilon(1.0, Bvh::build(&[make(0.0)]).scene_scale);
        let bvh = Bvh::build_with_coplanar(
            &[make(0.0), make(-gap)],
            &[1, 9],
            &[10, 11],
        );
        let h = bvh.trace(vec3f(0.0, 0.0, 1.0), vec3f(0.0, 0.0, -1.0), 10.0, false);
        assert_eq!(
            bvh.tri_order[h.tri as usize],
            0,
            "unrelated groups must use the true nearest surface"
        );
    }

    #[test]
    fn skip_id_excludes_the_source_triangle_from_the_tie_break() {
        let a = Tri {
            v0: vec3f(-1.0, -1.0, 0.0),
            v1: vec3f(1.0, -1.0, 0.0),
            v2: vec3f(0.0, 1.0, 0.0),
        };
        let bvh = Bvh::build(&[a.clone(), a]);
        let ro = vec3f(0.0, 0.0, 1.0);
        let rd = vec3f(0.0, 0.0, -1.0);
        let all = bvh.trace(ro, rd, 10.0, false);
        assert_eq!(bvh.tri_order[all.tri as usize], 0);
        let skipped = bvh.trace_skip(ro, rd, 0.0, 10.0, false, all.tri);
        assert!(skipped.is_hit());
        assert_ne!(skipped.tri, all.tri);
        assert_eq!(bvh.tri_order[skipped.tri as usize], 1);
    }

    #[test]
    fn first_hit_at_tmax_is_kept() {
        let tri = Tri {
            v0: vec3f(-1.0, -1.0, 0.0),
            v1: vec3f(1.0, -1.0, 0.0),
            v2: vec3f(0.0, 1.0, 0.0),
        };
        let bvh = Bvh::build(&[tri]);
        let ro = vec3f(0.0, 0.0, 1.0);
        let rd = vec3f(0.0, 0.0, -1.0);
        assert!(bvh.trace(ro, rd, 1.0, false).is_hit());
        assert!(bvh.trace_brute(ro, rd, 1.0).is_hit());
    }
}
