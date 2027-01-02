//! Building a graph's nodes into meshes, each node once per key.

use crate::*;
use makepad_csg_cad as cad;
use makepad_csg_cad::Region;
use makepad_csg_math::{dvec3, Vec3d};
use makepad_csg_mesh::subdiv::{catmull_clark, Levels};
use makepad_csg_mesh::transfer_tags;
use makepad_font_core::font_face::FontData;
use std::collections::{HashMap, HashSet};

/// Bundled TrueType font bytes for legacy callers (prefer `crate::font::resolve`).
pub fn font_bytes(font: &Font) -> Result<FontData, String> {
    Ok(crate::font::resolve(font)?.bytes)
}

/// The width of a [`Op::Text`]'s widest line, `size` its capitals' height: a layout places text
/// by it without building the text.
pub fn text_width(text: &str, size: f64, spacing: f64, font: Font) -> Result<f64, String> {
    let resolved = crate::font::resolve(&font)?;
    cad::text_width_with(resolved.as_ref(), text, &cad::TextStyle { cap_height: size, spacing, ..Default::default() })
}

/// A node that could not be built.
#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    pub node: NodeId,
    pub op: &'static str,
    /// A B-rep step's selector that names nothing on its body any more, by its place among the
    /// names the step selects by ([`BrepFailure::lost`]).
    pub lost: Option<usize>,
    pub message: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.op, self.message)
    }
}

/// Rounds a mesh stays cached after its last use, unless it is the kept build's ([`Evaluator::keep`]).
pub(crate) const KEEP_ROUNDS: u64 = 4;

/// The most holes one Hole drills (each is a boolean).
const MAX_HOLES: usize = 256;
/// The most triangles a node's result may hold: past it every op on it is minutes of work
/// and the plate is unprintable anyway.
const MAX_TRIANGLES: usize = 4_000_000;

/// Builds nodes into meshes and keeps every mesh it built by key (and, for
/// meshed fields, by draft), dropping those no evaluation used for [`KEEP_ROUNDS`] rounds
/// unless they are the kept build's.
pub struct Evaluator {
    pub tolerance: Tolerance,
    /// Field and shell cells are multiplied by this (a live drag's coarse
    /// preview: 2 meshes an eighth of the samples; below 1 is finer, for export).
    pub draft: f64,
    /// The finest default field cell.
    pub finest_cell: f64,
    cache: HashMap<(Key, u64), (Arc<TriMesh>, u64)>,
    /// The node keys of the build the person has ([`Self::keep`]): their meshes stay however
    /// many rounds pass.
    kept: HashSet<Key>,
    round: u64,
    /// Meshes built (not found in the cache) since the last `begin`.
    pub built: usize,
    /// What builds exact bodies; `None` in a host without them.
    pub brep: Option<Arc<dyn BrepEngine>>,
    /// The chord of an exact body's mesh (mm), times `draft`: what the meshes made from it
    /// (and their checks) see. A view shows it at its own ([`Self::brep_mesh`]).
    pub brep_chord: f64,
    /// The most bytes its meshes may take together while they are built and kept, for a graph that
    /// nobody has read: past it a node fails instead of growing. No limit unless a host sets one.
    pub most_bytes: usize,
    /// The bytes of the meshes in `cache`, where there is a limit.
    held: usize,
    /// What building a kept mesh noted ([`Self::note`]), by its key in `cache`: dropped with it.
    notes: HashMap<(Key, u64), StepNote>,
}

/// The chord (mm) exact bodies and cages are meshed at for print: about how far the mesh may
/// stray from the true surface.
pub const PRINT_CHORD: f64 = 0.05;

impl Default for Evaluator {
    fn default() -> Self {
        Evaluator { tolerance: Tolerance::default(), draft: 1.0, finest_cell: 0.25, cache: HashMap::new(), kept: HashSet::new(), round: 0, built: 0, brep: None, brep_chord: PRINT_CHORD, most_bytes: usize::MAX, held: 0, notes: HashMap::new() }
    }
}

/// The bytes a mesh holds.
fn mesh_bytes(m: &TriMesh) -> usize {
    std::mem::size_of_val(&*m.vertices) + std::mem::size_of_val(&*m.triangles) + std::mem::size_of_val(&*m.tags) + std::mem::size_of_val(&*m.corner_normals)
}

/// About what an op allocates at once by the counts it is given, before any of it is there to be
/// measured. 0 for an op whose size follows from its inputs or the tolerance.
fn asked_bytes(op: &Op) -> f64 {
    // A triangle's corners, and half a vertex: a closed mesh has half as many of those.
    const TRIANGLE: f64 = 24.0;
    let triangles = match op {
        Op::Sphere { segments, rings, .. } => 2.0 * f64::from(*segments) * f64::from(*rings),
        Op::Cylinder { segments, .. } => 4.0 * f64::from(*segments),
        Op::Torus { segments, sides, .. } => 2.0 * f64::from(*segments) * f64::from(*sides),
        Op::Cage { faces, levels: Some(levels), .. } => 8.0 * faces.len() as f64 * 4f64.powf(f64::from(*levels)),
        // A surface as large as half the box around it.
        Op::Field { shape, cell: Some(cell) } => {
            let [x, y, z] = std::array::from_fn(|i| (shape.max[i] - shape.min[i]) / cell);
            2.0 * (x * y + y * z + z * x)
        }
        _ => 0.0,
    };
    triangles * TRIANGLE
}

/// The frame of a sketch plane: (u, v, w).
pub fn plane_frame(p: Plane) -> (Vec3d, Vec3d, Vec3d) {
    match p {
        Plane::Xz => (dvec3(1.0, 0.0, 0.0), dvec3(0.0, 0.0, -1.0), dvec3(0.0, 1.0, 0.0)),
        Plane::Xy => (dvec3(1.0, 0.0, 0.0), dvec3(0.0, 1.0, 0.0), dvec3(0.0, 0.0, 1.0)),
        Plane::Yz => (dvec3(0.0, 0.0, 1.0), dvec3(0.0, 1.0, 0.0), dvec3(-1.0, 0.0, 0.0)),
    }
}

/// Rotation of `deg` about X, then Y, then Z (as rows).
pub fn rotation_xyz(deg: P3) -> [[f64; 3]; 3] {
    let (sx, cx) = deg[0].to_radians().sin_cos();
    let (sy, cy) = deg[1].to_radians().sin_cos();
    let (sz, cz) = deg[2].to_radians().sin_cos();
    let rx = [[1.0, 0.0, 0.0], [0.0, cx, -sx], [0.0, sx, cx]];
    let ry = [[cy, 0.0, sy], [0.0, 1.0, 0.0], [-sy, 0.0, cy]];
    let rz = [[cz, -sz, 0.0], [sz, cz, 0.0], [0.0, 0.0, 1.0]];
    mul3(&rz, &mul3(&ry, &rx))
}

fn mul3(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..3).map(|k| a[i][k] * b[k][j]).sum()))
}

/// The affine matrix (3 rows of 4) of a transform node.
pub fn transform_matrix(at: P3, rotate: P3, scale: P3) -> [[f64; 4]; 3] {
    let r = rotation_xyz(rotate);
    std::array::from_fn(|i| [r[i][0] * scale[0], r[i][1] * scale[1], r[i][2] * scale[2], at[i]])
}

/// The frame a body's hole points are written in. A hole with an identity placement
/// inherits its source's drilling frame, including through a chain of holes.
pub fn drill_frame(graph: &Graph, mut node: NodeId) -> [[f64; 4]; 3] {
    loop {
        match &graph.node(brep_source(graph, node)).op {
            Op::Brep { op: BrepOp::Place { at, rotate, scale }, inputs } => {
                if *at != [0.0; 3] || *rotate != [0.0; 3] || *scale != [1.0; 3] {
                    return transform_matrix(*at, *rotate, *scale);
                }
                let [input] = inputs.as_slice() else { break };
                node = brep_source(graph, *input);
                if !matches!(graph.node(node).op, Op::Brep { op: BrepOp::Hole { .. }, .. }) {
                    break;
                }
            }
            Op::Brep { op: BrepOp::Hole { .. }, inputs } => {
                let [input] = inputs.as_slice() else { break };
                node = *input;
            }
            _ => break,
        }
    }
    [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]]
}

fn place(mut m: TriMesh, frame: (Vec3d, Vec3d, Vec3d)) -> TriMesh {
    let (u, v, w) = frame;
    m.clear_normals();
    for p in &mut m.vertices {
        *p = u * p.x + v * p.y + w * p.z;
    }
    m
}

fn transform_mesh(mut out: TriMesh, at: P3, rotate: P3, scale: P3) -> TriMesh {
    let m = transform_matrix(at, rotate, scale);
    out.clear_normals();
    for p in &mut out.vertices {
        let q = [p.x, p.y, p.z];
        *p = dvec3(
            m[0][0] * q[0] + m[0][1] * q[1] + m[0][2] * q[2] + m[0][3],
            m[1][0] * q[0] + m[1][1] * q[1] + m[1][2] * q[2] + m[1][3],
            m[2][0] * q[0] + m[2][1] * q[1] + m[2][2] * q[2] + m[2][3],
        );
    }
    // A mirroring scale turns the triangles inside out.
    if scale[0] * scale[1] * scale[2] < 0.0 {
        for t in &mut out.triangles {
            t.swap(1, 2);
        }
    }
    out
}

fn nonempty(m: TriMesh, what: &str) -> Result<TriMesh, String> {
    if m.triangles.is_empty() {
        return Err(format!("the {what} is empty"));
    }
    Ok(m)
}

fn v3(p: P3) -> Vec3d {
    dvec3(p[0], p[1], p[2])
}

fn tag_mesh(mut mesh: TriMesh, tag: u32) -> TriMesh {
    mesh.tags = if tag == 0 { Vec::new() } else { vec![tag; mesh.triangle_count()] };
    mesh
}

fn field_has_slots(node: &SdfNode) -> bool {
    use SdfNode::*;
    match node {
        Material { .. } => true,
        Combine { of, .. } => of.iter().any(field_has_slots),
        Shell { of, .. } | Round { of, .. } | Transform { of, .. } | Instance { of, .. } | Bone { of, .. } | Deform { of, .. } | Id { of, .. } | Sculpt { of, .. } | Clay { of, .. } | Texture { of, .. } => field_has_slots(of),
        Sphere { .. } | Box { .. } | Cylinder { .. } | Torus { .. } | Capsule { .. } | Ellipsoid { .. } | Gyroid { .. } | Kernel(_) | Mesh(_) | Links(_) | Tubes(_) | Sketch(_) => false,
    }
}

// A tag changes the mesh channel, not the exact body used in a recipe.
fn brep_source(g: &Graph, mut id: NodeId) -> NodeId {
    while let Op::Tag { source, .. } = &g.node(id).op {
        id = *source;
    }
    id
}

// Do not tessellate earlier bodies just to transfer an absent channel.
fn brep_has_tags(g: &Graph, id: NodeId) -> bool {
    match &g.node(id).op {
        Op::Tag { tag, .. } => *tag != 0,
        Op::Brep { inputs, .. } => inputs.iter().any(|&i| brep_has_tags(g, i)),
        _ => false,
    }
}

/// The gear a node is (through transforms and tags).
fn gear_of(g: &Graph, id: NodeId) -> Option<&GearSpec> {
    match &g.node(id).op {
        Op::Gear { gear, .. } => Some(gear),
        Op::Transform { source, .. } | Op::Tag { source, .. } => gear_of(g, *source),
        _ => None,
    }
}

/// The recipe of a body: its steps, inputs before what reads them, each once.
pub fn brep_steps(g: &Graph, id: NodeId) -> Vec<BrepStep> {
    fn visit(g: &Graph, id: NodeId, seen: &mut Vec<NodeId>, out: &mut Vec<BrepStep>) {
        let id = brep_source(g, id);
        if seen.contains(&id) {
            return;
        }
        seen.push(id);
        let node = g.node(id);
        if let Op::Brep { op, inputs } = &node.op {
            for i in inputs {
                visit(g, *i, seen, out);
            }
            out.push(BrepStep { key: node.key, op: op.clone(), inputs: inputs.iter().map(|i| g.node(brep_source(g, *i)).key).collect() });
        }
    }
    let (mut seen, mut out) = (Vec::new(), Vec::new());
    visit(g, id, &mut seen, &mut out);
    out
}

fn cad_gear(g: &GearSpec) -> cad::Gear {
    cad::Gear { module: g.module, teeth: g.teeth as usize, pressure_deg: g.pressure, backlash: g.backlash, shift: g.shift, bore: g.bore }
}

impl Evaluator {
    /// The box for placing highlights and handles on a body node.
    pub fn brep_bounds(&self, g: &Graph, id: NodeId) -> Option<Result<(P3, P3), BrepFailure>> {
        matches!(g.node(id).op, Op::Brep { .. }).then(|| match &self.brep {
            Some(e) => e.bounds(brep_steps(g, id)),
            None => Err(BrepFailure { step: None, lost: None, message: "this build has no B-rep engine".into() }),
        })
    }

    /// Exact properties of a body node.
    pub fn brep_measure(&self, g: &Graph, id: NodeId) -> Option<Result<BrepMeasure, BrepFailure>> {
        matches!(g.node(id).op, Op::Brep { .. }).then(|| match &self.brep {
            Some(e) => e.measure(brep_steps(g, id)),
            None => Err(BrepFailure { step: None, lost: None, message: "this build has no B-rep engine".into() }),
        })
    }

    /// Centre of mass (mm) of a body node.
    pub fn brep_centroid(&self, g: &Graph, id: NodeId) -> Option<Result<P3, BrepFailure>> {
        matches!(g.node(id).op, Op::Brep { .. }).then(|| match &self.brep {
            Some(e) => e.centroid(brep_steps(g, id)),
            None => Err(BrepFailure { step: None, lost: None, message: "this build has no B-rep engine".into() }),
        })
    }

    /// Exact (edges, faces) of a body node.
    pub fn brep_entities(&self, g: &Graph, id: NodeId) -> Option<Result<(Vec<BrepEntity>, Vec<BrepEntity>), BrepFailure>> {
        matches!(g.node(id).op, Op::Brep { .. }).then(|| match &self.brep {
            Some(e) => e.entities(brep_steps(g, id)),
            None => Err(BrepFailure { step: None, lost: None, message: "this build has no B-rep engine".into() }),
        })
    }

    /// Cached tessellation of a body node paired with each triangle's face id
    /// (matching [`Self::brep_entities`]).
    pub fn brep_face_mesh(&self, g: &Graph, id: NodeId) -> Option<Result<(Arc<TriMesh>, Arc<Vec<u32>>), BrepFailure>> {
        if !matches!(g.node(id).op, Op::Brep { .. }) {
            return None;
        }
        match &self.brep {
            Some(e) => e.face_mesh(brep_steps(g, id)),
            None => Some(Err(BrepFailure { step: None, lost: None, message: "this build has no B-rep engine".into() })),
        }
    }

    /// What of a body node is at point `p` (see [`BrepEngine::at`]).
    pub fn brep_point(&self, g: &Graph, id: NodeId, p: [f64; 3], reach: f64) -> Option<Result<BrepAt, BrepFailure>> {
        matches!(g.node(id).op, Op::Brep { .. }).then(|| match &self.brep {
            Some(e) => e.at(brep_steps(g, id), p, reach),
            None => Err(BrepFailure { step: None, lost: None, message: "this build has no B-rep engine".into() }),
        })
    }

    /// What a body node's written selections took when the engine built it (see
    /// [`BrepEngine::taken`]); `None` for no exact body, or one the engine no longer holds.
    pub fn brep_taken(&self, g: &Graph, id: NodeId) -> Option<Vec<BrepTaken>> {
        let node = g.node(id);
        matches!(node.op, Op::Brep { .. }).then_some(())?;
        self.brep.as_ref()?.taken(node.key)
    }

    /// What building node `id` noted ([`StepNote`]): an exact body's as its engine keeps it,
    /// another's while its mesh at the current draft is kept. `None` for a node built without a
    /// note, or not built. One lookup, nothing built.
    pub fn note(&self, g: &Graph, id: NodeId) -> Option<StepNote> {
        let node = g.node(id);
        if let Op::Brep { .. } = node.op {
            return self.brep.as_ref()?.note(node.key);
        }
        let draft = if self.drafted(g, id) { (self.draft_scale() * self.brep_chord).to_bits() } else { 0 };
        self.notes.get(&(node.key, draft)).copied()
    }

    /// An evaluator that builds exact bodies with this engine.
    pub fn with_brep(engine: Arc<dyn BrepEngine>) -> Evaluator {
        Evaluator { brep: Some(engine), ..Evaluator::default() }
    }

    pub fn new() -> Evaluator {
        Evaluator::default()
    }

    /// The node keys of the build the person has: their meshes stay in the cache however many
    /// rounds (a drag's drafts) pass, until a later call names others.
    pub fn keep(&mut self, keys: impl IntoIterator<Item = Key>) {
        self.kept = keys.into_iter().collect();
    }

    /// Start an evaluation round: meshes none of the last few rounds used are dropped (the
    /// ones before stay for an undo and for a value dragged back).
    pub fn begin(&mut self) {
        self.round += 1;
        let (keep, kept) = (self.round.saturating_sub(KEEP_ROUNDS), &self.kept);
        self.cache.retain(|(key, _), (_, used)| *used >= keep || kept.contains(key));
        let cache = &self.cache;
        self.notes.retain(|at, _| cache.contains_key(at));
        self.recount();
        self.built = 0;
    }

    fn over_budget(&self) -> String {
        format!("the model takes more than {} MB while it is built: use fewer segments, coarser cells or fewer parts", self.most_bytes >> 20)
    }

    /// Counts a mesh that is about to be kept.
    fn charge(&mut self, m: &TriMesh) -> Result<(), String> {
        if self.most_bytes == usize::MAX {
            return Ok(());
        }
        self.held = self.held.saturating_add(mesh_bytes(m));
        if self.held > self.most_bytes { Err(self.over_budget()) } else { Ok(()) }
    }

    /// Counts the kept meshes anew, after some went or came from elsewhere.
    fn recount(&mut self) {
        if self.most_bytes != usize::MAX {
            self.held = self.cache.values().map(|(m, _)| mesh_bytes(m)).sum();
        }
    }

    /// The mesh of `id` (model frame).
    pub fn mesh(&mut self, g: &Graph, id: NodeId, cancelled: Option<&dyn Fn() -> bool>) -> Result<Arc<TriMesh>, Failure> {
        let node = g.node(id);
        // An exact body's mesh follows the draft too: both make its chord.
        if let Op::Brep { .. } = &node.op {
            return self.brep_at(g, id, self.brep_chord * self.draft_scale(), cancelled);
        }
        let draft = if self.drafted(g, id) { (self.draft_scale() * self.brep_chord).to_bits() } else { 0 };
        if let Some((m, used)) = self.cache.get_mut(&(node.key, draft)) {
            *used = self.round;
            return Ok(m.clone());
        }
        if cancelled.is_some_and(|c| c()) {
            return Err(Failure { node: id, op: node.op.name(), lost: None, message: "cancelled".into() });
        }
        let mut inputs = Vec::new();
        for i in node.op.inputs() {
            inputs.push(self.mesh(g, i, cancelled)?);
        }
        if let Some(big) = inputs.iter().find(|m| m.triangles.len() > MAX_TRIANGLES) {
            return Err(Failure { node: id, op: node.op.name(), lost: None, message: format!("an input has {} triangles (at most {MAX_TRIANGLES}): use a coarser cell or fewer segments", big.triangles.len()) });
        }
        if self.most_bytes != usize::MAX && !(self.held as f64 + asked_bytes(&node.op) <= self.most_bytes as f64) {
            return Err(Failure { node: id, op: node.op.name(), lost: None, message: self.over_budget() });
        }
        let m = self.build(g, (node.key, draft), &node.op, &inputs, cancelled).map_err(|message| Failure { node: id, op: node.op.name(), lost: None, message })?;
        if m.triangles.len() > MAX_TRIANGLES {
            return Err(Failure { node: id, op: node.op.name(), lost: None, message: format!("the result has {} triangles (at most {MAX_TRIANGLES}): use a coarser cell or fewer segments", m.triangles.len()) });
        }
        self.charge(&m).map_err(|message| Failure { node: id, op: node.op.name(), lost: None, message })?;
        let m = Arc::new(m);
        self.built += 1;
        self.cache.insert((node.key, draft), (m.clone(), self.round));
        Ok(m)
    }

    /// Builds the meshes [`Self::mesh`] would build for `ids` side by side, and keeps them as it
    /// would: the nodes below each id not kept yet, in groups that build none in common, each on an
    /// evaluator of its own (these settings, the kept meshes it reads), the caller building groups
    /// too while the CSG pool's workers take the others. `mesh` then finds them, the same meshes
    /// it builds itself. An id that builds an exact body is left to `mesh` (the B-rep engine
    /// reports on the thread that asks), and so is a mesh that fails.
    pub fn mesh_ahead(&mut self, g: &Graph, ids: &[NodeId], cancelled: Option<&dyn Fn() -> bool>) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{mpsc, Mutex};
        let workers = makepad_csg_math::thread_pool::thread_count();
        if workers < 2 || cancelled.is_some_and(|c| c()) {
            return;
        }
        // per id: the meshes it would build, and the kept ones they read
        struct Group {
            ids: Vec<NodeId>,
            builds: HashSet<(Key, u64)>,
            reads: HashMap<(Key, u64), (Arc<TriMesh>, u64)>,
        }
        let mut groups: Vec<Group> = Vec::new();
        'ids: for &id in ids {
            let mut group = Group { ids: vec![id], builds: HashSet::new(), reads: HashMap::new() };
            let mut stack = vec![id];
            while let Some(n) = stack.pop() {
                let node = g.node(n);
                let at = (node.key, if self.drafted(g, n) { (self.draft_scale() * self.brep_chord).to_bits() } else { 0 });
                if let Some(kept) = self.cache.get(&at) {
                    group.reads.insert(at, kept.clone());
                } else if matches!(node.op, Op::Brep { .. }) {
                    continue 'ids;
                } else if group.builds.insert(at) {
                    stack.extend(node.op.inputs());
                }
            }
            if group.builds.is_empty() {
                continue;
            }
            // ids that build a mesh in common are one group
            for other in std::mem::take(&mut groups) {
                if other.builds.is_disjoint(&group.builds) {
                    groups.push(other);
                } else {
                    group.ids.splice(0..0, other.ids);
                    group.builds.extend(other.builds);
                    group.reads.extend(other.reads);
                }
            }
            groups.push(group);
        }
        let total = groups.len();
        if total < 2 {
            return;
        }
        let (tolerance, draft, finest_cell, round, brep_chord, most_bytes, held) = (self.tolerance, self.draft, self.finest_cell, self.round, self.brep_chord, self.most_bytes, self.held);
        let build = move |g: &Graph, group: Group, cancelled: &dyn Fn() -> bool| {
            let mut e = Evaluator { tolerance, draft, finest_cell, cache: group.reads, kept: HashSet::new(), round, built: 0, brep: None, brep_chord, most_bytes, held, notes: HashMap::new() };
            for id in group.ids {
                if e.mesh(g, id, Some(cancelled)).is_err() {
                    break;
                }
            }
            e
        };
        let graph = Arc::new(g.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let queue = Arc::new(Mutex::new(groups));
        let (done, finished) = mpsc::channel::<Option<Evaluator>>();
        for _ in 1..total.min(workers) {
            let (graph, stop, queue, done) = (graph.clone(), stop.clone(), queue.clone(), done.clone());
            makepad_csg_math::thread_pool::spawn(move || loop {
                let Some(group) = queue.lock().unwrap().pop() else { break };
                // a panic is `mesh`'s to meet again; the caller hears the group is done
                let e = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| build(&graph, group, &|| stop.load(Ordering::Relaxed))));
                if done.send(e.ok()).is_err() {
                    break;
                }
            });
        }
        drop(done);
        let mut merge = |e: Option<Evaluator>| {
            if let Some(e) = e {
                self.built += e.built;
                self.cache.extend(e.cache);
                self.notes.extend(e.notes);
            }
        };
        // the caller's groups, with its cancel (which stops the others too)
        let watch = || {
            let c = cancelled.is_some_and(|c| c());
            if c {
                stop.store(true, Ordering::Relaxed);
            }
            c
        };
        let mut merged = 0;
        loop {
            let Some(group) = queue.lock().unwrap().pop() else { break };
            merge(Some(build(g, group, &watch)));
            merged += 1;
        }
        // then the ones the workers took
        while merged < total {
            match finished.recv_timeout(std::time::Duration::from_millis(2)) {
                Ok(e) => {
                    merge(e);
                    merged += 1;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    watch();
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        self.recount();
    }

    /// An exact body's mesh at `chord` (mm), whatever `brep_chord` is: what a view shows it at.
    /// `None`: `id` is no exact body. Kept with the meshes [`Self::mesh`] makes (one chord's
    /// mesh is the same mesh whichever asked for it).
    pub fn brep_mesh(&mut self, g: &Graph, id: NodeId, chord: f64, cancelled: Option<&dyn Fn() -> bool>) -> Option<Result<Arc<TriMesh>, Failure>> {
        matches!(g.node(id).op, Op::Brep { .. }).then(|| self.brep_at(g, id, chord, cancelled))
    }

    fn brep_at(&mut self, g: &Graph, id: NodeId, chord: f64, cancelled: Option<&dyn Fn() -> bool>) -> Result<Arc<TriMesh>, Failure> {
        let node = g.node(id);
        if let Some((m, used)) = self.cache.get_mut(&(node.key, chord.to_bits())) {
            *used = self.round;
            return Ok(m.clone());
        }
        if cancelled.is_some_and(|c| c()) {
            return Err(Failure { node: id, op: node.op.name(), lost: None, message: "cancelled".into() });
        }
        // A recipe for the engine: bodies, no meshes of the steps before.
        let engine = self.brep.clone().ok_or_else(|| Failure { node: id, op: node.op.name(), lost: None, message: "this build has no B-rep engine".into() })?;
        let mut m = engine.mesh(brep_steps(g, id), chord, cancelled).map_err(|f| {
            // The failure belongs at the step's own line, not the last op's.
            let at = f.step.and_then(|k| g.nodes.iter().position(|n| n.key == k)).map_or(id, |i| NodeId(i as u32));
            Failure { node: at, op: g.node(at).op.name(), lost: f.lost, message: f.message }
        })?;
        if let Op::Brep { op, inputs } = &node.op {
            if let [source] = inputs.as_slice() {
                if brep_has_tags(g, *source) {
                    let source = self.brep_tag_mesh(g, *source, chord, cancelled)?;
                    let tagged = source.is_tagged();
                    if tagged {
                        if let BrepOp::Place { at, rotate, scale } = op {
                            let placed = transform_mesh((*source).clone(), *at, *rotate, *scale);
                            transfer_tags(&placed, Arc::make_mut(&mut m));
                        } else {
                            transfer_tags(&source, Arc::make_mut(&mut m));
                        }
                    }
                }
            }
        }
        self.charge(&m).map_err(|message| Failure { node: id, op: node.op.name(), lost: None, message })?;
        self.built += 1;
        self.cache.insert((node.key, chord.to_bits()), (m.clone(), self.round));
        Ok(m)
    }

    fn brep_tag_mesh(&mut self, g: &Graph, id: NodeId, chord: f64, cancelled: Option<&dyn Fn() -> bool>) -> Result<Arc<TriMesh>, Failure> {
        if let Op::Tag { source, tag } = &g.node(id).op {
            let source = self.brep_tag_mesh(g, *source, chord, cancelled)?;
            Ok(Arc::new(tag_mesh((*source).clone(), *tag)))
        } else {
            self.brep_at(g, id, chord, cancelled)
        }
    }

    /// The draft as a cell scale: above 1 coarser (live editing), below 1 finer (export);
    /// anything not a positive finite number is 1.
    fn draft_scale(&self) -> f64 {
        if self.draft.is_finite() && self.draft > 0.0 { self.draft } else { 1.0 }
    }

    /// Whether the node's mesh depends on the draft (a field, a shell, an exact body or a cage
    /// below it).
    fn drafted(&self, g: &Graph, id: NodeId) -> bool {
        match &g.node(id).op {
            Op::Field { .. } | Op::Shell { .. } | Op::Offset { .. } | Op::Brep { .. } | Op::Cage { .. } => true,
            op => op.inputs().into_iter().any(|i| self.drafted(g, i)),
        }
    }

    fn regions(&self, s: &Sketch) -> Result<Vec<Region>, String> {
        s.regions(&self.tolerance)
    }

    /// The mesh of `op` (kept at `at` in the cache) from its inputs' meshes.
    fn build(&mut self, g: &Graph, at: (Key, u64), op: &Op, inputs: &[Arc<TriMesh>], cancelled: Option<&dyn Fn() -> bool>) -> Result<TriMesh, String> {
        let tol = self.tolerance;
        let mut out = match op {
            Op::Box { size, radius } => {
                if !(size[0] > 0.0 && size[1] > 0.0 && size[2] > 0.0) {
                    return Err("a box needs three positive sizes".into());
                }
                if *radius <= 0.0 {
                    return Ok(makepad_csg_primitives::cube(v3(*size), true));
                }
                if 2.0 * radius >= size[0].min(size[1]).min(size[2]) {
                    return Err(format!("a {radius} rounding does not fit a box of {:?}", size));
                }
                Ok(rounded_box(*size, *radius, tol.segments(*radius, std::f64::consts::FRAC_PI_2).max(2)))
            }
            Op::Hull { points } => makepad_csg_primitives::hull(&points.iter().map(|p| v3(*p)).collect::<Vec<_>>()),
            Op::HullOf { points, .. } => {
                let mut all: Vec<_> = points.iter().map(|p| v3(*p)).collect();
                // Only the vertices a triangle uses: a mesh may carry ones its last step dropped.
                for m in inputs {
                    let mut used = vec![false; m.vertices.len()];
                    m.triangles.iter().flatten().for_each(|&i| used[i as usize] = true);
                    all.extend(m.vertices.iter().zip(&used).filter(|(_, u)| **u).map(|(p, _)| *p));
                }
                makepad_csg_primitives::hull(&all)
            }
            Op::RingLoft { rings, prism } => {
                let rings: Vec<_> = rings.iter().map(|ring| makepad_csg_primitives::LoftRing {
                    origin: v3(ring.origin), u: v3(ring.u), v: v3(ring.v), points: ring.points.clone(), crease: ring.crease,
                }).collect();
                makepad_csg_primitives::ring_loft(&rings, *prism)
            }
            Op::Sphere { radius, segments, rings } => {
                if !(*radius > 0.0) {
                    return Err("a sphere needs a positive radius".into());
                }
                Ok(makepad_csg_primitives::sphere(*radius, *segments, *rings))
            }
            Op::Cylinder { radius, top_radius, height, segments } => {
                if !(*height > 0.0 && *radius >= 0.0 && *top_radius >= 0.0 && radius.max(*top_radius) > 0.0) {
                    return Err("a cylinder needs a positive height and radius".into());
                }
                if radius == top_radius {
                    Ok(makepad_csg_primitives::cylinder(*radius, *height, *segments, true))
                } else {
                    Ok(makepad_csg_primitives::tapered_cylinder(*radius, *top_radius, *height, *segments, true))
                }
            }
            Op::Torus { radius, tube, segments, sides } => {
                if !(*tube > 0.0 && radius > tube) {
                    return Err("a torus needs a tube thinner than its radius".into());
                }
                Ok(makepad_csg_primitives::torus(*radius, *tube, *segments, *sides))
            }
            Op::Extrude { sketch, plane, height, draft, both } => Ok(place(cad::extrude(&self.regions(sketch)?, *height, *draft, *both)?, plane_frame(*plane))),
            // revolve() builds about its Y axis with x the radius: the model frame already.
            Op::Revolve { sketch, angle } => cad::revolve(&self.regions(sketch)?, *angle, &tol),
            Op::Sweep { sketch, path, twist, scale } => {
                let (points, closed) = match path {
                    // Helix about +Y.
                    Path3::Helix { radius, pitch, turns } => (cad::helix(*radius, *pitch, *turns, &tol).into_iter().map(|p| dvec3(p.x, p.z, -p.y)).collect::<Vec<_>>(), false),
                    Path3::Points { points, closed } => (points.iter().map(|p| v3(*p)).collect(), *closed),
                };
                cad::sweep(&self.regions(sketch)?, &points, closed, *twist, *scale)
            }
            Op::Loft { sections, plane } => {
                let mut out = Vec::new();
                for (i, s) in sections.iter().enumerate() {
                    let regions = self.regions(&s.sketch).map_err(|e| format!("section {i}: {e}"))?;
                    if regions.len() != 1 || !regions[0].holes.is_empty() {
                        return Err(format!("section {i}: a loft section is one outline without holes"));
                    }
                    out.push(cad::Section { outline: regions[0].outer.clone(), z: s.at });
                }
                Ok(place(cad::loft(&out, &tol)?, plane_frame(*plane)))
            }
            Op::Text { text, size, depth, spacing, line_height, align, valign, font, kerning, uppercase, plane } => {
                let resolved = crate::font::resolve(font)?;
                let align_f = match align {
                    Align::Left => 0.0,
                    Align::Center => 0.5,
                    Align::Right => 1.0,
                };
                let style = cad::TextStyle {
                    cap_height: *size,
                    spacing: *spacing,
                    line_height: *line_height,
                    align: align_f,
                    valign: valign.unwrap_or(if align_f == 0.5 { 0.5 } else { 0.0 }),
                    kerning: *kerning,
                    uppercase: *uppercase,
                };
                let regions = cad::text_regions_with(resolved.as_ref(), text, &style, &tol)?;
                Ok(place(cad::extrude(&regions, *depth, 0.0, false)?, plane_frame(*plane)))
            }
            Op::Gear { gear, plane, mesh_with } => {
                let cg = cad_gear(gear);
                let mut m = cad::extrude(&[cg.region(&tol)?], gear.thickness, 0.0, false)?;
                let mut offset = dvec3(0.0, 0.0, 0.0);
                if let Some((other, angle)) = mesh_with {
                    let og = gear_of(g, *other).ok_or("'mesh_with' is not a gear")?;
                    if (og.module - gear.module).abs() > 1e-9 {
                        return Err(format!("gears mesh only with the same module ({} vs {})", og.module, gear.module));
                    }
                    let og = cad_gear(og);
                    // The other gear's centre: its vertices are evenly spread round it.
                    let om = &inputs[0];
                    let n = om.vertices.len().max(1) as f64;
                    let (sx, sz) = om.vertices.iter().fold((0.0, 0.0), |(x, z), p| (x + p.x, z + p.z));
                    let oc = dvec3(sx / n, om.bounding_box().min.y, sz / n);
                    let dir = angle.to_radians();
                    let d = cg.center_distance(&og);
                    offset = oc + dvec3(d * dir.cos(), 0.0, -d * dir.sin());
                    // Teeth in the gaps: the other gear has a tooth on its +X, so `dir` lies
                    // `phi` past one of its teeth; this gear (a tooth on its own +X) turns to
                    // put a gap toward it, and follows phi by the ratio.
                    let pitch_o = std::f64::consts::TAU / og.teeth as f64;
                    let phi = dir - (dir / pitch_o).round() * pitch_o;
                    let turn = std::f64::consts::PI + dir + std::f64::consts::PI / cg.teeth as f64 + phi * og.teeth as f64 / cg.teeth as f64;
                    let (s, c) = turn.sin_cos();
                    m.clear_normals();
                    for p in &mut m.vertices {
                        let (x, y) = (p.x, p.y);
                        p.x = x * c - y * s;
                        p.y = x * s + y * c;
                    }
                }
                let mut m = place(m, plane_frame(*plane));
                m.clear_normals();
                for p in &mut m.vertices {
                    *p = *p + offset;
                }
                Ok(m)
            }
            Op::Thread { diameter, pitch, length, clearance, left, runout, internal } => {
                let pitch = match pitch {
                    Some(p) => *p,
                    None => cad::iso_coarse_pitch(*diameter).ok_or_else(|| format!("no ISO coarse pitch for {diameter}: give 'pitch'"))?,
                };
                let t = cad::Thread { diameter: *diameter, pitch, length: *length, clearance: *clearance, left: *left, runout: *runout, internal: *internal };
                // Along +Y.
                Ok(place(t.solid(&tol)?, (dvec3(1.0, 0.0, 0.0), dvec3(0.0, 0.0, -1.0), dvec3(0.0, 1.0, 0.0))))
            }
            Op::Fillet { radius, edges, .. } | Op::Chamfer { size: radius, edges, .. } => {
                let source = &inputs[0];
                let chains = cad::feature_edges(source, 30.0);
                let picked = edges.select(source, &chains)?;
                let edge_op = if matches!(op, Op::Fillet { .. }) { cad::EdgeOp::Fillet(*radius) } else { cad::EdgeOp::Chamfer(*radius) };
                cad::apply_edges(source, &picked, edge_op, &tol, cancelled)
            }
            Op::Hole { kind, diameter, depth, at, dir, .. } => hole(&inputs[0], *kind, *diameter, *depth, at, *dir, &tol, cancelled),
            Op::Mirror { plane, center, keep, .. } => {
                let source = &inputs[0];
                let mut m = (**source).clone();
                m.clear_normals();
                for p in &mut m.vertices {
                    match plane {
                        MirrorPlane::Yz => p.x = 2.0 * center[0] - p.x,
                        MirrorPlane::Xz => p.y = 2.0 * center[1] - p.y,
                        MirrorPlane::Xy => p.z = 2.0 * center[2] - p.z,
                    }
                }
                for t in &mut m.triangles {
                    t.swap(1, 2);
                }
                Ok(if *keep { cad::union(source, &m) } else { m })
            }
            Op::Split { center, normal, piece, pins, .. } => {
                let source = &inputs[0];
                let plan = cad::split::plan(source, *center, *normal, pins)?;
                if *piece == SplitPiece::Pins && plan.spots.is_empty() {
                    return Err("no place on the cut has room for a pin: a smaller 'pin' radius fits a thinner cut".into());
                }
                if let Some(no_room) = plan.no_room {
                    self.notes.insert(at, StepNote::SplitWithoutPins(no_room));
                }
                let [u, n, w] = plan.turn();
                let placed = |m: TriMesh, at: Vec3d| {
                    let mut m = place(m, (u, n, w));
                    for p in &mut m.vertices {
                        *p = *p + at;
                    }
                    m
                };
                let slab = placed(makepad_csg_primitives::cube(dvec3(plan.slab, plan.slab, plan.slab), true), plan.slab_center);
                let rod = |r: &cad::split::Rod| placed(makepad_csg_primitives::cylinder(r.radius, r.length(), tol.segments(r.radius, std::f64::consts::TAU).max(12) as u32, true), r.middle());
                let (gain, lose) = plan.rods(*piece);
                let mut out = match piece {
                    SplitPiece::Below => cad::difference(source, &slab),
                    SplitPiece::Above => cad::intersection(source, &slab),
                    SplitPiece::Pins => TriMesh::new(),
                };
                for g in &gain {
                    out = if out.triangles.is_empty() { rod(g) } else { cad::union(&out, &rod(g)) };
                }
                for l in &lose {
                    out = cad::difference(&out, &rod(l));
                }
                nonempty(out, "split's piece")
            }
            Op::Shell { thickness, open, cell, .. } => shell(&inputs[0], *thickness, open, cell.map(|c| c * self.draft_scale()), self.draft_scale()),
            Op::Offset { distance, cell, .. } => offset(&inputs[0], *distance, cell.map(|c| c * self.draft_scale()), self.draft_scale()),
            Op::Boolean { mode, .. } => {
                let mut out = (*inputs[0]).clone();
                for other in &inputs[1..] {
                    if cancelled.is_some_and(|c| c()) {
                        return Err("cancelled".into());
                    }
                    // The shared booleans: part-scaled tolerance, touching and coplanar faces fused.
                    out = match mode {
                        BoolMode::Union => cad::union(&out, other),
                        BoolMode::Difference => cad::difference(&out, other),
                        BoolMode::Intersection => cad::intersection(&out, other),
                    };
                }
                nonempty(out, op.name())
            }
            Op::Transform { at, rotate, scale, .. } => Ok(transform_mesh((*inputs[0]).clone(), *at, *rotate, *scale)),
            Op::Tag { tag, .. } => Ok(tag_mesh((*inputs[0]).clone(), *tag)),
            Op::Field { shape, cell } => {
                let (min, max) = (v3(shape.min), v3(shape.max));
                if !(max.x > min.x && max.y > min.y && max.z > min.z) {
                    return Err("an SDF's bounds need min below max on every axis".into());
                }
                let cell = cell.unwrap_or_else(|| makepad_csg_sdf::default_cell(min, max, self.finest_cell)) * self.draft_scale();
                let mut out = makepad_csg_sdf::mesh_field(shape.field(), min, max, cell, shape.clearance());
                let tagged = field_has_slots(&shape.root);
                if tagged {
                    out.tags = (0..out.triangle_count()).map(|ti| {
                        let (a, b, c) = out.triangle_vertices(ti);
                        let p = a + ((b - a) + (c - a)) / 3.0;
                        makepad_csg_sdf::distance_slot(&shape.root, p).1 as u32
                    }).collect();
                }
                nonempty(out, "shape (nothing inside its surface)")
            }
            Op::Mesh { mesh } => Ok((**mesh).clone()),
            // `mesh` hands these to the engine before it gets here.
            Op::Brep { .. } => Err("an exact body reached the mesh builder".into()),
            Op::Links { links, sides, .. } => nonempty(links.mesh(*sides), "links (no link has three points)"),
            // A coarser draft (live editing) takes one level fewer; a finer one (export) a
            // finer chord.
            Op::Cage { points, faces, levels } => {
                let levels = match levels {
                    Some(n) => Levels::Steps(*n),
                    None => Levels::Chord(self.brep_chord * self.draft_scale().min(1.0)),
                };
                catmull_clark(&points.iter().map(|p| v3(*p)).collect::<Vec<_>>(), faces, levels, self.draft_scale() > 1.0)
            }
        }?;
        if matches!(op, Op::Fillet { .. } | Op::Chamfer { .. } | Op::Shell { .. } | Op::Offset { .. }) {
            let tagged = inputs[0].is_tagged();
            if tagged {
                transfer_tags(&inputs[0], &mut out);
            }
        }
        Ok(out)
    }
}

/// A box centred on the origin with every edge and corner rounded by `r`: each face a
/// grid whose lines include the rounding's arcs, every grid point pushed onto the
/// rounded surface (the inner box's nearest point plus `r` toward it), the faces
/// welded where they meet. `arc` grid steps round each quarter.
fn rounded_box(size: P3, r: f64, arc: usize) -> TriMesh {
    let half = [size[0] * 0.5, size[1] * 0.5, size[2] * 0.5];
    let inner = [half[0] - r, half[1] - r, half[2] - r];
    // Grid coordinates along each axis: the arc at each end and the flat between.
    let coords = |a: usize| -> Vec<f64> {
        let mut c: Vec<f64> = (0..=arc).map(|j| -inner[a] - r * (std::f64::consts::FRAC_PI_2 * (1.0 - j as f64 / arc as f64)).sin()).collect();
        let mirrored: Vec<f64> = c.iter().rev().map(|x| -x).collect();
        if inner[a] > 1e-12 {
            c.extend(mirrored);
        } else {
            c.extend(mirrored.into_iter().skip(1));
        }
        c
    };
    let axes = [coords(0), coords(1), coords(2)];
    let mut m = TriMesh::new();
    let mut ids: HashMap<[u64; 3], u32> = HashMap::new();
    let mut vertex = |m: &mut TriMesh, p: P3| -> u32 {
        let q = [p[0].clamp(-inner[0], inner[0]), p[1].clamp(-inner[1], inner[1]), p[2].clamp(-inner[2], inner[2])];
        let d = [p[0] - q[0], p[1] - q[1], p[2] - q[2]];
        let l = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt().max(1e-300);
        let s = [q[0] + d[0] / l * r, q[1] + d[1] / l * r, q[2] + d[2] / l * r];
        // Weld by the grid point (faces share their border points exactly).
        *ids.entry([p[0].to_bits(), p[1].to_bits(), p[2].to_bits()]).or_insert_with(|| m.add_vertex(dvec3(s[0], s[1], s[2])))
    };
    // Each face: the normal axis n at side +-1, spanned by axes u, v (u x v = +n).
    for (n, u, v) in [(0usize, 1usize, 2usize), (1, 2, 0), (2, 0, 1)] {
        for side in [-1.0f64, 1.0] {
            let (cu, cv) = (&axes[u], &axes[v]);
            let mut grid = vec![vec![0u32; cv.len()]; cu.len()];
            for (i, a) in cu.iter().enumerate() {
                for (j, b) in cv.iter().enumerate() {
                    let mut p = [0.0; 3];
                    p[n] = side * half[n];
                    p[u] = *a;
                    p[v] = *b;
                    grid[i][j] = vertex(&mut m, p);
                }
            }
            for i in 0..cu.len() - 1 {
                for j in 0..cv.len() - 1 {
                    let (a, b, c, d) = (grid[i][j], grid[i + 1][j], grid[i + 1][j + 1], grid[i][j + 1]);
                    if side > 0.0 {
                        m.add_triangle(a, b, c);
                        m.add_triangle(a, c, d);
                    } else {
                        m.add_triangle(a, c, b);
                        m.add_triangle(a, d, c);
                    }
                }
            }
        }
    }
    // Arc points that coincide (a rounding as large as a half side) leave slivers.
    m.triangles.retain(|t| t[0] != t[1] && t[1] != t[2] && t[0] != t[2]);
    m
}

fn hole(source: &TriMesh, kind: HoleKind, d: f64, depth: Option<f64>, points: &[P3], dir: P3, tol: &Tolerance, cancelled: Option<&dyn Fn() -> bool>) -> Result<TriMesh, String> {
    if points.len() > MAX_HOLES {
        return Err(format!("{} holes in one Hole (at most {MAX_HOLES})", points.len()));
    }
    let dir = v3(dir);
    if dir.length() < 1e-9 {
        return Err("'dir' must not be zero".into());
    }
    let dir = dir.normalize();
    if points.is_empty() {
        return Err("'at' is missing: where the hole starts".into());
    }
    let bb = source.bounding_box();
    let through = (bb.max - bb.min).length() + 2.0;
    let depth = depth.unwrap_or(through);
    let tool = match kind {
        HoleKind::Tapped { pitch, clearance } => {
            let pitch = match pitch {
                Some(p) => p,
                None => cad::iso_coarse_pitch(d).ok_or_else(|| format!("no ISO coarse pitch for {d}: give 'pitch'"))?,
            };
            let len = depth.min(through) + 1.0;
            let t = cad::Thread { diameter: d, pitch, length: len, clearance, left: false, runout: None, internal: true };
            let mut m = t.solid(tol)?;
            m.clear_normals();
            // Along +Z from 0: turned half round X (a rotation, so the hand stays) and
            // raised, it runs from 1 above the surface down.
            for p in &mut m.vertices {
                p.y = -p.y;
                p.z = 1.0 - p.z;
            }
            m
        }
        HoleKind::Simple => cad::hole_tool(&cad::Hole::Simple { diameter: d, depth }, 1.0, tol)?,
        HoleKind::Counterbore { bore_diameter, bore_depth } => cad::hole_tool(&cad::Hole::Counterbore { diameter: d, depth, bore_diameter, bore_depth }, 1.0, tol)?,
        HoleKind::Countersink { sink_diameter, angle } => cad::hole_tool(&cad::Hole::Countersink { diameter: d, depth, sink_diameter, angle_deg: angle }, 1.0, tol)?,
    };
    // Tool axis: -Z into the material. Map -Z to `dir`.
    let w = dir * -1.0;
    let helper = if w.x.abs() < 0.9 { dvec3(1.0, 0.0, 0.0) } else { dvec3(0.0, 1.0, 0.0) };
    let u = helper.cross(w).normalize();
    let vv = w.cross(u);
    let mut all = TriMesh::new();
    for p in points {
        if cancelled.is_some_and(|c| c()) {
            return Err("cancelled".into());
        }
        let o = v3(*p);
        let mut t = tool.clone();
        t.clear_normals();
        for q in &mut t.vertices {
            *q = o + u * q.x + vv * q.y + w * q.z;
        }
        all = cad::union(&all, &t);
    }
    let out = cad::difference(source, &all);
    if out.triangles.is_empty() {
        return Err("the holes removed the whole object".into());
    }
    Ok(out)
}

/// The cavity of a shell: points deeper than `t` inside the source.
struct Cavity {
    bvh: makepad_csg_mesh::bvh::Bvh,
    t: f64,
}

impl makepad_csg_sdf::Sdf3 for Cavity {
    fn distance(&self, p: Vec3d) -> f64 {
        self.bvh.signed_distance(p) + self.t
    }
}

/// A solid with its surface moved out by `d`.
struct Grown {
    bvh: makepad_csg_mesh::bvh::Bvh,
    d: f64,
}

impl makepad_csg_sdf::Sdf3 for Grown {
    fn distance(&self, p: Vec3d) -> f64 {
        self.bvh.signed_distance(p) - self.d
    }
}

/// `source` with its surface moved out by `d` (in, negative), meshed from the solid's distance
/// field at `cell`.
fn offset(source: &TriMesh, d: f64, cell: Option<f64>, draft: f64) -> Result<TriMesh, String> {
    if d == 0.0 {
        return Ok(source.clone());
    }
    let bb = source.bounding_box();
    let ext = bb.max - bb.min;
    let largest = ext.x.max(ext.y).max(ext.z);
    let cell = cell.unwrap_or((largest / 64.0).clamp(0.1, 2.0) * draft);
    let depth = ((largest / cell).log2().ceil() as usize).clamp(4, 8);
    let pad = d.max(0.0) + cell;
    let pad = dvec3(pad, pad, pad);
    let mut grown = makepad_csg_sdf::sdf_to_mesh(Grown { bvh: makepad_csg_mesh::bvh::Bvh::build(source), d }, bb.min - pad, bb.max + pad, depth);
    if grown.triangles.is_empty() {
        return Err(format!("an offset of {d} leaves nothing of the solid"));
    }
    if cad::signed_volume(&grown) < 0.0 {
        grown.clear_normals();
        for tri in &mut grown.triangles {
            tri.swap(1, 2);
        }
    }
    Ok(grown)
}

/// Hollow `source` to walls of `t`: the outer skin stays exactly as it was; the
/// cavity (everything deeper than the wall) is meshed from the solid's distance
/// field at `cell` and cut away, opened through the top or bottom face when asked.
fn shell(source: &TriMesh, t: f64, open: &Open, cell: Option<f64>, draft: f64) -> Result<TriMesh, String> {
    if let Open::Faces(_) = open {
        return Err("a shell opens faces by name only on an exact body (m.brep.shell)".into());
    }
    if !(t > 0.0) {
        return Err("'thickness' must be positive".into());
    }
    let bb = source.bounding_box();
    let ext = bb.max - bb.min;
    let smallest = ext.x.min(ext.y).min(ext.z);
    if 2.0 * t >= smallest {
        return Err(format!("a {t} wall fills the object (its thinnest extent is {smallest:.2})"));
    }
    let cell = cell.unwrap_or((t / 3.0).clamp(0.1, 2.0) * draft);
    let largest = ext.x.max(ext.y).max(ext.z);
    let depth = ((largest / cell).log2().ceil() as usize).clamp(4, 8);
    let field = Cavity { bvh: makepad_csg_mesh::bvh::Bvh::build(source), t };
    let pad = dvec3(cell, cell, cell);
    let mut cavity = makepad_csg_sdf::sdf_to_mesh(field, bb.min - pad, bb.max + pad, depth);
    if cavity.triangles.is_empty() {
        return Err("the walls fill the object: nothing left to hollow".into());
    }
    if cad::signed_volume(&cavity) < 0.0 {
        cavity.clear_normals();
        for tri in &mut cavity.triangles {
            tri.swap(1, 2);
        }
    }
    // Open it: the cavity's outline just inside the open face, carried out past it.
    let face = match open {
        Open::Top => Some(true),
        Open::Bottom => Some(false),
        Open::Closed | Open::Faces(_) => None,
    };
    if let Some(top) = face {
        let cut_y = if top { bb.max.y - t - cell } else { bb.min.y + t + cell };
        let regions = cad::measure::section(&cavity, 1, cut_y);
        if regions.is_empty() {
            return Err("the cavity does not reach the open face: a thinner wall or a smaller cell".into());
        }
        let (from, to) = if top { (cut_y - cell, bb.max.y + 1.0) } else { (bb.min.y - 1.0, cut_y + cell) };
        let mut prism = cad::extrude(&regions, to - from, 0.0, false)?;
        prism.clear_normals();
        // Section (u, v) = model (x, z); extrude +Z = model +Y.
        for p in &mut prism.vertices {
            *p = dvec3(p.x, from + p.z, p.y);
        }
        if cad::signed_volume(&prism) < 0.0 {
            for tri in &mut prism.triangles {
                tri.swap(1, 2);
            }
        }
        cavity = cad::union(&cavity, &prism);
    }
    let out = cad::difference(source, &cavity);
    if out.triangles.is_empty() {
        return Err("the shell removed the whole object".into());
    }
    Ok(out)
}
