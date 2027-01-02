//! Meshing a distance field: dual contouring on a sparse uniform grid that
//! follows the surface.
//!
//! - **Sparse.** Blocks of the grid whose centre is farther from the surface
//!   than their half diagonal (with a margin) hold no surface and are never
//!   sampled; the surviving bricks seed the surface cells.
//! - **Surface following.** From the seeds, every cell across a sign-changing
//!   edge is visited (its corners sampled on demand), so a surface is traced
//!   whole even where the culling was wrong (a field that is not a distance):
//!   the output is closed. The grid's outer corners count as outside, so a
//!   surface the box clips is capped.
//! - **Manifold.** Each face's contour (a saddle decided by the mean of its
//!   corners, the same in both cells sharing the face) gives directed
//!   segments between edge crossings; a cell chains its faces' segments into
//!   polygons and fans each from its QEF point. A segment belongs to exactly
//!   the two cells sharing its face, run in opposite directions, so every
//!   edge of the result is shared by exactly two triangles, consistently
//!   wound. One vertex per crossing edge, shared by its four cells.
//!
//! Corner positions come from integer grid indices only, so a corner sampled
//! twice has the same value: the signs the cells see are consistent.

use crate::lipschitz::Clearance;
use crate::sdf::Sdf3;
use makepad_csg_math::Vec3d;
use makepad_csg_mesh::mesh::TriMesh;
use std::sync::Arc;

/// The most cells along one side; a finer cell is coarsened to fit.
pub const MAX_CELLS: usize = 1024;
/// Cells per side of a brick (the unit the culling keeps).
const BRICK: usize = 8;
/// A block is culled when its centre is farther than this many half diagonals.
const CULL: f64 = 1.5;

/// The grid: `n` cells per axis of `cell` from `origin`.
#[derive(Clone, Copy)]
struct Grid {
    origin: Vec3d,
    cell: f64,
    n: [usize; 3],
}

impl Grid {
    fn corner(&self, i: [usize; 3]) -> Vec3d {
        Vec3d::new(self.origin.x + i[0] as f64 * self.cell, self.origin.y + i[1] as f64 * self.cell, self.origin.z + i[2] as f64 * self.cell)
    }
    fn on_border(&self, i: [usize; 3]) -> bool {
        (0..3).any(|k| i[k] == 0 || i[k] == self.n[k])
    }
}

/// Cells (or corners) in a brick.
const BRICK3: usize = BRICK * BRICK * BRICK;
/// No crossing, no block.
const NONE: u32 = u32::MAX;

/// What the mesher knows of the grid, kept by brick: a brick's block is made when the mesher
/// first reaches one of its corners or cells, so a sparse grid stays small and a lookup is two
/// array reads. A corner `i` and the cell whose low corner it is share a place.
struct Store {
    /// Bricks per axis: a corner's index runs to `n`, one past the last cell's.
    dims: [usize; 3],
    /// Per brick, its block in `blocks`, or [`NONE`].
    slot: Vec<u32>,
    blocks: Vec<Block>,
}

struct Block {
    value: [f64; BRICK3],
    /// Per corner: asked for (a round of the surface following samples all it asks for, so
    /// after the round's sampling its value is in `value`).
    asked: [bool; BRICK3],
    /// Per cell, a bit: visited.
    seen: [u64; BRICK3 / 64],
    /// Per corner and axis: the crossing on the grid edge from that corner along that axis.
    crossing: [[u32; 3]; BRICK3],
}

impl Store {
    fn new(n: [usize; 3]) -> Store {
        let dims = n.map(|x| x / BRICK + 1);
        Store { dims, slot: vec![NONE; dims[0] * dims[1] * dims[2]], blocks: Vec::new() }
    }

    fn brick(&self, i: [usize; 3]) -> usize {
        i[0] / BRICK + self.dims[0] * (i[1] / BRICK + self.dims[1] * (i[2] / BRICK))
    }

    fn place(i: [usize; 3]) -> usize {
        i[0] % BRICK + BRICK * (i[1] % BRICK + BRICK * (i[2] % BRICK))
    }

    /// The block and place of `i`, the block made if it is new.
    fn at(&mut self, i: [usize; 3]) -> (&mut Block, usize) {
        let b = self.brick(i);
        if self.slot[b] == NONE {
            self.slot[b] = self.blocks.len() as u32;
            self.blocks.push(Block { value: [0.0; BRICK3], asked: [false; BRICK3], seen: [0; BRICK3 / 64], crossing: [[NONE; 3]; BRICK3] });
        }
        let s = self.slot[b] as usize;
        (&mut self.blocks[s], Self::place(i))
    }

    /// A sampled corner's value.
    fn value(&self, i: [usize; 3]) -> f64 {
        self.blocks[self.slot[self.brick(i)] as usize].value[Self::place(i)]
    }

    /// Mark cell `i` visited: whether it was not before.
    fn visit(&mut self, i: [usize; 3]) -> bool {
        let (block, p) = self.at(i);
        let bit = 1u64 << (p % 64);
        let fresh = block.seen[p / 64] & bit == 0;
        block.seen[p / 64] |= bit;
        fresh
    }
}

/// Corner `c` (bit 0 x, bit 1 y, bit 2 z) of cell `i`.
fn cell_corner(i: [usize; 3], c: usize) -> [usize; 3] {
    [i[0] + (c & 1), i[1] + ((c >> 1) & 1), i[2] + ((c >> 2) & 1)]
}

/// The twelve edges of a cell as corner pairs (low, high), with their axis.
const EDGES: [(usize, usize, usize); 12] = [
    (0, 1, 0),
    (2, 3, 0),
    (4, 5, 0),
    (6, 7, 0),
    (0, 2, 1),
    (1, 3, 1),
    (4, 6, 1),
    (5, 7, 1),
    (0, 4, 2),
    (1, 5, 2),
    (2, 6, 2),
    (3, 7, 2),
];

fn edge_of(a: usize, b: usize) -> usize {
    let (lo, hi) = (a.min(b), a.max(b));
    EDGES.iter().position(|e| e.0 == lo && e.1 == hi).unwrap()
}

/// The six faces, each as its four corners counter-clockwise seen from outside the cell.
const FACES: [[usize; 4]; 6] = [[0, 4, 6, 2], [1, 3, 7, 5], [0, 1, 5, 4], [2, 6, 7, 3], [0, 2, 3, 1], [4, 5, 7, 6]];

/// Where an edge's surface crossing is, as a fraction from its first corner:
/// kept a thousandth of the edge off both corners, so the crossings of the
/// edges meeting at a corner the surface passes through stay apart (a weld
/// downstream must not fuse them).
fn crossing_t(a: f64, b: f64) -> f64 {
    (a / (a - b)).clamp(1e-3, 1.0 - 1e-3)
}

/// Points a field is asked for at a time. A tree's nodes each keep a few values per point while
/// they answer: for this many the allocator has the memory at hand, for a whole large chunk it is
/// mapped and faulted in again at every node.
const BATCH: usize = 1 << 14;

/// The distances at `points`, in parallel chunks.
pub(crate) fn sample(field: &Arc<dyn Sdf3 + Send + Sync>, points: Vec<Vec3d>) -> Vec<f64> {
    if points.is_empty() {
        return Vec::new();
    }
    let chunks = (makepad_csg_math::thread_count() * 4).max(1);
    let size = points.len().div_ceil(chunks).max(64);
    let points = Arc::new(points);
    let tasks: Vec<_> = (0..points.len().div_ceil(size))
        .map(|c| {
            let (field, points) = (field.clone(), points.clone());
            move || {
                let part = &points[c * size..((c + 1) * size).min(points.len())];
                let mut out = vec![0.0; part.len()];
                for (ps, out) in part.chunks(BATCH).zip(out.chunks_mut(BATCH)) {
                    field.distance_many(ps, out);
                }
                out
            }
        })
        .collect();
    makepad_csg_math::thread_pool::parallel_for(tasks).concat()
}

/// The field's normals at `points`, in parallel chunks.
fn normals(field: &Arc<dyn Sdf3 + Send + Sync>, points: &Arc<Vec<Vec3d>>) -> Vec<Vec3d> {
    if points.is_empty() {
        return Vec::new();
    }
    let chunks = (makepad_csg_math::thread_count() * 4).max(1);
    let size = points.len().div_ceil(chunks).max(64);
    let tasks: Vec<_> = (0..points.len().div_ceil(size))
        .map(|c| {
            let (field, points) = (field.clone(), points.clone());
            move || points[c * size..((c + 1) * size).min(points.len())].iter().map(|p| field.normal(*p)).collect::<Vec<_>>()
        })
        .collect();
    makepad_csg_math::thread_pool::parallel_for(tasks).concat()
}

/// One surface cell: its polygons, each a cycle of crossing edges (local
/// edge indices) and the point its fan meets at.
struct SurfaceCell {
    polygons: Vec<(Vec<u8>, Vec3d)>,
}

/// The polygons of a cell with corner values `v`, low and high corners `lo`, `hi` and its
/// edges' crossings `edges` (an index into `points` and `normals` per local edge): the face
/// segments (one per contour piece on each face, directed so the polygons face out of the
/// solid) chained into cycles.
fn surface_cell(lo: Vec3d, hi: Vec3d, v: [f64; 8], edges: [u32; 12], points: &[Vec3d], normals: &[Vec3d]) -> SurfaceCell {
    let inside = v.map(|x| x < 0.0);
    let mut next = [u8::MAX; 12];
    for face in FACES {
        let e: [usize; 4] = std::array::from_fn(|k| edge_of(face[k], face[(k + 1) % 4]));
        let cross: Vec<usize> = (0..4).filter(|k| inside[face[*k]] != inside[face[(*k + 1) % 4]]).collect();
        // Walking the face counter-clockwise, a segment runs from where the walk enters the inside to where it
        // leaves it: the polygons then face out of the solid.
        let mut segment = |from: usize, to: usize| {
            let (a, b) = if inside[face[from]] { (to, from) } else { (from, to) };
            next[e[a]] = e[b] as u8;
        };
        match cross.len() {
            2 => segment(cross[0], cross[1]),
            4 => {
                // A saddle: the corners that share the centre's side are joined through it,
                // the other two are cut off, each by the segment over its two edges.
                let centre = face.iter().map(|c| v[*c]).sum::<f64>() < 0.0;
                if centre == inside[face[0]] {
                    segment(0, 1);
                    segment(2, 3);
                } else {
                    segment(3, 0);
                    segment(1, 2);
                }
            }
            _ => {}
        }
    }
    let mut done = [false; 12];
    let mut polygons = Vec::new();
    for start in 0..12 {
        if next[start] == u8::MAX || done[start] {
            continue;
        }
        let mut cycle = Vec::new();
        let mut at = start;
        while !done[at] {
            done[at] = true;
            cycle.push(at as u8);
            at = next[at] as usize;
        }
        let samples: Vec<_> = cycle.iter().map(|k| {
            let i = edges[*k as usize] as usize;
            let (p, n) = (points[i], normals[i]);
            HermiteSample { pos: [p.x, p.y, p.z], normal: [n.x, n.y, n.z] }
        }).collect();
        // Keep adjacent cells' fans apart even when the surface runs through a grid vertex.
        let eps = (hi.x - lo.x) * 1e-3;
        let [x, y, z] = solve_cell_qef(&samples, [lo.x + eps, lo.y + eps, lo.z + eps], [hi.x - eps, hi.y - eps, hi.z - eps]);
        let q = Vec3d::new(x, y, z);
        polygons.push((cycle, q));
    }
    SurfaceCell { polygons }
}

/// Fields meshed in this process so far (every [`mesh_surface`]): meshing is the cost a
/// field-drawn part never pays outside export, and this is how that is checked.
pub fn meshes_built() -> u64 {
    MESHES_BUILT.load(std::sync::atomic::Ordering::Relaxed)
}

static MESHES_BUILT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Mesh `field` over the box `min..max` with cubic cells of `cell` (coarser
/// when the box would need more than [`MAX_CELLS`] along a side). The grid has
/// two cells of margin round the box. Triangles are wound outwards; the result
/// is closed and edge-manifold.
/// `clearance`: how far the field's values prove its surface away ([`Clearance`]; a distance's
/// value is its own radius): the culling drops a block only where its centre's value proves its
/// whole box clear, so a field steeper than a distance keeps its surface bricks.
pub fn mesh_surface(field: Arc<dyn Sdf3 + Send + Sync>, min: Vec3d, max: Vec3d, cell: f64, clearance: Clearance) -> TriMesh {
    MESHES_BUILT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let size = max - min;
    let extent = size.x.max(size.y).max(size.z).max(1e-9);
    let cell = cell.max(extent / (MAX_CELLS - 4) as f64).max(1e-9);
    let n = [size.x, size.y, size.z].map(|s| (s / cell).ceil().max(1.0) as usize + 4);
    let grid = Grid { origin: min - Vec3d::new(2.0 * cell, 2.0 * cell, 2.0 * cell), cell, n };

    // ---- the corner values, sampled on demand
    let mut store = Store::new(n);
    let fill = |store: &mut Store, corners: Vec<[usize; 3]>| {
        let points = corners.iter().map(|i| grid.corner(*i)).collect();
        let got = sample(&field, points);
        for (i, d) in corners.into_iter().zip(got) {
            // The grid's outer corners are outside: a clipped surface is capped.
            let d = if grid.on_border(i) { d.max(cell * 1e-3) } else { d };
            let (block, p) = store.at(i);
            block.value[p] = d;
        }
    };

    // ---- culling: blocks (in bricks) whose centre is far from the surface
    let nb = n.map(|x| x.div_ceil(BRICK));
    let mut blocks: Vec<([usize; 3], [usize; 3])> = vec![([0; 3], nb)];
    let mut bricks: Vec<[usize; 3]> = Vec::new();
    while !blocks.is_empty() {
        let centres = blocks
            .iter()
            .map(|(lo, hi)| {
                let a = grid.corner([lo[0] * BRICK, lo[1] * BRICK, lo[2] * BRICK]);
                let b = grid.corner([hi[0] * BRICK, hi[1] * BRICK, hi[2] * BRICK]);
                (a + b) * 0.5
            })
            .collect();
        let d = sample(&field, centres);
        let mut next = Vec::new();
        for ((lo, hi), d) in blocks.into_iter().zip(d) {
            let half = ((0..3).map(|k| (((hi[k] - lo[k]) * BRICK) as f64 * cell).powi(2)).sum::<f64>()).sqrt() * 0.5;
            if clearance.radius(d) > CULL * half + cell {
                continue;
            }
            if (0..3).all(|k| hi[k] - lo[k] == 1) {
                bricks.push(lo);
                continue;
            }
            // Split each side longer than one brick.
            let mids: [Vec<(usize, usize)>; 3] = std::array::from_fn(|k| if hi[k] - lo[k] > 1 { let m = (lo[k] + hi[k]) / 2; vec![(lo[k], m), (m, hi[k])] } else { vec![(lo[k], hi[k])] });
            for x in &mids[0] {
                for y in &mids[1] {
                    for z in &mids[2] {
                        next.push(([x.0, y.0, z.0], [x.1, y.1, z.1]));
                    }
                }
            }
        }
        blocks = next;
    }

    // ---- the bricks' cells: their corners, and the surface cells among them
    let mut queue: Vec<[usize; 3]> = Vec::new();
    for b in &bricks {
        for z in 0..BRICK {
            for y in 0..BRICK {
                for x in 0..BRICK {
                    let i = [b[0] * BRICK + x, b[1] * BRICK + y, b[2] * BRICK + z];
                    if (0..3).all(|k| i[k] < n[k]) && store.visit(i) {
                        queue.push(i);
                    }
                }
            }
        }
    }

    // ---- follow the surface: visit every cell across a crossing edge
    let mut surface: Vec<[usize; 3]> = Vec::new();
    while !queue.is_empty() {
        let mut need: Vec<[usize; 3]> = Vec::new();
        for i in &queue {
            for c in 0..8 {
                let k = cell_corner(*i, c);
                let (block, p) = store.at(k);
                if !block.asked[p] {
                    block.asked[p] = true;
                    need.push(k);
                }
            }
        }
        fill(&mut store, need);
        let mut next = Vec::new();
        for i in queue {
            let v: [f64; 8] = std::array::from_fn(|c| store.value(cell_corner(i, c)));
            let inside = v.map(|x| x < 0.0);
            if inside.iter().all(|s| *s) || inside.iter().all(|s| !*s) {
                continue;
            }
            surface.push(i);
            for &(a, b, axis) in &EDGES {
                if inside[a] == inside[b] {
                    continue;
                }
                // The four cells round this edge.
                let at = cell_corner(i, a);
                let (u, w) = ((axis + 1) % 3, (axis + 2) % 3);
                for (du, dw) in [(0usize, 0usize), (1, 0), (0, 1), (1, 1)] {
                    if at[u] < du || at[w] < dw {
                        continue;
                    }
                    let mut j = at;
                    j[u] -= du;
                    j[w] -= dw;
                    if (0..3).all(|k| j[k] < n[k]) && store.visit(j) {
                        next.push(j);
                    }
                }
            }
        }
        queue = next;
    }

    // ---- the crossings: one per crossing edge (shared by its four cells), its point and the
    // field's normal there, each found once
    let corner_values: Arc<Vec<[f64; 8]>> = Arc::new(surface.iter().map(|i| std::array::from_fn(|c| store.value(cell_corner(*i, c)))).collect());
    let mut points: Vec<Vec3d> = Vec::new();
    let edges: Arc<Vec<[u32; 12]>> = Arc::new(
        surface
            .iter()
            .zip(corner_values.iter())
            .map(|(i, v)| {
                let mut ids = [NONE; 12];
                for (e, &(a, b, axis)) in EDGES.iter().enumerate() {
                    if (v[a] < 0.0) == (v[b] < 0.0) {
                        continue;
                    }
                    let (ca, cb) = (cell_corner(*i, a), cell_corner(*i, b));
                    let (block, p) = store.at(ca);
                    if block.crossing[p][axis] == NONE {
                        block.crossing[p][axis] = points.len() as u32;
                        points.push(grid.corner(ca).lerp(grid.corner(cb), crossing_t(v[a], v[b])));
                    }
                    ids[e] = block.crossing[p][axis];
                }
                ids
            })
            .collect(),
    );
    let points = Arc::new(points);
    let normals = Arc::new(normals(&field, &points));

    // ---- each surface cell's polygons, in parallel
    let surface = Arc::new(surface);
    let chunks = (makepad_csg_math::thread_count() * 4).max(1);
    let size = surface.len().div_ceil(chunks).max(16);
    let g = grid;
    let tasks: Vec<_> = (0..surface.len().div_ceil(size))
        .map(|c| {
            let (surface, corner_values, edges, points, normals) = (surface.clone(), corner_values.clone(), edges.clone(), points.clone(), normals.clone());
            move || {
                (c * size..((c + 1) * size).min(surface.len()))
                    .map(|s| surface_cell(g.corner(surface[s]), g.corner(cell_corner(surface[s], 7)), corner_values[s], edges[s], &points, &normals))
                    .collect::<Vec<_>>()
            }
        })
        .collect();
    let cells: Vec<SurfaceCell> = makepad_csg_math::thread_pool::parallel_for(tasks).into_iter().flatten().collect();

    // ---- the mesh: one vertex per crossing, a fan per polygon
    let mut mesh = TriMesh::new();
    let mut vertex = vec![NONE; points.len()];
    for (s, sc) in cells.iter().enumerate() {
        for (cycle, centre) in &sc.polygons {
            let ids: Vec<u32> = cycle
                .iter()
                .map(|k| {
                    let c = edges[s][*k as usize] as usize;
                    if vertex[c] == NONE {
                        vertex[c] = mesh.add_vertex(points[c]);
                    }
                    vertex[c]
                })
                .collect();
            if ids.len() == 3 {
                mesh.add_triangle(ids[0], ids[1], ids[2]);
                continue;
            }
            let c = mesh.add_vertex(*centre);
            for k in 0..ids.len() {
                mesh.add_triangle(c, ids[k], ids[(k + 1) % ids.len()]);
            }
        }
    }
    mesh
}

/// A surface crossing in millimetres and its unit outward normal.
#[derive(Clone, Copy, Debug)]
pub struct HermiteSample {
    pub pos: [f64; 3],
    pub normal: [f64; 3],
}

/// Minimise the sum of squared tangent-plane residuals in mass-point coordinates,
/// retaining the mass point along unconstrained directions. Clamp the result to the cell.
/// Empty input selects the cell centre.
pub fn solve_cell_qef(samples: &[HermiteSample], cell_min: [f64; 3], cell_max: [f64; 3]) -> [f64; 3] {
    if samples.is_empty() {
        return std::array::from_fn(|i| cell_min[i] + 0.5 * (cell_max[i] - cell_min[i]));
    }
    let origin = samples[0].pos;
    let mass: [f64; 3] =
        std::array::from_fn(|i| origin[i] + samples.iter().map(|s| s.pos[i] - origin[i]).sum::<f64>() / samples.len() as f64);
    let mut gram = [[0.0; 3]; 3];
    let mut rhs = [0.0; 3];
    for s in samples {
        let residual: f64 = (0..3).map(|i| s.normal[i] * (s.pos[i] - mass[i])).sum();
        for i in 0..3 {
            rhs[i] += s.normal[i] * residual;
            for j in 0..3 {
                gram[i][j] += s.normal[i] * s.normal[j];
            }
        }
    }

    // Diagonalise the symmetric Gram matrix with Jacobi rotations. Each column
    // of axes tracks an eigenvector, including the free direction along a crease.
    let mut axes = [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]];
    let trace = gram[0][0] + gram[1][1] + gram[2][2];
    for _ in 0..12 {
        let mut rotated = false;
        for (i, j) in [(0, 1), (0, 2), (1, 2)] {
            let off = gram[i][j];
            if off.abs() <= f64::EPSILON * trace {
                continue;
            }
            rotated = true;
            let tau = (gram[j][j] - gram[i][i]) / (2.0 * off);
            let t = tau.signum() / (tau.abs() + tau.hypot(1.0));
            let c = 1.0 / t.hypot(1.0);
            let s = t * c;
            gram[i][i] -= t * off;
            gram[j][j] += t * off;
            gram[i][j] = 0.0;
            gram[j][i] = 0.0;
            let k = 3 - i - j;
            let (a, b) = (gram[k][i], gram[k][j]);
            gram[k][i] = c * a - s * b;
            gram[i][k] = gram[k][i];
            gram[k][j] = s * a + c * b;
            gram[j][k] = gram[k][j];
            for axis in &mut axes {
                let (a, b) = (axis[i], axis[j]);
                axis[i] = c * a - s * b;
                axis[j] = s * a + c * b;
            }
        }
        if !rotated {
            break;
        }
    }

    let mut point = mass;
    let cutoff = trace * 1e-8;
    for i in 0..3 {
        let eigen = gram[i][i];
        if eigen <= 0.0 {
            continue;
        }
        // Taper the inverse continuously to zero below the rank threshold.
        let inverse = if eigen >= cutoff { 1.0 / eigen } else { (eigen / cutoff) / cutoff };
        let offset = (0..3).map(|r| axes[r][i] * rhs[r]).sum::<f64>() * inverse;
        for r in 0..3 {
            point[r] += axes[r][i] * offset;
        }
    }
    std::array::from_fn(|i| point[i].clamp(cell_min[i], cell_max[i]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shape::{SdfNode, SdfOp};
    use std::collections::HashMap;

    #[test]
    fn qef_recovers_sharp_box_corner_and_edge_exact() {
        let planes = [
            HermiteSample { pos: [0.2, 0.7, 0.3], normal: [1., 0., 0.] },
            HermiteSample { pos: [0.8, 0.4, 0.7], normal: [0., 1., 0.] },
            HermiteSample { pos: [0.6, 0.8, 0.9], normal: [0., 0., 1.] },
        ];
        for (count, expect) in [(3, [0.2, 0.4, 0.9]), (2, [0.2, 0.4, 0.5])] {
            let p = solve_cell_qef(&planes[..count], [0.; 3], [1.; 3]);
            assert!((0..3).all(|i| (p[i] - expect[i]).abs() < 1e-6), "{count} planes: {p:?}");
        }
        // A rotated crease exercises the off-diagonal Gram matrix. Only its
        // free Z coordinate should follow the mass point.
        let u = std::f64::consts::FRAC_1_SQRT_2;
        let oblique = [
            HermiteSample { pos: [0.1, 0.5, 0.8], normal: [u, u, 0.] },
            HermiteSample { pos: [0.6, 0.8, 0.4], normal: [-u, u, 0.] },
            HermiteSample { pos: [0.4, 0.2, 0.6], normal: [u, u, 0.] },
        ];
        let p = solve_cell_qef(&oblique, [0.; 3], [1.; 3]);
        assert!((0..3).all(|i| (p[i] - [0.2, 0.4, 0.6][i]).abs() < 1e-6), "rotated crease: {p:?}");
        let mut outside = planes;
        outside[0].pos[0] = -0.5;
        assert_eq!(solve_cell_qef(&outside, [0.; 3], [1.; 3])[0], 0.);
        for tilt in [-1e-9, 0., 1e-9] {
            let samples = [
                HermiteSample { pos: [0.1, 0.2, 0.5], normal: [0., 0., 1.] },
                HermiteSample { pos: [0.9, 0.8, 0.500001], normal: [tilt, 0., 1.] },
            ];
            let p = solve_cell_qef(&samples, [0.; 3], [1.; 3]);
            assert!((0..3).all(|i| (p[i] - [0.5, 0.5, 0.5000005][i]).abs() < 1e-6), "near-planar fan: {p:?}");
        }
    }

    struct Node(SdfNode, f64);
    impl Sdf3 for Node {
        fn distance(&self, p: Vec3d) -> f64 {
            crate::shape::distance(&self.0, p) * self.1
        }
    }

    /// Every edge shared by exactly two triangles in opposite directions.
    fn closed(m: &TriMesh) -> bool {
        let (open, many, flipped) = defects(m);
        if open + many + flipped > 0 {
            eprintln!("defects: open {open}, more than two {many}, same direction {flipped}");
        }
        !m.triangles.is_empty() && open + many + flipped == 0
    }

    fn defects(m: &TriMesh) -> (usize, usize, usize) {
        let mut d: HashMap<(u32, u32), i32> = HashMap::new();
        let mut u: HashMap<(u32, u32), i32> = HashMap::new();
        for t in &m.triangles {
            for k in 0..3 {
                let (a, b) = (t[k], t[(k + 1) % 3]);
                *d.entry((a, b)).or_default() += 1;
                *u.entry((a.min(b), a.max(b))).or_default() += 1;
            }
        }
        let open = u.values().filter(|n| **n == 1).count();
        let many = u.values().filter(|n| **n > 2).count();
        let flipped = d.values().filter(|n| **n > 1).count();
        (open, many, flipped)
    }

    fn volume(m: &TriMesh) -> f64 {
        m.triangles.iter().map(|t| {
            let (a, b, c) = (m.vertices[t[0] as usize], m.vertices[t[1] as usize], m.vertices[t[2] as usize]);
            a.dot(b.cross(c)) / 6.0
        }).sum()
    }

    fn mesh(n: SdfNode, scale: f64, lo: f64, hi: f64, cell: f64) -> TriMesh {
        mesh_surface(Arc::new(Node(n, scale)), Vec3d::new(lo, lo, lo), Vec3d::new(hi, hi, hi), cell, Clearance::uniform(1.0))
    }

    fn at(p: [f64; 3], of: SdfNode) -> SdfNode {
        SdfNode::Transform { at: p, rotate: [0.0; 3], scale: 1.0, of: Box::new(of) }
    }

    #[test]
    fn a_sphere_is_closed_with_its_volume() {
        let m = mesh(SdfNode::Sphere { radius: 10.0 }, 1.0, -10.0, 10.0, 0.5);
        assert!(closed(&m));
        let v = 4.0 / 3.0 * std::f64::consts::PI * 1000.0;
        assert!((volume(&m) - v).abs() < v * 0.01, "{}", volume(&m));
    }

    #[test]
    fn touching_sheets_stay_manifold() {
        // Two spheres a hair apart and a thin torus: saddle faces and two sheets per cell.
        for gap in [0.01, 0.13, 0.27, 0.5] {
            let n = SdfNode::Combine { op: SdfOp::Union, blend: 0.0, of: vec![at([-3.0 - gap * 0.5, 0.0, 0.0], SdfNode::Sphere { radius: 3.0 }), at([3.0 + gap * 0.5, 0.1, 0.05], SdfNode::Sphere { radius: 3.0 })] };
            assert!(closed(&mesh(n, 1.0, -7.0, 7.0, 0.7)), "gap {gap}");
        }
        assert!(closed(&mesh(SdfNode::Torus { radius: 5.0, tube: 0.3 }, 1.0, -6.0, 6.0, 0.45)));
    }

    #[test]
    fn a_clipped_surface_is_capped() {
        // A gyroid fills its box: the box's faces close it.
        let m = mesh(SdfNode::Gyroid { period: 4.0, wall: 0.6 }, 1.0, -4.0, 4.0, 0.3);
        assert!(closed(&m));
    }

    /// A flat ellipsoid's estimate overstates how deep a point lies, by up to its radii's ratio,
    /// most in the plane of its long radii: a brick centred there reads far more than the
    /// distance to a small ball just over its face, which no surface leads to from elsewhere.
    /// Culled at the shape's bound, the ball is meshed as whole as with no culling at all.
    #[test]
    fn a_ball_over_a_flat_ellipsoid_is_meshed() {
        let centre = [1.0, 1.0, 1.25];
        let ball = at(centre, SdfNode::Sphere { radius: 0.5 });
        let root = SdfNode::Combine { op: SdfOp::Union, blend: 0.0, of: vec![SdfNode::Ellipsoid { radii: [100.0, 100.0, 0.5] }, ball] };
        let shape = crate::SdfShape { root, min: [-100.0, -100.0, -0.5], max: [100.0, 100.0, 1.75], materials: Vec::new() };
        // the bricks next to the ellipsoid's middle plane are centred on it
        let near = |c: Clearance| {
            let m = mesh_surface(shape.field(), Vec3d::new(-100.0, -100.0, -1.0), Vec3d::new(100.0, 100.0, 2.0), 0.5, c);
            m.vertices.iter().filter(|v| (**v - Vec3d::new(centre[0], centre[1], centre[2])).length() < 1.0).count()
        };
        let (got, all) = (near(shape.clearance()), near(Clearance::uniform(f64::INFINITY)));
        assert!(all > 10 && got == all, "the ball over the flat ellipsoid is meshed whole: {got} of its {all} vertices at {:?}", shape.clearance());
    }

    #[test]
    fn a_field_that_is_no_distance_is_still_traced_whole() {
        // Distances scaled by 0.2: the culling undershoots, the surface following does not.
        let full = mesh(SdfNode::Sphere { radius: 10.0 }, 1.0, -10.0, 10.0, 0.5);
        let slow = mesh(SdfNode::Sphere { radius: 10.0 }, 0.2, -10.0, 10.0, 0.5);
        assert!(closed(&slow));
        assert_eq!(full.triangles.len(), slow.triangles.len());
    }
}
