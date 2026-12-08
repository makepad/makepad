//! Mesh topology, shell orientation and geometric defect witnesses.

use crate::bvh::Bvh;
use crate::mesh::TriMesh;
use makepad_csg_math::fast_hash::{FastMap, FastSet};
use makepad_csg_math::{BBox3d, Vec3d};

#[derive(Clone, Copy, Debug)]
pub struct ValidateOptions {
    /// Run the BVH self-intersection check (off for interactive validation).
    pub check_self_intersections: bool,
    /// Maximum number of witnesses retained for each defect kind.
    pub max_witnesses: usize,
    /// Faces below this area, in squared mesh units, count as zero-area.
    pub min_area: f64,
}

impl Default for ValidateOptions {
    fn default() -> Self {
        Self { check_self_intersections: false, max_witnesses: 16, min_area: 1e-12 }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShellTopology {
    pub index: usize,
    pub vertices: usize,
    pub edges: usize,
    pub faces: usize,
    pub euler: i64,
    /// Genus of a closed, consistently oriented manifold shell.
    pub genus: Option<i64>,
    pub is_closed: bool,
    pub is_manifold: bool,
    pub is_consistently_oriented: bool,
    pub signed_volume: f64,
    /// Number of enclosing closed shells.
    pub nesting_depth: usize,
    /// Even depths require positive volume, cavities require negative volume.
    pub outward_oriented: bool,
    pub bounds_min: Vec3d,
    pub bounds_max: Vec3d,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefectKind {
    BoundaryEdge,
    NonManifoldEdge,
    NonManifoldVertex,
    FlippedEdge,
    InvertedShell,
    ZeroAreaTriangle,
    DegenerateTriangle,
    DuplicateTriangle,
    InvalidIndex,
    NonFiniteVertex,
    SelfIntersection,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DefectWitness {
    pub kind: DefectKind,
    /// Vertex for vertex defects, triangle for face, edge and shell defects.
    pub index: u32,
    /// Second triangle for edge or intersection defects, otherwise u32::MAX.
    pub other: u32,
    pub at: Vec3d,
}

#[derive(Clone, Debug)]
pub struct MeshReport {
    pub is_closed: bool,
    pub is_manifold: bool,
    pub is_consistently_oriented: bool,
    /// Whether tags are empty or have one entry per triangle.
    pub is_tag_length_valid: bool,
    pub boundary_edges: usize,
    pub non_manifold_edges: usize,
    pub degenerate_triangles: usize,
    pub total_edges: usize,
    /// Pairs of the triangles' vertices closer than [`NEAR_DUPLICATE`] times the mesh's scale (its
    /// largest coordinate, at least 1) but not at one position: two copies of one point left apart.
    /// The edge counts cannot see them, and an edge between them is too short for a flat triangle
    /// (its neighbours are needles of that height, far above [`FLAT_HEIGHT`]).
    pub near_duplicate_pairs: usize,
    /// Pairs at exactly one position that no edge joins: a boolean keeps the fans of a contact point
    /// apart this way on purpose.
    pub coincident_pairs: usize,
    /// Edge-connected shells of faces with distinct, in-range vertex indices.
    pub pieces: usize,
    /// Distinct mesh vertex indices used by those faces, counting a pinch once.
    pub used_vertices: usize,
    pub unique_edges: usize,
    /// V - E + F for the whole mesh, including vertices shared by multiple shells.
    pub euler: i64,
    pub non_manifold_vertices: usize,
    pub flipped_edges: usize,
    pub zero_area_triangles: usize,
    pub exact_duplicate_triangles: usize,
    pub invalid_index_triangles: usize,
    pub non_finite_vertices: usize,
    /// Total intersecting triangle pairs when checked, independent of the witness limit.
    pub self_intersections: usize,
    /// True when the optional traversal ran, including when it found no hits.
    pub self_intersections_checked: bool,
    pub is_outward_oriented: bool,
    pub is_watertight: bool,
    /// Sum of signed shell volumes (an inward cavity subtracts material).
    pub volume: f64,
    pub surface_area: f64,
    pub bounds_min: Vec3d,
    pub bounds_max: Vec3d,
    pub shells: Vec<ShellTopology>,
    pub witnesses: Vec<DefectWitness>,
}

/// The distance, relative to a mesh's scale, below which two vertices are copies of one point: the
/// boolean's coincidence scale (its plane tolerance).
pub const NEAR_DUPLICATE: f64 = 1e-9;

/// Undirected edge in increasing vertex order.
type Edge = (u32, u32);

struct Components {
    parents: Vec<usize>,
    sizes: Vec<usize>,
}

impl Components {
    fn new(n: usize) -> Self {
        Self { parents: (0..n).collect(), sizes: vec![1; n] }
    }

    fn root(&mut self, mut i: usize) -> usize {
        while self.parents[i] != i {
            self.parents[i] = self.parents[self.parents[i]];
            i = self.parents[i];
        }
        i
    }

    fn join(&mut self, a: usize, b: usize) -> bool {
        let (mut a, mut b) = (self.root(a), self.root(b));
        if a == b { return false; }
        if self.sizes[a] < self.sizes[b] { std::mem::swap(&mut a, &mut b); }
        self.parents[b] = a;
        self.sizes[a] += self.sizes[b];
        true
    }
}

/// Count triangle components joined by shared edges (two vertex indices).
/// An empty mesh has no pieces; sharing only a vertex does not join pieces.
pub fn pieces(mesh: &TriMesh) -> usize {
    let mut components = Components::new(mesh.triangle_count());
    let mut count = 0;
    let mut edges = FastMap::default();
    for (i, &[a, b, c]) in mesh.triangles.iter().enumerate() {
        if [a, b, c].iter().any(|&v| v as usize >= mesh.vertex_count()) { continue; }
        count += 1;
        for (a, b) in [(a, b), (b, c), (c, a)] {
            if a == b {
                continue;
            }
            let other = *edges.entry((a.min(b), a.max(b))).or_insert(i);
            if components.join(i, other) {
                count -= 1;
            }
        }
    }
    count
}

/// The height over its longest edge (model units) at or below which a triangle is flat: no
/// surface, a degenerate triangle. A mesh boolean's cut keeps every piece above it.
pub const FLAT_HEIGHT: f64 = 1e-10;

/// Whether a triangle is flat: its height over its longest edge is at most [`FLAT_HEIGHT`].
pub fn is_flat(a: Vec3d, b: Vec3d, c: Vec3d) -> bool {
    let twice_area_sq = (b - a).cross(c - a).length_sq();
    let longest_sq = (b - a).length_sq().max((c - b).length_sq()).max((a - c).length_sq());
    twice_area_sq <= FLAT_HEIGHT * FLAT_HEIGHT * longest_sq
}

struct Defects {
    counts: [usize; DefectKind::SelfIntersection as usize + 1],
    limit: usize,
    witnesses: Vec<DefectWitness>,
}

impl Defects {
    fn new(limit: usize) -> Self {
        Self { counts: [0; DefectKind::SelfIntersection as usize + 1], limit, witnesses: Vec::new() }
    }

    fn record(&mut self, kind: DefectKind, index: u32, other: u32, at: Vec3d) {
        let count = &mut self.counts[kind as usize];
        if *count < self.limit {
            // A corrupt coordinate cannot locate a witness on that axis.
            let finite = |x: f64| if x.is_finite() { x } else { 0.0 };
            let at = Vec3d::new(finite(at.x), finite(at.y), finite(at.z));
            self.witnesses.push(DefectWitness { kind, index, other, at });
        }
        *count += 1;
    }

    fn count(&self, kind: DefectKind) -> usize {
        self.counts[kind as usize]
    }
}

fn check_geometry(mesh: &TriMesh, min_area: f64, defects: &mut Defects) -> (BBox3d, f64) {
    use DefectKind::*;
    let mut bounds = BBox3d::empty();
    for (v, &p) in mesh.vertices.iter().enumerate() {
        if p.is_finite() {
            bounds.expand(p);
        } else {
            defects.record(NonFiniteVertex, v as u32, u32::MAX, p);
        }
    }

    let mut seen = FastSet::default();
    let mut surface_area = 0.0;
    for (i, &tri) in mesh.triangles.iter().enumerate() {
        let mut key = tri;
        key.sort_unstable();
        let repeated = key[0] == key[1] || key[1] == key[2];
        let duplicate = !seen.insert(key);
        let i = i as u32;
        let points = tri.map(|v| mesh.vertices.get(v as usize).copied());
        let at = points.iter().flatten().copied().find(|p| p.is_finite()).unwrap_or(Vec3d::ZERO);
        if duplicate { defects.record(DuplicateTriangle, i, u32::MAX, at); }
        if repeated { defects.record(DegenerateTriangle, i, u32::MAX, at); }
        let [Some(a), Some(b), Some(c)] = points else {
            defects.record(InvalidIndex, i, u32::MAX, at);
            continue;
        };
        if !(a.is_finite() && b.is_finite() && c.is_finite()) { continue; }
        let area = (b - a).cross(c - a).length() * 0.5;
        surface_area += area;
        if area < min_area { defects.record(ZeroAreaTriangle, i, u32::MAX, at); }
        if !repeated && is_flat(a, b, c) { defects.record(DegenerateTriangle, i, u32::MAX, at); }
    }
    (bounds, surface_area)
}

struct EdgeUses {
    first: u32,
    second: u32,
    forward: usize,
    reverse: usize,
}

struct ShellGraph {
    edges: FastMap<Edge, EdgeUses>,
    shell_of: Vec<usize>,
    faces: Vec<Vec<u32>>,
    offsets: Vec<usize>,
    incident: Vec<u32>,
}

impl ShellGraph {
    fn new(mesh: &TriMesh) -> Self {
        let mut components = Components::new(mesh.triangle_count());
        let mut edges = FastMap::default();
        let mut offsets = vec![0; mesh.vertex_count() + 1];
        let mut shell_of = vec![usize::MAX; mesh.triangle_count()];
        for (i, &[a, b, c]) in mesh.triangles.iter().enumerate() {
            if a == b || b == c || c == a || a.max(b).max(c) as usize >= mesh.vertex_count() {
                continue;
            }
            shell_of[i] = i;
            for (u, v) in [(a, b), (b, c), (c, a)] {
                offsets[u as usize + 1] += 1;
                let edge = edges.entry((u.min(v), u.max(v))).or_insert(EdgeUses {
                    first: i as u32, second: u32::MAX, forward: 0, reverse: 0,
                });
                if edge.first != i as u32 {
                    components.join(edge.first as usize, i);
                    if edge.second == u32::MAX { edge.second = i as u32; }
                }
                if u < v { edge.forward += 1; } else { edge.reverse += 1; }
            }
        }

        for i in 1..offsets.len() { offsets[i] += offsets[i - 1]; }
        let mut cursor = offsets[..mesh.vertex_count()].to_vec();
        let mut incident = vec![0; offsets[mesh.vertex_count()]];
        let mut root_shell = vec![usize::MAX; mesh.triangle_count()];
        let mut faces: Vec<Vec<u32>> = Vec::new();
        for (i, shell) in shell_of.iter_mut().enumerate() {
            if *shell == usize::MAX { continue; }
            let id = &mut root_shell[components.root(i)];
            if *id == usize::MAX {
                *id = faces.len();
                faces.push(Vec::new());
            }
            *shell = *id;
            faces[*id].push(i as u32);
            for &v in &mesh.triangles[i] {
                incident[cursor[v as usize]] = i as u32;
                cursor[v as usize] += 1;
            }
        }
        Self { edges, shell_of, faces, offsets, incident }
    }

    fn check_edges(&self, mesh: &TriMesh, shells: &mut [ShellTopology], defects: &mut Defects) {
        for (&(u, v), edge) in &self.edges {
            let shell = &mut shells[self.shell_of[edge.first as usize]];
            shell.edges += 1;
            let kind = match edge.forward + edge.reverse {
                1 => {
                    shell.is_closed = false;
                    shell.is_manifold = false;
                    DefectKind::BoundaryEdge
                }
                2 if edge.forward != 1 => {
                    shell.is_consistently_oriented = false;
                    DefectKind::FlippedEdge
                }
                2 => continue,
                _ => {
                    shell.is_manifold = false;
                    DefectKind::NonManifoldEdge
                }
            };
            let at = mesh.vertices[u as usize] * 0.5 + mesh.vertices[v as usize] * 0.5;
            defects.record(kind, edge.first, edge.second, at);
        }
    }

    fn check_vertices(&self, mesh: &TriMesh, shells: &mut [ShellTopology], defects: &mut Defects) -> usize {
        // Indexed scratch for one link at a time. Only touched entries need
        // resetting. A degree <= 2 graph needs just two slots per neighbor.
        let mut links = vec![[0u32; 2]; mesh.vertex_count()];
        let mut degree = vec![0u8; mesh.vertex_count()];
        let max_valence = self.offsets.windows(2).map(|w| w[1] - w[0]).max().unwrap_or(0);
        let capacity = mesh.vertex_count().min(2 * max_valence);
        let mut touched = Vec::with_capacity(capacity);
        let mut stack = Vec::with_capacity(capacity);
        let mut last_vertex = vec![usize::MAX; shells.len()];
        let mut used = 0;
        for (v, range) in self.offsets.windows(2).enumerate() {
            let fan = &self.incident[range[0]..range[1]];
            if fan.is_empty() { continue; }
            used += 1;
            let mut manifold = true;
            for &i in fan {
                let s = self.shell_of[i as usize];
                if last_vertex[s] != v {
                    shells[s].vertices += 1;
                    last_vertex[s] = v;
                }
                let [a, b, c] = mesh.triangles[i as usize];
                let (u, w) = if a == v as u32 { (b, c) } else if b == v as u32 { (c, a) } else { (a, b) };
                for (from, to) in [(u, w), (w, u)] {
                    let d = &mut degree[from as usize];
                    if *d == 2 {
                        manifold = false;
                        continue;
                    }
                    if *d == 0 { touched.push(from); }
                    links[from as usize][*d as usize] = to;
                    *d += 1;
                }
            }
            if manifold {
                // Consume the degree on the first visit to each link vertex.
                let start = touched[0] as usize;
                stack.extend_from_slice(&links[start][..degree[start] as usize]);
                degree[start] = 0;
                let mut reached = 1;
                while let Some(w) = stack.pop() {
                    let w = w as usize;
                    let d = std::mem::take(&mut degree[w]);
                    if d == 0 { continue; }
                    reached += 1;
                    for &next in &links[w][..d as usize] {
                        if degree[next as usize] != 0 { stack.push(next); }
                    }
                }
                manifold = reached == touched.len();
            }
            if !manifold {
                defects.record(DefectKind::NonManifoldVertex, v as u32, u32::MAX, mesh.vertices[v]);
                for &i in fan { shells[self.shell_of[i as usize]].is_manifold = false; }
                for &w in &touched { degree[w as usize] = 0; }
            }
            touched.clear();
        }
        used
    }

    fn shells(
        &self, mesh: &TriMesh, bounds: BBox3d, valid_geometry: bool, defects: &mut Defects,
    ) -> (Vec<ShellTopology>, usize) {
        let mut shells: Vec<_> = self.faces.iter().enumerate()
            .map(|(i, faces)| measure_shell(mesh, i, faces)).collect();
        self.check_edges(mesh, &mut shells, defects);
        let used_vertices = self.check_vertices(mesh, &mut shells, defects);
        if valid_geometry && shells.len() > 1 {
            nesting_depths(mesh, &self.faces, &mut shells, bounds);
        }
        for shell in &mut shells {
            shell.euler = shell.vertices as i64 - shell.edges as i64 + shell.faces as i64;
            let twice_genus = 2 - shell.euler;
            if shell.is_manifold && shell.is_consistently_oriented
                && twice_genus >= 0 && twice_genus % 2 == 0
            {
                shell.genus = Some(twice_genus / 2);
            }
            shell.outward_oriented = if shell.nesting_depth % 2 == 0 {
                shell.signed_volume > 0.0
            } else {
                shell.signed_volume < 0.0
            };
            if shell.needs_flip() {
                let i = self.faces[shell.index][0];
                let at = mesh.triangle_vertices(i as usize).0;
                defects.record(DefectKind::InvertedShell, i, u32::MAX, at);
            }
        }
        (shells, used_vertices)
    }
}

fn measure_shell(mesh: &TriMesh, index: usize, faces: &[u32]) -> ShellTopology {
    let mut bounds = BBox3d::empty();
    for &i in faces {
        for &v in &mesh.triangles[i as usize] {
            let p = mesh.vertices[v as usize];
            if p.is_finite() { bounds.expand(p); }
        }
    }
    let mut volume6 = 0.0;
    for &i in faces {
        let [a, b, c] = mesh.triangles[i as usize].map(|v| mesh.vertices[v as usize] - bounds.min);
        volume6 += a.dot(b.cross(c));
    }
    ShellTopology {
        index, vertices: 0, edges: 0, faces: faces.len(), euler: 0, genus: None,
        is_closed: true, is_manifold: true, is_consistently_oriented: true,
        signed_volume: volume6 / 6.0, nesting_depth: 0, outward_oriented: false,
        bounds_min: bounds.min, bounds_max: bounds.max,
    }
}

/// A point just inside the shell near a corner of a non-degenerate face.
/// The two tangential steps move it off the incident edges before the normal offset.
fn nesting_probe(mesh: &TriMesh, faces: &[u32], shell: &ShellTopology) -> Option<Vec3d> {
    for &i in faces {
        let (a, b, c) = mesh.triangle_vertices(i as usize);
        let ab = b - a;
        let ac = c - a;
        let n = ab.cross(ac);
        if n.length_sq() > 0.0 {
            let longest = ab.length().max(ac.length()).max((c - b).length());
            let inward = -shell.signed_volume.signum() * (1e-9 / longest);
            return Some(a + ((ab + ac) * 1e-5 + n * inward));
        }
    }
    None
}

fn shell_bvh(mesh: &TriMesh, faces: &[u32], shell: &ShellTopology, scale: f64) -> Bvh {
    let mut local = TriMesh::with_capacity(shell.vertices, faces.len());
    let mut remap = FastMap::default();
    for &i in faces {
        let tri = mesh.triangles[i as usize].map(|v| {
            *remap.entry(v).or_insert_with(|| {
                local.add_vertex((mesh.vertices[v as usize] - shell.bounds_min) / scale)
            })
        });
        local.triangles.push(tri);
    }
    Bvh::from_mesh(local)
}

fn nesting_depths(mesh: &TriMesh, faces: &[Vec<u32>], shells: &mut [ShellTopology], bounds: BBox3d) {
    let axis = bounds.longest_axis();
    let mut order: Vec<_> = (0..shells.len()).filter(|&s| shells[s].is_closed).collect();
    if order.len() < 2 { return; }
    order.sort_unstable_by(|&a, &b| {
        shells[a].bounds_min.component(axis).total_cmp(&shells[b].bounds_min.component(axis))
    });
    let probes: Vec<_> = shells.iter().map(|s| nesting_probe(mesh, &faces[s.index], s)).collect();
    for &outer in &order {
        let bb = BBox3d::from_min_max(shells[outer].bounds_min, shells[outer].bounds_max);
        let scale = bb.size().component(bb.longest_axis());
        if scale == 0.0 { continue; }
        let first = order.partition_point(|&s| {
            shells[s].bounds_min.component(axis) < bb.min.component(axis)
        });
        let mut bvh = None;
        for &inner in &order[first..] {
            let s = &shells[inner];
            if s.bounds_min.component(axis) > bb.max.component(axis) { break; }
            if outer == inner || !bb.contains(s.bounds_min) || !bb.contains(s.bounds_max) { continue; }
            let Some(p) = probes[inner] else { continue; };
            let enclosing = bvh.get_or_insert_with(|| {
                shell_bvh(mesh, &faces[outer], &shells[outer], scale)
            });
            if enclosing.inside((p - bb.min) / scale) { shells[inner].nesting_depth += 1; }
        }
    }
}

/// Validate topology with the interactive defaults.
pub fn validate_mesh(mesh: &TriMesh) -> MeshReport {
    validate_mesh_with(mesh, ValidateOptions::default())
}

/// Validate topology and optionally count all non-adjacent triangle intersections.
pub fn validate_mesh_with(mesh: &TriMesh, opts: ValidateOptions) -> MeshReport {
    use DefectKind::*;
    let mut defects = Defects::new(opts.max_witnesses);
    let (bounds, surface_area) = check_geometry(mesh, opts.min_area, &mut defects);
    let graph = ShellGraph::new(mesh);
    let valid_geometry = defects.count(InvalidIndex) == 0 && defects.count(NonFiniteVertex) == 0;
    let (shells, used_vertices) = graph.shells(mesh, bounds, valid_geometry, &mut defects);
    let self_intersections_checked = opts.check_self_intersections && valid_geometry;
    if self_intersections_checked {
        Bvh::build(mesh).visit_self_intersections(|hit| {
            defects.record(SelfIntersection, hit.tri_a, hit.tri_b, hit.at);
            true
        });
    }
    let unique_edges = graph.edges.len();
    let (near_duplicate_pairs, coincident_pairs) = close_pairs(mesh, &graph.edges);
    let boundary_edges = defects.count(BoundaryEdge);
    let non_manifold_edges = defects.count(NonManifoldEdge);
    let non_manifold_vertices = defects.count(NonManifoldVertex);
    let is_closed = boundary_edges == 0;
    let is_manifold = is_closed && non_manifold_edges == 0 && non_manifold_vertices == 0;
    let is_consistently_oriented = defects.count(FlippedEdge) == 0;
    let is_outward_oriented = shells.iter().all(|s| s.outward_oriented);
    let faces: usize = shells.iter().map(|s| s.faces).sum();
    MeshReport {
        is_closed, is_manifold, is_consistently_oriented, boundary_edges, non_manifold_edges,
        is_tag_length_valid: mesh.tags.is_empty() || mesh.tags.len() == mesh.triangle_count(),
        degenerate_triangles: defects.count(DegenerateTriangle),
        total_edges: unique_edges, near_duplicate_pairs, coincident_pairs,
        pieces: shells.len(), used_vertices, unique_edges,
        euler: used_vertices as i64 - unique_edges as i64 + faces as i64,
        non_manifold_vertices, flipped_edges: defects.count(FlippedEdge),
        zero_area_triangles: defects.count(ZeroAreaTriangle),
        exact_duplicate_triangles: defects.count(DuplicateTriangle),
        invalid_index_triangles: defects.count(InvalidIndex),
        non_finite_vertices: defects.count(NonFiniteVertex),
        self_intersections: defects.count(SelfIntersection), self_intersections_checked,
        is_outward_oriented,
        is_watertight: is_closed && is_manifold && is_consistently_oriented && is_outward_oriented && valid_geometry,
        volume: shells.iter().map(|s| s.signed_volume).sum(), surface_area,
        bounds_min: bounds.min, bounds_max: bounds.max, shells, witnesses: defects.witnesses,
    }
}

impl ShellTopology {
    fn needs_flip(&self) -> bool {
        self.is_closed && self.is_consistently_oriented && !self.outward_oriented
            && self.signed_volume.is_finite() && self.signed_volume != 0.0
    }
}

/// Reverse each closed, consistently wound shell whose sign contradicts its nesting depth.
pub fn orient_shells_outward(mesh: &mut TriMesh) -> usize {
    if mesh.vertices.iter().any(|p| !p.is_finite())
        || mesh.triangles.iter().flatten().any(|&v| v as usize >= mesh.vertex_count())
    {
        return 0;
    }
    let graph = ShellGraph::new(mesh);
    let (shells, _) = graph.shells(mesh, mesh.bounding_box(), true, &mut Defects::new(0));
    let mut flipped = 0;
    for shell in &shells {
        if shell.needs_flip() {
            for &i in &graph.faces[shell.index] { mesh.triangles[i as usize].swap(0, 1); }
            flipped += 1;
        }
    }
    if flipped > 0 { mesh.clear_normals(); }
    flipped
}

/// The vertex pairs closer than the near-duplicate radius: (apart, at one position and joined by no
/// edge; an edge between two at one position makes flat triangles, which are counted already).
/// Each used vertex goes in a grid of cells one radius wide; a pair within the radius lies in one cell
/// or two neighbouring ones, so each cell is compared with itself and its 13 forward neighbours.
fn close_pairs(mesh: &TriMesh, edges: &FastMap<Edge, EdgeUses>) -> (usize, usize) {
    let mut used: Vec<u32> = mesh.triangles.iter()
        .filter(|t| t.iter().all(|&v| (v as usize) < mesh.vertex_count()))
        .flatten().copied().filter(|&v| mesh.vertices[v as usize].is_finite()).collect();
    used.sort_unstable();
    used.dedup();
    let scale = used.iter().fold(1.0f64, |s, &v| {
        let p = mesh.vertices[v as usize];
        s.max(p.x.abs()).max(p.y.abs()).max(p.z.abs())
    });
    let radius = NEAR_DUPLICATE * scale;
    let cell = |p: Vec3d| [(p.x / radius).floor() as i64, (p.y / radius).floor() as i64, (p.z / radius).floor() as i64];
    let mut sorted: Vec<([i64; 3], u32)> = used.iter().map(|&v| (cell(mesh.vertices[v as usize]), v)).collect();
    sorted.sort_unstable();
    let mut cells: FastMap<[i64; 3], (usize, usize)> = FastMap::default();
    let mut start = 0;
    while start < sorted.len() {
        let mut end = start + 1;
        while end < sorted.len() && sorted[end].0 == sorted[start].0 {
            end += 1;
        }
        cells.insert(sorted[start].0, (start, end));
        start = end;
    }
    let (mut apart, mut together) = (0, 0);
    let mut compare = |i: u32, j: u32| {
        let (p, q) = (mesh.vertices[i as usize], mesh.vertices[j as usize]);
        if (q - p).length_sq() >= radius * radius {
            return;
        }
        if !(p.x == q.x && p.y == q.y && p.z == q.z) {
            apart += 1;
        } else if !edges.contains_key(&(i.min(j), i.max(j))) {
            together += 1;
        }
    };
    for (&c, &(s, e)) in &cells {
        for a in s..e {
            for b in a + 1..e {
                compare(sorted[a].1, sorted[b].1);
            }
        }
        // The 13 neighbours after this cell (the other 13 see it as theirs).
        for offset in FORWARD {
            if let Some(&(s2, e2)) = cells.get(&[c[0] + offset[0], c[1] + offset[1], c[2] + offset[2]]) {
                for a in s..e {
                    for b in s2..e2 {
                        compare(sorted[a].1, sorted[b].1);
                    }
                }
            }
        }
    }
    (apart, together)
}

/// Half of a cell's 26 neighbours: those after it in (x, y, z) order.
const FORWARD: [[i64; 3]; 13] = [
    [0, 0, 1],
    [0, 1, -1], [0, 1, 0], [0, 1, 1],
    [1, -1, -1], [1, -1, 0], [1, -1, 1],
    [1, 0, -1], [1, 0, 0], [1, 0, 1],
    [1, 1, -1], [1, 1, 0], [1, 1, 1],
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::make_unit_cube;
    use makepad_csg_math::dvec3;

    #[test]
    fn euler_and_genus_cube_torus_hollow_box() {
        let cube = make_unit_cube();
        let report = validate_mesh(&cube);
        assert_eq!((report.used_vertices, report.unique_edges, report.euler), (8, 18, 2));
        assert_eq!(report.shells[0].genus, Some(0));
        assert!(report.is_watertight && report.is_outward_oriented);
        assert!(!report.self_intersections_checked);

        // A square annulus extruded through z is a polygonal torus.
        let mut torus = TriMesh::new();
        for (r, z) in [(2.0, -1.0), (2.0, 1.0), (1.0, 1.0), (1.0, -1.0)] {
            for (x, y) in [(-r, -r), (r, -r), (r, r), (-r, r)] {
                torus.add_vertex(dvec3(x, y, z));
            }
        }
        for row in 0..4 {
            for i in 0..4 {
                let at = |r: u32, c: u32| 4 * (r % 4) + c % 4;
                let (a, b, c, d) = (at(row, i), at(row, i+1), at(row+1, i+1), at(row+1, i));
                torus.triangles.extend([[a, b, c], [a, c, d]]);
            }
        }
        let ring = validate_mesh(&torus);
        assert_eq!((ring.euler, ring.shells[0].genus), (0, Some(1)));
        assert!(ring.is_watertight);
        torus.merge(&cube);
        let in_hole = validate_mesh(&torus);
        assert_eq!(in_hole.shells[1].nesting_depth, 0, "the torus AABB includes its empty hole");
        assert!(in_hole.is_watertight);

        let mut hollow = cube.clone();
        let mut cavity = cube.clone();
        for v in &mut cavity.vertices { *v = *v * 0.5; }
        cavity.flip_normals();
        hollow.merge(&cavity);
        for v in &mut hollow.vertices { *v += 1e9; }
        let r = validate_mesh(&hollow);
        assert_eq!((r.pieces, r.euler), (2, 4));
        assert_eq!((r.shells[0].nesting_depth, r.shells[1].nesting_depth), (0, 1));
        assert!(r.shells.iter().all(|s| s.outward_oriented && s.genus == Some(0)));
        assert!(r.is_watertight && r.is_outward_oriented);
        assert_eq!((r.volume, r.surface_area), (0.875, 7.5));
        assert_eq!((r.bounds_min, r.bounds_max), (Vec3d::all(1e9 - 0.5), Vec3d::all(1e9 + 0.5)));
    }

    #[test]
    fn pinch_vertex_bowtie_detected_as_non_manifold() {
        let mut mesh = make_unit_cube();
        let mut other = mesh.clone();
        for v in &mut other.vertices { *v += 1.0; }
        mesh.merge(&other);
        mesh.weld_vertices(1e-8);
        let r = validate_mesh(&mesh);
        assert_eq!((r.pieces, r.non_manifold_edges, r.non_manifold_vertices), (2, 0, 1));
        assert!(r.is_closed && !r.is_manifold && !r.is_watertight);
        assert_eq!(r.euler, 3, "the two shells share one vertex");
        assert!(r.shells.iter().all(|s| s.euler == 2 && !s.is_manifold && s.genus.is_none()));
        let w = r.witnesses.iter().find(|w| w.kind == DefectKind::NonManifoldVertex).unwrap();
        assert_eq!(w.at, Vec3d::all(0.5));
        assert_eq!(mesh.vertices[w.index as usize], w.at);
    }

    #[test]
    fn inverted_cube_fails_outward_and_orient_repairs_it() {
        let mut mesh = make_unit_cube();
        mesh.flip_normals();
        mesh.corner_normals = vec![Vec3d::X; 3 * mesh.triangle_count()];
        let r = validate_mesh(&mesh);
        assert!(r.is_consistently_oriented && !r.is_outward_oriented && !r.is_watertight);
        assert_eq!(r.volume, -1.0);
        assert!(r.witnesses.iter().any(|w| w.kind == DefectKind::InvertedShell));
        assert_eq!(orient_shells_outward(&mut mesh), 1);
        let r = validate_mesh(&mesh);
        assert!(r.is_watertight && r.is_outward_oriented && r.volume > 0.0);
        assert!(mesh.corner_normals.is_empty());

        let outer = mesh.triangles.clone();
        let mut inner = mesh.clone();
        for v in &mut inner.vertices { *v = *v * 0.5; }
        mesh.merge(&inner);
        for v in &mut inner.vertices { *v = *v * 0.5; }
        mesh.merge(&inner);
        assert_eq!(orient_shells_outward(&mut mesh), 1, "only the cavity needs flipping");
        let r = validate_mesh(&mesh);
        assert!(r.is_watertight && r.shells[2].nesting_depth == 2);
        assert_eq!(mesh.triangles[..outer.len()], outer);
        mesh.corner_normals = vec![Vec3d::X; 3 * mesh.triangle_count()];
        assert_eq!(orient_shells_outward(&mut mesh), 0);
        assert!(mesh.exact_normals().is_some(), "no repair preserves the corner normals");
    }

    #[test]
    fn flipped_single_face_detected_as_flipped_edge() {
        let mut cube = make_unit_cube();
        cube.triangles[0].swap(1, 2);
        let r = validate_mesh(&cube);
        assert_eq!(r.flipped_edges, 3);
        assert!(!r.is_consistently_oriented && !r.is_watertight && r.shells[0].genus.is_none());
        assert_eq!(r.witnesses.iter().filter(|w| w.kind == DefectKind::FlippedEdge && w.index == 0 && w.other != u32::MAX).count(), 3);
        assert_eq!(orient_shells_outward(&mut cube), 0, "mixed winding needs a face-level repair");
    }

    #[test]
    fn corrupt_indices_and_nan_never_panic() {
        let mut mesh = make_unit_cube();
        let nan = mesh.add_vertex(dvec3(f64::NAN, 1.0, 0.0));
        mesh.triangles.extend([[nan, 1, 2], [0, u32::MAX, 1], [1, 1, 3]]);
        let [a, b, c] = mesh.triangles[0];
        mesh.triangles.extend([[b, a, c], [c, b, a]]);
        for check in [false, true] {
            let r = validate_mesh_with(&mesh, ValidateOptions { check_self_intersections: check, max_witnesses: 1, ..Default::default() });
            assert_eq!((r.invalid_index_triangles, r.non_finite_vertices), (1, 1));
            assert_eq!((r.degenerate_triangles, r.zero_area_triangles, r.exact_duplicate_triangles), (1, 1, 2));
            assert!(!r.is_watertight && !r.self_intersections_checked);
            assert!(r.witnesses.iter().all(|w| w.at.is_finite()));
            for kind in [DefectKind::InvalidIndex, DefectKind::NonFiniteVertex, DefectKind::DuplicateTriangle, DefectKind::NonManifoldEdge] {
                assert_eq!(r.witnesses.iter().filter(|w| w.kind == kind).count(), 1);
            }
        }
        let r = validate_mesh_with(&make_unit_cube(), ValidateOptions { min_area: 0.51, max_witnesses: 0, ..Default::default() });
        assert_eq!(r.zero_area_triangles, 12, "min_area is measured in squared mesh units");
        assert!(r.witnesses.is_empty());
    }

    #[test]
    fn pieces_join_triangles_only_across_edges() {
        assert_eq!(pieces(&TriMesh::new()), 0, "an empty mesh has no pieces");
        let mut mesh = make_unit_cube();
        assert_eq!(pieces(&mesh), 1, "a cube is one piece");
        let mut other = make_unit_cube();
        for p in &mut other.vertices {
            p.x += 2.0;
        }
        mesh.merge(&other);
        assert_eq!(pieces(&mesh), 2, "two disjoint cubes are two pieces");

        mesh.triangles = vec![[0, 1, 2], [2, 3, 4]];
        assert_eq!(pieces(&mesh), 2, "sharing only a vertex keeps pieces separate");
        mesh.triangles.push([2, 1, 3]);
        assert_eq!(pieces(&mesh), 1, "an edge bridge joins both pieces");
    }

    #[test]
    fn test_cube_is_valid() {
        let cube = make_unit_cube();
        let report = validate_mesh(&cube);
        assert!(report.is_closed, "cube should be closed");
        assert!(report.is_manifold, "cube should be manifold");
        assert!(
            report.is_consistently_oriented,
            "cube should be consistently oriented"
        );
        assert_eq!(report.boundary_edges, 0);
        assert_eq!(report.non_manifold_edges, 0);
        assert_eq!(report.degenerate_triangles, 0);
        // Cube has 12 edges
        assert_eq!(report.total_edges, 18); // 12 original edges + 6 diagonal edges from triangulation
    }

    #[test]
    fn close_pairs_count_copies_apart_and_contacts() {
        let report = validate_mesh(&make_unit_cube());
        assert_eq!((report.near_duplicate_pairs, report.coincident_pairs), (0, 0), "a cube has no close pairs");
        let shifted = |d: f64| {
            let mut copy = make_unit_cube();
            for p in &mut copy.vertices {
                *p += d;
            }
            let mut mesh = make_unit_cube();
            mesh.merge(&copy);
            validate_mesh(&mesh)
        };
        let report = shifted(1e-10);
        assert_eq!((report.near_duplicate_pairs, report.coincident_pairs), (8, 0),
            "each corner and its copy 1e-10 away are a near-duplicate pair");
        let report = shifted(1.0);
        assert_eq!((report.near_duplicate_pairs, report.coincident_pairs), (0, 1),
            "cubes touching at one corner keep one coincident pair");
    }

    #[test]
    fn test_open_mesh() {
        // Remove one triangle to create a hole
        let mut cube = make_unit_cube();
        cube.triangles.pop();
        let report = validate_mesh(&cube);
        assert!(
            !report.is_closed,
            "mesh with missing triangle should not be closed"
        );
        assert!(
            !report.is_manifold,
            "mesh with missing triangle should not be manifold"
        );
        assert!(report.boundary_edges > 0);
    }

    #[test]
    fn test_flipped_cube_oriented() {
        // Flipping all normals should still be consistently oriented
        let mut cube = make_unit_cube();
        cube.flip_normals();
        let report = validate_mesh(&cube);
        assert!(report.is_consistently_oriented);
        assert!(report.is_closed);
    }
}
