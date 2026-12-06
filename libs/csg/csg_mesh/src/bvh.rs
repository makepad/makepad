//! Triangle queries for closest points, rays and signed distances.

use crate::TriMesh;
use makepad_csg_math::{dvec3, Vec3d};
use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;

#[derive(Clone, Copy, Debug)]
struct Aabb {
    lo: Vec3d,
    hi: Vec3d,
}

impl Aabb {
    fn empty() -> Aabb {
        Aabb { lo: dvec3(f64::INFINITY, f64::INFINITY, f64::INFINITY), hi: dvec3(f64::NEG_INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY) }
    }
    fn add(&mut self, p: Vec3d) {
        self.lo = self.lo.min(p);
        self.hi = self.hi.max(p);
    }
    fn join(&mut self, o: &Aabb) {
        self.lo = self.lo.min(o.lo);
        self.hi = self.hi.max(o.hi);
    }
    fn center(&self) -> Vec3d {
        (self.lo + self.hi) * 0.5
    }
    fn dist2_box(&self, other: &Aabb) -> f64 {
        (self.lo - other.hi).max(other.lo - self.hi).max(Vec3d::ZERO).length_sq()
    }
    fn diag_sq(&self) -> f64 {
        self.lo.distance_sq(self.hi)
    }
    #[inline]
    fn overlaps(&self, other: &Self) -> bool {
        self.lo.x <= other.hi.x && other.lo.x <= self.hi.x
            && self.lo.y <= other.hi.y && other.lo.y <= self.hi.y
            && self.lo.z <= other.hi.z && other.lo.z <= self.hi.z
    }
    /// Distance squared from a point to the box (0 inside).
    fn dist2(&self, p: Vec3d) -> f64 {
        let d = dvec3((self.lo.x - p.x).max(0.0).max(p.x - self.hi.x), (self.lo.y - p.y).max(0.0).max(p.y - self.hi.y), (self.lo.z - p.z).max(0.0).max(p.z - self.hi.z));
        d.dot(d)
    }
    /// Entry distance of a ray, if it hits within `tmax`.
    fn ray(&self, o: Vec3d, inv: Vec3d, tmax: f64) -> Option<f64> {
        let mut t0 = 0.0f64;
        let mut t1 = tmax;
        for (lo, hi, oc, ic) in [(self.lo.x, self.hi.x, o.x, inv.x), (self.lo.y, self.hi.y, o.y, inv.y), (self.lo.z, self.hi.z, o.z, inv.z)] {
            if ic.is_infinite() {
                if oc < lo || oc > hi { return None; }
                continue;
            }
            let (a, b) = ((lo - oc) * ic, (hi - oc) * ic);
            let (a, b) = if a < b { (a, b) } else { (b, a) };
            t0 = t0.max(a);
            t1 = t1.min(b);
            if t0 > t1 {
                return None;
            }
        }
        Some(t0)
    }
}

struct Node {
    bb: Aabb,
    /// Leaf: range into `order`; inner: children.
    left: u32,
    right: u32,
    start: u32,
    count: u32,
}

/// A BVH over a mesh's triangles (it keeps its own copy of the mesh, so it
/// can be shared across threads).
pub struct Bvh {
    mesh: std::sync::Arc<TriMesh>,
    nodes: Vec<Node>,
    order: Vec<u32>,
    /// Bounds already computed for the split, in leaf order for pair traversal.
    triangle_bounds: Vec<Aabb>,
}

const LEAF: usize = 4;

/// An intersecting pair in original triangle order and a point on the intersection.
#[derive(Clone, Copy, Debug)]
pub struct TriIntersection {
    pub tri_a: u32,
    pub tri_b: u32,
    pub at: Vec3d,
}

/// Closest surface witnesses in the original meshes and their triangle indices.
#[derive(Clone, Copy, Debug)]
pub struct MeshDistance {
    pub distance: f64,
    pub point_a: Vec3d,
    pub point_b: Vec3d,
    pub tri_a: u32,
    pub tri_b: u32,
    /// True for crossing or touching surfaces.
    pub intersecting: bool,
}

#[derive(Clone, Copy)]
struct OrdF64(f64);

impl Ord for OrdF64 {
    fn cmp(&self, other: &Self) -> Ordering { self.0.total_cmp(&other.0) }
}
impl PartialOrd for OrdF64 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> { Some(self.cmp(other)) }
}
impl PartialEq for OrdF64 {
    fn eq(&self, other: &Self) -> bool { self.cmp(other) == Ordering::Equal }
}
impl Eq for OrdF64 {}

/// The exact minimum surface distance, including the cutoff itself. Empty meshes
/// and pairs farther apart than `max_dist` have no result.
pub fn mesh_min_distance(a: &Bvh, b: &Bvh, max_dist: f64) -> Option<MeshDistance> {
    if max_dist < 0.0 || max_dist.is_nan() { return None; }
    let root_d2 = a.nodes.first()?.bb.dist2_box(&b.nodes.first()?.bb);
    let max_d2 = max_dist * max_dist;
    let mut best = None;
    let mut best_d2 = f64::INFINITY;
    let mut queue = BinaryHeap::from([Reverse((OrdF64(root_d2), 0u32, 0u32))]);
    while let Some(Reverse((OrdF64(lower), ia, ib))) = queue.pop() {
        // Every remaining node pair is at least this far apart.
        if lower >= best_d2 || lower > max_d2 { break; }
        let (na, nb) = (&a.nodes[ia as usize], &b.nodes[ib as usize]);
        if na.count > 0 && nb.count > 0 {
            for i in na.start as usize..(na.start + na.count) as usize {
                let tri_a = a.order[i];
                let (a0, a1, a2) = a.tri(tri_a);
                for j in nb.start as usize..(nb.start + nb.count) as usize {
                    let lower = a.triangle_bounds[i].dist2_box(&b.triangle_bounds[j]);
                    if lower >= best_d2 || lower > max_d2 { continue; }
                    let tri_b = b.order[j];
                    let (b0, b1, b2) = b.tri(tri_b);
                    let (distance, point_a, point_b, intersecting) = tri_tri_distance(a0, a1, a2, b0, b1, b2);
                    let hit = MeshDistance { distance, point_a, point_b, tri_a, tri_b, intersecting };
                    if intersecting { return Some(hit); }
                    let d2 = point_a.distance_sq(point_b);
                    if d2 < best_d2 && distance <= max_dist {
                        best_d2 = d2;
                        best = Some(hit);
                    }
                }
            }
        } else {
            let children = if nb.count > 0 || (na.count == 0 && na.bb.diag_sq() >= nb.bb.diag_sq()) {
                [(na.left, ib), (na.right, ib)]
            } else {
                [(ia, nb.left), (ia, nb.right)]
            };
            for (i, j) in children {
                let d2 = a.nodes[i as usize].bb.dist2_box(&b.nodes[j as usize].bb);
                if d2 < best_d2 && d2 <= max_d2 { queue.push(Reverse((OrdF64(d2), i, j))); }
            }
        }
    }
    best
}

impl Bvh {
    pub fn build(mesh: &TriMesh) -> Bvh {
        Self::from_mesh(mesh.clone())
    }

    pub(crate) fn from_mesh(mesh: TriMesh) -> Bvh {
        let mesh = std::sync::Arc::new(mesh);
        let n = mesh.triangles.len();
        let mut order: Vec<u32> = (0..n as u32).collect();
        let boxes: Vec<Aabb> = mesh.triangles.iter().map(|t| {
            let mut b = Aabb::empty();
            for &i in t {
                b.add(mesh.vertices[i as usize]);
            }
            b
        }).collect();
        let mut nodes = Vec::with_capacity(2 * n / LEAF + 1);
        if n > 0 {
            Self::split(&mut nodes, &mut order, &boxes, 0, n);
        }
        let triangle_bounds = order.iter().map(|&t| boxes[t as usize]).collect();
        Bvh { mesh, nodes, order, triangle_bounds }
    }

    /// Find non-adjacent intersections, stopping as soon as `max_hits` are found.
    pub fn self_intersections(&self, max_hits: usize) -> Vec<TriIntersection> {
        let mut hits = Vec::new();
        if max_hits > 0 {
            self.visit_self_intersections(|hit| {
                hits.push(hit);
                hits.len() < max_hits
            });
        }
        hits
    }

    /// The visitor returns false to stop. Validation can count every hit while
    /// retaining only its witness budget.
    pub(crate) fn visit_self_intersections(&self, mut visit: impl FnMut(TriIntersection) -> bool) {
        let Some(root) = self.nodes.first() else { return };
        let eps = 1e-11 * (root.bb.hi - root.bb.lo).length();
        self.visit_pair(0, 0, eps, &mut visit);
    }

    fn visit_pair(&self, ia: u32, ib: u32, eps: f64, visit: &mut impl FnMut(TriIntersection) -> bool) -> bool {
        let (a, b) = (&self.nodes[ia as usize], &self.nodes[ib as usize]);
        if a.count > 0 && b.count > 0 {
            let end_b = (b.start + b.count) as usize;
            for i in a.start as usize..(a.start + a.count) as usize {
                let ba = &self.triangle_bounds[i];
                if !ba.overlaps(&b.bb) { continue; }
                let ta = self.order[i];
                let start = if ia == ib { i + 1 } else { b.start as usize };
                for j in start..end_b {
                    let bb = &self.triangle_bounds[j];
                    if !ba.overlaps(bb) { continue; }
                    let tb = self.order[j];
                    if let Some(at) = self.intersect_pair(ta, tb, ba, bb, eps) {
                        if !visit(TriIntersection { tri_a: ta.min(tb), tri_b: ta.max(tb), at }) {
                            return false;
                        }
                    }
                }
            }
            return true;
        }
        // Preorder guarantees that a's children precede b's children for
        // disjoint subtrees. On the diagonal omit the transposed child pair.
        let mut pair = |i, j| {
            let disjoint = i != j && !self.nodes[i as usize].bb.overlaps(&self.nodes[j as usize].bb);
            disjoint || self.visit_pair(i, j, eps, visit)
        };
        if ia == ib {
            pair(a.left, a.left) && pair(a.left, a.right) && pair(a.right, a.right)
        } else if a.count == 0 && b.count == 0 {
            pair(a.left, b.left) && pair(a.left, b.right)
                && pair(a.right, b.left) && pair(a.right, b.right)
        } else if a.count == 0 {
            pair(a.left, ib) && pair(a.right, ib)
        } else {
            pair(ia, b.left) && pair(ia, b.right)
        }
    }

    #[inline]
    fn intersect_pair(&self, ta: u32, tb: u32, ba: &Aabb, bb: &Aabb, eps: f64) -> Option<Vec3d> {
        let a = self.mesh.triangles[ta as usize];
        let b = self.mesh.triangles[tb as usize];
        let i = match a.map(|v| b.contains(&v)) {
            [false, false, false] => {
                let a = a.map(|v| self.mesh.vertices[v as usize]);
                let b = b.map(|v| self.mesh.vertices[v as usize]);
                return tri_tri_intersect(a[0], a[1], a[2], b[0], b[1], b[2], eps);
            }
            [true, false, false] => 0,
            [false, true, false] => 1,
            [false, false, true] => 2,
            _ => return None,
        };
        // A common supporting axis plane rules out a strict piercing.
        if ba.hi.x == bb.lo.x || bb.hi.x == ba.lo.x
            || ba.hi.y == bb.lo.y || bb.hi.y == ba.lo.y
            || ba.hi.z == bb.lo.z || bb.hi.z == ba.lo.z
        {
            return None;
        }
        let j = b.iter().position(|&v| v == a[i])?;
        let origin = self.mesh.vertices[a[i] as usize];
        let relative = |v: u32| self.mesh.vertices[v as usize] - origin;
        let (a1, a2) = (relative(a[(i + 1) % 3]), relative(a[(i + 2) % 3]));
        let (b1, b2) = (relative(b[(j + 1) % 3]), relative(b[(j + 2) % 3]));
        // Both cuts start at the shared corner. If either opposite edge
        // stays to one side, both triangles can meet only on their boundary.
        let an = a1.cross(a2);
        let (d1, d2) = (an.dot(b1), an.dot(b2));
        if !opposite_signs(d1, d2) { return None; }
        let bn = b1.cross(b2);
        let (e1, e2) = (bn.dot(a1), bn.dot(a2));
        if !opposite_signs(e1, e2) { return None; }
        pierces(a1, a2, e1, e2, b1, b2, bn)
            .or_else(|| pierces(b1, b2, d1, d2, a1, a2, an))
            .map(|p| origin + p)
    }

    /// Whether `p` is inside the (closed) mesh: hit parity along three
    /// skewed rays, the majority wins (a ray grazing an edge counts wrong).
    pub fn inside(&self, p: Vec3d) -> bool {
        let dirs = [dvec3(0.5773, 0.5774, 0.5775), dvec3(-0.6012, 0.3421, 0.7221), dvec3(0.2113, -0.8832, 0.4188)];
        let odd = dirs.iter().filter(|d| self.hits(p, **d) % 2 == 1).count();
        odd >= 2
    }

    /// How many triangles a ray from `o` along `d` crosses.
    pub fn hits(&self, o: Vec3d, d: Vec3d) -> usize {
        if self.nodes.is_empty() {
            return 0;
        }
        let inv = dvec3(1.0 / d.x, 1.0 / d.y, 1.0 / d.z);
        let mut n = 0;
        let mut stack = vec![0u32];
        while let Some(ni) = stack.pop() {
            let node = &self.nodes[ni as usize];
            if node.bb.ray(o, inv, f64::INFINITY).is_none() {
                continue;
            }
            if node.count > 0 {
                for &t in &self.order[node.start as usize..(node.start + node.count) as usize] {
                    let (a, b, c) = self.tri(t);
                    if ray_tri(o, d, a, b, c).is_some_and(|h| h > 1e-12) {
                        n += 1;
                    }
                }
            } else {
                stack.push(node.left);
                stack.push(node.right);
            }
        }
        n
    }

    /// Signed distance to the mesh surface: negative inside. When the
    /// closest point lies inside a face, that face's normal gives the sign;
    /// near an edge or a corner (where normals disagree) ray parity does.
    pub fn signed_distance(&self, p: Vec3d) -> f64 {
        let Some((d, q, t)) = self.closest(p) else { return f64::INFINITY };
        let (a, b, c) = self.tri(t);
        let n = (b - a).cross(c - a);
        let area2 = n.length();
        if area2 > 1e-18 && d > 1e-12 {
            // Barycentric weights of q: all clear of zero means the face interior.
            let wa = (b - q).cross(c - q).length() / area2;
            let wb = (c - q).cross(a - q).length() / area2;
            let wc = (a - q).cross(b - q).length() / area2;
            if wa.min(wb).min(wc) > 1e-6 {
                return if (p - q).dot(n) < 0.0 { -d } else { d };
            }
        }
        if self.inside(p) { -d } else { d }
    }

    fn split(nodes: &mut Vec<Node>, order: &mut [u32], boxes: &[Aabb], start: usize, end: usize) -> u32 {
        let mut bb = Aabb::empty();
        for &t in &order[start..end] {
            bb.join(&boxes[t as usize]);
        }
        let id = nodes.len() as u32;
        nodes.push(Node { bb, left: 0, right: 0, start: start as u32, count: (end - start) as u32 });
        if end - start <= LEAF {
            return id;
        }
        let ext = bb.hi - bb.lo;
        let axis = if ext.x >= ext.y && ext.x >= ext.z { 0 } else if ext.y >= ext.z { 1 } else { 2 };
        let key = |t: &u32| boxes[*t as usize].center().component(axis);
        order[start..end].sort_by(|a, b| key(a).total_cmp(&key(b)));
        let mid = (start + end) / 2;
        let l = Self::split(nodes, order, boxes, start, mid);
        let r = Self::split(nodes, order, boxes, mid, end);
        let node = &mut nodes[id as usize];
        node.left = l;
        node.right = r;
        node.count = 0;
        id
    }

    fn tri(&self, t: u32) -> (Vec3d, Vec3d, Vec3d) {
        let tr = self.mesh.triangles[t as usize];
        (self.mesh.vertices[tr[0] as usize], self.mesh.vertices[tr[1] as usize], self.mesh.vertices[tr[2] as usize])
    }

    /// The first triangle a ray hits (Möller-Trumbore), skipping `skip`.
    pub fn ray(&self, o: Vec3d, d: Vec3d, tmax: f64, skip: Option<u32>) -> Option<(f64, u32)> {
        if self.nodes.is_empty() {
            return None;
        }
        let inv = dvec3(1.0 / d.x, 1.0 / d.y, 1.0 / d.z);
        let mut best: Option<(f64, u32)> = None;
        let mut stack = vec![0u32];
        while let Some(ni) = stack.pop() {
            let node = &self.nodes[ni as usize];
            let limit = best.map_or(tmax, |b| b.0);
            if node.bb.ray(o, inv, limit).is_none() {
                continue;
            }
            if node.count > 0 {
                for &t in &self.order[node.start as usize..(node.start + node.count) as usize] {
                    if Some(t) == skip {
                        continue;
                    }
                    let (a, b, c) = self.tri(t);
                    if let Some(h) = ray_tri(o, d, a, b, c) {
                        if h > 1e-9 && h < best.map_or(tmax, |b| b.0) {
                            best = Some((h, t));
                        }
                    }
                }
            } else {
                stack.push(node.left);
                stack.push(node.right);
            }
        }
        best
    }

    /// The closest point of the mesh to `p`: (distance, point, triangle).
    pub fn closest(&self, p: Vec3d) -> Option<(f64, Vec3d, u32)> {
        if self.nodes.is_empty() {
            return None;
        }
        let mut best: Option<(f64, Vec3d, u32)> = None;
        let mut stack = vec![0u32];
        while let Some(ni) = stack.pop() {
            let node = &self.nodes[ni as usize];
            let bd = best.map_or(f64::INFINITY, |b| b.0 * b.0);
            if node.bb.dist2(p) > bd {
                continue;
            }
            if node.count > 0 {
                for &t in &self.order[node.start as usize..(node.start + node.count) as usize] {
                    let (a, b, c) = self.tri(t);
                    let q = closest_on_tri(p, a, b, c);
                    let d = q.distance(p);
                    if best.map_or(true, |b| d < b.0) {
                        best = Some((d, q, t));
                    }
                }
            } else {
                // Nearer child first.
                let (l, r) = (node.left, node.right);
                let (dl, dr) = (self.nodes[l as usize].bb.dist2(p), self.nodes[r as usize].bb.dist2(p));
                if dl < dr {
                    stack.push(r);
                    stack.push(l);
                } else {
                    stack.push(l);
                    stack.push(r);
                }
            }
        }
        best
    }
}

/// Closest points on two closed segments (Ericson's clamped segment parameters).
pub fn seg_seg_closest(p1: Vec3d, q1: Vec3d, p2: Vec3d, q2: Vec3d) -> (Vec3d, Vec3d) {
    let (u, v, r) = (q1 - p1, q2 - p2, p1 - p2);
    let (a, e) = (u.length_sq(), v.length_sq());
    if e == 0.0 {
        let s = if a == 0.0 { 0.0 } else { (-u.dot(r) / a).clamp(0.0, 1.0) };
        return (p1 + u * s, p2);
    }
    // The squared cross product avoids subtracting two nearly equal squared
    // dot products when the lines are nearly parallel.
    let normal = u.cross(v);
    let det = normal.length_sq();
    let mut s = if det == 0.0 { 0.0 } else { (v.cross(r).dot(normal) / det).clamp(0.0, 1.0) };
    let t = v.dot(r + u * s) / e;
    let t_clamped = t.clamp(0.0, 1.0);
    if t != t_clamped && a > 0.0 {
        s = (u.dot(v * t_clamped - r) / a).clamp(0.0, 1.0);
    }
    (p1 + u * s, p2 + v * t_clamped)
}

/// A zero-area triangle is a segment (possibly a point). Its edge may pierce
/// the interior of a face even when both endpoints and all other edges miss.
fn collapsed_face_hit(segment: [Vec3d; 3], face: [Vec3d; 3], normal: Vec3d) -> Option<Vec3d> {
    for i in 0..3 {
        let (p, q) = (segment[i], segment[(i + 1) % 3]);
        let (d, e) = (normal.dot(p - face[0]), normal.dot(q - face[0]));
        if opposite_signs(d, e) {
            let at = p.lerp(q, d / (d - e));
            if (0..3).all(|k| (face[(k + 1) % 3] - face[k]).cross(at - face[k]).dot(normal) >= 0.0) {
                return Some(at);
            }
        }
    }
    None
}

/// Minimum surface distance, witnesses in argument order, and whether the triangles meet.
pub fn tri_tri_distance(
    a0: Vec3d, a1: Vec3d, a2: Vec3d,
    b0: Vec3d, b1: Vec3d, b2: Vec3d,
) -> (f64, Vec3d, Vec3d, bool) {
    let a = [a0, a1, a2];
    let b = [b0, b1, b2];
    let na = (a1 - a0).cross(a2 - a0);
    let nb = (b1 - b0).cross(b2 - b0);
    let hit = if na == Vec3d::ZERO {
        collapsed_face_hit(a, b, nb)
    } else if nb == Vec3d::ZERO {
        collapsed_face_hit(b, a, na)
    } else {
        tri_tri_intersect(a0, a1, a2, b0, b1, b2, 1e-12).and_then(|at| {
            let da = at.distance_sq(closest_on_tri(at, a0, a1, a2));
            let db = at.distance_sq(closest_on_tri(at, b0, b1, b2));
            if da == 0.0 && db == 0.0 { return Some(at); }
            // A tolerant candidate can bridge a real sub-tolerance gap. Use the
            // unsnapped plane cuts and intervals to confirm an inexact witness.
            if da <= 1e-22 && db <= 1e-22 {
                tri_tri_intersect(a0, a1, a2, b0, b1, b2, 0.0).map(|_| at)
            } else {
                None
            }
        })
    };
    if let Some(at) = hit { return (0.0, at, at, true); }

    let mut best = (a0.distance_sq(b0), a0, b0);
    let mut consider = |p: Vec3d, q: Vec3d| {
        let d2 = p.distance_sq(q);
        if d2 < best.0 { best = (d2, p, q); }
    };
    for i in 0..3 {
        for j in 0..3 {
            let (p, q) = seg_seg_closest(a[i], a[(i + 1) % 3], b[j], b[(j + 1) % 3]);
            consider(p, q);
        }
        if nb != Vec3d::ZERO { consider(a[i], closest_on_tri(a[i], b0, b1, b2)); }
        if na != Vec3d::ZERO { consider(closest_on_tri(b[i], a0, a1, a2), b[i]); }
    }
    (best.0.sqrt(), best.1, best.2, best.0 == 0.0)
}

fn opposite_signs(a: f64, b: f64) -> bool {
    (a < 0.0 && b > 0.0) || (a > 0.0 && b < 0.0)
}

/// The segment straddles the face plane. Both faces use the shared corner
/// as their local origin; use strict barycentric weights in the target face.
fn pierces(start: Vec3d, end: Vec3d, d0: f64, d1: f64, ab: Vec3d, ac: Vec3d, normal: Vec3d) -> Option<Vec3d> {
    let p = start + (end - start) * (d0 / (d0 - d1));
    let det = normal.length_sq();
    let u = p.cross(ac).dot(normal);
    let v = ab.cross(p).dot(normal);
    const EPS: f64 = 1e-11;
    let tol = EPS * det;
    (u > tol && v > tol && det - u - v > tol).then_some(p)
}

/// Möller's triangle/triangle plane and interval test. `eps` is a distance in
/// mesh units. Coplanar faces use the edge separating axes in the dominant 2D
/// projection. Degenerate triangles have no face interior.
pub fn tri_tri_intersect(
    a0: Vec3d, a1: Vec3d, a2: Vec3d,
    b0: Vec3d, b1: Vec3d, b2: Vec3d,
    eps: f64,
) -> Option<Vec3d> {
    let a = [a0, a1, a2];
    let b = [b0, b1, b2];
    let slice = |origin: Vec3d, normal: Vec3d, points: [Vec3d; 3]| {
        let length = normal.length();
        let tol = eps * length;
        let d = points.map(|p| {
            (p.x - origin.x) * normal.x + (p.y - origin.y) * normal.y + (p.z - origin.z) * normal.z
        });
        if length == 0.0 || d.iter().all(|&s| s > tol) || d.iter().all(|&s| s < -tol) {
            return None;
        }
        Some((d, tol))
    };
    let na = (a1 - a0).cross(a2 - a0);
    let (db, tol_b) = slice(a0, na, b)?;
    let nb = (b1 - b0).cross(b2 - b0);
    let (da, tol_a) = slice(b0, nb, a)?;
    if da.iter().all(|d| d.abs() <= tol_a) && db.iter().all(|d| d.abs() <= tol_b) {
        return coplanar_overlap(a, b, na.dominant_axis(), eps);
    }
    let axis = na.cross(nb).dominant_axis();
    let cut = |tri: [Vec3d; 3], mut d: [f64; 3], tol: f64| {
        // Keep the true signs when the entire small face fits in the tolerance
        // slab of a much larger, transverse face.
        if d.iter().any(|s| s.abs() > tol) {
            for s in &mut d {
                if s.abs() <= tol { *s = 0.0; }
            }
        }
        let mut ends = [Vec3d::ZERO; 2];
        let mut n = 0;
        for i in 0..3 {
            let j = (i + 1) % 3;
            if d[i] == 0.0 {
                ends[n] = tri[i];
            } else if (d[i] < 0.0 && d[j] > 0.0) || (d[i] > 0.0 && d[j] < 0.0) {
                ends[n] = tri[i] + (tri[j] - tri[i]) * (d[i] / (d[i] - d[j]));
            } else {
                continue;
            }
            n += 1;
            if n == 2 { break; }
        }
        if n == 0 { return None; }
        if n == 1 { ends[1] = ends[0]; }
        if ends[0].component(axis) > ends[1].component(axis) { ends.swap(0, 1); }
        Some(ends)
    };
    let [al, ah] = cut(a, da, tol_a)?;
    let [bl, bh] = cut(b, db, tol_b)?;
    let low = if al.component(axis) > bl.component(axis) { al } else { bl };
    let high = if ah.component(axis) < bh.component(axis) { ah } else { bh };
    (low.component(axis) - high.component(axis) <= eps)
        .then(|| low + (high - low) * 0.5)
}

fn coplanar_overlap(a: [Vec3d; 3], b: [Vec3d; 3], axis: usize, eps: f64) -> Option<Vec3d> {
    // Each row gives the signed distances of three vertices along one
    // separating axis, scaled by the length of its edge in the projection.
    let sides = |tri: [Vec3d; 3], points: [Vec3d; 3]| {
        let mut rows = [[0.0; 3]; 3];
        let sign = (tri[1] - tri[0]).cross(tri[2] - tri[0]).component(axis).signum();
        for i in 0..3 {
            let edge = tri[(i + 1) % 3] - tri[i];
            let tol = eps * (edge.component((axis + 1) % 3).hypot(edge.component((axis + 2) % 3)));
            rows[i] = points.map(|p| {
                let d = sign * edge.cross(p - tri[i]).component(axis);
                if d.abs() <= tol { 0.0 } else { d }
            });
            if rows[i].iter().all(|&d| d < 0.0) { return None; }
        }
        Some(rows)
    };
    let b_in_a = sides(a, b)?;
    let a_in_b = sides(b, a)?;
    for i in 0..3 {
        if b_in_a.iter().all(|row| row[i] >= 0.0) { return Some(b[i]); }
        if a_in_b.iter().all(|row| row[i] >= 0.0) { return Some(a[i]); }
    }
    // With no contained vertex, a pair of boundary segments crosses.
    for i in 0..3 {
        for j in 0..3 {
            let (d0, d1) = (a_in_b[j][i], a_in_b[j][(i + 1) % 3]);
            let (e0, e1) = (b_in_a[i][j], b_in_a[i][(j + 1) % 3]);
            if d0 != d1 && d0.min(d1) <= 0.0 && d0.max(d1) >= 0.0
                && e0.min(e1) <= 0.0 && e0.max(e1) >= 0.0
            {
                return Some(a[i] + (a[(i + 1) % 3] - a[i]) * (d0 / (d0 - d1)));
            }
        }
    }
    None
}

fn ray_tri(o: Vec3d, d: Vec3d, a: Vec3d, b: Vec3d, c: Vec3d) -> Option<f64> {
    let e1 = b - a;
    let e2 = c - a;
    let p = d.cross(e2);
    let det = e1.dot(p);
    if det.abs() < 1e-14 {
        return None;
    }
    let inv = 1.0 / det;
    let s = o - a;
    let u = s.dot(p) * inv;
    if !(-1e-9..=1.0 + 1e-9).contains(&u) {
        return None;
    }
    let q = s.cross(e1);
    let v = d.dot(q) * inv;
    if v < -1e-9 || u + v > 1.0 + 1e-9 {
        return None;
    }
    Some(e2.dot(q) * inv)
}

/// The closest point of triangle abc to p (Ericson).
pub fn closest_on_tri(p: Vec3d, a: Vec3d, b: Vec3d, c: Vec3d) -> Vec3d {
    let ab = b - a;
    let ac = c - a;
    let ap = p - a;
    let d1 = ab.dot(ap);
    let d2 = ac.dot(ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return a;
    }
    let bp = p - b;
    let d3 = ab.dot(bp);
    let d4 = ac.dot(bp);
    if d3 >= 0.0 && d4 <= d3 {
        return b;
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        return a + ab * (d1 / (d1 - d3));
    }
    let cp = p - c;
    let d5 = ab.dot(cp);
    let d6 = ac.dot(cp);
    if d6 >= 0.0 && d5 <= d6 {
        return c;
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        return a + ac * (d2 / (d2 - d6));
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        return b + (c - b) * ((d4 - d3) / ((d4 - d3) + (d5 - d6)));
    }
    let denom = 1.0 / (va + vb + vc);
    a + ab * (vb * denom) + ac * (vc * denom)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_ray_on_slab_boundary_keeps_the_entry_distance() {
        let bb = Aabb { lo: Vec3d::ZERO, hi: dvec3(1.0, 1.0, 1.0) };
        for inv_x in [f64::INFINITY, f64::NEG_INFINITY] {
            let inv = dvec3(inv_x, f64::INFINITY, 1.0);
            for x in [0.0, 1.0] {
                assert_eq!(bb.ray(dvec3(x, 0.5, -2.0), inv, 3.0), Some(2.0));
            }
            for x in [-0.5, 1.5] {
                assert_eq!(bb.ray(dvec3(x, 0.5, -2.0), inv, 3.0), None);
            }
        }
    }

    #[test]
    fn tri_tri_distance_catches_skew_edge_crossing() {
        let mut a = crate::make_unit_cube();
        let mut b = a.clone();
        for p in &mut a.vertices { p.x *= 24.0; }
        for p in &mut b.vertices { p.y *= 24.0; p.z += 0.25; }
        let (ba, bb) = (Bvh::build(&a), Bvh::build(&b));
        assert!(a.vertices.iter().all(|&p| bb.closest(p).unwrap().0 >= 10.0));
        assert!(b.vertices.iter().all(|&p| ba.closest(p).unwrap().0 >= 10.0));
        let hit = mesh_min_distance(&ba, &bb, 0.0).unwrap();
        assert!(hit.intersecting && hit.distance == 0.0 && hit.point_a == hit.point_b);
        for (tree, index) in [(&ba, hit.tri_a), (&bb, hit.tri_b)] {
            let (x, y, z) = tree.tri(index);
            assert!(hit.point_a.distance(closest_on_tri(hit.point_a, x, y, z)) < 1e-12);
        }
    }

    #[test]
    fn tri_tri_distance_matches_exact_gap_and_skew_edge_gap() {
        let triangle = |vertices: [Vec3d; 3]| TriMesh {
            vertices: vertices.to_vec(), triangles: vec![[0, 1, 2]], ..TriMesh::new()
        };
        let a = triangle([-Vec3d::X, Vec3d::X, -Vec3d::Z]);
        let lift = Vec3d::Z * 0.25;
        let b = triangle([lift - Vec3d::Y, lift + Vec3d::Y, lift + Vec3d::Z]);
        let (a, b) = (Bvh::build(&a), Bvh::build(&b));
        let hit = mesh_min_distance(&a, &b, 0.25).expect("the cutoff includes the exact gap");
        assert!(!hit.intersecting && (hit.distance - 0.25).abs() < 1e-12);
        assert_eq!((hit.point_a, hit.point_b), (Vec3d::ZERO, lift));
        assert!(mesh_min_distance(&a, &b, 0.249).is_none());
        assert!(mesh_min_distance(&a, &Bvh::build(&TriMesh::new()), f64::INFINITY).is_none());

        let z = Vec3d::Z * 1e-13;
        let (d, _, _, hit) = tri_tri_distance(Vec3d::ZERO, Vec3d::X, Vec3d::Y, z, Vec3d::X + z, Vec3d::Y + z);
        assert!(!hit && d == z.z, "parallel faces retain even a sub-tolerance gap");
        let p = dvec3(0.25, 0.25, 0.0);
        let (d, at, _, hit) = tri_tri_distance(p - Vec3d::Z, p + Vec3d::Z, p + Vec3d::Z, Vec3d::ZERO, Vec3d::X, Vec3d::Y);
        assert!(hit && d == 0.0 && at == p, "a collapsed face can pierce a triangle");
    }

    #[test]
    fn self_intersection_catches_crossing_triangles_and_passes_clean_cube() {
        use crate::{validate_mesh_with, DefectKind, ValidateOptions};
        let opts = ValidateOptions { check_self_intersections: true, max_witnesses: 1, ..Default::default() };
        let mut mesh = crate::make_unit_cube();
        let clean = validate_mesh_with(&mesh, opts);
        assert!(clean.self_intersections_checked && clean.self_intersections == 0);

        let mut other = mesh.clone();
        for p in &mut other.vertices { *p += dvec3(0.35, 0.4, 0.25); }
        mesh.merge(&other);
        let tree = Bvh::build(&mesh);
        let hits = tree.self_intersections(usize::MAX);
        assert!(hits.len() > 1);
        let mut pairs = std::collections::BTreeSet::new();
        for hit in &hits {
            assert!(hit.tri_a < 12 && hit.tri_b >= 12, "only the two different cubes cross");
            assert!(pairs.insert((hit.tri_a, hit.tri_b)), "each pair is visited once");
            for i in [hit.tri_a, hit.tri_b] {
                let (a, b, c) = mesh.triangle_vertices(i as usize);
                assert!(hit.at.distance(closest_on_tri(hit.at, a, b, c)) < 1e-12);
            }
        }
        assert!(tree.self_intersections(0).is_empty());
        assert_eq!(tree.self_intersections(1).len(), 1);
        let r = validate_mesh_with(&mesh, opts);
        assert_eq!(r.self_intersections, hits.len(), "witness budget leaves the count exact");
        let witnesses: Vec<_> = r.witnesses.iter().filter(|w| w.kind == DefectKind::SelfIntersection).collect();
        assert_eq!(witnesses.len(), 1);
        assert!(pairs.contains(&(witnesses[0].index, witnesses[0].other)));

        let mut fan = TriMesh::new();
        fan.vertices = vec![Vec3d::ZERO, Vec3d::X, Vec3d::Y, dvec3(0.25, 0.25, 1.0), dvec3(0.25, 0.5, 1.0)];
        fan.triangles = vec![[0, 1, 2], [0, 3, 4]];
        assert!(Bvh::build(&fan).self_intersections(1).is_empty(), "a shared corner is allowed");
        fan.vertices[4] = dvec3(0.25, 0.25, -1.0);
        let hits = Bvh::build(&fan).self_intersections(2);
        assert_eq!(hits.len(), 1, "the opposite edge pierces the first face");
        assert_eq!(hits[0].at, dvec3(0.25, 0.25, 0.0));

        // Coplanar overlap with no contained vertex; then a separating
        // diagonal despite overlapping boxes. Exercise all three projections.
        for axis in 0..3 {
            let p = |x, y| match axis { 0 => dvec3(0.0, x, y), 1 => dvec3(y, 0.0, x), _ => dvec3(x, y, 0.0) };
            let (a, b, c) = (p(-2.0, -1.0), p(2.0, -1.0), p(0.0, 2.0));
            let (d, e, f) = (p(-2.0, 1.0), p(2.0, 1.0), p(0.0, -2.0));
            let at = tri_tri_intersect(a, b, c, d, e, f, 1e-11).unwrap();
            assert!(at.distance(closest_on_tri(at, a, b, c)) < 1e-12);
            assert!(at.distance(closest_on_tri(at, d, e, f)) < 1e-12);
            assert!(tri_tri_intersect(a, b, c, p(1.0, 1.0), p(2.0, 1.0), p(2.0, 2.0), 1e-11).is_none());
            assert!(tri_tri_intersect(a, b, c, p(0.0, 0.0), p(0.1, 0.0), p(0.0, 0.1), 1e-11).is_some());
        }
    }

    #[test]
    fn closest_matches_brute_force_and_keeps_ties_stable() {
        let mesh = crate::make_unit_cube();
        let bvh = Bvh::build(&mesh);
        for p in [dvec3(0.0, 0.0, 0.0), dvec3(0.2, 0.1, 0.5), dvec3(0.8, 0.2, 0.1), dvec3(-0.8, 0.7, -0.9), dvec3(0.5, 0.5, 0.5)] {
            let brute = (0..mesh.triangle_count()).map(|ti| {
                let (a, b, c) = mesh.triangle_vertices(ti);
                closest_on_tri(p, a, b, c).distance(p)
            }).fold(f64::INFINITY, f64::min);
            let hit = bvh.closest(p).expect("box closest: a nonempty mesh has a closest point");
            assert!((hit.0 - brute).abs() < 1e-12, "box closest at {p:?}: distance agrees with brute force");
            let (a, b, c) = mesh.triangle_vertices(hit.2 as usize);
            assert_eq!(hit.1, closest_on_tri(p, a, b, c), "box closest at {p:?}: point belongs to the returned triangle");
            assert_eq!(Bvh::build(&mesh).closest(p), Some(hit), "box closest at {p:?}: rebuilding preserves ties");
        }
        let o = dvec3(0.1, 0.2, 2.0);
        let d = dvec3(0.0, 0.0, -1.0);
        let (distance, ti) = bvh.ray(o, d, 10.0, None).expect("box ray: first face is hit");
        assert!((distance - 1.5).abs() < 1e-12, "box ray: first hit distance survives the move");
        assert!((bvh.ray(o, d, 10.0, Some(ti)).unwrap().0 - 2.5).abs() < 1e-12, "box ray: skipping the first triangle reaches the back face");
        assert_eq!(bvh.hits(o, d), 2, "box ray: both faces are counted");
        assert!(bvh.signed_distance(dvec3(0.1, 0.2, 0.0)) < 0.0, "box signed distance: an interior point is negative");
        assert!(Bvh::build(&TriMesh::new()).closest(o).is_none(), "empty closest: no triangle is returned");
    }
}

