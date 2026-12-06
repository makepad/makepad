//! Clay over a body that was regenerated under it, on a triangle mesh alone (no modelling
//! kernel): the island keeps its bricks in the frame it was baked in and follows its face.
//!
//! - Tier 1, rigid transport: the mesh round the island is the same in the island's canonical
//!   frame, so only the island's pose changes. No brick is read or written.
//! - Tier 2, transfer: where the base under the island changed (a hole, a boss), the sculpted
//!   difference is carried over to the new base, brick by brick, sign-exact.
//! - Tier 3, partial replay: the strokes that reach the changed bricks are replayed in order
//!   on the new base, in those bricks alone.

use crate::clay::{
    apply_rigid, apply_rigid_dir, box_coords, brick_at, quantize, stroke_op_to_clay, voxel_at, AbsentBrick, AnchorStatus, ClayAnchor, ClayBrick,
    ClayBrickEntry, ClayBrushOp, ClayDab, ClayIsland, Coord, RigidPose, BAND_HALF_CELLS, IDENTITY_RIGID, QUANT_MAX, UNITS,
};
use crate::shape::P3;
use crate::strokes::{StrokeAnchorRecord, StrokeOp, Strokes};
/// The mesh a body's clay lies over, for callers without the mesh crate.
pub use makepad_csg_mesh::mesh::TriMesh;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, OnceLock};

/// The edge of a dirty-detection cell (mm): two clay bricks at the default pitch.
pub const DIRTY_CELL_MM: f64 = 3.2;
/// A base that moved less than this (mm) leaves a voxel exactly as it is.
pub const BASE_EPS_MM: f64 = 1e-4;
/// Vertices are hashed in micrometres: a rigid map's rounding does not show, an edit does.
const HASH_QUANT_INV: f64 = 1000.0;
/// Vertices that agree to a tenth of a micrometre are one vertex of the surface.
const WELD_INV: f64 = 1.0e4;

type Rigid = [[f64; 4]; 3];

fn sub(a: P3, b: P3) -> P3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn dot(a: P3, b: P3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: P3, b: P3) -> P3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
fn unit(a: P3) -> Option<P3> {
    let l = dot(a, a).sqrt();
    (l > 1e-300 && l.is_finite()).then(|| a.map(|c| c / l))
}
fn splitmix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// The mesh's vertices in the canonical frame.
fn canonical_vertices(mesh: &TriMesh, to_canonical: &Rigid) -> Vec<P3> {
    if *to_canonical == IDENTITY_RIGID {
        mesh.vertices.iter().map(|v| [v.x, v.y, v.z]).collect()
    } else {
        mesh.vertices.iter().map(|v| apply_rigid(to_canonical, [v.x, v.y, v.z])).collect()
    }
}

fn corners(vertices: &[P3], t: &[u32; 3]) -> Option<[P3; 3]> {
    Some([*vertices.get(t[0] as usize)?, *vertices.get(t[1] as usize)?, *vertices.get(t[2] as usize)?])
}

fn tri_box(t: &[P3; 3]) -> (P3, P3) {
    (std::array::from_fn(|k| t[0][k].min(t[1][k]).min(t[2][k])), std::array::from_fn(|k| t[0][k].max(t[1][k]).max(t[2][k])))
}

fn boxes_meet(a: &(P3, P3), b: &(P3, P3)) -> bool {
    (0..3).all(|k| a.0[k] <= b.1[k] && b.0[k] <= a.1[k])
}

fn grow_box((lo, hi): (P3, P3), by: f64) -> (P3, P3) {
    (lo.map(|c| c - by), hi.map(|c| c + by))
}

/// A hash of the mesh's triangles by dirty cell, whatever their order: equal hashes, the same
/// triangles through that cell, facing the same way.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CellTriHash {
    /// `f64::to_bits` of the cell's edge.
    pub cell_mm: u64,
    pub cells: HashMap<Coord, u64>,
}

impl CellTriHash {
    /// Each triangle of `mesh`, in the canonical frame, hashed (its corners in micrometres,
    /// from its least corner round: where its winding starts does not show, which way it
    /// faces does) into every cell its box meets; with `roi`, the
    /// cells meeting that box alone, so geometry far from an island costs one box test.
    /// O(triangles) box tests and O(triangles near x their cells) hashes.
    pub fn build(mesh: &TriMesh, to_canonical: &Rigid, roi: Option<(P3, P3)>) -> Self {
        let vertices = canonical_vertices(mesh, to_canonical);
        let mut cells: HashMap<Coord, u64> = HashMap::new();
        let cell = |x: f64| (x / DIRTY_CELL_MM).floor() as i32;
        for t in &mesh.triangles {
            let Some(tri) = corners(&vertices, t) else { continue };
            let (mut lo, mut hi) = tri_box(&tri);
            if let Some(roi) = &roi {
                if !boxes_meet(&(lo, hi), roi) {
                    continue;
                }
                lo = std::array::from_fn(|k| lo[k].max(roi.0[k]));
                hi = std::array::from_fn(|k| hi[k].min(roi.1[k]));
            }
            let q = tri.map(|p| p.map(|c| (c * HASH_QUANT_INV).round() as i64));
            // The least of its three rotations: a flipped triangle is another one.
            let q = [[q[0], q[1], q[2]], [q[1], q[2], q[0]], [q[2], q[0], q[1]]].into_iter().min().unwrap();
            let h = q.iter().flatten().fold(0x7472_6968_6173_6821u64, |h, c| splitmix(h ^ *c as u64));
            for c in box_coords(lo.map(cell), hi.map(cell)) {
                let slot = cells.entry(c).or_insert(0);
                *slot = slot.wrapping_add(h | 1);
            }
        }
        CellTriHash { cell_mm: DIRTY_CELL_MM.to_bits(), cells }
    }

    /// The cells whose hash differs between the two (a cell only one has differs), each grown
    /// by `grow_cells` along every axis.
    pub fn diff_cells(&self, other: &Self, grow_cells: i32) -> BTreeSet<Coord> {
        let mut out = BTreeSet::new();
        let mut differs = |c: &Coord| out.extend(box_coords(c.map(|v| v - grow_cells), c.map(|v| v + grow_cells)));
        for (c, h) in &self.cells {
            if other.cells.get(c) != Some(h) {
                differs(c);
            }
        }
        for c in other.cells.keys() {
            if !self.cells.contains_key(c) {
                differs(c);
            }
        }
        out
    }
}

/// The point of triangle `a b c` nearest `p`, and where on it: corner 0, 1 or 2, edge
/// 3 (`a b`), 4 (`b c`) or 5 (`c a`), or 6, its inside.
fn closest_feature(p: P3, [a, b, c]: [P3; 3]) -> (P3, usize) {
    let (ab, ac, ap) = (sub(b, a), sub(c, a), sub(p, a));
    let (d1, d2) = (dot(ab, ap), dot(ac, ap));
    if d1 <= 0.0 && d2 <= 0.0 {
        return (a, 0);
    }
    let bp = sub(p, b);
    let (d3, d4) = (dot(ab, bp), dot(ac, bp));
    if d3 >= 0.0 && d4 <= d3 {
        return (b, 1);
    }
    let along = |from: P3, dir: P3, t: f64| -> P3 { std::array::from_fn(|k| from[k] + dir[k] * t) };
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        return (along(a, ab, d1 / (d1 - d3)), 3);
    }
    let cp = sub(p, c);
    let (d5, d6) = (dot(ab, cp), dot(ac, cp));
    if d6 >= 0.0 && d5 <= d6 {
        return (c, 2);
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        return (along(a, ac, d2 / (d2 - d6)), 5);
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && d4 - d3 >= 0.0 && d5 - d6 >= 0.0 {
        return (along(b, sub(c, b), (d4 - d3) / ((d4 - d3) + (d5 - d6))), 4);
    }
    let denom = 1.0 / (va + vb + vc);
    let (v, w) = (vb * denom, vc * denom);
    (std::array::from_fn(|k| a[k] + ab[k] * v + ac[k] * w), 6)
}

/// The point of triangle `tri` nearest `p`.
pub fn closest_point_on_triangle(p: P3, tri: [P3; 3]) -> P3 {
    closest_feature(p, tri).0
}

/// A bounding-volume tree over triangles: a node's box, then its two children or its
/// triangles (`order[start..start + count]`).
#[derive(Default)]
struct LocalBvh {
    nodes: Vec<BvhNode>,
    order: Vec<u32>,
}

struct BvhNode {
    lo: P3,
    hi: P3,
    /// A leaf's first triangle in `order`; an inner node's right child (its left is the next node).
    at: u32,
    /// A leaf's triangles; 0 for an inner node.
    count: u32,
}

impl LocalBvh {
    fn build(tris: &[[P3; 3]]) -> Self {
        let mut bvh = LocalBvh { nodes: Vec::with_capacity(tris.len() / 2 + 1), order: (0..tris.len() as u32).collect() };
        if !tris.is_empty() {
            let centres: Vec<P3> = tris.iter().map(|t| std::array::from_fn(|k| (t[0][k] + t[1][k] + t[2][k]) / 3.0)).collect();
            bvh.split(tris, &centres, 0, tris.len());
        }
        bvh
    }

    /// The node over `order[from..to]`, split at the median of its centres' longest axis.
    fn split(&mut self, tris: &[[P3; 3]], centres: &[P3], from: usize, to: usize) -> u32 {
        let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        let (mut clo, mut chi) = (lo, hi);
        for &i in &self.order[from..to] {
            let (a, b) = tri_box(&tris[i as usize]);
            for k in 0..3 {
                lo[k] = lo[k].min(a[k]);
                hi[k] = hi[k].max(b[k]);
                clo[k] = clo[k].min(centres[i as usize][k]);
                chi[k] = chi[k].max(centres[i as usize][k]);
            }
        }
        let node = self.nodes.len() as u32;
        self.nodes.push(BvhNode { lo, hi, at: from as u32, count: (to - from) as u32 });
        if to - from > 4 {
            let axis = (0..3).max_by(|&a, &b| (chi[a] - clo[a]).total_cmp(&(chi[b] - clo[b]))).unwrap();
            let mid = (from + to) / 2;
            self.order[from..to].select_nth_unstable_by(mid - from, |&a, &b| centres[a as usize][axis].total_cmp(&centres[b as usize][axis]));
            self.split(tris, centres, from, mid);
            let right = self.split(tris, centres, mid, to);
            self.nodes[node as usize].at = right;
            self.nodes[node as usize].count = 0;
        }
        node
    }
}

/// Whether the ray from `o` along `d` crosses the triangle past its start (Moller-Trumbore).
fn ray_hits(o: P3, d: P3, [a, b, c]: &[P3; 3]) -> bool {
    let (e1, e2) = (sub(*b, *a), sub(*c, *a));
    let p = cross(d, e2);
    let det = dot(e1, p);
    if det == 0.0 || !det.is_finite() {
        return false;
    }
    let (inv, s) = (1.0 / det, sub(o, *a));
    let u = dot(s, p) * inv;
    if !(0.0..=1.0).contains(&u) {
        return false;
    }
    let q = cross(s, e1);
    let v = dot(d, q) * inv;
    v >= 0.0 && u + v <= 1.0 && dot(e2, q) * inv > 0.0
}

impl LocalBvh {
    /// How many of `tris` (the triangles the tree was built over) the ray from `o` along `d`
    /// crosses; `d` has no zero component. O(log n) and the triangles along the ray.
    fn ray_crossings(&self, tris: &[[P3; 3]], o: P3, d: P3) -> usize {
        if self.nodes.is_empty() {
            return 0;
        }
        let inv = d.map(|c| 1.0 / c);
        let mut crossings = 0;
        let mut stack = [0u32; 64];
        let mut depth = 1;
        while depth > 0 {
            depth -= 1;
            let index = stack[depth] as usize;
            let node = &self.nodes[index];
            let (mut enter, mut leave) = (0.0f64, f64::INFINITY);
            for k in 0..3 {
                let (a, z) = ((node.lo[k] - o[k]) * inv[k], (node.hi[k] - o[k]) * inv[k]);
                enter = enter.max(a.min(z));
                leave = leave.min(a.max(z));
            }
            // A flat box is met at one value: a rounding's width is let through.
            if enter > leave + 1e-9 * (1.0 + leave.abs()) {
                continue;
            }
            if node.count > 0 {
                crossings += self.order[node.at as usize..(node.at + node.count) as usize].iter().filter(|&&t| ray_hits(o, d, &tris[t as usize])).count();
                continue;
            }
            if depth + 2 > stack.len() {
                continue;
            }
            stack[depth] = index as u32 + 1;
            stack[depth + 1] = node.at;
            depth += 2;
        }
        crossings
    }
}

fn box_dist2(p: P3, lo: &P3, hi: &P3) -> f64 {
    (0..3).map(|k| (lo[k] - p[k]).max(p[k] - hi[k]).max(0.0).powi(2)).sum()
}

/// Triangles with their angle-weighted pseudonormals (Baerentzen and Aanaes 2005): the sign
/// of a point against the nearest feature's pseudonormal is its side of a closed surface,
/// whether that feature is a face, an edge or a vertex.
struct TriField {
    tris: Vec<[P3; 3]>,
    /// Unit outward normals, one per triangle.
    face_normals: Vec<P3>,
    /// Per triangle corner: the angle-weighted sum of the normals of every triangle at it.
    vert_normals: Vec<[P3; 3]>,
    /// Per triangle edge (`a b`, `b c`, `c a`): the sum of the normals of the triangles on it.
    edge_normals: Vec<[P3; 3]>,
    bvh: LocalBvh,
}

type Weld = [i64; 3];

fn weld(p: P3) -> Weld {
    p.map(|c| (c * WELD_INV).round() as i64)
}

impl TriField {
    /// The field of `subset` of `all` (every triangle without one). Pseudonormals sum over the
    /// triangles of `all` at each vertex and edge, so a triangle at the subset's rim has its
    /// true ones. O(all) for the sums, O(n log n) for the tree.
    fn of(all: &[[P3; 3]], subset: Option<&[u32]>) -> TriField {
        let normal = |t: &[P3; 3]| unit(cross(sub(t[1], t[0]), sub(t[2], t[0])));
        let picked: Vec<u32> = match subset {
            Some(s) => s.iter().copied().filter(|&i| normal(&all[i as usize]).is_some()).collect(),
            None => (0..all.len() as u32).filter(|&i| normal(&all[i as usize]).is_some()).collect(),
        };
        let mut verts: HashMap<Weld, P3> = HashMap::with_capacity(picked.len() * 3);
        for &i in &picked {
            for p in all[i as usize] {
                verts.entry(weld(p)).or_insert([0.0; 3]);
            }
        }
        let mut edges: HashMap<(Weld, Weld), P3> = HashMap::with_capacity(picked.len() * 3);
        let edge_key = |a: Weld, b: Weld| if a <= b { (a, b) } else { (b, a) };
        for t in all {
            let keys = t.map(weld);
            // Only the triangles at a picked vertex add to anything.
            if !keys.iter().any(|k| verts.contains_key(k)) {
                continue;
            }
            let Some(n) = normal(t) else { continue };
            for c in 0..3 {
                if let Some(sum) = verts.get_mut(&keys[c]) {
                    let (e0, e1) = (unit(sub(t[(c + 1) % 3], t[c])), unit(sub(t[(c + 2) % 3], t[c])));
                    let angle = e0.zip(e1).map_or(0.0, |(a, b)| dot(a, b).clamp(-1.0, 1.0).acos());
                    for k in 0..3 {
                        sum[k] += n[k] * angle;
                    }
                }
                let (a, b) = (keys[c], keys[(c + 1) % 3]);
                if verts.contains_key(&a) && verts.contains_key(&b) {
                    let sum = edges.entry(edge_key(a, b)).or_insert([0.0; 3]);
                    for k in 0..3 {
                        sum[k] += n[k];
                    }
                }
            }
        }
        let tris: Vec<[P3; 3]> = picked.iter().map(|&i| all[i as usize]).collect();
        let face_normals: Vec<P3> = tris.iter().map(|t| normal(t).unwrap()).collect();
        let vert_normals = tris.iter().map(|t| t.map(|p| verts[&weld(p)])).collect();
        let edge_normals = tris.iter().map(|t| std::array::from_fn(|c| edges[&edge_key(weld(t[c]), weld(t[(c + 1) % 3]))])).collect();
        let bvh = LocalBvh::build(&tris);
        TriField { tris, face_normals, vert_normals, edge_normals, bvh }
    }

    /// The distance to the nearest triangle and that distance signed (negative inside); `None`
    /// without triangles. Branch and bound over the tree: O(log n) for a point near the surface.
    fn nearest(&self, p: P3) -> Option<(f64, f64)> {
        self.nearest_feature(p).map(|(d, signed, _, _)| (d, signed))
    }

    /// [`Self::nearest`] with the nearest triangle and where on it ([`closest_feature`]).
    fn nearest_feature(&self, p: P3) -> Option<(f64, f64, usize, usize)> {
        if self.tris.is_empty() {
            return None;
        }
        let mut best = (f64::INFINITY, 0usize, [0.0; 3], 6usize);
        let mut stack = [0u32; 64];
        let mut depth = 1;
        while depth > 0 {
            depth -= 1;
            let index = stack[depth] as usize;
            let node = &self.bvh.nodes[index];
            if box_dist2(p, &node.lo, &node.hi) >= best.0 {
                continue;
            }
            if node.count > 0 {
                for &t in &self.bvh.order[node.at as usize..(node.at + node.count) as usize] {
                    let (q, feature) = closest_feature(p, self.tris[t as usize]);
                    let d = sub(p, q);
                    let d2 = dot(d, d);
                    if d2 < best.0 {
                        best = (d2, t as usize, d, feature);
                    }
                }
                continue;
            }
            // The nearer child last, so it is searched first.
            let (left, right) = (index as u32 + 1, node.at);
            let near = |n: u32| box_dist2(p, &self.bvh.nodes[n as usize].lo, &self.bvh.nodes[n as usize].hi);
            let (first, second) = if near(left) <= near(right) { (left, right) } else { (right, left) };
            if depth + 2 > stack.len() {
                continue;
            }
            stack[depth] = second;
            stack[depth + 1] = first;
            depth += 2;
        }
        let (d2, t, offset, feature) = best;
        let n = match feature {
            0..=2 => self.vert_normals[t][feature],
            3..=5 => self.edge_normals[t][feature - 3],
            _ => self.face_normals[t],
        };
        let d = d2.sqrt();
        // A pseudonormal that summed to nothing (a fold): the triangle's own side.
        let side = if dot(n, n) > 1e-24 { dot(offset, n) } else { dot(offset, self.face_normals[t]) };
        Some((d, if side < 0.0 { -d } else { d }, t, feature))
    }

    /// Whether every triangle whose box comes within `reach` of the box `lo..hi` lies in the
    /// plane `dot(n, p) = o`, facing along `n`. O(log n) and the triangles near the box.
    fn only_plane_near(&self, lo: &P3, hi: &P3, reach: f64, n: P3, o: f64) -> bool {
        if self.tris.is_empty() {
            return true;
        }
        let near = |a: &P3, z: &P3| (0..3).map(|k| (a[k] - hi[k]).max(lo[k] - z[k]).max(0.0).powi(2)).sum::<f64>() <= reach * reach;
        let mut stack = [0u32; 64];
        let mut depth = 1;
        while depth > 0 {
            depth -= 1;
            let index = stack[depth] as usize;
            let node = &self.bvh.nodes[index];
            if !near(&node.lo, &node.hi) {
                continue;
            }
            if node.count > 0 {
                for &t in &self.bvh.order[node.at as usize..(node.at + node.count) as usize] {
                    let tri = &self.tris[t as usize];
                    let (a, z) = tri_box(tri);
                    if near(&a, &z) && !(dot(self.face_normals[t as usize], n) >= 1.0 - 1e-12 && tri.iter().all(|v| (dot(n, *v) - o).abs() <= 1e-9)) {
                        return false;
                    }
                }
                continue;
            }
            if depth + 2 > stack.len() {
                return false;
            }
            stack[depth] = index as u32 + 1;
            stack[depth + 1] = node.at;
            depth += 2;
        }
        true
    }
}

/// The signed distance to a mesh round one box: the triangles that meet the box, in a tree,
/// with their true pseudonormals. It is exact wherever the surface is no farther from a point
/// than the box's nearest face is (so: within the margin the box was grown by, anywhere in the
/// box before growing). Farther in, the whole mesh answers, its field built on first use.
pub struct LocalBaseField {
    local: TriField,
    /// The mesh's triangles in the canonical frame: what the whole-mesh field is built from.
    all: Vec<[P3; 3]>,
    whole: OnceLock<TriField>,
    /// A tree over `all` for counting a ray's crossings (no welding, no pseudonormal): built
    /// on first use, for a point farther from every local triangle than it is inside the box
    /// (the middle of a wide hole).
    parity_bvh: OnceLock<LocalBvh>,
    /// The local triangles are all of them.
    complete: bool,
    hull_bounds: (P3, P3),
}

impl LocalBaseField {
    /// The field of `mesh`, mapped by `to_canonical`, round `roi` (a canonical box, grown by
    /// the caller as far as its samples reach from the surface: the clay band).
    /// O(triangles) to pick and sum, O(n log n) for the local tree.
    pub fn build(mesh: &TriMesh, to_canonical: &Rigid, roi: (P3, P3)) -> Self {
        let vertices = canonical_vertices(mesh, to_canonical);
        let all: Vec<[P3; 3]> = mesh.triangles.iter().filter_map(|t| corners(&vertices, t)).collect();
        let picked: Vec<u32> = (0..all.len() as u32).filter(|&i| boxes_meet(&tri_box(&all[i as usize]), &roi)).collect();
        let complete = picked.len() == all.len();
        LocalBaseField { local: TriField::of(&all, Some(&picked)), all, whole: OnceLock::new(), parity_bvh: OnceLock::new(), complete, hull_bounds: roi }
    }

    /// The field of all of `mesh` as it stands.
    pub fn whole(mesh: &TriMesh) -> Self {
        Self::build(mesh, &IDENTITY_RIGID, ([f64::NEG_INFINITY; 3], [f64::INFINITY; 3]))
    }

    /// The plane `(n, o)` (`dot(n, p) - o` is the signed distance) when it is the only surface
    /// the box `lo..hi` can read: the box's centre and corners are nearest the inside of
    /// triangles of one plane, and no triangle off that plane comes as near the box as its
    /// farthest corner is from the plane. Every point of the box then has its foot on that
    /// plane's triangles (an edge of them under the box would bring its other triangle that
    /// near), so its distance is the plane's. `None` otherwise, and where the local triangles
    /// do not reach that far. Nine distance reads and one walk of the tree.
    fn plane_through(&self, lo: P3, hi: P3) -> Option<(P3, f64)> {
        let centre: P3 = std::array::from_fn(|k| (lo[k] + hi[k]) * 0.5);
        let (_, _, tri, feature) = self.local.nearest_feature(centre)?;
        if feature != 6 {
            return None;
        }
        let n = self.local.face_normals[tri];
        let o = dot(n, self.local.tris[tri][0]);
        let corner = |c: usize| -> P3 { std::array::from_fn(|k| if c & (1 << k) == 0 { lo[k] } else { hi[k] }) };
        let reach = (0..8).map(|c| (dot(n, corner(c)) - o).abs()).fold(0.0, f64::max) + 1e-9;
        let (hull_lo, hull_hi) = &self.hull_bounds;
        if !self.complete && (0..3).any(|k| lo[k] - reach < hull_lo[k] || hi[k] + reach > hull_hi[k]) {
            return None;
        }
        let on_plane = |c: usize| {
            self.local.nearest_feature(corner(c)).is_some_and(|(_, _, t, f)| f == 6 && dot(self.local.face_normals[t], n) >= 1.0 - 1e-12 && (dot(n, self.local.tris[t][0]) - o).abs() <= 1e-9)
        };
        ((0..8).all(on_plane) && self.local.only_plane_near(&lo, &hi, reach, n, o)).then_some((n, o))
    }

    /// Which side of the closed surface canonical `p` is on, by counting crossings: -1.0
    /// inside, 1.0 outside. Three rays, each a little off an axis so none runs along a mesh
    /// edge of an axis-aligned body; the side two of them agree on (a ray through an edge or
    /// a vertex may count it twice or not at all). The tree is built once (O(n log n) over
    /// the whole mesh); a point then costs three walks of it.
    pub fn classify_far_sign(&self, p: P3) -> f64 {
        const RAYS: [P3; 3] = [[1.0, 1.37e-4, 2.93e-4], [1.91e-4, 1.0, 1.13e-4], [2.57e-4, 1.73e-4, 1.0]];
        let bvh = self.parity_bvh.get_or_init(|| LocalBvh::build(&self.all));
        let odd = RAYS.iter().filter(|d| bvh.ray_crossings(&self.all, p, **d) % 2 == 1).count();
        if odd >= 2 {
            -1.0
        } else {
            1.0
        }
    }

    /// The one value every voxel within `reach_plus_band - band` of `centre` saturates to,
    /// when no triangle of the whole mesh is within `reach_plus_band` of it: `-QUANT_MAX`
    /// inside, `QUANT_MAX` outside. That is proven where `centre` is at least that far inside
    /// the box the local triangles were picked by and none of them is that near (a nearer one
    /// of the mesh would meet the box, so be local); the whole-mesh field is never built for
    /// it. `None` with a surface that near, or where the local triangles cannot tell.
    pub fn brick_far_saturated(&self, centre: P3, reach_plus_band: f64) -> Option<i16> {
        let near = self.local.nearest(centre);
        if near.is_some_and(|(d, _)| d <= reach_plus_band) {
            return None;
        }
        if self.complete {
            // Every triangle is local: the nearest one's own side.
            return Some(if near.is_some_and(|(_, signed)| signed < 0.0) { -QUANT_MAX } else { QUANT_MAX });
        }
        let (lo, hi) = &self.hull_bounds;
        let inside = (0..3).map(|k| (centre[k] - lo[k]).min(hi[k] - centre[k])).fold(f64::INFINITY, f64::min);
        if inside < reach_plus_band {
            return None;
        }
        Some(if self.classify_far_sign(centre) < 0.0 { -QUANT_MAX } else { QUANT_MAX })
    }

    /// The local triangles (those meeting the box).
    pub fn local_triangles(&self) -> usize {
        self.local.tris.len()
    }

    /// The signed distance at canonical `p` (negative inside): the distance to the nearest
    /// feature, signed by its pseudonormal. `f64::INFINITY` for a mesh with no triangle.
    pub fn signed_distance(&self, p: P3) -> f64 {
        let near = self.local.nearest(p);
        if self.complete {
            return near.map_or(f64::INFINITY, |(_, signed)| signed);
        }
        // How far `p` is inside the box: a surface nearer than that has its triangle here.
        let (lo, hi) = &self.hull_bounds;
        let inside = (0..3).map(|k| (p[k] - lo[k]).min(hi[k] - p[k])).fold(f64::INFINITY, f64::min);
        if let Some((_, signed)) = near.filter(|(d, _)| *d <= inside) {
            return signed;
        }
        self.whole.get_or_init(|| TriField::of(&self.all, None)).nearest(p).map_or(f64::INFINITY, |(_, signed)| signed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegenTier {
    /// The island moved with its face; no brick was sampled anew.
    Tier1Rigid,
    /// The base changed under the island: its dirty bricks were transferred; a replay may follow.
    Tier2Transfer,
    /// The face was split or is gone: the island holds its last pose and asks to be re-anchored.
    HeldNeedsReanchor,
}

/// What a partial replay redoes: the canonical bricks it resets, and the strokes that reach them.
#[derive(Clone, Debug)]
pub struct Tier3ReplayPlan {
    pub replay_bricks: BTreeSet<Coord>,
    /// The applied strokes, in log order, with a capsule that reads or writes a replay brick.
    pub stroke_indices: Vec<usize>,
    /// Their capsules that do.
    pub segment_count: usize,
}

#[derive(Clone, Debug)]
pub struct RegenOutcome {
    pub tier: RegenTier,
    pub island: ClayIsland,
    pub cell_hashes: CellTriHash,
    /// The bricks whose field the transfer changed (none on Tier 1).
    pub dirty_sdf_bricks: Vec<Coord>,
    /// The bricks whose colour it took away (none on Tier 1).
    pub dirty_color_bricks: Vec<Coord>,
    /// The replay that refines the transfer, when a stroke reaches a changed brick.
    pub tier3_plan: Option<Tier3ReplayPlan>,
    pub elapsed_ms: f64,
}

/// What maps stroke `stroke`'s points into `island`'s canonical frame (`None`: nothing). A
/// stroke anchored like the island is canonical already; one drawn on the same face after it
/// moved maps from that pose back to the bake's; one in the part's own frame maps from where
/// the part is now.
fn stroke_to_canonical(island: &ClayIsland, strokes: &Strokes, anchor_id: u32) -> Option<Rigid> {
    let ClayAnchor::RigidFaceFrame { feature, role, bake_pose, .. } = &island.anchor else { return None };
    match strokes.anchor(anchor_id) {
        None => (!island.is_identity_transport).then_some(island.to_canonical),
        Some(record) if record.feature == *feature && record.role == *role && !record.bake_pose.approx_eq(bake_pose, 1e-9) => Some(record.bake_pose.delta_to(bake_pose)),
        Some(_) => None,
    }
}

/// Stroke `i`'s points and gesture plane in `island`'s canonical frame.
pub fn stroke_in_canonical(island: &ClayIsland, strokes: &Strokes, i: usize) -> (Vec<P3>, Option<(P3, P3)>) {
    let stroke = strokes.stroke(i);
    let plane = stroke.gesture_plane.map(|(p, n)| (p.map(f64::from), n.map(f64::from)));
    match stroke_to_canonical(island, strokes, stroke.anchor_id) {
        None => (strokes.stroke_points(i).to_vec(), plane),
        Some(m) => (strokes.stroke_points(i).iter().map(|p| apply_rigid(&m, *p)).collect(), plane.map(|(p, n)| (apply_rigid(&m, p), apply_rigid_dir(&m, n)))),
    }
}

/// The island of a log baked cold over part-local `base`: every applied stroke in order, in
/// the canonical frame of `anchor` (`None`: the part's own, as [`ClayIsland::from_strokes`]).
/// An anchor whose face has moved since (`current_pose`) bakes on the base as it is now, seen
/// from the bake's frame.
pub fn bake_island(pitch: f32, strokes: &Strokes, anchor: Option<(&StrokeAnchorRecord, RigidPose, AnchorStatus)>, base: &dyn Fn(P3) -> f64) -> ClayIsland {
    let mut island = ClayIsland::new(pitch);
    if let Some((record, current_pose, status)) = anchor {
        island.set_anchor(ClayAnchor::RigidFaceFrame { feature: record.feature.clone(), role: record.role.clone(), bake_pose: record.bake_pose, current_pose }, status);
    }
    let from = island.from_canonical;
    let moved = !island.is_identity_transport;
    let canonical_base = |p: P3| if moved { base(apply_rigid(&from, p)) } else { base(p) };
    for (i, stroke) in strokes.applied() {
        let (points, plane) = stroke_in_canonical(&island, strokes, i);
        island.apply_stroke_in(stroke, &points, plane, &canonical_base);
    }
    island
}

fn scale(pitch: f32) -> f64 {
    f64::from(pitch) / UNITS
}

/// One brick's 512 values as the entry that holds them: saturated all through, no data.
fn entry_of(sdf: [i16; 512], rev: u64) -> ClayBrickEntry {
    if sdf.iter().all(|&q| q == -QUANT_MAX) {
        ClayBrickEntry::Absent(AbsentBrick::SolidInterior)
    } else if sdf.iter().all(|&q| q == QUANT_MAX) {
        ClayBrickEntry::Absent(AbsentBrick::EmptyExterior)
    } else {
        ClayBrickEntry::Data(Arc::new(ClayBrick { sdf, max_grad: 1.0, rev }))
    }
}

fn same_voxels(a: Option<&ClayBrickEntry>, b: Option<&ClayBrickEntry>) -> bool {
    match (a, b) {
        (Some(ClayBrickEntry::Data(x)), Some(ClayBrickEntry::Data(y))) => Arc::ptr_eq(x, y) || x.sdf == y.sdf,
        (Some(ClayBrickEntry::Absent(x)), Some(ClayBrickEntry::Absent(y))) => x == y,
        (None, None) => true,
        _ => false,
    }
}

/// The new base at brick `b`'s voxels, quantized as a bake samples it; `None` for a brick
/// wholly past the band on one side (its saturated value instead).
fn base_brick(local: &LocalBaseField, b: Coord, h: f64) -> Result<Box<[i16; 512]>, i16> {
    base_brick_by(local, b, h, true)
}

/// [`base_brick`], reading a flat wall's plane (`planes`) or every voxel's own distance.
fn base_brick_by(local: &LocalBaseField, b: Coord, h: f64, planes: bool) -> Result<Box<[i16; 512]>, i16> {
    let band = f64::from(BAND_HALF_CELLS) * h;
    let centre = b.map(|c| (f64::from(c * 8) + 3.5) * h);
    let reach = 3.5 * 3f64.sqrt() * h;
    // Deep inside or far outside: one side all through, without the whole mesh's field.
    if let Some(q) = local.brick_far_saturated(centre, reach + band) {
        return Err(q);
    }
    let c = local.signed_distance(centre);
    if c - reach > band {
        return Err(QUANT_MAX);
    }
    if c + reach < -band {
        return Err(-QUANT_MAX);
    }
    let mut out = Box::new([0i16; 512]);
    let saturate = |d: f64| {
        if d < -band {
            -QUANT_MAX
        } else if d > band {
            QUANT_MAX
        } else {
            quantize(d, h)
        }
    };
    // A brick over one flat wall (however it is cut into triangles) reads the wall's plane.
    if let Some((n, o)) = planes.then(|| local.plane_through(b.map(|c| f64::from(c * 8) * h), b.map(|c| f64::from(c * 8 + 7) * h))).flatten() {
        for (i, q) in out.iter_mut().enumerate() {
            *q = saturate(dot(n, voxel_at(b, i).map(|c| f64::from(c) * h)) - o);
        }
        return Ok(out);
    }
    // By eighths: one read at an eighth's centre settles its 64 voxels when it lies past the
    // band by more than its half diagonal (a unit-slope field cannot come back in that far).
    let sub_reach = 1.5 * 3f64.sqrt() * h;
    for sub in 0..8usize {
        let first = [sub & 1, (sub >> 1) & 1, sub >> 2].map(|s| 4 * s);
        let at: P3 = std::array::from_fn(|k| (f64::from(b[k] * 8) + first[k] as f64 + 1.5) * h);
        let c = local.signed_distance(at);
        let settled = if c - sub_reach > band {
            Some(QUANT_MAX)
        } else if c + sub_reach < -band {
            Some(-QUANT_MAX)
        } else {
            None
        };
        for z in first[2]..first[2] + 4 {
            for y in first[1]..first[1] + 4 {
                for x in first[0]..first[0] + 4 {
                    let i = x + 8 * y + 64 * z;
                    out[i] = settled.unwrap_or_else(|| saturate(local.signed_distance(voxel_at(b, i).map(|c| f64::from(c) * h))));
                }
            }
        }
    }
    Ok(out)
}

/// The canonical box of an island's coloured and finished bricks (a cell before them: what
/// [`ClayIsland::sample_color_canonical`] reaches); none for an island with neither.
pub fn color_local_bounds(island: &ClayIsland) -> Option<(P3, P3)> {
    let h = f64::from(island.pitch);
    let mut out: Option<(P3, P3)> = None;
    for (b, _) in island.colors.iter().chain(island.finishes.iter()) {
        let lo = b.map(|c| f64::from(8 * c - 1) * h);
        let hi = b.map(|c| f64::from(8 * c + 8) * h);
        out = Some(match out {
            None => (lo, hi),
            Some((a, z)) => (std::array::from_fn(|k| a[k].min(lo[k])), std::array::from_fn(|k| z[k].max(hi[k]))),
        });
    }
    out
}

/// The canonical box a regeneration looks at the body in: the island's bricks and its
/// coloured bricks together (a log that only sprays has colour and no brick). The cell hashes
/// kept with an island are built over this box grown by the band.
pub fn regen_bounds(island: &ClayIsland) -> Option<(P3, P3)> {
    match (island.local_bounds, color_local_bounds(island)) {
        (Some((a, z)), Some((lo, hi))) => Some((std::array::from_fn(|k| a[k].min(lo[k])), std::array::from_fn(|k| z[k].max(hi[k])))),
        (bricks, colors) => bricks.or(colors),
    }
}

/// Whether `entry` is `q` all through.
fn saturated_as(entry: &ClayBrickEntry, q: i16) -> bool {
    match entry {
        ClayBrickEntry::Absent(AbsentBrick::SolidInterior) => q == -QUANT_MAX,
        ClayBrickEntry::Absent(AbsentBrick::EmptyExterior) => q == QUANT_MAX,
        ClayBrickEntry::Data(d) => d.sdf.iter().all(|&v| v == q),
        // A brick with no base of its own reads the body's: nothing of it can be stale.
        ClayBrickEntry::Absent(_) => true,
    }
}

/// The dirty cells that hold a triangle, for asking whether any is near a brick: a grid over
/// their box (one byte a cell), or the hashes themselves where that box is too large.
struct CellOccupancy<'a> {
    cells: &'a HashMap<Coord, u64>,
    lo: Coord,
    size: [usize; 3],
    grid: Vec<bool>,
}

impl<'a> CellOccupancy<'a> {
    fn of(cells: &'a HashMap<Coord, u64>) -> Self {
        let (mut lo, mut hi) = ([i32::MAX; 3], [i32::MIN; 3]);
        for c in cells.keys() {
            for k in 0..3 {
                lo[k] = lo[k].min(c[k]);
                hi[k] = hi[k].max(c[k]);
            }
        }
        let size: [usize; 3] = std::array::from_fn(|k| if cells.is_empty() { 0 } else { (i64::from(hi[k]) - i64::from(lo[k]) + 1) as usize });
        let volume = size.iter().try_fold(1usize, |v, s| v.checked_mul(*s)).filter(|v| *v <= 1 << 24);
        let mut grid = Vec::new();
        if let Some(volume) = volume {
            grid.resize(volume, false);
            for c in cells.keys() {
                let at: [usize; 3] = std::array::from_fn(|k| (c[k] - lo[k]) as usize);
                grid[at[0] + size[0] * (at[1] + size[1] * at[2])] = true;
            }
        }
        CellOccupancy { cells, lo, size, grid }
    }

    /// Whether any cell of the box `lo..=hi` holds a triangle.
    fn any_in(&self, lo: Coord, hi: Coord) -> bool {
        if self.cells.is_empty() {
            return false;
        }
        if self.grid.is_empty() {
            return box_coords(lo, hi).any(|c| self.cells.contains_key(&c));
        }
        let from: [i64; 3] = std::array::from_fn(|k| (i64::from(lo[k]) - i64::from(self.lo[k])).max(0));
        let to: [i64; 3] = std::array::from_fn(|k| (i64::from(hi[k]) - i64::from(self.lo[k])).min(self.size[k] as i64 - 1));
        (from[2]..=to[2]).any(|z| (from[1]..=to[1]).any(|y| (from[0]..=to[0]).any(|x| self.grid[x as usize + self.size[0] * (y as usize + self.size[1] * z as usize)])))
    }
}

/// How far past its bricks a local base is read: a brick (a redistance reads the halo), the
/// band, and two cells (a normal's taps).
fn base_margin(h: f64) -> f64 {
    (8.0 + f64::from(BAND_HALF_CELLS) + 2.0) * h
}

/// The island after the body under it was regenerated as `new_mesh`: moved with its face
/// (Tier 1) and, where the base changed under it, transferred (Tier 2). `resolved_pose` is the
/// anchor face's frame on the new body and `status` what resolving it found; an island that
/// needs re-anchoring is held as it is.
///
/// Tier 1 costs O(triangles) box tests and the hashes near the island; when a cell's hash
/// moved (the same flat wall cut into other triangles), also the island's bricks in those
/// cells, 512 distance reads each, and one nearest-triangle read for each of its other
/// bricks. Tier 2 adds a redistance of the changed bricks.
///
/// A brick outside the changed cells is farther than the band from every changed triangle,
/// so no new surface reaches a voxel of it: its base can only have changed side as a whole
/// (the inside of a wide hole, clay in the open taken in by a growing body). Those bricks are
/// found by which side they are on now ([`LocalBaseField::brick_far_saturated`]). With no
/// changed cell at all only a brick with no triangle in its cells or the cells round them can
/// have done so; an island with one costs a tree over the whole mesh
/// ([`LocalBaseField::classify_far_sign`]), one with none nothing.
pub fn regenerate_tiers_1_2(
    old_island: &ClayIsland,
    old_cell_hashes: Option<&CellTriHash>,
    new_mesh: &TriMesh,
    resolved_pose: Option<RigidPose>,
    status: AnchorStatus,
    strokes: &Strokes,
) -> RegenOutcome {
    let started = std::time::Instant::now();
    let outcome = |tier, island, cell_hashes, dirty_sdf_bricks, dirty_color_bricks, tier3_plan| RegenOutcome {
        tier,
        island,
        cell_hashes,
        dirty_sdf_bricks,
        dirty_color_bricks,
        tier3_plan,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    };
    let (bake_pose, held) = match &old_island.anchor {
        ClayAnchor::RigidFaceFrame { bake_pose, current_pose, .. } => (Some(*bake_pose), Some(*current_pose)),
        ClayAnchor::PartLocal => (None, None),
    };
    let mut island = old_island.clone();
    if matches!(status, AnchorStatus::NeedsReanchor { .. }) {
        island.set_anchor_pose(held.unwrap_or(RigidPose::IDENTITY), status);
        return outcome(RegenTier::HeldNeedsReanchor, island, old_cell_hashes.cloned().unwrap_or_default(), Vec::new(), Vec::new(), None);
    }
    let next_pose = bake_pose.and(resolved_pose.or(held));
    island.set_anchor_pose(next_pose.unwrap_or(RigidPose::IDENTITY), AnchorStatus::Bound);
    let to_canonical = island.to_canonical;
    let h = f64::from(old_island.pitch);
    let band = f64::from(BAND_HALF_CELLS) * h;
    let Some(roi_bounds) = regen_bounds(old_island) else {
        // Neither a brick nor a colour: nothing to carry.
        return outcome(RegenTier::Tier1Rigid, island, CellTriHash::default(), Vec::new(), Vec::new(), None);
    };
    let roi = grow_box(roi_bounds, band);
    let new_hashes = CellTriHash::build(new_mesh, &to_canonical, Some(roi));
    let grow_cells = ((band / DIRTY_CELL_MM).ceil() as i32).max(1);
    let dirty_cells: Option<BTreeSet<Coord>> = old_cell_hashes.map(|old| old.diff_cells(&new_hashes, grow_cells));
    let clean = dirty_cells.as_ref().is_some_and(|cells| cells.is_empty());
    let brick_cells = |b: Coord| (b.map(|c| (f64::from(c * 8) * h / DIRTY_CELL_MM).floor() as i32), b.map(|c| (f64::from(c * 8 + 7) * h / DIRTY_CELL_MM).floor() as i32));
    let centre_of = |b: Coord| -> P3 { b.map(|c| (f64::from(c * 8) + 3.5) * h) };
    let base_of = |b: Coord| old_island.base_at_bake.get(b).or_else(|| old_island.bricks.get(b));
    // Each brick's new base, where any voxel of it moved.
    let mut moved: Vec<(Coord, Result<Box<[i16; 512]>, i16>)> = Vec::new();
    let mut transfer = false;
    if clean {
        // No triangle near the island changed. A brick with none near it at all may still be
        // on the other side of a surface that changed farther off.
        let occupied = CellOccupancy::of(&new_hashes.cells);
        let isolated: Vec<Coord> = old_island
            .bricks
            .iter()
            .map(|(b, _)| b)
            .filter(|b| {
                let (lo, hi) = brick_cells(*b);
                !occupied.any_in(lo.map(|v| v - grow_cells), hi.map(|v| v + grow_cells))
            })
            .collect();
        if isolated.is_empty() {
            return outcome(RegenTier::Tier1Rigid, island, new_hashes, Vec::new(), Vec::new(), None);
        }
        // Only sides are asked: no triangle need be local.
        let sides = LocalBaseField::build(new_mesh, &to_canonical, ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]));
        for b in isolated {
            let q = if sides.classify_far_sign(centre_of(b)) < 0.0 { -QUANT_MAX } else { QUANT_MAX };
            if base_of(b).is_some_and(|was| !saturated_as(was, q)) {
                transfer = true;
                moved.push((b, Err(q)));
            }
        }
        if !transfer {
            return outcome(RegenTier::Tier1Rigid, island, new_hashes, Vec::new(), Vec::new(), None);
        }
    }
    // The island's bricks, and its colour's, in the cells that changed (all of them without
    // hashes to compare).
    let in_dirty = |b: Coord| {
        let Some(cells) = &dirty_cells else { return true };
        let (lo, hi) = brick_cells(b);
        box_coords(lo, hi).any(|c| cells.contains(&c))
    };
    let candidates: Vec<Coord> = old_island.bricks.iter().map(|(b, _)| b).filter(|b| in_dirty(*b)).collect();
    let colored: Vec<Coord> = old_island.colors.iter().map(|(b, _)| b).filter(|b| in_dirty(*b)).collect();
    let local = Arc::new(LocalBaseField::build(new_mesh, &to_canonical, grow_box(roi_bounds, base_margin(h))));
    let unit_mm = scale(old_island.pitch);
    let tier1_eps = BASE_EPS_MM.max(1.5 * unit_mm);
    let brick_reach = 3.5 * 3f64.sqrt() * h;
    // The new base at every candidate: each brick on its own, so across the pool's threads
    // (the caller's helping) once there are enough of them to be worth the hand-off.
    let sampled: Vec<Result<Box<[i16; 512]>, i16>> = if candidates.len() < 16 {
        candidates.iter().map(|b| base_brick(&local, *b, h)).collect()
    } else {
        let field = local.clone();
        makepad_csg_math::thread_pool::parallel_map(&candidates, move |bricks: &[Coord]| bricks.iter().map(|b| base_brick(&field, *b, h)).collect())
    };
    for (&b, now) in candidates.iter().zip(sampled) {
        let Some(base_was) = base_of(b) else { continue };
        let mut worst = 0i32;
        for i in 0..512 {
            let Some(was) = base_was.voxel(i) else { continue };
            let new = now.as_ref().map_or_else(|q| *q, |v| v[i]);
            worst = worst.max((i32::from(new) - i32::from(was)).abs());
        }
        if f64::from(worst) * unit_mm > BASE_EPS_MM {
            transfer |= f64::from(worst) * unit_mm > tier1_eps;
            moved.push((b, now));
        }
    }
    if !clean {
        // The bricks outside the changed cells: one that is all on one side now, and was not
        // all on that side, changed side whole.
        for (b, _) in old_island.bricks.iter() {
            if in_dirty(b) {
                continue;
            }
            let Some(q) = local.brick_far_saturated(centre_of(b), brick_reach + band) else { continue };
            if base_of(b).is_some_and(|was| !saturated_as(was, q)) {
                transfer = true;
                moved.push((b, Err(q)));
            }
        }
    }
    // Colour on bricks the island never sampled lies on the base itself: a base that left it.
    let mut stranded: Vec<(Coord, Box<[i16; 512]>)> = Vec::new();
    for &b in &colored {
        if old_island.bricks.get(b).is_some() {
            continue;
        }
        let now = match base_brick(&local, b, h) {
            Ok(v) => v,
            Err(q) => Box::new([q; 512]),
        };
        let texels = old_island.colors.get(b).unwrap();
        if (0..512).any(|i| texels.voxel(i)[3] != 0 && f64::from(now[i]) * unit_mm > 2.5 * h) {
            transfer = true;
            stranded.push((b, now));
        }
    }
    if !clean {
        // The same outside the changed cells: colour wholly in the open, farther from every
        // surface than colour is kept.
        for (b, texels) in old_island.colors.iter() {
            if old_island.bricks.get(b).is_some() || in_dirty(b) || !(0..512).any(|i| texels.voxel(i)[3] != 0) {
                continue;
            }
            if local.brick_far_saturated(centre_of(b), brick_reach + 2.5 * h) == Some(QUANT_MAX) {
                transfer = true;
                stranded.push((b, Box::new([QUANT_MAX; 512])));
            }
        }
    }
    if !transfer {
        return outcome(RegenTier::Tier1Rigid, island, new_hashes, Vec::new(), Vec::new(), None);
    }

    // Tier 2. With `b` the old base, `f` the sculpted field and `n` the new base (negative
    // inside), the clay added is `max(f, -b)` and the clay carved `max(b, -f)`; the new field is
    // the new base with the first united and the second cut away:
    // `max(min(n, max(f, -b)), -max(b, -f))`. Its sign is exact: a hole through untouched
    // solid opens, a boss in untouched air appears, a bump or a groove keeps its side.
    // A voxel holds at most one of the two, so only that one is applied: where no dab moved
    // the field it is the new base itself, where clay was added `min(n, max(f, -b))` and where
    // it was carved `max(n, -max(b, -f))`. The sign is the full expression's in every case,
    // and no term that stands for nothing (the old surface, where `b` is 0) shortens a distance.
    let rev = island.revision + 1;
    let mut written: Vec<Coord> = Vec::new();
    // The bricks where the new base met sculpted clay: only there can the result be off a
    // distance (the new base alone is one), so only they are redistanced.
    let mut seamed: Vec<Coord> = Vec::new();
    for (b, now) in &moved {
        let field_was = old_island.bricks.get(*b).unwrap();
        let base_was = old_island.base_at_bake.get(*b).unwrap_or(field_was);
        let (mut sdf, mut base) = ([0i16; 512], [0i16; 512]);
        let mut seam = false;
        for i in 0..512 {
            let (qf, qb) = (field_was.voxel(i).unwrap_or(QUANT_MAX), base_was.voxel(i).unwrap_or(QUANT_MAX));
            let qn = now.as_ref().map_or_else(|q| *q, |v| v[i]);
            if f64::from((i32::from(qn) - i32::from(qb)).abs()) * unit_mm <= BASE_EPS_MM {
                (sdf[i], base[i]) = (qf, qb);
                continue;
            }
            let (f, was, new) = (f64::from(qf) * unit_mm, f64::from(qb) * unit_mm, f64::from(qn) * unit_mm);
            let d = match i32::from(qf) - i32::from(qb) {
                -1..=1 => new,
                i32::MIN..=-2 => {
                    seam = true;
                    new.min(f.max(-was))
                }
                _ => {
                    seam = true;
                    new.max(-(was.max(-f)))
                }
            };
            (sdf[i], base[i]) = (quantize(d, h), qn);
        }
        let next = entry_of(sdf, rev);
        if !same_voxels(Some(&next), Some(field_was)) {
            written.push(*b);
            if seam {
                seamed.push(*b);
            }
            island.put_base_and_sdf(*b, entry_of(base, rev), next);
        } else {
            island.put_base_and_sdf(*b, entry_of(base, rev), field_was.clone());
        }
    }
    let base = |p: P3| local.signed_distance(p);
    island.redistance_bricks(&seamed, &base);
    // The redistance also moved the data bricks round them.
    let mut dirty_sdf: BTreeSet<Coord> = written.iter().copied().collect();
    for &b in &seamed {
        dirty_sdf.extend(box_coords(b.map(|v| v - 1), b.map(|v| v + 1)).filter(|c| !same_voxels(island.bricks.get(*c), old_island.bricks.get(*c))));
    }
    // Colour the new surface left behind in the open (a hole's inside) goes; the rest stays.
    // The finish goes with it.
    let mut dirty_color = Vec::new();
    let (color_rev, finish_rev) = (island.color_revision + 1, island.finish_revision + 1);
    let (mut color_pruned, mut finish_pruned) = (false, false);
    let far = |q: i16| f64::from(q) * unit_mm > 2.5 * h;
    let mut prune = |island: &mut ClayIsland, b: Coord, field: &dyn Fn(usize) -> i16| {
        for finish in [false, true] {
            let Some(entry) = (if finish { island.finishes.get(b) } else { island.colors.get(b) }) else { continue };
            if !(0..512).any(|i| entry.voxel(i)[3] != 0 && far(field(i))) {
                continue;
            }
            let mut rgba = entry.texels();
            for (i, c) in rgba.iter_mut().enumerate() {
                if c[3] != 0 && far(field(i)) {
                    *c = [0; 4];
                }
            }
            if finish {
                island.put_finish(b, rgba, finish_rev);
                finish_pruned = true;
            } else {
                island.put_color(b, rgba, color_rev);
                color_pruned = true;
            }
            if dirty_color.last() != Some(&b) {
                dirty_color.push(b);
            }
        }
    };
    for &b in &dirty_sdf {
        let Some(entry) = island.bricks.get(b).cloned() else { continue };
        prune(&mut island, b, &|i| entry.voxel(i).unwrap_or(0));
    }
    for (b, now) in &stranded {
        prune(&mut island, *b, &|i| now[i]);
    }
    if color_pruned {
        island.color_revision = color_rev;
    }
    if finish_pruned {
        island.finish_revision = finish_rev;
    }
    let dirty_sdf: Vec<Coord> = dirty_sdf.into_iter().collect();
    let tier3_plan = build_tier3_plan(&island, strokes, &dirty_sdf);
    outcome(RegenTier::Tier2Transfer, island, new_hashes, dirty_sdf, dirty_color, tier3_plan)
}

/// Whether any brick of the box is in `set`.
fn box_meets(lo: Coord, hi: Coord, set: &BTreeSet<Coord>) -> bool {
    let cells = (0..3).map(|k| f64::from(hi[k] - lo[k] + 1).max(0.0)).product::<f64>();
    if cells <= set.len() as f64 {
        box_coords(lo, hi).any(|c| set.contains(&c))
    } else {
        set.iter().any(|c| (0..3).all(|k| lo[k] <= c[k] && c[k] <= hi[k]))
    }
}

/// How far from its capsule a dab samples bricks ([`ClayIsland::apply_dab_full`]'s own box).
fn dab_extent(op: ClayBrushOp, radius: f64, strength: f64, h: f64) -> f64 {
    let band = f64::from(BAND_HALF_CELLS) * h;
    match op {
        ClayBrushOp::Spraypaint => radius,
        ClayBrushOp::ClayAdd | ClayBrushOp::ClayCarve => (radius * (0.35 + 0.65 * strength.clamp(0.05, 1.0)) + radius * 0.45 + band).max(radius + band),
        _ => radius + band,
    }
}

/// The capsules of a stroke's canonical points.
fn capsules(points: &[P3]) -> Vec<(P3, P3)> {
    match points {
        [] => Vec::new(),
        [p] => vec![(*p, *p)],
        _ => points.windows(2).map(|w| (w[0], w[1])).collect(),
    }
}

/// The bricks a capsule's dab writes: its box grown by the dab's extent and a brick.
fn write_box(a: P3, b: P3, extent: f64, h: f64) -> (Coord, Coord) {
    (
        std::array::from_fn(|k| ((a[k].min(b[k]) - extent) / (8.0 * h)).floor() as i32 - 1),
        std::array::from_fn(|k| ((a[k].max(b[k]) + extent) / (8.0 * h)).floor() as i32 + 1),
    )
}

/// The most bricks a smooth's reach may grow a partial replay to: past it the plan stands as it
/// is (a chain of smooths across the whole island is then replayed in part, as before any of
/// it grew; the next cold bake is exact).
pub const MAX_TIER3_REPLAY_BRICKS: usize = 4096;

/// The replay that follows a transfer: the changed bricks and the island's bricks two round
/// them (so each stroke's redistance has a brick of its own halo round every changed brick,
/// free to move), and every applied stroke with a capsule whose write box, or that box
/// and a brick (a smooth's stencil, a spray's rays), meets them; a smooth or a grab (each
/// reads the field round what it writes) that does also takes in the island's bricks round
/// where it writes, up to [`MAX_TIER3_REPLAY_BRICKS`]. `None`
/// when no stroke reaches a changed brick: the transfer is final. O(strokes' capsules) box
/// tests for each pass that grew the set.
pub fn build_tier3_plan(island: &ClayIsland, strokes: &Strokes, dirty_sdf_bricks: &[Coord]) -> Option<Tier3ReplayPlan> {
    if dirty_sdf_bricks.is_empty() {
        return None;
    }
    let h = f64::from(island.pitch);
    let mut replay: BTreeSet<Coord> = BTreeSet::new();
    for &b in dirty_sdf_bricks {
        replay.extend(box_coords(b.map(|v| v - 2), b.map(|v| v + 2)).filter(|c| *c == b || island.bricks.get(*c).is_some()));
    }
    let boxes: Vec<(usize, bool, Vec<(Coord, Coord)>)> = strokes
        .applied()
        .filter_map(|(i, stroke)| {
            let op = stroke_op_to_clay(stroke.op)?;
            let extent = dab_extent(op, stroke.radius, stroke.strength, h);
            let (points, _) = stroke_in_canonical(island, strokes, i);
            Some((i, matches!(stroke.op, StrokeOp::Smooth | StrokeOp::Grab), capsules(&points).into_iter().map(|(a, b)| write_box(a, b, extent, h)).collect()))
        })
        .collect();
    loop {
        let (mut stroke_indices, mut segment_count, mut grown) = (Vec::new(), 0, Vec::new());
        for (i, smooth, segments) in &boxes {
            let mut reached = false;
            for &(lo, hi) in segments {
                if !box_meets(lo.map(|v| v - 1), hi.map(|v| v + 1), &replay) {
                    continue;
                }
                reached = true;
                segment_count += 1;
                if *smooth {
                    for c in box_coords(lo, hi).filter(|c| replay.contains(c)) {
                        grown.extend(box_coords(c.map(|v| v - 1), c.map(|v| v + 1)).filter(|n| !replay.contains(n) && island.bricks.get(*n).is_some()));
                    }
                }
            }
            if reached {
                stroke_indices.push(*i);
            }
        }
        if grown.is_empty() || replay.len() >= MAX_TIER3_REPLAY_BRICKS {
            return (!stroke_indices.is_empty()).then_some(Tier3ReplayPlan { replay_bricks: replay, stroke_indices, segment_count });
        }
        let room = MAX_TIER3_REPLAY_BRICKS - replay.len();
        grown.sort_unstable();
        grown.dedup();
        replay.extend(grown.into_iter().take(room));
    }
}

/// The transferred island with `plan`'s bricks replayed on the new base: each reset to its
/// base (the transfer's new one) with its colour gone, then the plan's strokes in log order,
/// written in those bricks alone and redistanced after each stroke as a cold replay does. A
/// smooth reads the field before its dab, the plan's rim included; a flatten and a spray use
/// their stored gesture plane. Returns the island and the bricks whose field and whose colour
/// differ from `tier2_island`'s, or `None` once `cancelled` says so (polled before each stroke;
/// `tier2_island` is never written).
///
/// Cost: the plan's bricks times the capsules that reach them, whatever else the log holds.
pub fn execute_tier3_partial_replay(
    tier2_island: &ClayIsland,
    new_base: &LocalBaseField,
    strokes: &Strokes,
    plan: &Tier3ReplayPlan,
    cancelled: &dyn Fn() -> bool,
) -> Option<(ClayIsland, Vec<Coord>, Vec<Coord>)> {
    if cancelled() {
        return None;
    }
    let mut island = tier2_island.clone();
    let h = f64::from(island.pitch);
    let base = |p: P3| new_base.signed_distance(p);
    for &b in &plan.replay_bricks {
        if let Some(reset) = tier2_island.base_at_bake.get(b).or_else(|| tier2_island.bricks.get(b)) {
            island.remove_brick_for_replay(b, reset.clone());
        }
    }
    for &si in &plan.stroke_indices {
        if cancelled() {
            return None;
        }
        let stroke = strokes.stroke(si);
        let Some(op) = stroke_op_to_clay(stroke.op) else { continue };
        let (points, plane) = stroke_in_canonical(tier2_island, strokes, si);
        let extent = dab_extent(op, stroke.radius, stroke.strength, h);
        // A surface follow lifts the surface its gesture began on.
        let start = (op == ClayBrushOp::SurfaceFollow).then(|| island.clone());
        let mut dirty = BTreeSet::new();
        for (a, b) in capsules(&points) {
            let (lo, hi) = write_box(a, b, extent, h);
            if !box_meets(lo.map(|v| v - 1), hi.map(|v| v + 1), &plan.replay_bricks) {
                continue;
            }
            let dab = ClayDab { op, a, b, radius: stroke.radius, strength: stroke.strength, plane, color: stroke.rgba, finish: stroke.finish };
            dirty.extend(island.apply_dab_masked_with_start(&dab, &base, &plan.replay_bricks, start.as_ref()).sdf);
        }
        if !dirty.is_empty() {
            let dirty: Vec<Coord> = dirty.into_iter().collect();
            island.redistance_bricks_masked(&dirty, &base, &plan.replay_bricks);
        }
    }
    let dirty_sdf = plan.replay_bricks.iter().copied().filter(|b| !same_voxels(island.bricks.get(*b), tier2_island.bricks.get(*b))).collect();
    let dirty_color = plan.replay_bricks.iter().copied().filter(|b| island.colors.get(*b) != tier2_island.colors.get(*b) || island.finishes.get(*b) != tier2_island.finishes.get(*b)).collect();
    Some((island, dirty_sdf, dirty_color))
}

/// The brick holding canonical point `p`.
pub fn brick_of_point(p: P3, pitch: f32) -> Coord {
    brick_at(p.map(|c| (c / f64::from(pitch)).floor() as i32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clay::{AnchorFace, AnchorFeature, AnchorRole, ClayColorEntry, DEFAULT_PITCH_MM};
    use crate::strokes::Swatch;
    use makepad_csg_math::Vec3d;

    const HALF: [f64; 2] = [15.0, 10.0];

    fn mesh(vertices: Vec<P3>, triangles: Vec<[u32; 3]>) -> TriMesh {
        let mut m = TriMesh::new();
        m.vertices = vertices.into_iter().map(|p| Vec3d::new(p[0], p[1], p[2])).collect();
        m.triangles = triangles;
        m
    }

    /// A box `x0..x1` by 30 by 20 about the x axis, its +x face plain (two triangles), raised
    /// as a pad (`pad`: its half width and its height) or drilled along x (`hole`: its radius).
    fn body(x0: f64, x1: f64, pad: Option<(f64, f64)>, hole: Option<f64>) -> TriMesh {
        let [hy, hz] = HALF;
        let mut v: Vec<P3> = Vec::new();
        let mut t: Vec<[u32; 3]> = Vec::new();
        let rect = |x: f64, y: f64, z: f64| [[x, -y, -z], [x, y, -z], [x, y, z], [x, -y, z]];
        // The outer corners: 0..4 at x1 (counter-clockwise seen from +x), 4..8 at x0.
        v.extend(rect(x1, hy, hz));
        v.extend(rect(x0, hy, hz));
        let quad = |t: &mut Vec<[u32; 3]>, a: u32, b: u32, c: u32, d: u32| t.extend([[a, b, c], [a, c, d]]);
        for k in 0..4u32 {
            // The four sides, outward: from an edge of the +x face back to x0.
            let n = (k + 1) % 4;
            quad(&mut t, k, k + 4, n + 4, n);
        }
        match (pad, hole) {
            (Some((half, height)), _) => {
                let at = v.len() as u32;
                v.extend(rect(x1, half, half));
                v.extend(rect(x1 + height, half, half));
                for k in 0..4u32 {
                    let n = (k + 1) % 4;
                    // The face round the pad, the pad's wall, then its top.
                    quad(&mut t, k, n, at + n, at + k);
                    quad(&mut t, at + k, at + n, at + 4 + n, at + 4 + k);
                }
                quad(&mut t, at + 4, at + 5, at + 6, at + 7);
                quad(&mut t, 4, 7, 6, 5);
            }
            (None, Some(radius)) => {
                // Rays to the rectangle: the four corners among them, so its outline is exact.
                let mut angles: Vec<f64> = (0..32).map(|i| f64::from(i) * std::f64::consts::TAU / 32.0).collect();
                let corner = (hz / hy).atan();
                angles.extend([corner, std::f64::consts::PI - corner, std::f64::consts::PI + corner, std::f64::consts::TAU - corner]);
                angles.sort_by(f64::total_cmp);
                let n = angles.len() as u32;
                let at = v.len() as u32;
                for x in [x1, x0] {
                    for a in &angles {
                        let (s, c) = a.sin_cos();
                        let reach = (hy / c.abs()).min(hz / s.abs());
                        v.push([x, c * radius, s * radius]);
                        v.push([x, c * reach, s * reach]);
                    }
                }
                for i in 0..n {
                    let j = (i + 1) % n;
                    let (ci, ri, cj, rj) = (at + 2 * i, at + 2 * i + 1, at + 2 * j, at + 2 * j + 1);
                    let back = 2 * n;
                    quad(&mut t, ci, ri, rj, cj);
                    quad(&mut t, ci + back, cj + back, rj + back, ri + back);
                    // The hole's wall faces its axis.
                    t.extend([[ci, cj, cj + back], [ci, cj + back, ci + back]]);
                }
            }
            (None, None) => {
                quad(&mut t, 0, 1, 2, 3);
                quad(&mut t, 4, 7, 6, 5);
            }
        }
        mesh(v, t)
    }

    fn right_face(x: f64) -> RigidPose {
        RigidPose { origin: [x, 0.0, 0.0], u: [0.0, 1.0, 0.0], v: [0.0, 0.0, 1.0], normal: [1.0, 0.0, 0.0] }
    }

    fn record() -> StrokeAnchorRecord {
        StrokeAnchorRecord { feature: AnchorFeature { id: "box".into(), instance: 0 }, role: AnchorRole::Named(AnchorFace::Right), bake_pose: right_face(20.0) }
    }

    fn bake(strokes: &Strokes, on: &TriMesh) -> (ClayIsland, CellTriHash) {
        let field = LocalBaseField::whole(on);
        let island = bake_island(DEFAULT_PITCH_MM, strokes, Some((&record(), right_face(20.0), AnchorStatus::Bound)), &|p| field.signed_distance(p));
        let band = f64::from(BAND_HALF_CELLS * DEFAULT_PITCH_MM);
        let hashes = CellTriHash::build(on, &IDENTITY_RIGID, regen_bounds(&island).map(|b| grow_box(b, band)));
        (island, hashes)
    }

    /// The box of bricks, in mm.
    fn bricks_box(bricks: impl Iterator<Item = Coord>, h: f64) -> Option<(P3, P3)> {
        let mut out: Option<(Coord, Coord)> = None;
        for b in bricks {
            out = Some(match out {
                None => (b, b),
                Some((lo, hi)) => (std::array::from_fn(|k| lo[k].min(b[k])), std::array::from_fn(|k| hi[k].max(b[k]))),
            });
        }
        out.map(|(lo, hi)| (lo.map(|c| f64::from(c * 8) * h), hi.map(|c| f64::from(c * 8 + 8) * h)))
    }

    fn data(island: &ClayIsland, b: Coord) -> Option<&Arc<ClayBrick>> {
        match island.bricks.get(b) {
            Some(ClayBrickEntry::Data(d)) => Some(d),
            _ => None,
        }
    }

    #[test]
    fn local_base_field_is_the_signed_distance_inside_and_out() {
        // The plain box against its analytic distance, the whole mesh and a local box alike.
        let plain = body(-20.0, 20.0, None, None);
        let exact = |p: P3| {
            let q = [p[0].abs() - 20.0, p[1].abs() - HALF[0], p[2].abs() - HALF[1]];
            let outside = q.map(|c| c.max(0.0));
            dot(outside, outside).sqrt() + q[0].max(q[1]).max(q[2]).min(0.0)
        };
        let whole = LocalBaseField::whole(&plain);
        let local = LocalBaseField::build(&plain, &IDENTITY_RIGID, ([18.0, -3.0, -3.0], [22.0, 3.0, 3.0]));
        assert_eq!((whole.local_triangles(), local.local_triangles()), (12, 2), "the local field holds the +x face alone");
        for p in [[20.5, 0.0, 0.0], [19.5, 1.0, -1.0], [21.0, 16.0, 11.0], [0.0, 0.0, 0.0], [20.3, 15.2, 0.0], [-25.0, 3.0, 2.0], [19.0, 14.9, 9.9], [20.0, 15.0, 10.0]] {
            assert!((whole.signed_distance(p) - exact(p)).abs() < 1e-12, "whole at {p:?}: {} against {}", whole.signed_distance(p), exact(p));
            assert!((local.signed_distance(p) - exact(p)).abs() < 1e-12, "local at {p:?}: {} against {}", local.signed_distance(p), exact(p));
        }
        // The drilled box: open along its axis, solid past the hole's wall.
        let drilled = LocalBaseField::whole(&body(-20.0, 20.0, None, Some(2.0)));
        assert!((drilled.signed_distance([0.0, 0.0, 0.0]) - 2.0).abs() < 0.02 && (drilled.signed_distance([0.0, 3.0, 0.0]) + 1.0).abs() < 0.02);
        assert!((drilled.signed_distance([20.0, 0.0, 0.0]) - 2.0).abs() < 0.02 && drilled.signed_distance([19.0, 8.0, 0.0]) < -0.99);
        // A brick's base read off a flat wall's plane is the one read voxel by voxel: on the
        // plain face, on the drilled one (cut into a ring of slivers), and never across the
        // hole's rim or a box edge, where no one plane is the surface.
        let h = f64::from(DEFAULT_PITCH_MM);
        let drilled_mesh = body(-20.0, 20.0, None, Some(2.0));
        let roi = ([16.0, -12.0, -8.0], [24.0, 12.0, 8.0]);
        let (mut planar, mut by_voxel) = (0, 0);
        for mesh in [&plain, &drilled_mesh] {
            let field = LocalBaseField::build(mesh, &IDENTITY_RIGID, roi);
            for b in box_coords([10, -6, -4], [13, 5, 3]) {
                let (fast, slow) = (base_brick_by(&field, b, h, true), base_brick_by(&field, b, h, false));
                let worst = match (&fast, &slow) {
                    (Ok(a), Ok(z)) => (0..512).map(|i| (i32::from(a[i]) - i32::from(z[i])).abs()).max().unwrap(),
                    (a, z) => i32::from(a.as_ref().err() != z.as_ref().err()) * i32::MAX,
                };
                assert!(worst <= 1, "brick {b:?}: the plane's base is {worst} units from the voxels' own");
                if field.plane_through(b.map(|c| f64::from(c * 8) * h), b.map(|c| f64::from(c * 8 + 7) * h)).is_some() {
                    planar += 1;
                } else if slow.is_ok() {
                    by_voxel += 1;
                }
            }
        }
        assert!(planar > 100 && by_voxel > 10, "{planar} bricks read a plane, {by_voxel} their voxels");
        let rim = brick_of_point([19.9, 1.9, 0.1], DEFAULT_PITCH_MM);
        let drilled_field = LocalBaseField::build(&drilled_mesh, &IDENTITY_RIGID, roi);
        assert!(drilled_field.plane_through(rim.map(|c| f64::from(c * 8) * h), rim.map(|c| f64::from(c * 8 + 7) * h)).is_none(), "a brick at the hole's rim reads no plane");
        // Order and winding start leave a cell's hash as it is; a moved vertex does not, nor
        // does a triangle turned to face the other way.
        let mut shuffled = plain.clone();
        shuffled.triangles.reverse();
        shuffled.triangles.iter_mut().for_each(|t| t.rotate_left(1));
        let hash = |m: &TriMesh| CellTriHash::build(m, &IDENTITY_RIGID, None);
        assert_eq!(hash(&plain), hash(&shuffled));
        assert!(hash(&plain).diff_cells(&hash(&shuffled), 1).is_empty());
        let wider = hash(&body(-20.0, 25.0, None, None));
        assert!(!hash(&plain).diff_cells(&wider, 0).is_empty());
        let mut flipped = plain.clone();
        flipped.triangles.iter_mut().for_each(|t| t.swap(1, 2));
        assert!(!hash(&plain).diff_cells(&hash(&flipped), 0).is_empty(), "a flipped face hashes anew");
    }

    #[test]
    fn tier1_rigid_transport_box_widen_plus_10mm_under_5ms_zero_resampling() {
        // A red bump, a blue groove and a green spray on the +x face of a 40 x 30 x 20 box.
        let mut log = Strokes::new();
        let [red, blue, green] = [[1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]].map(|rgb| log.slot_for(Swatch { rgb, filament: None }));
        let anchor = log.register_anchor(record());
        log.begin_colored(StrokeOp::ClayAdd, 1.5, 1.0, None, anchor, Some(red));
        log.extend(&[[20.0, 0.0, 0.0]]);
        log.begin_colored(StrokeOp::ClayCarve, 0.8, 1.0, None, anchor, Some(blue));
        log.extend(&[[20.0, -5.0, -3.0], [20.0, -5.0, 3.0]]);
        log.begin_anchored(StrokeOp::Spraypaint { slot: green }, 2.0, 1.0, Some(([20.0, 5.0, 0.0], [1.0, 0.0, 0.0])), anchor);
        log.extend(&[[20.0, 5.0, 0.0]]);
        let narrow = body(-20.0, 20.0, None, None);
        let (old, hashes) = bake(&log, &narrow);
        let narrow_base = LocalBaseField::whole(&narrow);
        assert!(old.sample([20.8, 0.0, 0.0], &|p| narrow_base.signed_distance(p)) < 0.0, "the bump stands on the face");
        assert!(old.sample([20.0, -5.0, 0.0], &|p| narrow_base.signed_distance(p)) > 0.0, "the groove is cut into it");
        assert!(old.sample_color([20.0, 0.0, 0.0])[3] > 200 && old.sample_color([20.0, 5.0, 0.0])[1] > 200);
        assert!(old.bricks.iter().all(|(b, _)| old.base_at_bake.get(b).is_some()) && old.base_at_bake.len() == old.bricks.len(), "every brick keeps its base");

        // The box widens to 50 mm: the face moves 5 mm out, and so does its clay.
        let wide = body(-25.0, 25.0, None, None);
        let wide_base = LocalBaseField::whole(&wide);
        let mut best = f64::INFINITY;
        let mut out = None;
        for _ in 0..5 {
            let o = regenerate_tiers_1_2(&old, Some(&hashes), &wide, Some(right_face(25.0)), AnchorStatus::Bound, &log);
            best = best.min(o.elapsed_ms);
            out = Some(o);
        }
        let out = out.unwrap();
        eprintln!("clay regen tier 1: {best:.4} ms (best of 5), {} bricks, {} colour bricks", old.bricks.len(), old.colors.len());
        assert_eq!(out.tier, RegenTier::Tier1Rigid);
        assert!(out.dirty_sdf_bricks.is_empty() && out.dirty_color_bricks.is_empty() && out.tier3_plan.is_none());
        let island = &out.island;
        // Not one brick, base or colour was sampled anew: the same allocations.
        assert_eq!((island.bricks.len(), island.bricks.signature(), island.colors.signature()), (old.bricks.len(), old.bricks.signature(), old.colors.signature()));
        for (b, entry) in old.bricks.iter() {
            match (entry, island.bricks.get(b), old.base_at_bake.get(b), island.base_at_bake.get(b)) {
                (ClayBrickEntry::Data(a), Some(ClayBrickEntry::Data(z)), Some(base_a), Some(base_z)) => {
                    assert!(Arc::ptr_eq(a, z), "brick {b:?} was copied");
                    assert!(same_voxels(Some(base_a), Some(base_z)));
                }
                (a, z, _, _) => assert_eq!(Some(a), z),
            }
        }
        for (b, entry) in old.colors.iter() {
            match (entry, island.colors.get(b)) {
                (ClayColorEntry::Soft(a), Some(ClayColorEntry::Soft(z))) => assert!(Arc::ptr_eq(a, z), "colour brick {b:?} was copied"),
                (a, z) => assert_eq!(Some(a), z),
            }
        }
        assert!(!island.is_identity_transport && island.transport_hash() != 0 && island.content_hash != old.content_hash);
        assert_eq!(island.from_canonical, [[1.0, 0.0, 0.0, 5.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]]);
        let (lo, hi) = (old.bounds.unwrap(), island.bounds.unwrap());
        assert!((hi.0[0] - lo.0[0] - 5.0).abs() < 1e-12 && (hi.1[0] - lo.1[0] - 5.0).abs() < 1e-12 && hi.0[1] == lo.0[1], "the part-local bounds moved with it");
        assert_eq!(island.local_bounds, old.local_bounds);
        let wide_at = |p: P3| island.sample(p, &|q| wide_base.signed_distance(q));
        assert!(wide_at([25.8, 0.0, 0.0]) < 0.0 && wide_at([25.0, -5.0, 0.0]) > 0.0, "bump and groove are on the moved face");
        assert!((wide_at([25.8, 0.0, 0.0]) - old.sample([20.8, 0.0, 0.0], &|p| narrow_base.signed_distance(p))).abs() < 1e-12, "the same field, 5 mm on");
        assert!(wide_at([20.8, 0.0, 0.0]) < -0.79, "where the bump was is inside the wider box");
        assert!(island.sample_color([25.0, 0.0, 0.0])[3] > 200 && island.sample_color([25.0, 5.0, 0.0])[1] > 200);
        assert_eq!(island.sample_color([25.0, 0.0, 0.0]), old.sample_color([20.0, 0.0, 0.0]));
        assert_eq!((island.sample_color([20.0, 5.0, 0.0]), island.color_clearance([20.0, 0.0, -9.0])), ([0; 4], 7.0 * f64::from(DEFAULT_PITCH_MM)));
        // A hundred edits later the bricks are still the bake's: nothing blurs.
        let mut again = out.island.clone();
        let mut cells = out.cell_hashes.clone();
        for step in 1..=100 {
            let x = 25.0 + f64::from(step) * 0.37;
            let o = regenerate_tiers_1_2(&again, Some(&cells), &body(-x, x, None, None), Some(right_face(x)), AnchorStatus::Bound, &log);
            assert_eq!(o.tier, RegenTier::Tier1Rigid);
            (again, cells) = (o.island, o.cell_hashes);
        }
        assert_eq!((again.bricks.signature(), again.colors.signature()), (old.bricks.signature(), old.colors.signature()));
        assert!(Arc::ptr_eq(data(&again, brick_of_point([20.0, 0.0, 0.0], again.pitch)).unwrap(), data(&old, brick_of_point([20.0, 0.0, 0.0], old.pitch)).unwrap()));
        // The same wall cut into other triangles moves the hashes, and still only the pose.
        let mut recut = wide.clone();
        let split = recut.triangles.iter().position(|t| *t == [0, 1, 2]).unwrap();
        recut.triangles[split] = [0, 1, 3];
        recut.triangles[split + 1] = [1, 2, 3];
        let o = regenerate_tiers_1_2(&old, Some(&hashes), &recut, Some(right_face(25.0)), AnchorStatus::Bound, &log);
        assert_ne!(o.cell_hashes, out.cell_hashes);
        assert_eq!((o.tier, o.dirty_sdf_bricks.len(), o.island.bricks.signature()), (RegenTier::Tier1Rigid, 0, old.bricks.signature()));
        // A face that split holds the island where it was.
        let split = AnchorStatus::NeedsReanchor { reason: crate::clay::ReanchorReason::FaceSplit, candidates: vec![(3, right_face(25.0)), (9, right_face(25.0))] };
        let held = regenerate_tiers_1_2(&old, Some(&hashes), &wide, None, split.clone(), &log);
        assert_eq!((held.tier, &held.island.anchor_status, held.island.is_identity_transport, held.island.bounds), (RegenTier::HeldNeedsReanchor, &split, true, old.bounds));
        #[cfg(not(debug_assertions))]
        assert!(best < 5.0, "tier 1 rigid transport took {best:.3} ms");
    }

    #[test]
    fn tier2_sign_exact_csg_transfer_through_hole_preserves_untouched_clay_and_color() {
        // A blue dimple and a green spray at the middle of the +x face, a red bump 8 mm along it.
        let mut log = Strokes::new();
        let [red, blue, green] = [[1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]].map(|rgb| log.slot_for(Swatch { rgb, filament: None }));
        let anchor = log.register_anchor(record());
        log.begin_colored(StrokeOp::ClayCarve, 1.0, 1.0, None, anchor, Some(blue));
        log.extend(&[[20.0, 0.0, 0.0]]);
        log.begin_anchored(StrokeOp::Spraypaint { slot: green }, 4.0, 1.0, Some(([20.0, 0.0, 0.0], [1.0, 0.0, 0.0])), anchor);
        log.extend(&[[20.0, 0.0, 0.0]]);
        log.begin_colored(StrokeOp::ClayAdd, 1.0, 1.0, None, anchor, Some(red));
        log.extend(&[[20.0, 8.0, 0.0]]);
        let plain = body(-20.0, 20.0, None, None);
        let (old, hashes) = bake(&log, &plain);
        let plain_base = LocalBaseField::whole(&plain);
        let [in_hole, kept] = [[20.0, 1.2, 0.0], [20.0, 3.2, 0.0]];
        assert!(old.sample([19.5, 0.0, 0.0], &|p| plain_base.signed_distance(p)) > 0.0 && old.sample([18.0, 0.0, 0.0], &|p| plain_base.signed_distance(p)) < 0.0);
        assert!(old.sample_color(in_hole)[3] > 100 && old.sample_color(kept)[3] > 20 && old.sample_color([20.0, 8.0, 0.0])[0] > 200);

        // A 4 mm hole is drilled through the dimple, along x.
        let drilled = body(-20.0, 20.0, None, Some(2.0));
        let drilled_base = LocalBaseField::whole(&drilled);
        let mut best = f64::INFINITY;
        let mut out = None;
        for _ in 0..3 {
            let o = regenerate_tiers_1_2(&old, Some(&hashes), &drilled, Some(right_face(20.0)), AnchorStatus::Bound, &log);
            best = best.min(o.elapsed_ms);
            out = Some(o);
        }
        let out = out.unwrap();
        eprintln!("clay regen tier 2: {best:.3} ms (best of 3), {} of {} bricks changed, {} colour bricks", out.dirty_sdf_bricks.len(), old.bricks.len(), out.dirty_color_bricks.len());
        assert_eq!(out.tier, RegenTier::Tier2Transfer);
        let island = &out.island;
        let at = |p: P3| island.sample(p, &|q| drilled_base.signed_distance(q));
        // The hole is open all the way in, on the face and under the dimple.
        assert!(at([20.0, 0.0, 0.0]) > 0.5 && at([18.0, 0.0, 0.0]) > 0.5 && at([19.0, 1.0, 0.0]) > 0.5, "{} {} {}", at([20.0, 0.0, 0.0]), at([18.0, 0.0, 0.0]), at([19.0, 1.0, 0.0]));
        // Its wall is where the drill left it, and the solid past it is solid.
        assert!(at([19.0, 2.0, 0.0]).abs() < 0.05 && at([19.0, 2.6, 0.0]) < -0.5, "{} {}", at([19.0, 2.0, 0.0]), at([19.0, 2.6, 0.0]));
        // Paint that was on the face inside the hole is gone; just outside it, it is as it was.
        assert_eq!((island.sample_color([20.0, 0.0, 0.0])[3], island.sample_color(in_hole)[3]), (0, 0));
        assert_eq!(island.sample_color(kept), old.sample_color(kept));
        assert!(!out.dirty_color_bricks.is_empty() && island.colors.signature() != old.colors.signature());
        // The bump 8 mm away: the very same bricks, bases and colours.
        let far = brick_of_point([20.0, 8.0, 0.0], island.pitch);
        let mut untouched = 0;
        for b in box_coords(far.map(|c| c - 1), far.map(|c| c + 1)) {
            assert!(!out.dirty_sdf_bricks.contains(&b) && !out.dirty_color_bricks.contains(&b));
            if let (Some(a), Some(z)) = (data(&old, b), data(island, b)) {
                assert!(Arc::ptr_eq(a, z), "brick {b:?} at the far bump was written");
                untouched += 1;
            }
            assert_eq!(island.colors.get(b), old.colors.get(b));
            assert!(same_voxels(island.base_at_bake.get(b), old.base_at_bake.get(b)));
        }
        assert!(untouched >= 4);
        assert!(at([20.6, 8.0, 0.0]) < 0.0 && island.sample_color([20.0, 8.0, 0.0]) == old.sample_color([20.0, 8.0, 0.0]));
        // Outside the changed bricks nothing was written at all.
        let dirty: BTreeSet<Coord> = out.dirty_sdf_bricks.iter().copied().collect();
        for (b, entry) in old.bricks.iter() {
            if !dirty.contains(&b) {
                assert!(same_voxels(Some(entry), island.bricks.get(b)), "brick {b:?} changed outside the dirty set");
            }
        }
        assert!(dirty.len() < old.bricks.len() / 2, "{} of {} bricks", dirty.len(), old.bricks.len());
        // The transfer is redistanced to a cold bake's own slope. Its bound is no 1.15: the
        // drilled body's exact distance has a crease along the hole's rim (sqrt 2 by this
        // bound, with no clay at all), and the same strokes baked cold on it reach the same.
        let cold = bake(&log, &drilled).0;
        let mut pristine = ClayIsland::new(DEFAULT_PITCH_MM);
        pristine.materialize_region([18.0, -3.0, -3.0], [21.0, 3.0, 3.0], &|p| drilled_base.signed_distance(p));
        eprintln!("clay regen tier 2 gradient: {} after the transfer, {} baked cold on the drilled body, {} its base alone", island.max_grad, cold.max_grad, pristine.max_grad);
        assert!(pristine.max_grad > 1.4 && island.max_grad <= cold.max_grad.max(1.25), "gradient {} after the redistance, {} baked cold", island.max_grad, cold.max_grad);
        // The changed bricks hold the new base, and the strokes that reach them are planned.
        let hole = brick_of_point([19.0, 0.0, 0.0], island.pitch);
        assert!(!same_voxels(island.base_at_bake.get(hole), old.base_at_bake.get(hole)));
        let plan = out.tier3_plan.as_ref().expect("the dimple and the spray reach the hole");
        assert!(plan.stroke_indices.starts_with(&[0, 1]) && plan.segment_count >= 2, "{:?}", plan.stroke_indices);
        // The replay is the changed bricks and the island's two round them (no smooth grows
        // it): the near side of the far bump at most, never the bump's own brick or past it.
        assert!(plan.replay_bricks.is_superset(&dirty) && plan.replay_bricks.iter().all(|b| dirty.iter().any(|d| (0..3).all(|k| (b[k] - d[k]).abs() <= 2))));
        assert!(!plan.replay_bricks.contains(&brick_of_point([20.0, 8.1, 0.0], island.pitch)) && !plan.replay_bricks.contains(&[far[0], far[1] + 2, far[2]]));
        // The same body again is no edit.
        let again = regenerate_tiers_1_2(island, Some(&out.cell_hashes), &drilled, Some(right_face(20.0)), AnchorStatus::Bound, &log);
        assert_eq!((again.tier, again.island.bricks.signature()), (RegenTier::Tier1Rigid, island.bricks.signature()));
        #[cfg(not(debug_assertions))]
        assert!(best < 50.0, "tier 2 transfer took {best:.3} ms");
    }

    #[test]
    fn tier3_partial_replay_smooth_pingpong_and_flatten_plane_matches_cold_replay() {
        // Add, smooth, flatten (on its stored plane, tilted) and spray at the middle of the
        // +x face; a second bump far along it.
        let plane = Some(([20.6, 0.0, 0.0], [0.96, 0.28, 0.0]));
        let build = |with_plane: bool| {
            let mut log = Strokes::new();
            let [red, green] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]].map(|rgb| log.slot_for(Swatch { rgb, filament: None }));
            let anchor = log.register_anchor(record());
            log.begin_colored(StrokeOp::ClayAdd, 1.2, 1.0, None, anchor, Some(red));
            log.extend(&[[20.0, 0.0, 0.0], [20.0, 0.4, 0.2]]);
            log.begin_anchored(StrokeOp::Smooth, 1.5, 1.0, None, anchor);
            log.extend(&[[20.6, 0.5, 0.0], [20.6, -0.5, 0.0]]);
            log.begin_anchored(StrokeOp::Flatten, 1.5, 1.0, plane.filter(|_| with_plane), anchor);
            log.extend(&[[20.6, 0.0, 0.0]]);
            log.begin_anchored(StrokeOp::Spraypaint { slot: green }, 2.5, 1.0, Some(([21.0, 0.0, 0.0], [1.0, 0.0, 0.0])), anchor);
            log.extend(&[[21.0, 0.0, 0.0]]);
            log.begin_colored(StrokeOp::ClayAdd, 0.6, 1.0, None, anchor, Some(red));
            log.extend(&[[20.0, 12.5, 0.0]]);
            log
        };
        let log = build(true);
        let plain = body(-20.0, 20.0, None, None);
        let (old, hashes) = bake(&log, &plain);
        // A pad 12 mm square and 0.4 mm high rises under the first four strokes.
        let padded = body(-20.0, 20.0, Some((6.0, 0.4)), None);
        let padded_base = LocalBaseField::whole(&padded);
        let tier2 = regenerate_tiers_1_2(&old, Some(&hashes), &padded, Some(right_face(20.0)), AnchorStatus::Bound, &log);
        assert_eq!(tier2.tier, RegenTier::Tier2Transfer);
        let plan = tier2.tier3_plan.clone().expect("the strokes reach the pad");
        assert_eq!(plan.stroke_indices, vec![0, 1, 2, 3], "the far bump is not replayed");
        let far = brick_of_point([20.0, 12.5, 0.0], old.pitch);
        assert!(!plan.replay_bricks.contains(&far) && plan.replay_bricks.iter().all(|b| tier2.island.bricks.get(*b).is_some()));
        assert!(tier2.island.sample([20.2, 5.0, 5.0], &|p| padded_base.signed_distance(p)) < 0.0, "the pad is solid after the transfer");

        // Cancelled, it returns nothing and the transferred island is as it was.
        let snapshot = (tier2.island.bricks.signature(), tier2.island.colors.signature(), tier2.island.revision);
        assert!(execute_tier3_partial_replay(&tier2.island, &padded_base, &log, &plan, &|| true).is_none());
        let polls = std::cell::Cell::new(0);
        let after_two = || {
            polls.set(polls.get() + 1);
            polls.get() > 2
        };
        assert!(execute_tier3_partial_replay(&tier2.island, &padded_base, &log, &plan, &after_two).is_none(), "polled between strokes");
        assert_eq!(snapshot, (tier2.island.bricks.signature(), tier2.island.colors.signature(), tier2.island.revision));

        let roi = grow_box(bricks_box(plan.replay_bricks.iter().copied(), f64::from(old.pitch)).unwrap(), base_margin(f64::from(old.pitch)));
        let local = LocalBaseField::build(&padded, &tier2.island.to_canonical, roi);
        let (replayed, dirty_sdf, dirty_color) = execute_tier3_partial_replay(&tier2.island, &local, &log, &plan, &|| false).expect("not cancelled");
        let cold = bake(&log, &padded).0;
        let cold_without_plane = bake(&build(false), &padded).0;
        // Inside the plan: the cold replay on the new body, field and colour.
        let (mut worst, mut worst_color, mut plane_matters) = (0i32, 0i32, false);
        for &b in &plan.replay_bricks {
            let (got, want, other) = (replayed.bricks.get(b).unwrap(), cold.bricks.get(b).expect("the cold replay has the brick"), cold_without_plane.bricks.get(b).unwrap());
            for i in 0..512 {
                worst = worst.max((i32::from(got.voxel(i).unwrap()) - i32::from(want.voxel(i).unwrap())).abs());
                plane_matters |= (i32::from(other.voxel(i).unwrap()) - i32::from(want.voxel(i).unwrap())).abs() > 40;
                let (c, w) = (replayed.colors.get(b).map_or([0; 4], |e| e.voxel(i)), cold.colors.get(b).map_or([0; 4], |e| e.voxel(i)));
                if c[3] != 0 || w[3] != 0 {
                    worst_color = worst_color.max((0..4).map(|k| (i32::from(c[k]) - i32::from(w[k])).abs()).max().unwrap());
                }
            }
        }
        eprintln!("clay regen tier 3: {} bricks, {} strokes ({} capsules), field within {worst} units, colour within {worst_color}", plan.replay_bricks.len(), plan.stroke_indices.len(), plan.segment_count);
        assert!(worst <= 2, "the replayed field is {worst} units from the cold replay");
        assert!(worst_color <= 2, "the replayed colour is {worst_color} from the cold replay");
        assert!(plane_matters, "the flatten's stored plane shapes the result");
        assert!(replayed.colors.len() > 2 && !dirty_sdf.is_empty() && !dirty_color.is_empty());
        // Along the flatten's plane the surface leans as the plane does, not as the face.
        let at = |island: &ClayIsland, p: P3| island.sample(p, &|q| padded_base.signed_distance(q));
        let on_plane = |y: f64| [20.6 - 0.28 * y / 0.96, y, 0.0];
        assert!((at(&replayed, on_plane(0.5)) - at(&cold, on_plane(0.5))).abs() < 1e-3 && (at(&replayed, on_plane(-0.5)) - at(&cold, on_plane(-0.5))).abs() < 1e-3);
        // Outside the plan: not a brick, base or colour was written.
        for (b, entry) in tier2.island.bricks.iter() {
            if plan.replay_bricks.contains(&b) {
                continue;
            }
            match (entry, replayed.bricks.get(b)) {
                (ClayBrickEntry::Data(a), Some(ClayBrickEntry::Data(z))) => assert!(Arc::ptr_eq(a, z), "brick {b:?} outside the plan was written"),
                (a, z) => assert_eq!(Some(a), z),
            }
            assert_eq!(tier2.island.colors.get(b), replayed.colors.get(b));
        }
        assert!(Arc::ptr_eq(data(&replayed, far).unwrap(), data(&old, far).unwrap()), "the far bump is the bake's own brick");
        assert!(dirty_sdf.iter().chain(&dirty_color).all(|b| plan.replay_bricks.contains(b)));
    }

    #[test]
    fn tier2_wide_12mm_hole_flips_deep_interior_solid_bricks_and_prunes_spray() {
        // Two red ridges along the +x face, 12 mm apart, and a green spray between them: their
        // bricks reach more than 4.8 mm into the solid behind the face. The ridges' blend ends
        // 2.4 mm short of the middle, so the face there is the body's own.
        let mut log = Strokes::new();
        let [red, green] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]].map(|rgb| log.slot_for(Swatch { rgb, filament: None }));
        let anchor = log.register_anchor(record());
        for z in [-6.0, 6.0] {
            log.begin_colored(StrokeOp::ClayAdd, 2.5, 1.0, None, anchor, Some(red));
            log.extend(&[[20.0, -6.0, z], [20.0, 6.0, z]]);
        }
        log.begin_anchored(StrokeOp::Spraypaint { slot: green }, 3.0, 1.0, Some(([20.0, 0.0, 0.0], [1.0, 0.0, 0.0])), anchor);
        log.extend(&[[20.0, 0.0, 0.0]]);
        let plain = body(-20.0, 20.0, None, None);
        let (old, hashes) = bake(&log, &plain);
        let deep = [brick_of_point([16.8, 0.7, 0.7], old.pitch), brick_of_point([18.4, 0.7, 0.7], old.pitch)];
        let solid = ClayBrickEntry::Absent(AbsentBrick::SolidInterior);
        assert!(old.bricks.iter().any(|(b, e)| f64::from(b[0] * 8 + 7) * f64::from(old.pitch) < 15.2 && *e == solid), "solid bricks reach 4.8 mm behind the face");
        for b in deep {
            assert_eq!((old.bricks.get(b), old.base_at_bake.get(b)), (Some(&solid), Some(&solid)), "brick {b:?} is deep in the solid");
        }
        assert!(old.sample_color([20.0, 0.0, 0.0])[3] > 100 && old.sample_color([20.0, 1.0, 0.0])[3] > 100, "the face is sprayed");

        // A 12 mm hole is drilled through, along x: its axis is 6 mm from its wall.
        let drilled = body(-20.0, 20.0, None, Some(6.0));
        let drilled_base = LocalBaseField::whole(&drilled);
        let out = regenerate_tiers_1_2(&old, Some(&hashes), &drilled, Some(right_face(20.0)), AnchorStatus::Bound, &log);
        eprintln!("clay regen tier 2, 12 mm hole: {:.3} ms, {} of {} bricks changed, {} colour bricks", out.elapsed_ms, out.dirty_sdf_bricks.len(), old.bricks.len(), out.dirty_color_bricks.len());
        assert_eq!(out.tier, RegenTier::Tier2Transfer);
        let island = &out.island;
        let empty = ClayBrickEntry::Absent(AbsentBrick::EmptyExterior);
        let h = f64::from(old.pitch);
        let mut flipped = 0;
        for (b, entry) in old.bricks.iter() {
            // Every brick wholly within 2 mm of the axis, behind the face: open now.
            let within = |k: usize| f64::from(b[k] * 8) * h > -1.5 && f64::from(b[k] * 8 + 7) * h < 1.5;
            if *entry == solid && within(1) && within(2) {
                assert_eq!((island.bricks.get(b), island.base_at_bake.get(b)), (Some(&empty), Some(&empty)), "brick {b:?} on the hole's axis is still solid");
                flipped += 1;
            }
        }
        assert!(flipped >= 4 && deep.iter().all(|b| island.bricks.get(*b) == Some(&empty)), "{flipped} bricks on the axis opened");
        let at = |p: P3| island.sample(p, &|q| drilled_base.signed_distance(q));
        assert!(at([17.0, 0.0, 0.0]) > 0.5 && at([16.0, 0.5, -0.5]) > 0.5 && at([18.5, 0.7, 0.7]) > 0.5, "{} {} {}", at([17.0, 0.0, 0.0]), at([16.0, 0.5, -0.5]), at([18.5, 0.7, 0.7]));
        // The solid past the hole's wall is solid, and paint on the face that is gone is gone.
        assert!(at([18.0, 8.5, 0.0]) < -0.5, "{}", at([18.0, 8.5, 0.0]));
        assert_eq!((island.sample_color([20.0, 0.0, 0.0])[3], island.sample_color([20.0, 1.0, 0.0])[3]), (0, 0));
        assert!(!out.dirty_color_bricks.is_empty());
        // Far along the face (y from 9.6 mm) not a brick was written: the bake's own.
        let mut untouched = 0;
        for (b, entry) in old.bricks.iter().filter(|(b, _)| b[1] >= 6) {
            assert!(!out.dirty_sdf_bricks.contains(&b));
            match (entry, island.bricks.get(b)) {
                (ClayBrickEntry::Data(a), Some(ClayBrickEntry::Data(z))) => {
                    assert!(Arc::ptr_eq(a, z), "brick {b:?} at y = 10 mm was written");
                    untouched += 1;
                }
                (a, z) => assert_eq!(Some(a), z),
            }
        }
        assert!(untouched >= 4, "{untouched} data bricks from y = 9.6 mm");
        // The same body again is no edit.
        let again = regenerate_tiers_1_2(island, Some(&out.cell_hashes), &drilled, Some(right_face(20.0)), AnchorStatus::Bound, &log);
        assert_eq!((again.tier, again.island.bricks.signature()), (RegenTier::Tier1Rigid, island.bricks.signature()));

        // A brick's side far from every surface is read off a count of crossings, with no
        // triangle near it and without the whole mesh's field: on the hole's axis, where the
        // local box holds no triangle at all, and in the plain body's solid.
        let reach_band = (3.5 * 3f64.sqrt() + f64::from(BAND_HALF_CELLS)) * h;
        let roi = ([14.0, -3.0, -3.0], [21.0, 3.0, 3.0]);
        let (in_hole, in_solid) = (LocalBaseField::build(&drilled, &IDENTITY_RIGID, roi), LocalBaseField::build(&plain, &IDENTITY_RIGID, roi));
        assert_eq!((in_hole.local_triangles(), in_solid.local_triangles()), (0, 2));
        assert_eq!(in_hole.brick_far_saturated([17.0, 0.1, 0.1], reach_band), Some(QUANT_MAX));
        assert_eq!(in_solid.brick_far_saturated([17.0, 0.1, 0.1], reach_band), Some(-QUANT_MAX));
        assert_eq!(in_solid.brick_far_saturated([19.0, 0.1, 0.1], reach_band), None, "the face is within reach");
        assert_eq!(in_hole.brick_far_saturated([14.5, 0.1, 0.1], reach_band), None, "too near the box's side to tell");
        assert!(in_hole.whole.get().is_none() && in_solid.whole.get().is_none(), "the whole mesh's field was never built");
        assert_eq!(base_brick(&in_hole, deep[0], h).err(), Some(QUANT_MAX));
        for (field, sides) in [(&in_hole, [1.0, -1.0, 1.0, 1.0]), (&in_solid, [-1.0, -1.0, 1.0, -1.0])] {
            let got = [[0.3, 0.2, 0.1], [0.3, 8.1, 0.2], [30.0, 0.1, 0.2], [-19.0, 5.9, 0.3]].map(|p| field.classify_far_sign(p));
            assert_eq!(got, sides);
        }

        // No cell near the island changed, yet its bricks changed side: a blob of clay in the
        // open off the face, taken in whole by a boss that grew round it from farther off.
        let mut log = Strokes::new();
        let anchor = log.register_anchor(record());
        log.begin_anchored(StrokeOp::ClayAdd, 1.2, 1.0, None, anchor);
        log.extend(&[[28.0, 0.0, 0.0]]);
        let (blob, hashes) = bake(&log, &plain);
        assert!(hashes.cells.is_empty() && blob.bricks.len() > 8, "no triangle is near the blob");
        let plain_base = LocalBaseField::whole(&plain);
        assert!(blob.sample([28.0, 0.0, 0.0], &|p| plain_base.signed_distance(p)) < 0.0 && blob.sample([30.5, 0.0, 0.0], &|p| plain_base.signed_distance(p)) > 0.5);
        let same = regenerate_tiers_1_2(&blob, Some(&hashes), &plain, Some(right_face(20.0)), AnchorStatus::Bound, &log);
        assert_eq!((same.tier, same.island.bricks.signature()), (RegenTier::Tier1Rigid, blob.bricks.signature()));
        let grown = body(-20.0, 40.0, None, None);
        let grown_base = LocalBaseField::whole(&grown);
        let taken = regenerate_tiers_1_2(&blob, Some(&hashes), &grown, Some(right_face(20.0)), AnchorStatus::Bound, &log);
        eprintln!("clay regen tier 2, blob taken in: {:.3} ms, {} of {} bricks changed", taken.elapsed_ms, taken.dirty_sdf_bricks.len(), blob.bricks.len());
        assert!(taken.cell_hashes.cells.is_empty(), "still no triangle near it");
        assert_eq!((taken.tier, taken.dirty_sdf_bricks.len()), (RegenTier::Tier2Transfer, blob.bricks.len()));
        assert!(taken.island.bricks.iter().all(|(_, e)| *e == solid), "every brick of it is inside the body now");
        let at = |p: P3| taken.island.sample(p, &|q| grown_base.signed_distance(q));
        assert!(at([28.0, 0.0, 0.0]) < -0.5 && at([30.5, 0.0, 0.0]) < -0.5, "{} {}", at([28.0, 0.0, 0.0]), at([30.5, 0.0, 0.0]));
    }

    #[test]
    fn tier2_spray_only_island_prunes_stranded_paint_in_drilled_hole() {
        // A green spray on the +x face and nothing else: colour on no brick.
        let mut log = Strokes::new();
        let green = log.slot_for(Swatch { rgb: [0.0, 1.0, 0.0], filament: None });
        let anchor = log.register_anchor(record());
        log.begin_anchored(StrokeOp::Spraypaint { slot: green }, 4.0, 1.0, Some(([20.0, 0.0, 0.0], [1.0, 0.0, 0.0])), anchor);
        log.extend(&[[20.0, 0.0, 0.0]]);
        let plain = body(-20.0, 20.0, None, None);
        let (old, hashes) = bake(&log, &plain);
        assert!(old.bricks.is_empty() && !old.colors.is_empty() && old.local_bounds.is_none(), "{} bricks, {} colour bricks", old.bricks.len(), old.colors.len());
        assert_eq!(regen_bounds(&old), color_local_bounds(&old));
        assert!(!hashes.cells.is_empty(), "the face under the paint is hashed");
        let [in_hole, kept] = [[20.0, 0.0, 0.0], [20.0, 3.2, 0.0]];
        assert!(old.sample_color(in_hole)[3] > 200 && old.sample_color(kept)[3] > 20);
        // The face moves and nothing else: the paint rides it, not a texel touched.
        let wide = regenerate_tiers_1_2(&old, Some(&hashes), &body(-25.0, 25.0, None, None), Some(right_face(25.0)), AnchorStatus::Bound, &log);
        assert_eq!((wide.tier, wide.island.colors.signature(), wide.island.sample_color([25.0, 0.0, 0.0])), (RegenTier::Tier1Rigid, old.colors.signature(), old.sample_color(in_hole)));

        // A 4 mm hole is drilled through the paint, along x.
        let out = regenerate_tiers_1_2(&old, Some(&hashes), &body(-20.0, 20.0, None, Some(2.0)), Some(right_face(20.0)), AnchorStatus::Bound, &log);
        assert_eq!(out.tier, RegenTier::Tier2Transfer);
        let island = &out.island;
        assert!(island.bricks.is_empty() && out.dirty_sdf_bricks.is_empty() && out.tier3_plan.is_none(), "a spray moves no surface");
        assert_eq!((island.sample_color(in_hole)[3], island.sample_color([20.0, 1.2, 0.0])[3]), (0, 0), "paint in the hole is gone");
        assert_eq!(island.sample_color(kept), old.sample_color(kept), "paint past the hole is as it was");
        assert!(!out.dirty_color_bricks.is_empty() && island.colors.signature() != old.colors.signature() && island.color_revision > old.color_revision);
        // The same body again is no edit.
        let again = regenerate_tiers_1_2(island, Some(&out.cell_hashes), &body(-20.0, 20.0, None, Some(2.0)), Some(right_face(20.0)), AnchorStatus::Bound, &log);
        assert_eq!((again.tier, again.island.colors.signature()), (RegenTier::Tier1Rigid, island.colors.signature()));
    }
}
