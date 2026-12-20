//! Deterministic solid Voronoi fracture in mesh-local metres (Y up).
//! Bake once on a worker. A piece index is a stable bit in all masks for
//! the same input buffers and recipe. No spatial grid or sampled surface.
#![forbid(unsafe_code)]

use makepad_csg_math::{dvec3, Vec3d as V};
use std::collections::BTreeSet;
use std::ops::Range;

mod triangulate;
#[cfg(test)]
mod tests;

/// Flat draw buffers. Indices form outward-facing triangles. Normals and
/// UVs are per vertex, materials per triangle. Empty attribute streams
/// request face normals, zero UVs or material zero respectively.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FractureMesh {
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub indices: Vec<u32>,
    pub material_ids: Vec<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AnchorRule {
    Bottom,
    /// Perimeter of a panel, ignoring its shortest (thickness) axis.
    Edges,
    None,
    /// The plane dot(normal, position) = offset.
    Plane { normal: [f32; 3], offset: f32 },
    /// A closed support region in mesh space.
    Box { min: [f32; 3], max: [f32; 3] },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FractureSpec {
    pub seed: u64,
    pub piece_count: u8,
    /// Target and clustering strength in 0..=1.
    pub impact_bias: Option<([f32; 3], f32)>,
    pub anchor: AnchorRule,
    pub interior_material: u16,
}

impl Default for FractureSpec {
    fn default() -> Self {
        Self {
            seed: 0,
            piece_count: 16,
            impact_bias: None,
            anchor: AnchorRule::Bottom,
            interior_material: 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CellSet {
    pub original: FractureMesh,
    pub spec: FractureSpec,
    pub pieces: Vec<FracturePiece>,
    pub anchored_mask: u64,
}

impl CellSet {
    pub fn full_mask(&self) -> u64 {
        u64::MAX >> (64 - self.pieces.len())
    }

    /// The live broad-phase boxes and closed triangle colliders, in bit order.
    pub fn surviving(&self, mask: u64) -> impl Iterator<Item = (usize, &FracturePiece)> {
        self.pieces.iter().enumerate().filter(move |(i, _)| mask & (1 << i) != 0)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct FracturePiece {
    pub mesh: FractureMesh,
    pub aabb: [[f32; 3]; 2],
    pub center_of_mass: [f32; 3],
    /// Cubic metres, also mass for unit density.
    pub volume: f64,
    pub anchored: bool,
    pub neighbors: u64,
    sections: Vec<Section>,
}

// Disjoint vertex/index ranges let assembly copy whole visible surfaces.
#[derive(Clone, Debug, PartialEq)]
struct Section {
    hidden_by: u64,
    vertices: Range<usize>,
    triangles: Range<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FractureError {
    InvalidSpec,
    InvalidMesh,
    OpenOrInconsistentSurface,
    DegenerateCell,
    InvalidCut,
}

impl std::fmt::Display for FractureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "mesh fracture failed ({self:?})")
    }
}

impl std::error::Error for FractureError {}

type Result<T> = std::result::Result<T, FractureError>;

fn wide([x, y, z]: [f32; 3]) -> V {
    dvec3(x as f64, y as f64, z as f64)
}

fn narrow(p: V) -> [f32; 3] {
    [p.x as f32, p.y as f32, p.z as f32]
}

fn bounds(mut points: impl Iterator<Item = [f32; 3]>) -> [[f32; 3]; 2] {
    let mut lo = wide(points.next().unwrap());
    let mut hi = lo;
    for p in points {
        lo = lo.min(wide(p));
        hi = hi.max(wide(p));
    }
    [narrow(lo), narrow(hi)]
}

impl FractureSpec {
    fn validate(self) -> Result<()> {
        let valid_anchor = match self.anchor {
            AnchorRule::Plane { normal, offset } => {
                wide(normal).is_finite() && wide(normal) != V::ZERO && offset.is_finite()
            }
            AnchorRule::Box { min, max } => {
                wide(min).is_finite() && wide(max).is_finite() && (0..3).all(|i| min[i] <= max[i])
            }
            _ => true,
        };
        if !valid_anchor || !(2..=64).contains(&self.piece_count)
            || self.impact_bias.is_some_and(|(p, t)| !wide(p).is_finite() || !(0.0..=1.0).contains(&t))
        {
            return Err(FractureError::InvalidSpec);
        }
        Ok(())
    }
}

impl FractureMesh {
    fn triangle(&self, t: usize) -> [usize; 3] {
        std::array::from_fn(|i| self.indices[3 * t + i] as usize)
    }

    fn points(&self, t: usize) -> [V; 3] {
        self.triangle(t).map(|i| wide(self.positions[i]))
    }

    fn source_faces(&self) -> Result<Vec<Face>> {
        let n = self.positions.len();
        if self.indices.is_empty() || self.indices.len() % 3 != 0
            || self.indices.iter().any(|&v| v as usize >= n)
            || ![0, n].contains(&self.normals.len()) || ![0, n].contains(&self.uvs.len())
            || ![0, self.indices.len() / 3].contains(&self.material_ids.len())
            || self.positions.iter().chain(&self.normals).flatten().any(|x| !x.is_finite())
            || self.uvs.iter().flatten().any(|x| !x.is_finite())
        {
            return Err(FractureError::InvalidMesh);
        }
        // Weld positions only for topology. Attribute seams remain independent.
        let key = |i: usize| self.positions[i].map(|x| if x == 0.0 { 0 } else { x.to_bits() });
        let mut edges = BTreeSet::new();
        let mut faces = Vec::with_capacity(self.indices.len() / 3);
        let origin = wide(self.positions[self.indices[0] as usize]);
        let mut volume = 0.0;
        for t in 0..self.indices.len() / 3 {
            let [a, b, c] = self.points(t);
            let normal = (b - a).cross(c - a);
            if normal == V::ZERO {
                return Err(FractureError::InvalidMesh);
            }
            volume += (a - origin).dot(normal);
            let [i, j, k] = self.triangle(t).map(key);
            for (p, q) in [(i, j), (j, k), (k, i)] {
                if !edges.insert((p, q)) {
                    return Err(FractureError::OpenOrInconsistentSurface);
                }
            }
            faces.push(Face {
                kind: Surface::Exterior(t),
                normal,
                edges: vec![[a, b], [b, c], [c, a]],
            });
        }
        if edges.iter().any(|&(p, q)| !edges.contains(&(q, p))) {
            return Err(FractureError::OpenOrInconsistentSurface);
        }
        if volume <= 0.0 {
            return Err(FractureError::InvalidMesh);
        }
        Ok(faces)
    }
}

// SplitMix64. Open unit interval, fixed number of significant bits and no
// platform libm calls. All tie breaks use original face/site order.
struct Random(u64);

impl Random {
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        (((x ^ (x >> 31)) >> 12) as f64 + 0.5) / 4503599627370496.0
    }
}

// Sample a chord through a random projected surface triangle. This avoids
// empty sites in arches, hollow columns and thin diagonal panels. Paired
// crossings are the intervals of solid material along the chord.
struct Sampler<'a> {
    faces: &'a [Face],
    axis: V,
    cumulative_area: Vec<f64>,
    hits: Vec<f64>,
}

// Signed distance along an axis-aligned line. Orient the projected
// triangle consistently, then include just one side of each shared edge.
fn crossing([a, b, c]: [V; 3], normal: V, p: V, axis: V) -> Option<f64> {
    let d = axis.dot(normal);
    if d == 0.0 {
        return None;
    }
    for (from, to) in [(a, b), (b, c), (c, a)] {
        let edge = if d > 0.0 { to - from } else { from - to };
        let side = axis.dot(edge.cross(p - from));
        if side < 0.0 {
            return None;
        }
        if side == 0.0 {
            let i = axis.dominant_axis();
            let u = edge.component((i + 1) % 3);
            let v = edge.component((i + 2) % 3);
            if u < 0.0 || (u == 0.0 && v <= 0.0) {
                return None;
            }
        }
    }
    Some((a - p).dot(normal) / d)
}

impl<'a> Sampler<'a> {
    fn new(faces: &'a [Face]) -> Self {
        let area = faces.iter().fold(V::ZERO, |s, f| s + f.normal.abs());
        let axis = [V::X, V::Y, V::Z][area.dominant_axis()];
        let mut sum = 0.0;
        let cumulative_area = faces.iter().map(|f| {
            sum += f.normal.dot(axis).abs();
            sum
        }).collect();
        Self { faces, axis, cumulative_area, hits: Vec::new() }
    }

    fn spans(&mut self, p: V) -> &[[f64; 2]] {
        self.hits.clear();
        for f in self.faces {
            let tri = [f.edges[0][0], f.edges[1][0], f.edges[2][0]];
            if let Some(t) = crossing(tri, f.normal, p, self.axis) {
                self.hits.push(t);
            }
        }
        self.hits.sort_unstable_by(f64::total_cmp);
        self.hits.as_chunks::<2>().0
    }

    fn candidate(&mut self, rng: &mut Random) -> Result<V> {
        let pick = rng.unit() * self.cumulative_area.last().unwrap();
        let i = self.cumulative_area.partition_point(|&v| v < pick);
        let f = &self.faces[i];
        let [a, b] = f.edges[0];
        let c = f.edges[1][1];
        let u = rng.unit().sqrt();
        let p = a.lerp(b.lerp(c, rng.unit()), u);
        let axis = self.axis;
        let spans = self.spans(p);
        let len: f64 = spans.iter().map(|[a, b]| b - a).sum();
        let mut offset = rng.unit() * len;
        for &[a, b] in spans {
            if offset < b - a {
                return Ok(p + axis * (a + offset));
            }
            offset -= b - a;
        }
        Err(FractureError::DegenerateCell)
    }

    fn sites(&mut self, spec: FractureSpec) -> Result<Vec<V>> {
        let mut rng = Random(spec.seed);
        let mut sites = Vec::with_capacity(spec.piece_count as usize);
        for _ in 0..spec.piece_count {
            // Best of four keeps some jitter while discouraging tiny slivers.
            let mut best = V::ZERO;
            let mut score = -1.0;
            for _ in 0..4 {
                let p = self.candidate(&mut rng)?;
                let separation = sites.iter().fold(f64::INFINITY, |s, &q| s.min(p.distance_sq(q)));
                if separation > score {
                    best = p;
                    score = separation;
                }
            }
            if let Some((target, strength)) = spec.impact_bias {
                let p = best.lerp(wide(target), strength as f64 * rng.unit());
                if self.spans(p).iter().any(|[a, b]| *a < 0.0 && *b > 0.0) {
                    best = p;
                }
            }
            sites.push(best);
        }
        Ok(sites)
    }
}

#[derive(Clone, Copy)]
enum Surface {
    Exterior(usize),
    Cut(usize),
}

// Directed boundaries also represent disjoint contours and holes. Cutting
// these before triangulation avoids propagating artificial diagonal edges
// into the next cap (and T-junctions where three cells meet).
#[derive(Clone)]
struct Face {
    kind: Surface,
    normal: V,
    edges: Vec<[V; 2]>,
}

fn clip(faces: &mut Vec<Face>, site: V, other: V, neighbor: usize) -> Result<()> {
    let normal = other - site;
    let mid = (site + other) * 0.5;
    let mut cap = Vec::new();
    let mut crossings = Vec::new();
    for face in faces.iter_mut() {
        crossings.clear();
        face.edges.retain_mut(|edge| {
            let [a, b] = *edge;
            let da = (a - mid).dot(normal);
            let db = (b - mid).dot(normal);
            if da <= 0.0 && db <= 0.0 {
                return true;
            }
            if da > 0.0 && db > 0.0 {
                return false;
            }
            // Always interpolate from the inside endpoint. Both incident
            // faces get bit-identical coordinates even at an attribute seam.
            let exits = da <= 0.0;
            let p = if exits { a.lerp(b, da / (da - db)) } else { b.lerp(a, db / (db - da)) };
            edge[exits as usize] = p;
            crossings.push((p, exits));
            edge[0] != edge[1]
        });
        if crossings.len() > 2 {
            let axis = normal.cross(face.normal).dominant_axis();
            crossings.sort_unstable_by(|(a, _), (b, _)| a.component(axis).total_cmp(&b.component(axis)));
        }
        let (pairs, rest) = crossings.as_chunks::<2>();
        if !rest.is_empty() {
            return Err(FractureError::InvalidCut);
        }
        for &[(a, exits), (b, other_exits)] in pairs {
            if a == b {
                continue;
            }
            if exits == other_exits {
                return Err(FractureError::InvalidCut);
            }
            let [from, to] = if exits { [a, b] } else { [b, a] };
            face.edges.push([from, to]);
            cap.push([to, from]);
        }
    }
    faces.retain(|f| f.edges.len() >= 3);
    if !cap.is_empty() {
        faces.push(Face { kind: Surface::Cut(neighbor), normal, edges: cap });
    }
    Ok(())
}

impl FractureMesh {
    fn append_face(&mut self, source: &Self, face: Face, interior: u16) -> Result<()> {
        let normal = face.normal.normalize();
        let base = self.positions.len();
        let (points, triangles) = triangulate::triangles(face.edges, normal)?;
        let material = match face.kind {
            Surface::Exterior(t) => {
                let [a, b, c] = source.points(t);
                let ids = source.triangle(t);
                // Evaluate the source triangle's affine fields once, even
                // after many cuts. Normalize smooth normals only at the end.
                let dual = face.normal / face.normal.length_sq();
                for &p in &points {
                    let u = (p - a).cross(c - a).dot(dual);
                    let v = (b - a).cross(p - a).dot(dual);
                    let w = [1.0 - u - v, u, v];
                    let mut uv = [0.0; 2];
                    let mut n = V::ZERO;
                    for (&i, weight) in ids.iter().zip(w) {
                        if let Some(&value) = source.normals.get(i) {
                            n += wide(value) * weight;
                        }
                        if let Some(&value) = source.uvs.get(i) {
                            uv[0] += value[0] as f64 * weight;
                            uv[1] += value[1] as f64 * weight;
                        }
                    }
                    self.normals.push(narrow(if n == V::ZERO { normal } else { n.normalize() }));
                    self.uvs.push(uv.map(|x| x as f32));
                }
                source.material_ids.get(t).copied().unwrap_or(0)
            }
            Surface::Cut(_) => {
                let reference = if normal.x.abs() < 0.8 { V::X } else { V::Y };
                let tangent = normal.cross(reference).normalize();
                let bitangent = normal.cross(tangent);
                for &p in &points {
                    self.normals.push(narrow(normal));
                    self.uvs.push([p.dot(tangent) as f32, p.dot(bitangent) as f32]);
                }
                interior
            }
        };
        self.positions.extend(points.into_iter().map(narrow));
        for tri in triangles {
            let [a, b, c] = tri.map(|i| wide(self.positions[base + i]));
            if (b - a).cross(c - a).dot(normal) <= 0.0 {
                return Err(FractureError::DegenerateCell);
            }
            self.indices.extend(tri.map(|i| (base + i) as u32));
            self.material_ids.push(material);
        }
        Ok(())
    }

    fn mass_properties(&self, origin: V) -> Result<(f64, [f32; 3])> {
        let mut volume6 = 0.0;
        let mut moment = V::ZERO;
        for t in 0..self.indices.len() / 3 {
            let [a, b, c] = self.points(t).map(|p| p - origin);
            let v = a.dot(b.cross(c));
            volume6 += v;
            moment += (a + b + c) * v;
        }
        if volume6 <= 0.0 {
            return Err(FractureError::DegenerateCell);
        }
        Ok((volume6 / 6.0, narrow(origin + moment / (4.0 * volume6))))
    }
}

fn touches_box(points: [V; 3], center: V, extent: V) -> bool {
    let [a, b, c] = points.map(|p| p - center);
    let overlaps = |axis: V| {
        let radius = axis.abs().dot(extent);
        let [x, y, z] = [a, b, c].map(|p| p.dot(axis));
        x.min(y).min(z) <= radius && x.max(y).max(z) >= -radius
    };
    let axes = [V::X, V::Y, V::Z];
    axes.into_iter().all(overlaps) && overlaps((b - a).cross(c - a))
        && [b - a, c - b, a - c].into_iter().all(|edge| {
            axes.into_iter().all(|axis| overlaps(edge.cross(axis)))
        })
}

fn anchored(rule: AnchorRule, outer: [[f32; 3]; 2], aabb: [[f32; 3]; 2], mesh: &FractureMesh) -> bool {
    match rule {
        AnchorRule::None => false,
        AnchorRule::Bottom => aabb[0][1] == outer[0][1],
        AnchorRule::Edges => {
            let thickness = (0..3).min_by(|&a, &b| {
                (outer[1][a] - outer[0][a]).total_cmp(&(outer[1][b] - outer[0][b]))
            }).unwrap();
            (0..3).any(|i| i != thickness
                && (aabb[0][i] == outer[0][i] || aabb[1][i] == outer[1][i]))
        }
        AnchorRule::Plane { normal, offset } => (0..mesh.indices.len() / 3).any(|t| {
            let d = mesh.points(t).map(|p| p.dot(wide(normal)) - offset as f64);
            d.iter().any(|&v| v <= 0.0) && d.iter().any(|&v| v >= 0.0)
        }),
        AnchorRule::Box { min, max } => {
            let center = (wide(min) + wide(max)) * 0.5;
            let half = (wide(max) - wide(min)) * 0.5;
            // A support fully enclosed by a piece has no surface crossings.
            let mut inside = false;
            for t in 0..mesh.indices.len() / 3 {
                let tri = mesh.points(t);
                if touches_box(tri, center, half) {
                    return true;
                }
                let [a, b, c] = tri;
                let normal = (b - a).cross(c - a);
                if crossing(tri, normal, center, V::X).is_some_and(|t| t > 0.0) {
                    inside = !inside;
                }
            }
            inside
        }
    }
}

fn build_piece(source: &FractureMesh, spec: FractureSpec, outer: [[f32; 3]; 2],
    faces: Vec<Face>, site: V) -> Result<FracturePiece> {
    let mut mesh = FractureMesh::default();
    let mut sections: Vec<Section> = Vec::new();
    let mut neighbors = 0;
    for face in faces {
        let hidden_by = match face.kind {
            Surface::Exterior(_) => 0,
            Surface::Cut(i) => 1u64 << i,
        };
        neighbors |= hidden_by;
        let v = mesh.positions.len();
        let t = mesh.material_ids.len();
        mesh.append_face(source, face, spec.interior_material)?;
        if let Some(prev) = sections.last_mut().filter(|s| s.hidden_by == hidden_by) {
            prev.vertices.end = mesh.positions.len();
            prev.triangles.end = mesh.material_ids.len();
        } else {
            sections.push(Section {
                hidden_by,
                vertices: v..mesh.positions.len(),
                triangles: t..mesh.material_ids.len(),
            });
        }
    }
    let (volume, center_of_mass) = mesh.mass_properties(site)?;
    let aabb = bounds(mesh.positions.iter().copied());
    let anchored = anchored(spec.anchor, outer, aabb, &mesh);
    Ok(FracturePiece { mesh, aabb, center_of_mass, volume, anchored, neighbors, sections })
}

/// Clip a watertight oriented mesh. A malformed input or cut which cannot
/// be represented as nondegenerate f32 triangles fails the whole bake.
pub fn fracture_mesh(source: &FractureMesh, spec: FractureSpec) -> Result<CellSet> {
    spec.validate()?;
    let faces = source.source_faces()?;
    let outer = bounds(source.indices.iter().map(|&i| source.positions[i as usize]));
    let sites = Sampler::new(&faces).sites(spec)?;
    let mut pieces = Vec::with_capacity(sites.len());
    let mut anchored_mask = 0;
    let mut order = Vec::with_capacity(sites.len());
    for (i, &site) in sites.iter().enumerate() {
        let mut cell = faces.clone();
        order.clear();
        for (j, &other) in sites.iter().enumerate() {
            if i != j {
                order.push((site.distance_sq(other), j));
            }
        }
        // Nearby cuts shrink the working set first. A sphere around this
        // site enclosing all remaining vertices bounds all later cuts.
        order.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let mut radius_sq = f64::INFINITY;
        for &(distance_sq, j) in &order {
            if distance_sq > 4.0 * radius_sq {
                break;
            }
            clip(&mut cell, site, sites[j], j)?;
            radius_sq = cell.iter().flat_map(|f| &f.edges)
                .fold(0.0f64, |r, e| r.max(site.distance_sq(e[0])));
        }
        let piece = build_piece(source, spec, outer, cell, site)?;
        if piece.anchored {
            anchored_mask |= 1u64 << i;
        }
        pieces.push(piece);
    }
    for (i, piece) in pieces.iter().enumerate() {
        let mut adjacent = piece.neighbors;
        while adjacent != 0 {
            let j = adjacent.trailing_zeros() as usize;
            if pieces[j].neighbors & (1 << i) == 0 {
                return Err(FractureError::InvalidCut);
            }
            adjacent &= adjacent - 1;
        }
    }
    Ok(CellSet { original: source.clone(), spec, pieces, anchored_mask })
}

/// Rebuild on mask changes only. Internal faces between two survivors are
/// omitted. At full health callers may also borrow `cells.original` directly.
pub fn assemble_intact_mesh(cells: &CellSet, intact_mask: u64) -> FractureMesh {
    if intact_mask & cells.full_mask() == cells.full_mask() {
        return cells.original.clone();
    }
    let visible = || cells.surviving(intact_mask).flat_map(|(_, p)| {
        p.sections.iter().filter(move |s| s.hidden_by & intact_mask == 0)
            .map(move |s| (&p.mesh, s))
    });
    let (vertices, triangles) = visible().fold((0, 0), |(v, t), (_, s)| {
        (v + s.vertices.len(), t + s.triangles.len())
    });
    let mut mesh = FractureMesh {
        positions: Vec::with_capacity(vertices),
        normals: Vec::with_capacity(vertices),
        uvs: Vec::with_capacity(vertices),
        indices: Vec::with_capacity(triangles * 3),
        material_ids: Vec::with_capacity(triangles),
    };
    for (part, section) in visible() {
        let v = section.vertices.clone();
        let t = section.triangles.clone();
        let base = mesh.positions.len() as u32;
        mesh.indices.extend(part.indices[3 * t.start..3 * t.end].iter()
            .map(|&i| base + (i - v.start as u32)));
        mesh.positions.extend_from_slice(&part.positions[v.clone()]);
        mesh.normals.extend_from_slice(&part.normals[v.clone()]);
        mesh.uvs.extend_from_slice(&part.uvs[v]);
        mesh.material_ids.extend_from_slice(&part.material_ids[t]);
    }
    mesh
}
