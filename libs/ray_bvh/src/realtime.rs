//! The real-time variants: nearest hits only, with no coplanar priorities and no shadow rays.
//!
//! [`TriBvh`] holds small lit meshes such as furnished rooms, [`BoxBvh`] holds oriented boxes such
//! as a city's proxy. Their GPU twins are `mod.draw.RayBvhTriangles` and `mod.draw.RayBvhBoxes`.
//!
//! Neither has a step limit: a walk only ever moves forward through the nodes, so it ends after at
//! most one visit to each and never truncates. Of exactly equal hits, the first in BVH order wins.

use crate::{
    ray::{RayPrep, Tri},
    tree::{Aabb, FlatNode, Tree},
};
use makepad_draw::*;
use std::ops::Range;

/// Texels per triangle:
///
/// ```text
/// (v0, daylight 0) (v1, daylight 1) (v2, daylight 2) (lamps 0, lamps 1, lamps 2, material)
/// ```
pub const TRI_TEXELS: usize = 4;

/// Texels per box: `(center, half.x) (axis_x, half.y) (axis_y, half.z)`.
pub const BOX_TEXELS: usize = 3;

/// A triangle with its baked light, one value per corner, so that a hit casts no shadow rays.
#[derive(Clone, Debug)]
pub struct LitTri {
    pub tri: Tri,
    /// Irradiance through the windows, to scale by the sky's colour.
    pub daylight: [f32; 3],
    /// Irradiance with the lamps on, to scale by the lamps' colour.
    pub lamps: [f32; 3],
    /// Index into the host's materials, below 2^24.
    pub material: u32,
}

impl LitTri {
    /// Daylight and lamp irradiance at barycentrics (u, v).
    pub fn light(&self, u: f32, v: f32) -> (f32, f32) {
        let at = |c: &[f32; 3]| c[0] * (1.0 - u - v) + c[1] * u + c[2] * v;
        (at(&self.daylight), at(&self.lamps))
    }
}

/// The nearest triangle: its BVH-order index and the barycentrics (u, v) of v1/v2.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TriHit {
    pub t: f32,
    pub tri: u32,
    pub u: f32,
    pub v: f32,
}

#[derive(Clone, Debug, Default)]
pub struct TriBvh {
    pub nodes: Vec<FlatNode>,
    /// Triangles in BVH order. Their light may be written after the build; their corners may not.
    pub tris: Vec<LitTri>,
    /// BVH-order triangle index → original triangle index.
    pub order: Vec<u32>,
}

impl TriBvh {
    pub fn build(tris: &[LitTri]) -> Self {
        let boxes: Vec<Aabb> = tris
            .iter()
            .map(|t| {
                let mut b = Aabb::empty();
                b.grow(t.tri.v0);
                b.grow(t.tri.v1);
                b.grow(t.tri.v2);
                b
            })
            .collect();
        let Tree { nodes, order, .. } = Tree::build(&boxes);
        let tris = order.iter().map(|&i| tris[i as usize].clone()).collect();
        Self { nodes, tris, order }
    }

    /// The nearest triangle, seen from either side, at `0 < t <= tmax`.
    pub fn trace(&self, ro: Vec3f, rd: Vec3f, tmax: f32) -> Option<TriHit> {
        let ray = RayPrep::new(ro, rd);
        let mut hit = None;
        walk(&self.nodes, &ray, tmax, |leaf, limit| self.nearest(&ray, leaf, limit, &mut hit));
        hit
    }

    /// Tests a run of triangles, keeps the nearest in `hit` and returns the new limit.
    fn nearest(&self, ray: &RayPrep, run: Range<usize>, mut limit: f32, hit: &mut Option<TriHit>) -> f32 {
        for k in run {
            if let Some((t, u, v, _)) = ray.intersect(&self.tris[k].tri, limit) {
                if hit.is_none() || t < limit {
                    *hit = Some(TriHit { t, tri: k as u32, u, v });
                    limit = t;
                }
            }
        }
        limit
    }

    /// Pack the triangles into texels ([`TRI_TEXELS`] each).
    pub fn tri_texels(&self) -> Vec<f32> {
        let mut out = Vec::with_capacity(self.tris.len() * TRI_TEXELS * 4);
        for t in &self.tris {
            for (p, daylight) in [t.tri.v0, t.tri.v1, t.tri.v2].into_iter().zip(t.daylight) {
                out.extend([p.x, p.y, p.z, daylight]);
            }
            out.extend([t.lamps[0], t.lamps[1], t.lamps[2], t.material as f32]);
        }
        out
    }
}

/// A box turned to any orientation.
#[derive(Clone, Copy, Debug)]
pub struct OrientedBox {
    center: Vec3f,
    half: Vec3f,
    axis_x: Vec3f,
    axis_y: Vec3f,
    axis_z: Vec3f,
}

impl OrientedBox {
    /// `half` is measured along the box's own axes. `axis_x` and `axis_y` must not be parallel;
    /// they are made unit length, and `axis_y` square to `axis_x`.
    pub fn new(center: Vec3f, half: Vec3f, axis_x: Vec3f, axis_y: Vec3f) -> Self {
        let axis_x = axis_x.normalize();
        let axis_y = (axis_y - axis_x * axis_x.dot(axis_y)).normalize();
        Self { center, half, axis_x, axis_y, axis_z: Vec3f::cross(axis_x, axis_y) }
    }

    /// A world point in the box's frame, in world units from its centre.
    pub fn local_point(&self, p: Vec3f) -> Vec3f {
        self.local_dir(p - self.center)
    }

    pub fn center(&self) -> Vec3f { self.center }

    pub fn half(&self) -> Vec3f { self.half }

    /// The world direction of `d`, given along the box's axes.
    pub fn world_dir(&self, d: Vec3f) -> Vec3f { self.axis_x * d.x + self.axis_y * d.y + self.axis_z * d.z }

    /// A world direction along the box's axes.
    pub fn local_dir(&self, d: Vec3f) -> Vec3f {
        vec3f(d.dot(self.axis_x), d.dot(self.axis_y), d.dot(self.axis_z))
    }

    /// Where a ray enters the box, and through which face (see [`BoxHit::face`]).
    fn enter(&self, ro: Vec3f, rd: Vec3f) -> Option<(f32, u32)> {
        // In the box's frame its own slabs are axis aligned.
        let ray = RayPrep::new(self.local_point(ro), self.local_dir(rd));
        let t0 = vec3f(
            (0.0 - self.half.x - ray.ro.x) * ray.inv.x,
            (0.0 - self.half.y - ray.ro.y) * ray.inv.y,
            (0.0 - self.half.z - ray.ro.z) * ray.inv.z,
        );
        let t1 = vec3f(
            (self.half.x - ray.ro.x) * ray.inv.x,
            (self.half.y - ray.ro.y) * ray.inv.y,
            (self.half.z - ray.ro.z) * ray.inv.z,
        );
        let lo = vec3f(t0.x.min(t1.x), t0.y.min(t1.y), t0.z.min(t1.z));
        let near = lo.x.max(lo.y).max(lo.z);
        let far = t0.x.max(t1.x).min(t0.y.max(t1.y)).min(t0.z.max(t1.z));
        if near < 0.0 || near > far {
            return None;
        }
        let (axis, inv) = if near == lo.x {
            (0, ray.inv.x)
        } else if near == lo.y {
            (1, ray.inv.y)
        } else {
            (2, ray.inv.z)
        };
        Some((near, axis * 2 + u32::from(inv < 0.0)))
    }

    /// World bounds, `pad` wider on every side.
    fn bounds(&self, pad: f32) -> Aabb {
        let reach = self.reach() + vec3f(pad, pad, pad);
        Aabb { min: self.center - reach, max: self.center + reach }
    }

    /// Half the size of the world bounds.
    fn reach(&self) -> Vec3f {
        let (x, y, z, h) = (self.axis_x, self.axis_y, self.axis_z, self.half);
        vec3f(
            x.x.abs() * h.x + y.x.abs() * h.y + z.x.abs() * h.z,
            x.y.abs() * h.x + y.y.abs() * h.y + z.y.abs() * h.z,
            x.z.abs() * h.x + y.z.abs() * h.y + z.z.abs() * h.z,
        )
    }
}

/// The nearest box: its BVH-order index and the face the ray enters by.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoxHit {
    pub t: f32,
    pub index: u32,
    /// In the box's frame: 0 is -x, 1 is +x, 2 is -y, 3 is +y, 4 is -z, 5 is +z.
    pub face: u32,
}

#[derive(Clone, Debug, Default)]
pub struct BoxBvh {
    pub nodes: Vec<FlatNode>,
    /// Boxes in BVH order.
    pub boxes: Vec<OrientedBox>,
    /// BVH-order box index → original box index.
    pub order: Vec<u32>,
}

impl BoxBvh {
    pub fn build(boxes: &[OrientedBox]) -> Self {
        // A box rounds its hits in its own frame and its node in the world's. The pad, some 16
        // ulps of the largest coordinate, keeps a grazing hit inside the node.
        let largest = boxes.iter().fold(0.0f32, |m, b| {
            let (c, r) = (b.center, b.reach());
            m.max(c.x.abs() + r.x).max(c.y.abs() + r.y).max(c.z.abs() + r.z)
        });
        let bounds: Vec<Aabb> = boxes.iter().map(|b| b.bounds(largest * 2.0e-6)).collect();
        let Tree { nodes, order, .. } = Tree::build(&bounds);
        let boxes = order.iter().map(|&i| boxes[i as usize]).collect();
        Self { nodes, boxes, order }
    }

    /// The nearest box entered from outside at `0 <= t <= tmax`. A box the ray starts in is not
    /// hit, so a ray leaving a detailed surface passes the box that stands in for it.
    pub fn trace(&self, ro: Vec3f, rd: Vec3f, tmax: f32) -> Option<BoxHit> { self.trace_in(&self.nodes, ro, rd, tmax) }

    /// [`Self::trace`] over `nodes`, this tree's own in another order ([`crate::nodes_facing`]).
    pub fn trace_in(&self, nodes: &[FlatNode], ro: Vec3f, rd: Vec3f, tmax: f32) -> Option<BoxHit> {
        let mut hit = None;
        walk(nodes, &RayPrep::new(ro, rd), tmax, |leaf, limit| self.nearest(ro, rd, leaf, limit, &mut hit));
        hit
    }

    /// Tests a run of boxes, keeps the nearest in `hit` and returns the new limit.
    fn nearest(&self, ro: Vec3f, rd: Vec3f, run: Range<usize>, mut limit: f32, hit: &mut Option<BoxHit>) -> f32 {
        for k in run {
            if let Some((t, face)) = self.boxes[k].enter(ro, rd) {
                if t < limit || (hit.is_none() && t == limit) {
                    *hit = Some(BoxHit { t, index: k as u32, face });
                    limit = t;
                }
            }
        }
        limit
    }

    /// Pack the boxes into texels ([`BOX_TEXELS`] each).
    pub fn box_texels(&self) -> Vec<f32> {
        let mut out = Vec::with_capacity(self.boxes.len() * BOX_TEXELS * 4);
        for b in &self.boxes {
            for (v, half) in [(b.center, b.half.x), (b.axis_x, b.half.y), (b.axis_y, b.half.z)] {
                out.extend([v.x, v.y, v.z, half]);
            }
        }
        out
    }
}

/// Visits the leaves a ray meets, in node order. `leaf` takes a run of primitives and the current
/// limit, and returns the limit to go on with.
fn walk(nodes: &[FlatNode], ray: &RayPrep, tmax: f32, mut leaf: impl FnMut(Range<usize>, f32) -> f32) {
    let mut limit = tmax;
    let mut i = 0;
    while let Some(nd) = nodes.get(i) {
        let is_leaf = nd.code < 0.0;
        let meets = ray.meets_node(nd, 0.0, limit);
        if meets && is_leaf {
            let first = nd.skip as usize;
            limit = leaf(first..first + (0.0 - nd.code) as usize, limit);
        }
        i = if meets || is_leaf { i + 1 } else { nd.skip as usize };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{city, city_rays, room, room_rays, Lcg};

    /// Every triangle in turn: the oracle for the walk.
    fn brute_tris(bvh: &TriBvh, ro: Vec3f, rd: Vec3f, tmax: f32) -> Option<TriHit> {
        let mut hit = None;
        bvh.nearest(&RayPrep::new(ro, rd), 0..bvh.tris.len(), tmax, &mut hit);
        hit
    }

    fn brute_boxes(bvh: &BoxBvh, ro: Vec3f, rd: Vec3f, tmax: f32) -> Option<BoxHit> {
        let mut hit = None;
        bvh.nearest(ro, rd, 0..bvh.boxes.len(), tmax, &mut hit);
        hit
    }

    /// The same hit. At a shared edge or on touching faces two triangles tie to within rounding,
    /// and the walk may keep either.
    fn assert_same_tri(a: Option<TriHit>, b: Option<TriHit>, ray: (Vec3f, Vec3f)) {
        match (a, b) {
            (None, None) => (),
            (Some(a), Some(b)) => assert!(a == b || (a.tri != b.tri && (a.t - b.t).abs() <= b.t * 2.0e-6), "{a:?} vs {b:?} for {ray:?}"),
            _ => panic!("{a:?} vs {b:?} for {ray:?}"),
        }
    }

    #[test]
    fn room_walk_matches_brute_force() {
        let bvh = TriBvh::build(&room(2000));
        assert_eq!(bvh.tris.len(), 2000);
        let (mut hits, mut misses) = (0, 0);
        for (ro, rd) in room_rays(&bvh, 1500) {
            let hit = bvh.trace(ro, rd, 1.0e30);
            assert_same_tri(hit, brute_tris(&bvh, ro, rd, 1.0e30), (ro, rd));
            if hit.is_some() { hits += 1 } else { misses += 1 }
        }
        assert!(hits > 500 && misses > 100, "{hits} hits, {misses} misses");
    }

    #[test]
    fn a_lone_triangle_is_hit_from_both_sides_and_keeps_its_light() {
        let tri = Tri { v0: vec3f(0.0, 0.0, 0.0), v1: vec3f(1.0, 0.0, 0.0), v2: vec3f(0.0, 1.0, 0.0) };
        let bvh = TriBvh::build(&[LitTri { tri, daylight: [1.0, 2.0, 3.0], lamps: [4.0, 5.0, 6.0], material: 7 }]);
        for z in [1.0, -1.0] {
            let hit = bvh.trace(vec3f(0.25, 0.5, z), vec3f(0.0, 0.0, -z), 1.0).expect("a hit at tmax counts");
            assert_eq!((hit.t, hit.tri, hit.u, hit.v), (1.0, 0, 0.25, 0.5));
            assert_eq!(bvh.tris[0].light(hit.u, hit.v), (2.25, 5.25));
        }
        let (ro, down) = (vec3f(0.25, 0.5, 1.0), vec3f(0.0, 0.0, -1.0));
        assert_eq!(bvh.trace(ro, down, 0.99), None, "beyond tmax");
        assert_eq!(bvh.trace(ro, vec3f(0.0, 0.0, 1.0), 9.0), None, "behind the ray");
        assert_eq!(bvh.trace(vec3f(0.8, 0.8, 1.0), down, 9.0), None, "beside the triangle");
        assert_eq!(bvh.trace(vec3f(-1.0, 0.2, 0.0), vec3f(1.0, 0.0, 0.0), 9.0), None, "in its plane");
        assert_eq!(TriBvh::default().trace(ro, down, 9.0), None, "an empty mesh");
    }

    /// Every node of this pile is met, more of them than the path tracer's walk may visit.
    #[test]
    fn a_long_walk_never_truncates() {
        let mut s = Lcg(5);
        let mut tris = Vec::new();
        for i in 0..20_000 {
            // Slanted slivers whose bounds the ray crosses and whose faces it misses.
            let (x, y) = (i as f32 * 0.01, 1.0e-3 + s.unit() * 1.0e-3);
            let tri = Tri { v0: vec3f(x, y, 0.0), v1: vec3f(x + 0.01, y + 1.0, 0.0), v2: vec3f(x, -1.0, 1.0) };
            tris.push(LitTri { tri, daylight: [0.0; 3], lamps: [0.0; 3], material: 0 });
        }
        let wall = Tri { v0: vec3f(300.0, -9.0, -9.0), v1: vec3f(300.0, 9.0, -9.0), v2: vec3f(300.0, 0.0, 9.0) };
        tris.push(LitTri { tri: wall, daylight: [0.0; 3], lamps: [0.0; 3], material: 0 });
        let bvh = TriBvh::build(&tris);
        let (ro, rd) = (vec3f(-1.0, -0.3, 0.75), vec3f(1.0, 0.0, 0.0));
        let ray = RayPrep::new(ro, rd);
        let met = bvh.nodes.iter().filter(|nd| ray.meets_node(nd, 0.0, 1.0e30)).count();
        assert!(met > crate::coplanar::MAX_STEPS as usize, "{met} nodes met");
        let hit = bvh.trace(ro, rd, 1.0e30).expect("the wall");
        assert_eq!(bvh.order[hit.tri as usize], 20_000);
    }

    #[test]
    fn city_walk_matches_brute_force() {
        let bvh = BoxBvh::build(&city(4096));
        assert_eq!(bvh.boxes.len(), 4096);
        let (mut hits, mut misses) = (0, 0);
        for (ro, rd) in city_rays(1500) {
            let hit = bvh.trace(ro, rd, 1.0e30);
            let brute = brute_boxes(&bvh, ro, rd, 1.0e30);
            assert_eq!(hit.map(|h| h.t), brute.map(|h| h.t), "{ro:?} {rd:?}");
            assert_eq!(hit, brute, "{ro:?} {rd:?}");
            if hit.is_some() { hits += 1 } else { misses += 1 }
        }
        assert!(hits > 500 && misses > 100, "{hits} hits, {misses} misses");
    }

    /// Every order finds the same boxes, and the one that faces the ray visits fewer nodes.
    #[test]
    fn a_tree_that_faces_the_ray_finds_the_same_in_fewer_steps() {
        let bvh = BoxBvh::build(&city(4096));
        let steps = |nodes: &[FlatNode], ro: Vec3f, rd: Vec3f| {
            let (ray, mut limit, mut i, mut n) = (RayPrep::new(ro, rd), 600.0, 0, 0);
            while let Some(nd) = nodes.get(i) {
                n += 1;
                let meets = ray.meets_node(nd, 0.0, limit);
                if meets && nd.code < 0.0 {
                    let first = nd.skip as usize;
                    limit = bvh.nearest(ro, rd, first..first + (0.0 - nd.code) as usize, limit, &mut None);
                }
                i = if meets || nd.code < 0.0 { i + 1 } else { nd.skip as usize };
            }
            n
        };
        let sign = |v: f32| if v < 0.0 { -1.0 } else { 1.0 };
        let (mut plain, mut facing) = (0, 0);
        for (ro, rd) in city_rays(800) {
            let nodes = crate::nodes_facing(&bvh.nodes, sign(rd.x), sign(rd.z));
            assert_eq!(nodes.len(), bvh.nodes.len());
            assert_eq!(bvh.trace_in(&nodes, ro, rd, 600.0).map(|h| h.t), bvh.trace(ro, rd, 600.0).map(|h| h.t), "{ro:?} {rd:?}");
            plain += steps(&bvh.nodes, ro, rd);
            facing += steps(&nodes, ro, rd);
        }
        eprintln!("nodes visited: {plain} in one order, {facing} facing the ray");
        assert!(facing * 10 < plain * 9, "{facing} of {plain}");
    }

    #[test]
    fn a_box_is_entered_by_the_face_the_ray_meets() {
        let half = vec3f(1.0, 2.0, 3.0);
        // A quarter turn about z: the box's x axis is the world's y.
        let turned = OrientedBox::new(vec3f(10.0, 0.0, 0.0), half, vec3f(0.0, 1.0, 0.0), vec3f(-1.0, 0.0, 0.0));
        let bvh = BoxBvh::build(&[turned]);
        for (from, t, face) in [
            (vec3f(0.0, -9.0, 0.0), 8.0, 0),
            (vec3f(0.0, 9.0, 0.0), 8.0, 1),
            (vec3f(9.0, 0.0, 0.0), 7.0, 2),
            (vec3f(-9.0, 0.0, 0.0), 7.0, 3),
            (vec3f(0.0, 0.0, -9.0), 6.0, 4),
            (vec3f(0.0, 0.0, 9.0), 6.0, 5),
        ] {
            let rd = from.normalize() * -1.0;
            assert_eq!(bvh.trace(vec3f(10.0, 0.0, 0.0) + from, rd, t), Some(BoxHit { t, index: 0, face }));
        }
        let entry = turned.local_point(vec3f(8.0, 0.5, 1.0));
        assert_eq!((entry.x, entry.y, entry.z), (0.5, 2.0, 1.0));
        assert_eq!(bvh.trace(vec3f(10.0, 0.0, 0.0), vec3f(1.0, 0.0, 0.0), 99.0), None, "from inside");
        assert_eq!(bvh.trace(vec3f(12.0, 0.0, 0.0), vec3f(1.0, 0.0, 0.0), 99.0), None, "leaving a face");
        assert_eq!(BoxBvh::default().trace(vec3f(0.0, 0.0, 0.0), vec3f(1.0, 0.0, 0.0), 99.0), None, "no boxes");
    }
}
