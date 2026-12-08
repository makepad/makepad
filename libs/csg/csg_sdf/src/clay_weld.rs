//! At-rest replacement of the CAD surface inside a sculpt island. The exterior
//! and the contour cells consume the very same directed CAD section segments.
//! A shared vertex index on each side closes the seam.

use crate::surface_mesh::{solve_cell_qef, HermiteSample};
use makepad_csg_math::{dvec3, Vec3d};
use makepad_csg_mesh::{bvh::Bvh, is_flat, mesh::TriMesh, FLAT_HEIGHT};
use std::collections::HashMap;

/// A closed composite and the partition of its triangle count.
#[derive(Clone, Debug)]
pub struct WeldedComposite {
    pub mesh: TriMesh,
    /// CAD triangles copied verbatim outside the imprint.
    pub preserved_base_tris: usize,
    /// Clipped exterior triangles and fans touching the boundary of the box.
    pub collar_tris: usize,
    /// Surface triangles in the interior cells.
    pub island_tris: usize,
}

type P = [f64; 3];
type Index = [usize; 3];
type Edge = (Index, usize);
type Segment = (u32, u32);
type Field<'a> = dyn Fn(P) -> f64 + 'a;
type Normal<'a> = dyn Fn(P) -> P + 'a;

fn xyz(p: Vec3d) -> P {
    [p.x, p.y, p.z]
}
fn vec([x, y, z]: P) -> Vec3d {
    dvec3(x, y, z)
}

struct Grid {
    lo: P,
    h: f64,
    n: Index,
    tolerance: f64,
}

impl Grid {
    fn at(&self, i: Index) -> P {
        std::array::from_fn(|k| self.plane(k, i[k]))
    }
    fn plane(&self, k: usize, i: usize) -> f64 {
        self.lo[k] + i as f64 * self.h
    }
    fn cell_at(&self, p: P) -> Index {
        std::array::from_fn(|k| (((p[k] - self.lo[k]) / self.h).floor() as usize).min(self.n[k] - 1))
    }
    fn boundary(&self, i: Index, k: usize) -> bool {
        i[k] == 0 || i[k] == self.n[k]
    }
}

/// Choose a transverse translation at the same pitch. On each axis exclude
/// the projections of CAD vertices and all vertices introduced by the earlier
/// axes' grid planes. Thus no CAD vertex lies on a plane, no CAD edge meets
/// two planes at once, and no grid corner lies in a CAD triangle. Only a
/// collar with a lattice contact pays for this construction.
fn transverse_grid(base: &TriMesh, bounds: (P, P), grid: &mut Grid, clay_lattice: bool) -> Result<(), String> {
    let patch = Box3 { lo: vec(bounds.0) - Vec3d::all(2. * grid.h), hi: vec(bounds.1) + Vec3d::all(4. * grid.h) };
    let triangles: Vec<_> = base
        .triangles
        .iter()
        .map(|t| t.map(|i| base.vertices[i as usize]))
        .filter(|&[a, b, c]| patch.overlaps(Box3 { lo: a.min(b).min(c), hi: a.max(b).max(c) }))
        .collect();
    for axis in 0..3 {
        let mut phases = vec![0., 1.];
        let mut exclude = |p: Vec3d| phases.push(((bounds.0[axis] - p.component(axis)) / grid.h).rem_euclid(1.));
        // Grid planes crossed by an edge on a previously placed axis.
        let crossings = |a: Vec3d, b: Vec3d, k: usize, emit: &mut dyn FnMut(usize, Vec3d)| {
            let (x, y) = (a.component(k), b.component(k));
            let first = ((x.min(y) - grid.lo[k]) / grid.h).ceil().max(0.) as usize;
            let last = ((x.max(y) - grid.lo[k]) / grid.h).floor().min(grid.n[k] as f64) as isize;
            if last >= 0 {
                for i in first..=last as usize {
                    let plane = grid.plane(k, i);
                    if x.min(y) < plane && plane < x.max(y) {
                        emit(i, a.lerp(b, (plane - x) / (y - x)));
                    }
                }
            }
        };
        for &[a, b, c] in &triangles {
            for p in [a, b, c] {
                exclude(p);
            }
            let mut sections = HashMap::new();
            for (p, q) in [(a, b), (b, c), (c, a)] {
                for k in 0..axis {
                    crossings(p, q, k, &mut |i, p| {
                        exclude(p);
                        if axis == 2 && k == 0 {
                            if let Some(q) = sections.remove(&i) {
                                crossings(p, q, 1, &mut |_, p| exclude(p));
                            } else {
                                sections.insert(i, p);
                            }
                        }
                    });
                }
            }
        }
        phases.sort_unstable_by(f64::total_cmp);
        let margin = 4. * grid.tolerance / grid.h;
        let mut gaps = phases.windows(2).filter(|w| w[1] - w[0] > 2. * margin);
        let gap = if clay_lattice { gaps.next() } else { gaps.max_by(|a, b| (a[1] - a[0]).total_cmp(&(b[1] - b[0]))) };
        let gap = gap.ok_or("no transverse collar plane at mesh coordinate precision")?;
        let half_gap = (gap[1] - gap[0]) * 0.5;
        let shift = gap[0] + if clay_lattice { half_gap.min(margin.max(1e-5)) } else { half_gap };
        grid.lo[axis] = bounds.0[axis] - (1. + shift) * grid.h;
    }
    Ok(())
}

fn step(mut i: Index, k: usize) -> Index {
    i[k] += 1;
    i
}

/// Which edges of the original triangle a vertex lies on. A clipping plane
/// cutting an original edge preserves that provenance exactly.
#[derive(Clone, Copy)]
struct Corner {
    id: u32,
    sides: u8,
}

#[derive(Default)]
struct Collar {
    /// The two triangles incident on a cut edge get the same intersection.
    intersections: HashMap<(u32, u32, usize, usize), u32>,
    /// Directed as the surface being inserted.
    faces: HashMap<Index, Vec<Segment>>,
    /// CAD crossings on boundary grid edges, shared with the interior grid faces.
    edges: HashMap<Edge, Vec<u32>>,
}

enum ClipError {
    LatticeContact,
    InvalidHull,
}

impl Collar {
    fn intersect(&mut self, mesh: &mut TriMesh, grid: &Grid, a: Corner, b: Corner, axis: usize, i: usize) -> Corner {
        let v = grid.plane(axis, i);
        let id = *self.intersections.entry((a.id.min(b.id), a.id.max(b.id), axis, i)).or_insert_with(|| {
            let (p, q) = (mesh.vertices[a.id as usize], mesh.vertices[b.id as usize]);
            if p.component(axis) == v {
                return a.id;
            }
            if q.component(axis) == v {
                return b.id;
            }
            let t = (v - p.component(axis)) / (q.component(axis) - p.component(axis));
            let mut r = xyz(p.lerp(q, t));
            r[axis] = v;
            mesh.add_vertex(vec(r))
        });
        Corner { id, sides: a.sides & b.sides }
    }

    fn clip(&mut self, mesh: &mut TriMesh, grid: &Grid, mut ring: Vec<Corner>) -> Vec<Corner> {
        for k in 0..3 {
            for i in [0, grid.n[k]] {
                if ring.is_empty() {
                    return ring;
                }
                let v = grid.plane(k, i);
                let inside = |p: Vec3d| if i == 0 { p.component(k) >= v } else { p.component(k) <= v };
                let mut out = Vec::new();
                let mut a = *ring.last().unwrap();
                for b in ring {
                    let pa = mesh.vertices[a.id as usize];
                    let pb = mesh.vertices[b.id as usize];
                    if inside(pa) != inside(pb) && pa.component(k) != v && pb.component(k) != v {
                        out.push(self.intersect(mesh, grid, a, b, k, i));
                    }
                    if inside(pb) {
                        out.push(b);
                    }
                    a = b;
                }
                ring = out;
            }
        }
        ring
    }

    /// Split a true section segment only where it crosses a grid line on the
    /// box face. Retain all the subedges for both the CAD and the cell fan.
    fn section(
        &mut self,
        mesh: &mut TriMesh,
        grid: &Grid,
        a: Corner,
        b: Corner,
        face: usize,
        side: usize,
        hull: &mut Vec<Corner>,
    ) -> Result<(), ClipError> {
        let (p, q) = (xyz(mesh.vertices[a.id as usize]), xyz(mesh.vertices[b.id as usize]));
        let mut cuts = Vec::new();
        for axis in [(face + 1) % 3, (face + 2) % 3] {
            // A section ending on an interior grid line, or running down it,
            // has ambiguous edge ownership. Select a transverse lattice before
            // extracting any cells.
            for x in [p[axis], q[axis]] {
                let i = ((x - grid.lo[axis]) / grid.h).round() as usize;
                if i > 0 && i < grid.n[axis] && (grid.plane(axis, i) - x).abs() <= grid.tolerance {
                    return Err(ClipError::LatticeContact);
                }
            }
            let min = p[axis].min(q[axis]);
            let max = p[axis].max(q[axis]);
            let first = (((min - grid.lo[axis]) / grid.h).floor() as usize).saturating_sub(1).max(1);
            let last = (((max - grid.lo[axis]) / grid.h).ceil() as usize).min(grid.n[axis] - 1);
            for i in first..=last {
                let v = grid.plane(axis, i);
                if min < v && v < max {
                    cuts.push(((v - p[axis]) / (q[axis] - p[axis]), axis, i));
                }
            }
        }
        cuts.sort_by(|a, b| a.0.total_cmp(&b.0));
        let length = (vec(p) - vec(q)).length();
        if cuts.windows(2).any(|w| (w[1].0 - w[0].0) * length <= grid.tolerance) {
            return Err(ClipError::LatticeContact);
        }
        let mut prev = a;
        for (_, axis, i) in cuts {
            let c = self.intersect(mesh, grid, a, b, axis, i);
            self.face_segment(mesh, grid, prev.id, c.id);
            let mut edge = grid.cell_at(xyz(mesh.vertices[c.id as usize]));
            edge[axis] = i;
            edge[face] = side;
            self.edges.entry((edge, 3 - face - axis)).or_default().push(c.id);
            hull.push(c);
            prev = c;
        }
        self.face_segment(mesh, grid, prev.id, b.id);

        // At a box edge two face sections meet. Their endpoint is itself a
        // grid-edge crossing; each adjacent face registers the same vertex.
        for (c, pos) in [(a, p), (b, q)] {
            for axis in [(face + 1) % 3, (face + 2) % 3] {
                let i = ((pos[axis] - grid.lo[axis]) / grid.h).round() as usize;
                if i <= grid.n[axis] && pos[axis] == grid.plane(axis, i) {
                    let mut edge = grid.cell_at(pos);
                    edge[axis] = i;
                    edge[face] = side;
                    self.edges.entry((edge, 3 - face - axis)).or_default().push(c.id);
                }
            }
        }
        Ok(())
    }

    fn face_segment(&mut self, mesh: &TriMesh, grid: &Grid, a: u32, b: u32) {
        let mid = mesh.vertices[a as usize].lerp(mesh.vertices[b as usize], 0.5);
        self.faces.entry(grid.cell_at(xyz(mid))).or_default().push((a, b));
    }

    fn exterior(&mut self, out: &mut WeldedComposite, base: &TriMesh, grid: &Grid, ti: usize) -> Result<(), ClipError> {
        let tri = base.triangles[ti];
        let verts = tri.map(|i| base.vertices[i as usize]);
        let outside = (0..3)
            .any(|k| verts.iter().all(|p| p.component(k) < grid.lo[k]) || verts.iter().all(|p| p.component(k) > grid.plane(k, grid.n[k])));
        if !outside
            && verts.iter().any(|p| {
                (0..3).any(|k| [grid.lo[k], grid.plane(k, grid.n[k])].iter().any(|v| (p.component(k) - v).abs() <= grid.tolerance))
            })
        {
            return Err(ClipError::LatticeContact);
        }
        let original = std::array::from_fn::<_, 3, _>(|j| Corner { id: tri[j], sides: (1 << j) | (1 << ((j + 2) % 3)) });
        let ring = if outside { Vec::new() } else { self.clip(&mut out.mesh, grid, original.to_vec()) };
        let tag = base.tag(ti);
        if ring.len() < 3 {
            out.mesh.add_tagged_triangle(tri[0], tri[1], tri[2], tag);
            out.preserved_base_tris += 1;
            return Ok(());
        }
        let mut hull = Vec::new();
        for j in 0..ring.len() {
            let (a, b) = (ring[j], ring[(j + 1) % ring.len()]);
            hull.push(a);
            let p = out.mesh.vertices[a.id as usize];
            let q = out.mesh.vertices[b.id as usize];
            for k in 0..3 {
                for side in [0, grid.n[k]] {
                    if p.component(k) == grid.plane(k, side) && q.component(k) == grid.plane(k, side) {
                        self.section(&mut out.mesh, grid, a, b, k, side, &mut hull)?;
                    }
                }
            }
        }
        // Grow the convex clipped polygon back to its original triangle.
        // Each visible hull edge sweeps exactly one exterior triangle. In
        // particular a section wholly inside one large CAD triangle works
        // without bridging a hole or splitting a neighbouring untouched face.
        let normal = base.triangle_normal_unnormalized(ti);
        for c in original {
            if hull.iter().any(|v| v.id == c.id) {
                continue;
            }
            let pc = out.mesh.vertices[c.id as usize];
            let visible: Vec<_> = (0..hull.len())
                .map(|i| {
                    let (a, b) = (hull[i], hull[(i + 1) % hull.len()]);
                    let (pa, pb) = (out.mesh.vertices[a.id as usize], out.mesh.vertices[b.id as usize]);
                    a.sides & b.sides & c.sides == 0 && (pb - pa).cross(pc - pa).dot(normal) < 0.
                })
                .collect();
            let start = (0..hull.len()).find(|&i| !visible[i] && visible[(i + hull.len() - 1) % hull.len()]);
            let Some(start) = start else { return Err(ClipError::InvalidHull) };
            let mut grown = vec![c, hull[start]];
            for j in 0..hull.len() {
                let i = (start + j) % hull.len();
                let (a, b) = (hull[i], hull[(i + 1) % hull.len()]);
                if visible[i] {
                    out.mesh.add_tagged_triangle(b.id, a.id, c.id, tag);
                    out.collar_tris += 1;
                } else {
                    grown.push(b);
                }
            }
            hull = grown;
        }
        Ok(())
    }
}

struct Island<'a> {
    bounds: (P, P),
    sdf: &'a Field<'a>,
    hermite: Option<&'a Normal<'a>>,
    pristine: Option<&'a Field<'a>>,
    cad: Bvh,
}

impl Island<'_> {
    fn value(&self, p: P) -> f64 {
        if (0..3).any(|k| p[k] < self.bounds.0[k] || p[k] > self.bounds.1[k]) {
            self.cad.signed_distance(vec(p))
        } else {
            (self.sdf)(p)
        }
    }

    fn gradient(&self, p: P, h: f64) -> P {
        let grad = std::array::from_fn(|k| {
            let (mut a, mut b) = (p, p);
            a[k] -= h;
            b[k] += h;
            self.value(b) - self.value(a)
        });
        xyz(vec(grad).normalize())
    }

    fn normal(&self, p: P, h: f64) -> P {
        if let Some(hermite) = self.hermite {
            // The input is a field, without a stroke-history mask. Compare the
            // two zero sets at this crossing. The callback may also return zero
            // where the caller's clay data records a modified cell.
            let weight = if (0..3).any(|k| p[k] < self.bounds.0[k] || p[k] > self.bounds.1[k]) {
                1.
            } else if let Some(pristine) = self.pristine {
                pristine(p)
            } else {
                let d = self.cad.closest(vec(p)).map_or(f64::INFINITY, |hit| hit.0);
                (2. - 2. * d / (h * 1e-5)).clamp(0., 1.)
            };
            if weight > 0. {
                let exact = vec(hermite(p)).normalize();
                if exact.is_finite() && exact != Vec3d::ZERO {
                    if weight >= 1. {
                        return xyz(exact);
                    }
                    let grid = vec(self.gradient(p, h * 1e-3));
                    return xyz(grid.lerp(exact, weight * weight * (3. - 2. * weight)).normalize());
                }
            }
        }
        self.gradient(p, h * 1e-3)
    }

    fn root(&self, a: P, b: P, va: f64, vb: f64) -> Result<P, String> {
        let at = |t| xyz(vec(a).lerp(vec(b), t));
        let (mut lo, mut hi, mut v0, mut v1) = (0., 1., va, vb);
        // Keep a bracket for a sampled clay field as well as an analytic one.
        while hi - lo > 1e-8 {
            let t = (lo + hi) * 0.5;
            let v = self.value(at(t));
            if !v.is_finite() {
                return Err("non-finite sculpt field at an edge crossing".into());
            }
            if v == 0. {
                lo = t;
                hi = t;
                break;
            }
            if (v < 0.) == (va < 0.) {
                lo = t;
                v0 = v;
            } else {
                hi = t;
                v1 = v;
            }
        }
        // Separate the distinct incident edges of a zero-valued grid corner.
        let t = lo + (hi - lo) * (v0 / (v0 - v1));
        Ok(at(t.clamp(1e-7, 1. - 1e-7)))
    }
}

struct Cells<'a> {
    grid: Grid,
    collar: Collar,
    island: Island<'a>,
    /// Only edges and faces crossed by the surface need entries.
    roots: HashMap<Edge, u32>,
    faces: HashMap<Edge, Vec<Segment>>,
    normals: HashMap<u32, P>,
}

impl Cells<'_> {
    fn normal(&mut self, mesh: &TriMesh, id: u32) -> P {
        *self.normals.entry(id).or_insert_with(|| self.island.normal(xyz(mesh.vertices[id as usize]), self.grid.h))
    }

    fn crossings(&mut self, mesh: &mut TriMesh, edge: Edge, a: f64, b: f64) -> Result<Vec<u32>, String> {
        let (i, axis) = edge;
        if (0..3).any(|k| k != axis && self.grid.boundary(i, k)) {
            let ids = self.collar.edges.get(&edge).cloned().unwrap_or_default();
            if (ids.len() % 2 == 1) != ((a < 0.) != (b < 0.)) {
                return Err(format!("CAD section and corner signs disagree on grid edge {edge:?}"));
            }
            return Ok(ids);
        }
        if (a < 0.) == (b < 0.) {
            return Ok(Vec::new());
        }
        if let Some(&id) = self.roots.get(&edge) {
            return Ok(vec![id]);
        }
        let p = self.island.root(self.grid.at(i), self.grid.at(step(i, axis)), a, b)?;
        let id = mesh.add_vertex(vec(p));
        self.roots.insert(edge, id);
        Ok(vec![id])
    }

    /// The contour as seen from the positive axis, from entry into the solid
    /// to exit on the CCW perimeter. A saddle connects through its centre's
    /// side. More than one CAD crossing on a boundary edge is legal.
    fn face(&mut self, mesh: &mut TriMesh, i: Index, axis: usize, values: [f64; 4]) -> Result<Vec<Segment>, String> {
        if let Some(segments) = self.faces.remove(&(i, axis)) {
            return Ok(segments);
        }
        let (u, v) = ((axis + 1) % 3, (axis + 2) % 3);
        let perimeter = [(i, u), (step(i, u), v), (step(i, v), u), (i, v)];
        let mut cuts = Vec::new();
        for (k, edge) in perimeter.into_iter().enumerate() {
            let (a, b) = (values[k], values[(k + 1) % 4]);
            let mut ids = if k < 2 { self.crossings(mesh, edge, a, b)? } else { self.crossings(mesh, edge, b, a)? };
            if k >= 2 {
                ids.reverse();
            }
            let mut inside = a < 0.;
            for id in ids {
                inside = !inside;
                cuts.push((k, id, inside));
            }
        }
        let mut segments = Vec::new();
        if cuts.is_empty() {
            return Ok(segments);
        }
        let min = self.grid.at(i);
        let max = self.grid.at(step(step(i, u), v));
        let center = vec(min).lerp(vec(max), 0.5);
        let center_value = self.island.value(xyz(center));
        if !center_value.is_finite() {
            return Err("non-finite sculpt field on a grid face".into());
        }
        for k in 0..cuts.len() {
            let (side, a, inside_arc) = cuts[k];
            let (next_side, b, _) = cuts[(k + 1) % cuts.len()];
            if inside_arc == (center_value < 0.) {
                continue;
            }
            let (from, to) = if inside_arc { (a, b) } else { (b, a) };
            let (pa, pb) = (mesh.vertices[a as usize], mesh.vertices[b as usize]);
            let mut bend = None;
            if side == next_side {
                // Both ends on one grid edge: take the arc through the face
                // interior, within the wedge from this edge to the centre.
                let mid = xyz(pa.lerp(pb, 0.5));
                let vmid = self.island.value(mid);
                let p = if (vmid < 0.) == inside_arc && vmid.is_finite() {
                    self.island.root(mid, xyz(center), vmid, center_value)?
                } else {
                    xyz(vec(mid).lerp(center, 0.5))
                };
                bend = Some(vec(p));
            } else if self.island.hermite.is_some() && cuts.len() == 2 {
                // A CAD crease crosses this face at the intersection of its two
                // tangent lines in the face. The cell QEF then connects the
                // two face creases (or several of them at a corner).
                let normals = [self.normal(mesh, a), self.normal(mesh, b)];
                if vec(normals[0]).dot(vec(normals[1])) < 0.99 {
                    let samples = std::array::from_fn::<_, 2, _>(|j| {
                        let mut n = normals[j];
                        n[axis] = 0.;
                        HermiteSample { pos: xyz([pa, pb][j]), normal: xyz(vec(n).normalize()) }
                    });
                    let p = solve_cell_qef(&samples, min, max);
                    let inset = self.grid.h * 1e-7;
                    if [u, v].iter().all(|&d| p[d] > min[d] + inset && p[d] < max[d] - inset) {
                        bend = Some(vec(p));
                    }
                }
            }
            if let Some(p) = bend {
                let m = mesh.add_vertex(p);
                segments.extend([(from, m), (m, to)]);
            } else {
                segments.push((from, to));
            }
        }
        self.faces.insert((i, axis), segments.clone());
        Ok(segments)
    }

    fn cell(&mut self, out: &mut WeldedComposite, i: Index, values: [f64; 8]) -> Result<(), String> {
        let mut segments = self.collar.faces.remove(&i).unwrap_or_default();
        if segments.is_empty() && values.iter().all(|v| (*v < 0.) == (values[0] < 0.)) {
            return Ok(());
        }
        let in_collar = (0..3).any(|k| i[k] == 0 || i[k] + 1 == self.grid.n[k]);
        for axis in 0..3 {
            let (u, v) = ((axis + 1) % 3, (axis + 2) % 3);
            for high in [false, true] {
                let face = if high { step(i, axis) } else { i };
                if self.grid.boundary(face, axis) {
                    continue;
                }
                let c = (high as usize) << axis;
                let vs = [c, c | 1 << u, c | 1 << u | 1 << v, c | 1 << v].map(|j| values[j]);
                for (a, b) in self.face(&mut out.mesh, face, axis, vs)? {
                    segments.push(if high { (a, b) } else { (b, a) });
                }
            }
        }
        let mut next = HashMap::new();
        for &(a, b) in &segments {
            if next.insert(a, b).is_some() {
                return Err(format!("branching surface contour in cell {i:?}"));
            }
        }
        let lo = self.grid.at(i);
        let hi = self.grid.at(i.map(|x| x + 1));
        for (start, _) in segments {
            if !next.contains_key(&start) {
                continue;
            }
            let mut ring = Vec::new();
            let mut a = start;
            loop {
                ring.push(a);
                a = next.remove(&a).ok_or_else(|| format!("open surface contour in cell {i:?}"))?;
                if a == start {
                    break;
                }
            }
            if ring.len() < 3 {
                return Err(format!("collapsed surface contour in cell {i:?}"));
            }
            let samples: Vec<_> = ring
                .iter()
                .map(|&id| HermiteSample { pos: xyz(out.mesh.vertices[id as usize]), normal: self.normal(&out.mesh, id) })
                .collect();
            // The open interval makes a fan embedded for any simple contour
            // on this convex cell, including a contour on just one box face.
            let inset = self.grid.h * 1e-6;
            let q = solve_cell_qef(&samples, lo.map(|x| x + inset), hi.map(|x| x - inset));
            let center = out.mesh.add_vertex(vec(q));
            for j in 0..ring.len() {
                out.mesh.add_triangle(center, ring[j], ring[(j + 1) % ring.len()]);
            }
            if in_collar {
                out.collar_tris += ring.len();
            } else {
                out.island_tris += ring.len();
            }
        }
        Ok(())
    }

    fn extract(&mut self, out: &mut WeldedComposite) -> Result<(), String> {
        let [nx, ny, nz] = self.grid.n;
        let width = nx + 1;
        let len = width.checked_mul(ny + 1).ok_or("island sampling plane exceeds address space")?;
        let mut lower = Vec::new();
        let mut upper = Vec::new();
        for z in 0..=nz {
            upper.clear();
            upper.try_reserve(len).map_err(|e| e.to_string())?;
            for y in 0..=ny {
                for x in 0..=nx {
                    let v = self.island.value(self.grid.at([x, y, z]));
                    if !v.is_finite() {
                        return Err("non-finite sculpt field at a grid corner".into());
                    }
                    upper.push(v);
                }
            }
            if z > 0 {
                for y in 0..ny {
                    for x in 0..nx {
                        let values = std::array::from_fn(|c| {
                            let s: &Vec<f64> = if c & 4 == 0 { &lower } else { &upper };
                            s[x + (c & 1) + width * (y + ((c >> 1) & 1))]
                        });
                        self.cell(out, [x, y, z - 1], values)?;
                    }
                }
            }
            std::mem::swap(&mut lower, &mut upper);
        }
        Ok(())
    }
}

/// Replace the base surface within the island with the negative-inside sculpt
/// field at the requested pitch (mm). A one-cell CAD collar outside the field's
/// bounds supplies the exact seam. The field includes the unmodified solid;
/// the optional Hermite callback supplies its exact CAD normals at crossings.
pub fn weld_clay_composite(
    base: &TriMesh,
    island_bounds: (P, P),
    island_sdf: &Field<'_>,
    base_hermite: Option<&Normal<'_>>,
    pitch_mm: f64,
) -> Result<WeldedComposite, String> {
    weld(base, island_bounds, island_sdf, base_hermite, None, pitch_mm)
}

/// Weld a materialized sparse clay island with the same base field used to
/// author its bricks. Compare stored lattice values in quantized units, so a
/// pristine brick (including pristine cells of a modified brick) keeps the
/// original analytic crossings and Hermite normals even on curved CAD.
pub fn weld_clay_island(
    base: &TriMesh,
    clay: &crate::clay::ClayIsland,
    base_sdf: &Field<'_>,
    base_hermite: Option<&Normal<'_>>,
) -> Result<WeldedComposite, String> {
    use crate::clay::{AbsentBrick, ClayBrickEntry, BAND_HALF_CELLS, BRICK_DIM, QUANT_MAX};
    let Some(bounds) = clay.bounds else {
        verify_watertight_manifold(base)?;
        return Ok(WeldedComposite { mesh: base.clone(), preserved_base_tris: base.triangles.len(), collar_tris: 0, island_tris: 0 });
    };
    let h = f64::from(clay.pitch);
    let band = h * f64::from(BAND_HALF_CELLS);
    let units = f64::from(QUANT_MAX) / f64::from(BAND_HALF_CELLS);
    // Edge refinement and gradient probes repeatedly query the same lattice
    // cell. Cache just that cell; the sampler never materializes a clay brick.
    let last = std::cell::Cell::new(None);
    let sample = |p: P| {
        let coords = p.map(|x| x / h);
        let cell = coords.map(|x| x.floor() as i32);
        let read = || {
            std::array::from_fn::<_, 8, _>(|j| {
                let at: [i32; 3] = std::array::from_fn(|k| cell[k] + ((j >> k) & 1) as i32);
                let dim = BRICK_DIM as i32;
                let stored = match clay.bricks.get(at.map(|x| x.div_euclid(dim))) {
                    Some(ClayBrickEntry::Data(brick)) => {
                        let [x, y, z] = at.map(|x| x.rem_euclid(dim) as usize);
                        brick.sdf[x + BRICK_DIM * (y + BRICK_DIM * z)]
                    }
                    Some(ClayBrickEntry::Absent(AbsentBrick::SolidInterior)) => -QUANT_MAX,
                    Some(ClayBrickEntry::Absent(AbsentBrick::EmptyExterior)) => QUANT_MAX,
                    _ => return None,
                };
                // Same f64 rounding and saturation as clay's lattice materialization.
                let original = ((base_sdf(at.map(|v| f64::from(v) * h)) / h * units)
                    .round()
                    .clamp(-f64::from(QUANT_MAX), f64::from(QUANT_MAX))) as i16;
                Some((original, stored))
            })
        };
        let corners = match last.get() {
            Some((at, corners)) if at == cell => corners,
            _ => {
                let corners = read();
                last.set(Some((cell, corners)));
                corners
            }
        };
        let exact = base_sdf(p).clamp(-band, band);
        let (mut changed, mut delta, mut gridding_error) = (0., 0., 0.);
        for (j, corner) in corners.into_iter().enumerate() {
            let Some((original, stored)) = corner else { continue };
            let weight: f64 = (0..3)
                .map(|k| {
                    let t = coords[k] - f64::from(cell[k]);
                    if j & (1 << k) == 0 {
                        1. - t
                    } else {
                        t
                    }
                })
                .product();
            gridding_error += weight * (f64::from(original) * (h / units) - exact);
            if stored != original {
                changed += weight;
                delta += weight * (f64::from(stored) - f64::from(original)) * (h / units);
            }
        }
        // Trilinear edits remain continuous across brick/cell faces. At zero
        // edited weight the field is exact CAD, at unit weight it is the
        // stored clay interpolant. Every authored lattice value is retained.
        (exact + delta + changed * gridding_error, (1. - changed).clamp(0., 1.))
    };
    weld(base, bounds, &|p| sample(p).0, base_hermite, Some(&|p| sample(p).1), h)
}

fn imprint(base: &TriMesh, grid: &Grid) -> Result<(WeldedComposite, Collar, Vec<Vec3d>), ClipError> {
    let mut out = WeldedComposite { mesh: TriMesh::new(), preserved_base_tris: 0, collar_tris: 0, island_tris: 0 };
    out.mesh.vertices.clone_from(&base.vertices);
    let mut collar = Collar::default();
    let mut corner_normals = Vec::new();
    for ti in 0..base.triangles.len() {
        let first = out.mesh.triangles.len();
        collar.exterior(&mut out, base, grid, ti)?;
        if let Some(normals) = base.exact_normals() {
            let original = &normals[ti * 3..ti * 3 + 3];
            let (a, b, c) = base.triangle_vertices(ti);
            let normal = (b - a).cross(c - a);
            for &t in &out.mesh.triangles[first..] {
                if t == base.triangles[ti] {
                    corner_normals.extend_from_slice(original);
                } else {
                    for id in t {
                        let p = out.mesh.vertices[id as usize];
                        let u = (b - p).cross(c - p).dot(normal) / normal.length_sq();
                        let v = (c - p).cross(a - p).dot(normal) / normal.length_sq();
                        corner_normals.push((original[0] * u + original[1] * v + original[2] * (1. - u - v)).normalize());
                    }
                }
            }
        }
    }
    Ok((out, collar, corner_normals))
}

fn weld(
    base: &TriMesh,
    island_bounds: (P, P),
    island_sdf: &Field<'_>,
    base_hermite: Option<&Normal<'_>>,
    pristine: Option<&Field<'_>>,
    pitch_mm: f64,
) -> Result<WeldedComposite, String> {
    let (min, max) = island_bounds;
    if !pitch_mm.is_finite() || pitch_mm <= 0. || (0..3).any(|k| !min[k].is_finite() || !max[k].is_finite() || min[k] >= max[k]) {
        return Err("expected finite increasing island bounds and positive pitch".into());
    }
    verify_watertight_manifold(base)?;
    let scale = min.into_iter().chain(max).map(f64::abs).fold(pitch_mm, f64::max);
    let tolerance = FLAT_HEIGHT.max(scale * 16. * f64::EPSILON);
    if pitch_mm <= 32. * tolerance {
        return Err("island pitch is below mesh coordinate precision".into());
    }
    // Keep materialized cells aligned with the authored lattice. A generic
    // continuous field can start staggered on its three axes.
    let phase = if pristine.is_some() { [0.; 3] } else { [0.5, 0.25, 0.125] };
    let lo = std::array::from_fn(|k| min[k] - (1. + phase[k]) * pitch_mm);
    let spans: P = std::array::from_fn(|k| ((max[k] - min[k]) / pitch_mm).ceil() + 4.);
    if spans.iter().any(|&v| !v.is_finite() || v >= usize::MAX as f64) {
        return Err("island lattice exceeds index precision".into());
    }
    let mut grid = Grid { lo, h: pitch_mm, n: spans.map(|x| x as usize), tolerance };
    let imprinted = match imprint(base, &grid) {
        Err(ClipError::LatticeContact) => {
            transverse_grid(base, island_bounds, &mut grid, pristine.is_some())?;
            imprint(base, &grid)
        }
        result => result,
    };
    let (mut out, mut collar, mut corner_normals) = imprinted.map_err(|e| match e {
        ClipError::InvalidHull => "could not triangulate the clipped CAD face",
        ClipError::LatticeContact => "CAD section below mesh coordinate precision on the collar",
    })?;
    for (&(_, axis), cuts) in &mut collar.edges {
        cuts.sort_by(|&a, &b| out.mesh.vertices[a as usize].component(axis).total_cmp(&out.mesh.vertices[b as usize].component(axis)));
        cuts.dedup();
    }
    let island = Island { bounds: island_bounds, sdf: island_sdf, hermite: base_hermite, pristine, cad: Bvh::build(base) };
    let mut cells = Cells { grid, collar, island, roots: HashMap::new(), faces: HashMap::new(), normals: HashMap::new() };
    let first_island = out.mesh.triangles.len();
    cells.extract(&mut out)?;
    if base.exact_normals().is_some() {
        for t in first_island..out.mesh.triangles.len() {
            corner_normals.extend([out.mesh.triangle_normal_unnormalized(t).normalize(); 3]);
        }
        out.mesh.corner_normals = corner_normals;
    }
    // Clipping creates intermediate vertices and the sculpture may remove
    // former extrema. Only referenced vertices belong in the composite bounds.
    let mut remap = vec![u32::MAX; out.mesh.vertices.len()];
    let mut used = Vec::new();
    for t in &mut out.mesh.triangles {
        for id in t {
            let new = &mut remap[*id as usize];
            if *new == u32::MAX {
                *new = used.len() as u32;
                used.push(out.mesh.vertices[*id as usize]);
            }
            *id = *new;
        }
    }
    out.mesh.vertices = used;
    verify_watertight_manifold(&out.mesh)?;
    Ok(out)
}

#[derive(Clone, Copy)]
struct Box3 {
    lo: Vec3d,
    hi: Vec3d,
}

impl Box3 {
    fn empty() -> Self {
        Self { lo: Vec3d::all(f64::INFINITY), hi: Vec3d::all(f64::NEG_INFINITY) }
    }
    fn add(&mut self, p: Vec3d) {
        self.lo = self.lo.min(p);
        self.hi = self.hi.max(p);
    }
    fn overlaps(self, b: Self) -> bool {
        (0..3).all(|k| self.lo.component(k) <= b.hi.component(k) && b.lo.component(k) <= self.hi.component(k))
    }
    fn contains(self, p: Vec3d) -> bool {
        self.lo.min(p) == self.lo && self.hi.max(p) == self.hi
    }
}

/// Does this pair meet anywhere beyond its common indexed vertices or edge?
fn overlap(mesh: &TriMesh, a: [u32; 3], b: [u32; 3]) -> bool {
    use makepad_csg_math::{orient2d, orient3d};
    let side = |t: [u32; 3], v| {
        if t.contains(&v) {
            return 0.;
        }
        let [p, q, r] = t.map(|i| mesh.vertices[i as usize]);
        orient3d(p, q, r, mesh.vertices[v as usize])
    };
    let sa = a.map(|i| side(b, i));
    let sb = b.map(|i| side(a, i));
    let separate = |s: [f64; 3]| s.iter().all(|&d| d > 0.) || s.iter().all(|&d| d < 0.);
    if separate(sa) || separate(sb) {
        return false;
    }
    let shared = a.iter().filter(|v| b.contains(v)).count();
    if shared == 3 {
        return true;
    }
    if shared == 2 && sa.iter().any(|&s| s != 0.) {
        return false;
    }
    for (tri, s, other) in [(a, sa, b), (b, sb, a)] {
        let [p, q, r] = other.map(|i| mesh.vertices[i as usize]);
        let k = (q - p).cross(r - p).dominant_axis();
        let uv = |p: Vec3d| (p.component((k + 1) % 3), p.component((k + 2) % 3));
        let turn = |p, q, r| {
            let ((a, b), (c, d), (e, f)) = (uv(p), uv(q), uv(r));
            orient2d(a, b, c, d, e, f)
        };
        let within = |s: [f64; 3]| s.iter().all(|&f| f >= 0.) || s.iter().all(|&f| f <= 0.);
        for i in 0..3 {
            let j = (i + 1) % 3;
            let (v, w) = (mesh.vertices[tri[i] as usize], mesh.vertices[tri[j] as usize]);
            if s[i] == 0. && !other.contains(&tri[i]) && within([turn(p, q, v), turn(q, r, v), turn(r, p, v)]) {
                return true;
            }
            if s[i] == 0. && s[j] == 0. {
                for (u, t) in [(p, q), (q, r), (r, p)] {
                    let crosses = |x: f64, y: f64| (x < 0. && y > 0.) || (x > 0. && y < 0.);
                    if crosses(turn(v, w, u), turn(v, w, t)) && crosses(turn(u, t, v), turn(u, t, w)) {
                        return true;
                    }
                }
            } else if s[i] != 0. && s[j] != 0. && (s[i] < 0.) != (s[j] < 0.) {
                if within([orient3d(v, w, p, q), orient3d(v, w, q, r), orient3d(v, w, r, p)]) {
                    return true;
                }
            }
        }
    }
    false
}

struct Tree {
    bounds: Box3,
    range: std::ops::Range<usize>,
    children: Option<Box<[Tree; 2]>>,
}

impl Tree {
    fn build(faces: &mut [usize], first: usize, boxes: &[Box3]) -> Self {
        let mut bounds = Box3::empty();
        for &face in faces.iter() {
            bounds.add(boxes[face].lo);
            bounds.add(boxes[face].hi);
        }
        let range = first..first + faces.len();
        let children = if faces.len() <= 8 {
            None
        } else {
            let mid = faces.len() / 2;
            let axis = (bounds.hi - bounds.lo).dominant_axis();
            let center = |i: usize| boxes[i].lo.component(axis) + boxes[i].hi.component(axis);
            faces.select_nth_unstable_by(mid, |&a, &b| center(a).total_cmp(&center(b)));
            let (l, r) = faces.split_at_mut(mid);
            Some(Box::new([Self::build(l, first, boxes), Self::build(r, first + mid, boxes)]))
        };
        Tree { bounds, range, children }
    }

    fn check(&self, b: &Self, faces: &[usize], boxes: &[Box3], mesh: &TriMesh) -> Result<(), String> {
        if self.range.start >= b.range.end || !self.bounds.overlaps(b.bounds) {
            return Ok(());
        }
        if let Some(ab) = &self.children {
            if b.children.is_none() || self.range.len() >= b.range.len() {
                ab[0].check(b, faces, boxes, mesh)?;
                return ab[1].check(b, faces, boxes, mesh);
            }
        }
        if let Some(cd) = &b.children {
            self.check(&cd[0], faces, boxes, mesh)?;
            return self.check(&cd[1], faces, boxes, mesh);
        }
        for i in self.range.clone() {
            for j in b.range.clone().skip_while(|&j| j <= i) {
                let (a, b) = (faces[i], faces[j]);
                if boxes[a].overlaps(boxes[b]) && overlap(mesh, mesh.triangles[a], mesh.triangles[b]) {
                    return Err(format!("triangles {a} and {b} intersect beyond their shared boundary"));
                }
            }
        }
        Ok(())
    }
}

/// Check oriented half-edge twins, single-cycle vertex links, geometric
/// degeneracy and intersections. Outer shells must face out, cavity shells in.
pub fn verify_watertight_manifold(mesh: &TriMesh) -> Result<(), String> {
    if mesh.triangles.is_empty() {
        return Err("empty solid".into());
    }
    if !mesh.tags.is_empty() && mesh.tags.len() != mesh.triangles.len() {
        return Err("invalid triangle tag count".into());
    }
    let mut edges = HashMap::new();
    let mut twin = vec![usize::MAX; 3 * mesh.triangles.len()];
    let mut links = vec![(0usize, 0usize); mesh.vertices.len()];
    let mut boxes = Vec::with_capacity(mesh.triangles.len());
    for (i, &t) in mesh.triangles.iter().enumerate() {
        if t.iter().any(|&v| v as usize >= mesh.vertices.len()) {
            return Err(format!("invalid vertex index on triangle {i}"));
        }
        let [p, q, r] = t.map(|v| mesh.vertices[v as usize]);
        if !p.is_finite() || !q.is_finite() || !r.is_finite() || is_flat(p, q, r) {
            return Err(format!("degenerate triangle {i}"));
        }
        boxes.push(Box3 { lo: p.min(q).min(r), hi: p.max(q).max(r) });
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            let h = 3 * i + k;
            if edges.insert((a, b), h).is_some() {
                return Err(format!("repeated directed edge {a} -> {b}"));
            }
            if let Some(&j) = edges.get(&(b, a)) {
                twin[h] = j;
                twin[j] = h;
            }
            links[a as usize].0 = h;
            links[a as usize].1 += 1;
        }
    }
    drop(edges);
    if let Some(h) = twin.iter().position(|&i| i == usize::MAX) {
        return Err(format!("open edge on triangle {}", h / 3));
    }
    for (v, &(first, count)) in links.iter().enumerate().filter(|(_, l)| l.1 > 0) {
        let mut h = first;
        let mut degree = 0;
        loop {
            h = twin[(h / 3) * 3 + (h + 2) % 3];
            degree += 1;
            if h == first {
                break;
            }
        }
        if degree != count {
            return Err(format!("disconnected surface fans at vertex {v}"));
        }
    }

    let mut order: Vec<_> = (0..boxes.len()).collect();
    let tree = Tree::build(&mut order, 0, &boxes);
    tree.check(&tree, &order, &boxes, mesh)?;

    let mut visited = vec![false; boxes.len()];
    let mut shells = Vec::new();
    for seed in 0..boxes.len() {
        if visited[seed] {
            continue;
        }
        let probe = mesh.vertices[mesh.triangles[seed][0] as usize];
        let mut volume6 = 0.;
        let mut bounds = Box3::empty();
        let mut shell = Vec::new();
        let mut stack = vec![seed];
        visited[seed] = true;
        while let Some(t) = stack.pop() {
            shell.push(t);
            bounds.add(boxes[t].lo);
            bounds.add(boxes[t].hi);
            let [a, b, c] = mesh.triangles[t].map(|v| mesh.vertices[v as usize] - probe);
            volume6 += a.dot(b.cross(c));
            for h in &twin[3 * t..3 * t + 3] {
                let other = h / 3;
                if !visited[other] {
                    visited[other] = true;
                    stack.push(other);
                }
            }
        }
        shells.push((probe, bounds, volume6, shell));
    }
    for (i, (p, _, volume, faces)) in shells.iter().enumerate() {
        let mut cavity = false;
        for (j, (_, bounds, _, tris)) in shells.iter().enumerate() {
            if i == j || !bounds.contains(*p) {
                continue;
            }
            let angle: f64 = tris
                .iter()
                .map(|&t| {
                    let [a, b, c] = mesh.triangles[t].map(|v| (mesh.vertices[v as usize] - *p).normalize());
                    a.dot(b.cross(c)).atan2(1. + a.dot(b) + b.dot(c) + c.dot(a))
                })
                .sum();
            if angle.abs() > std::f64::consts::PI {
                cavity = !cavity;
            }
        }
        if !volume.is_finite() || *volume == 0. || (*volume < 0.) != cavity {
            return Err(format!("incorrect shell orientation at triangle {}", faces[0]));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_csg_mesh::{make_unit_cube, mesh_volume};

    #[test]
    fn weld_clay_composite_is_watertight_manifold_and_preserves_exterior() {
        let mut base = make_unit_cube();
        for p in &mut base.vertices {
            *p = dvec3(p.x * 40., p.y * 40., p.z * 20.);
        }
        base.tags = (1..=12).collect();
        base.corner_normals = (0..12).flat_map(|i| [base.triangle_normal_unnormalized(i).normalize(); 3]).collect();
        let radius = 3.;
        let sdf = |[x, y, z]: P| (z - 10.).min((x * x + y * y + (z - 10.) * (z - 10.)).sqrt() - radius);
        // The initial grid's Z plane lands exactly on the top face, forcing the
        // transverse imprint as well as splitting the two top triangles.
        let out = weld_clay_composite(&base, ([-4., -4., 9.0625], [4., 4., 14.]), &sdf, Some(&|_| [0., 0., 1.]), 0.5).unwrap();
        assert!(verify_watertight_manifold(&out.mesh).is_ok());
        assert_eq!(out.preserved_base_tris, 10, "only the two top triangles meet the island");
        for i in 2..12 {
            let original = base.triangles[i].map(|id| base.vertices[id as usize]);
            assert!(
                out.mesh.triangles.iter().enumerate().any(|(t, tri)| out.mesh.tag(t) == base.tag(i)
                    && tri.map(|id| out.mesh.vertices[id as usize]) == original
                    && out.mesh.corner_normals[3 * t..3 * t + 3] == base.corner_normals[3 * i..3 * i + 3]),
                "exterior triangle {i} changed"
            );
        }
        assert!(out.collar_tris > 0 && out.island_tris > 0);
        assert_eq!(out.mesh.triangles.len(), out.preserved_base_tris + out.collar_tris + out.island_tris);
        let added = mesh_volume(&out.mesh) - 40. * 40. * 20.;
        let hemisphere = 2. / 3. * std::f64::consts::PI * radius.powi(3);
        assert!((added - hemisphere).abs() < 0.04 * hemisphere, "added {added}, expected {hemisphere}");
    }

    #[test]
    fn materialized_clay_keeps_the_analytic_cad_corner_in_its_interior() {
        let mut base = make_unit_cube();
        let size = dvec3(1.38, 1.7, 1.12);
        for p in &mut base.vertices {
            *p = dvec3(p.x * size.x, p.y * size.y, p.z * size.z);
        }
        let sdf = |p| {
            let q = vec(p).abs() - size * 0.5;
            q.max(Vec3d::ZERO).length() + q.x.max(q.y).max(q.z).min(0.)
        };
        let normal = |p| {
            let q = vec(p).abs() - size * 0.5;
            let k = if q.x >= q.y && q.x >= q.z {
                0
            } else if q.y >= q.z {
                1
            } else {
                2
            };
            let mut n = [0.; 3];
            n[k] = p[k].signum();
            n
        };
        let mut clay = crate::clay::ClayIsland::new(0.25);
        clay.materialize_region([0.; 3], [0.; 3], &sdf);
        let out = weld_clay_island(&base, &clay, &sdf, Some(&normal)).unwrap();
        for corner in &base.vertices {
            let error = out.mesh.vertices.iter().map(|p| p.distance(*corner)).fold(f64::INFINITY, f64::min);
            assert!(error < 1e-6, "CAD corner {corner:?} moved {error} mm in a pristine clay brick");
        }
        assert!((mesh_volume(&out.mesh) - mesh_volume(&base)).abs() < 1e-6);
        let at = [0., 0., size.z * 0.5];
        clay.apply_dab(
            &crate::clay::ClayDab { op: crate::clay::ClayBrushOp::ClayCarve, a: at, b: at, radius: 0.45, strength: 1., plane: None, color: None, finish: None },
            &sdf,
        );
        let carved = weld_clay_island(&base, &clay, &sdf, Some(&normal)).unwrap();
        assert!(mesh_volume(&carved.mesh) < mesh_volume(&base) - 0.1);
        for corner in &base.vertices {
            let error = carved.mesh.vertices.iter().map(|p| p.distance(*corner)).fold(f64::INFINITY, f64::min);
            assert!(error < 1e-6, "local carve rounded CAD corner {corner:?} by {error} mm");
        }
    }

    #[test]
    fn oblique_collar_inside_one_large_cad_triangle_preserves_a_recess() {
        let n = dvec3(-0.2, 0.1, 1.).normalize();
        let mut base = make_unit_cube();
        for p in &mut base.vertices {
            *p = dvec3(40. * p.x, 40. * p.y, 20. * p.z + 8. * p.x - 4. * p.y);
        }
        let center = dvec3(7., -4., 11.8);
        let sdf = |p: P| {
            let d = vec(p) - center;
            d.dot(n).max(1. - d.length())
        };
        let out = weld_clay_composite(&base, (xyz(center - Vec3d::all(1.3)), xyz(center + Vec3d::all(1.3))), &sdf, None, 0.2).unwrap();
        assert_eq!(out.preserved_base_tris, 11);
        let removed = mesh_volume(&base) - mesh_volume(&out.mesh);
        assert!((removed - std::f64::consts::TAU / 3.).abs() < 0.1, "hemispherical recess volume {removed}");
    }

    #[test]
    fn manifold_checks_tangent_shells_intersections_and_cavity_orientation() {
        let cube = make_unit_cube();
        let mut hollow = cube.clone();
        let mut inner = cube.clone();
        for p in &mut inner.vertices {
            *p = *p * 0.5;
        }
        hollow.merge(&inner);
        assert!(verify_watertight_manifold(&hollow).is_err(), "cavity faces must point into the void");
        for t in &mut hollow.triangles[12..] {
            t.swap(1, 2);
        }
        verify_watertight_manifold(&hollow).unwrap();
        for offset in [Vec3d::ZERO, dvec3(0.4, 0.6, 0.8), Vec3d::ONE] {
            let mut second = cube.clone();
            for p in &mut second.vertices {
                *p = *p + offset;
            }
            let mut mesh = cube.clone();
            mesh.merge(&second);
            assert!(verify_watertight_manifold(&mesh).is_err(), "overlap or contact at {offset:?}");
        }
    }
}
