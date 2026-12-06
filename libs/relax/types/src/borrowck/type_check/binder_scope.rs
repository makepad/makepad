//! The binder of a fn signature (rustc issues 25860 and 129005). A binder opened with placeholders may assume
//! the outlives bounds that well-formedness of its inputs and output implies, the bounds a fn item with that
//! signature assumes; a binder opened with fresh variables must prove its instantiated inputs and output well
//! formed. `S <: for<..> fn(I) -> O` then holds iff `fn shim<..>(a: I) -> O { s(a) }` would borrow-check.
//!
//! Region inference knows no assumptions, so the binder's own regions are eliminated before its constraints
//! reach it. An existential stands for the regions it must outlive (paths through existentials end at a
//! placeholder or an outside region); a relation between a placeholder and another region is dropped when the
//! assumptions give it, rewritten when exactly one assumption bounds the placeholder, and otherwise kept as it
//! is, for region inference's placeholder rules to reject. A type-outlives assumption is used only for its exact
//! subject. The elimination can only make the check stricter than the rule, never looser.
//!
//! An alias obligation `A: r` raised while a scope is open, whose alias matches an assumption's subject regions and
//! rigidity aside, is not decided when it is raised: rustc's alias rule leaves its unique-bound shortcut when the
//! environment has a bound for the alias, and the shim's environment has the assumption. The innermost open scope
//! holds it, and at its close discharges each target that is its own placeholder when an assumption `A': q` covers
//! that placeholder and `A'` is the same alias, its region arguments proven equal by the constraints at close;
//! every other target goes back through the ordinary rule.
//!
//! A relation nested in the signature that opens no scope of its own (a `dyn`'s higher-ranked principal) makes
//! placeholders and variables of its own. Grouped by the scope's raw constraints, a component of the scope's regions
//! other than its own placeholders that no constraint, type test or held obligation ties to any other region, and
//! that holds such a later placeholder, is the nested relation's alone: it is set aside untouched, never walked
//! through, and pushed back as it was when the scope is done. Only a later placeholder still named by the rest
//! keeps the scope's constraints as they are.
use super::*;
use crate::borrowck::constraints::OutlivesEdge;
use crate::borrowck::implied_bounds::ImpliedBounds;
use crate::fxhash::{HashMap, HashSet};
use crate::types::{TypeFlags, Types};
use std::sync::atomic::{AtomicU64, Ordering};

/// Scope closes by outcome, for the check's summary: eliminated; kept as they are for a later placeholder; kept as
/// they are for a type test naming the scope's regions; and nested components set aside.
static SCOPE_CLOSES: [AtomicU64; 4] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
static SCOPE_ROLLBACKS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
/// Eliminated binder scopes that reclaimed their variables, and those that retained them.
pub fn scope_rollbacks() -> [u64; 2] { std::array::from_fn(|i| SCOPE_ROLLBACKS[i].load(Ordering::Relaxed)) }

const ELIMINATED: usize = 0;
const KEPT_LATER: usize = 1;
const KEPT_TEST: usize = 2;
const SET_ASIDE: usize = 3;
fn count(outcome: usize, n: u64) { SCOPE_CLOSES[outcome].fetch_add(n, Ordering::Relaxed); }
/// The scope closes of this process by outcome: eliminated, kept for a later placeholder, kept for a type test, and
/// nested components set aside.
pub fn scope_closes() -> [u64; 4] { std::array::from_fn(|i| SCOPE_CLOSES[i].load(Ordering::Relaxed)) }

/// What a binder's constraints are separated from: the lengths of the region variables, outlives constraints,
/// type tests and placeholders when it was opened, and the assumptions of its placeholder side.
pub(super) struct BinderScope {
    vars: RegionVid,
    outlives: usize,
    type_tests: usize,
    placeholders: usize,
    advisories: usize,
    rollback_token: Option<RegionRollbackToken>,
    /// The end of this binder's own placeholders in the placeholder list (None: none opened).
    own_end: Option<usize>,
    /// `a: b` that the placeholder side's well-formedness implies.
    regions: Vec<(RegionVid, RegionVid)>,
    /// `T: b` that the placeholder side's well-formedness implies.
    types: Vec<(TyId, RegionVid)>,
    /// Whether it pushed a frame (`assume_wf`), which its close pops.
    frame: bool,
}

/// An alias obligation `ty: region` that an open binder scope holds until it closes.
#[derive(Clone, Debug)]
pub(crate) struct HeldAlias {
    pub(crate) ty: TyId,
    pub(crate) region: RegionId,
    /// The category of the operation that raised it, and its own.
    pub(crate) outer: ConstraintCategory,
    pub(crate) category: ConstraintCategory,
    pub(crate) locations: Locations,
    pub(crate) span: Span,
}

/// An open scope that assumed its signature well formed: the subjects of its alias assumptions (regions and
/// rigidity aside) and the alias obligations it holds.
#[derive(Clone, Debug)]
pub(crate) struct BinderFrame { subjects: Vec<TyId>, held: Vec<HeldAlias> }
impl BinderFrame {
    /// The frame of a scope whose assumptions are `types` (`T: b`, only the alias subjects count).
    pub(crate) fn new(tys: &Types, types: &[(TyId, RegionVid)]) -> Self {
        let subjects = types.iter().filter(|&&(t, _)| matches!(tys.kind(t), TyKind::Alias(..))).map(|&(t, _)| erased(tys, t)).collect();
        BinderFrame { subjects, held: Vec::new() }
    }
}

/// The type as an environment bound is matched with it (`approx_declared_bounds_from_env`): regions erased,
/// rigidity forgotten.
fn erased(tys: &Types, t: TyId) -> TyId { crate::infer::outlives::verify::forget_rigidity(tys, tys.erase_regions(t)) }

/// Constraint conversion's hook into the alias rule: the innermost open scope holds an alias obligation when its
/// alias matches the subject of an assumption of any open scope; anything else takes the ordinary rule.
pub(crate) fn hold_alias(frames: &mut [BinderFrame], tys: &Types, held: HeldAlias) -> bool {
    if frames.is_empty() { return false; }
    let key = erased(tys, held.ty);
    if !frames.iter().any(|f| f.subjects.contains(&key)) { return false; }
    frames.last_mut().expect("an open frame").held.push(held);
    true
}

/// A closing scope's verdict on the alias obligations it held: `(held index, target)` for each target the ordinary
/// rule must still decide (`None`: the obligation's own region, which names no region variable). The targets of
/// `A: rho` are `rho`, or what it reaches through the scope's existentials (`is_e`) in its constraints (`raw`). A
/// target that is one of the scope's own placeholders is discharged when an assumption `A': q` has `q` at or above
/// it and `A'` is the same alias: equal regions and rigidity aside, and each pair of region arguments mutually
/// reachable in the constraints at close (`all`); one direction is not equality.
#[allow(clippy::too_many_arguments)]
pub(crate) fn held_targets(tys: &Types, held: &[HeldAlias], vid: &dyn Fn(RegionId) -> Option<RegionVid>, own: &[RegionVid],
    is_e: &dyn Fn(RegionVid) -> bool, raw: &[OutlivesEdge], all: &[OutlivesEdge], regions: &[(RegionVid, RegionVid)],
    types: &[(TyId, RegionVid)], static_vid: RegionVid) -> Vec<(usize, Option<RegionVid>)> {
    let mut out = Vec::new();
    let mut raw_graph = None;
    let mut assumed_graph = None;
    let mut all_graph = None;
    let mut targets_buf = Vec::new();
    for (i, h) in held.iter().enumerate() {
        let Some(rho) = vid(h.region) else { out.push((i, None)); continue };
        let targets = if is_e(rho) {
            let g = raw_graph.get_or_insert_with(|| ExistentialReachGraph::from_edges(raw, is_e));
            g.reach_outside(rho, &mut targets_buf);
            targets_buf.as_slice()
        } else {
            std::slice::from_ref(&rho)
        };
        for &t in targets {
            let discharged = own.contains(&t) && types.iter().any(|&(a, q)|
                assumed_in(&mut assumed_graph, regions, own, static_vid, q, t)
                    && same_alias(tys, h.ty, a, vid, all, &mut all_graph));
            if !discharged { out.push((i, Some(t))); }
        }
    }
    out
}

const NO_NODE: u32 = u32::MAX;
const NO_EDGE: u32 = u32::MAX;

#[derive(Default)]
enum NodeIndex {
    #[default]
    Empty,
    Dense { base: RegionVid, to_local: Vec<u32> },
    Sparse(HashMap<RegionVid, u32>),
}

impl NodeIndex {
    fn new_for_bounds(min: RegionVid, max: RegionVid, edge_count: usize) -> Self {
        if edge_count == 0 { return Self::Empty; }
        let span = (max - min) as usize;
        if span < edge_count.saturating_mul(4).max(64) {
            Self::Dense { base: min, to_local: vec![NO_NODE; span + 1] }
        } else {
            Self::Sparse(HashMap::default())
        }
    }

    #[inline]
    fn get(&self, v: RegionVid) -> Option<u32> {
        match self {
            Self::Empty => None,
            Self::Dense { base, to_local } => {
                let id = *to_local.get(v.checked_sub(*base)? as usize)?;
                (id != NO_NODE).then_some(id)
            }
            Self::Sparse(map) => map.get(&v).copied(),
        }
    }

    #[inline]
    fn get_or_insert(&mut self, v: RegionVid, next_id: &mut u32, local_to_vid: Option<&mut Vec<RegionVid>>) -> u32 {
        let slot = match self {
            Self::Empty => unreachable!(),
            Self::Dense { base, to_local } => &mut to_local[(v - *base) as usize],
            Self::Sparse(map) => map.entry(v).or_insert(NO_NODE),
        };
        if *slot == NO_NODE {
            assert!(*next_id < NO_NODE, "binder_scope graph node count exceeds u32::MAX - 1");
            *slot = *next_id;
            *next_id += 1;
            if let Some(vids) = local_to_vid { vids.push(v); }
        }
        *slot
    }
}

/// Assign local IDs and scatter edges into contiguous successor lists. Scattering in input order
/// preserves both the order of a DFS and the original index of its first edge.
fn build_csr<E: Copy + Default>(
    edge_count: usize, edges: impl Iterator<Item = (RegionVid, RegionVid)> + Clone,
    mut local_to_vid: Option<&mut Vec<RegionVid>>, entry: impl Fn(u32, u32) -> E,
) -> (NodeIndex, Vec<u32>, Vec<E>) {
    if edge_count == 0 { return (NodeIndex::Empty, Vec::new(), Vec::new()); }
    assert!(edge_count < u32::MAX as usize, "binder_scope edge count exceeds u32::MAX - 1");
    let (min, max) = edges.clone().fold((RegionVid::MAX, 0), |(min, max), (s, t)| (min.min(s).min(t), max.max(s).max(t)));
    let mut nodes = NodeIndex::new_for_bounds(min, max, edge_count);
    let mut next_id = 0;
    let mut offsets = vec![0u32];
    let mut mapped = Vec::with_capacity(edge_count);
    for (s, t) in edges {
        let src = nodes.get_or_insert(s, &mut next_id, local_to_vid.as_deref_mut());
        let dst = nodes.get_or_insert(t, &mut next_id, local_to_vid.as_deref_mut());
        offsets.resize(next_id as usize + 1, 0);
        offsets[src as usize + 1] += 1;
        mapped.push((src, dst));
    }
    debug_assert_eq!(mapped.len(), edge_count);
    for i in 1..offsets.len() { offsets[i] += offsets[i - 1]; }
    let mut cursor = offsets[..next_id as usize].to_vec();
    let mut entries = vec![E::default(); edge_count];
    for (i, (src, dst)) in mapped.into_iter().enumerate() {
        let slot = &mut cursor[src as usize];
        entries[*slot as usize] = entry(dst, i as u32);
        *slot += 1;
    }
    (nodes, offsets, entries)
}

#[inline]
fn successors(offsets: &[u32], node: u32) -> std::ops::Range<usize> {
    let i = node as usize;
    offsets[i] as usize..offsets[i + 1] as usize
}

/// Each walk starts with fresh marks. Clear the array only when reusing the first stamp.
#[inline]
fn next_gen(gen: &mut u32, visited: &mut [u32]) -> u32 {
    *gen = gen.wrapping_add(1);
    if *gen == 0 {
        visited.fill(0);
        *gen = 1;
    }
    *gen
}

#[derive(Default)]
struct ReachGraph {
    nodes: NodeIndex,
    offsets: Vec<u32>,
    targets: Vec<u32>,
    step_allowed: Vec<bool>,
    visited: Vec<u32>,
    gen: u32,
    stack: Vec<u32>,
}

impl ReachGraph {
    fn empty() -> Self { Self::default() }

    fn from_edges(
        edge_count: usize,
        edges: impl Iterator<Item = (RegionVid, RegionVid)> + Clone,
        step_filter: Option<&[RegionVid]>,
    ) -> Self {
        if edge_count == 0 { return Self::empty(); }
        let (nodes, offsets, targets) = build_csr(edge_count, edges, None, |target, _| target);
        let n = offsets.len() - 1;
        let mut step_allowed = Vec::new();
        if let Some(own) = step_filter {
            step_allowed.resize(n, false);
            for &v in own {
                if let Some(id) = nodes.get(v) { step_allowed[id as usize] = true; }
            }
        }
        Self { nodes, offsets, targets, step_allowed, visited: vec![0; n], gen: 0, stack: Vec::new() }
    }

    fn reaches(&mut self, a: RegionVid, b: RegionVid) -> bool {
        if a == b { return true; }
        let (Some(start), Some(goal)) = (self.nodes.get(a), self.nodes.get(b)) else { return false };
        let gen = next_gen(&mut self.gen, &mut self.visited);
        self.stack.clear();
        self.visited[start as usize] = gen;
        self.stack.push(start);
        while let Some(node) = self.stack.pop() {
            for &next in &self.targets[successors(&self.offsets, node)] {
                if next == goal { return true; }
                let i = next as usize;
                if self.visited[i] != gen && (self.step_allowed.is_empty() || self.step_allowed[i]) {
                    self.visited[i] = gen;
                    self.stack.push(next);
                }
            }
        }
        false
    }
}

/// A held obligation walks only edges leaving existential regions.
struct ExistentialReachGraph {
    nodes: NodeIndex,
    local_to_vid: Vec<RegionVid>,
    is_existential: Vec<bool>,
    offsets: Vec<u32>,
    targets: Vec<u32>,
    visited: Vec<u32>,
    gen: u32,
    stack: Vec<u32>,
}

impl ExistentialReachGraph {
    fn from_edges(raw: &[OutlivesEdge], is_e: &dyn Fn(RegionVid) -> bool) -> Self {
        let edges = raw.iter().filter(|e| is_e(e.sup)).map(|e| (e.sup, e.sub));
        let mut local_to_vid = Vec::new();
        let (nodes, offsets, targets) = build_csr(edges.clone().count(), edges, Some(&mut local_to_vid), |target, _| target);
        let is_existential = local_to_vid.iter().copied().map(is_e).collect();
        let visited = vec![0; local_to_vid.len()];
        Self { nodes, local_to_vid, is_existential, offsets, targets, visited, gen: 0, stack: Vec::new() }
    }

    fn reach_outside(&mut self, start: RegionVid, out: &mut Vec<RegionVid>) {
        out.clear();
        let Some(start) = self.nodes.get(start) else { return };
        let gen = next_gen(&mut self.gen, &mut self.visited);
        self.stack.clear();
        self.visited[start as usize] = gen;
        self.stack.push(start);
        while let Some(node) = self.stack.pop() {
            for &next in &self.targets[successors(&self.offsets, node)] {
                let i = next as usize;
                if self.visited[i] == gen { continue; }
                self.visited[i] = gen;
                if self.is_existential[i] { self.stack.push(next); } else { out.push(self.local_to_vid[i]); }
            }
        }
    }
}

/// Elimination also needs the first input constraint on each retained path, for blame.
struct ProvenanceReachGraph {
    nodes: NodeIndex,
    local_to_vid: Vec<RegionVid>,
    is_existential: Vec<bool>,
    offsets: Vec<u32>,
    edges: Vec<(u32, u32)>,
    visited: Vec<u32>,
    gen: u32,
    stack: Vec<(u32, u32)>,
}

impl ProvenanceReachGraph {
    fn from_edges(outlives: &[OutlivesEdge], is_e: impl Fn(RegionVid) -> bool) -> Self {
        let mut local_to_vid = Vec::new();
        let (nodes, offsets, edges) = build_csr(outlives.len(), outlives.iter().map(|e| (e.sup, e.sub)),
            Some(&mut local_to_vid), |target, index| (target, index));
        let is_existential = local_to_vid.iter().copied().map(is_e).collect();
        let visited = vec![0; local_to_vid.len()];
        Self { nodes, local_to_vid, is_existential, offsets, edges, visited, gen: 0, stack: Vec::new() }
    }

    fn reach(&mut self, start: RegionVid, mut on_target: impl FnMut(RegionVid, usize)) {
        let Some(start) = self.nodes.get(start) else { return };
        let gen = next_gen(&mut self.gen, &mut self.visited);
        self.stack.clear();
        if self.is_existential[start as usize] { self.visited[start as usize] = gen; }
        self.stack.push((start, NO_EDGE));
        while let Some((node, first)) = self.stack.pop() {
            for &(next, edge) in &self.edges[successors(&self.offsets, node)] {
                let i = next as usize;
                if self.visited[i] == gen { continue; }
                self.visited[i] = gen;
                let first = if first == NO_EDGE { edge } else { first };
                if self.is_existential[i] {
                    self.stack.push((next, first));
                } else {
                    on_target(self.local_to_vid[i], first as usize);
                }
            }
        }
    }
}

/// `a: b` follows from the scope's region assumptions, through its own placeholders only.
fn assumed_in(graph: &mut Option<ReachGraph>, regions: &[(RegionVid, RegionVid)], own: &[RegionVid],
    static_vid: RegionVid, a: RegionVid, b: RegionVid) -> bool {
    if a == b || a == static_vid { return true; }
    if regions.is_empty() { return false; }
    graph.get_or_insert_with(|| ReachGraph::from_edges(regions.len(), regions.iter().copied(), Some(own))).reaches(a, b)
}

/// `a` and `b` are one alias: equal regions and rigidity aside, each pair of region arguments the same region or
/// mutually reachable in `all` (the graph is built once, when first needed).
fn same_alias(tys: &Types, a: TyId, b: TyId, vid: &dyn Fn(RegionId) -> Option<RegionVid>, all: &[OutlivesEdge],
    graph: &mut Option<ReachGraph>) -> bool {
    if !matches!(tys.kind(a), TyKind::Alias(..)) || erased(tys, a) != erased(tys, b) { return false; }
    let regions_in = |t: TyId| {
        let out = std::cell::RefCell::new(Vec::new());
        tys.map_regions(t, &|r, _| { out.borrow_mut().push(r); r }, 0);
        out.into_inner()
    };
    let (ra, rb) = (regions_in(a), regions_in(b));
    ra.len() == rb.len() && ra.iter().zip(&rb).all(|(&x, &y)| {
        if x == y { return true; }
        let (Some(x), Some(y)) = (vid(x), vid(y)) else { return false };
        if x == y { return true; }
        let g = graph.get_or_insert_with(|| ReachGraph::from_edges(all.len(), all.iter().map(|e| (e.sup, e.sub)), None));
        g.reaches(x, y) && g.reaches(y, x)
    })
}

/// Each held obligation against its own region (a scope that keeps its constraints as they are).
/// Which of a scope's raw constraints to set aside, and how many components that is: `free` are the scope's regions
/// other than its own placeholders, grouped by the raw constraints relating two of them. A component is open when a
/// raw constraint ties one of its regions to any other region, or `tied` (the regions the scope's type tests and held
/// obligations name) holds one; a closed component that holds one of the `later` placeholders is set aside.
pub(crate) fn set_aside(raw: &[OutlivesEdge], free: &dyn Fn(RegionVid) -> bool, later: &[RegionVid], tied: &[RegionVid]) -> (Vec<bool>, usize) {
    fn root(parent: &mut HashMap<RegionVid, RegionVid>, v: RegionVid) -> RegionVid {
        let mut r = v;
        while let Some(&up) = parent.get(&r) { r = up; }
        let mut x = v;
        while x != r { let up = parent[&x]; parent.insert(x, r); x = up; }
        r
    }
    let mut parent: HashMap<RegionVid, RegionVid> = HashMap::default();
    for c in raw {
        if free(c.sup) && free(c.sub) {
            let (a, b) = (root(&mut parent, c.sup), root(&mut parent, c.sub));
            if a != b { parent.insert(a, b); }
        }
    }
    let mut open: HashSet<RegionVid> = HashSet::default();
    for &v in tied { if free(v) { open.insert(root(&mut parent, v)); } }
    for c in raw {
        match (free(c.sup), free(c.sub)) {
            (true, false) => { open.insert(root(&mut parent, c.sup)); }
            (false, true) => { open.insert(root(&mut parent, c.sub)); }
            _ => {}
        }
    }
    let mut closed: HashSet<RegionVid> = HashSet::default();
    for &l in later { if free(l) { let r = root(&mut parent, l); if !open.contains(&r) { closed.insert(r); } } }
    let mut components: HashSet<RegionVid> = HashSet::default();
    let mask = raw.iter().map(|c| {
        let aside = free(c.sup) && closed.contains(&root(&mut parent, c.sup));
        if aside { components.insert(root(&mut parent, c.sup)); }
        aside
    }).collect();
    (mask, components.len())
}

/// `tail` without the constraints `aside` marks, and those, each in its order.
pub(crate) fn split_aside(tail: OutlivesConstraintSet, aside: &[bool]) -> (OutlivesConstraintSet, OutlivesConstraintSet) {
    let (mut rest, mut set) = (OutlivesConstraintSet::default(), OutlivesConstraintSet::default());
    for ((e, b), &a) in tail.edges.into_iter().zip(tail.blame).zip(aside) {
        if a { set.push_parts(e, b) } else { rest.push_parts(e, b) }
    }
    (rest, set)
}

fn own_regions(held: &[HeldAlias]) -> Vec<(usize, Option<RegionVid>)> { (0..held.len()).map(|i| (i, None)).collect() }

fn ty_implies_no_bounds(tys: &Types, ty: TyId, depth: u32) -> bool {
    use TypeFlags as F;
    let closed_forbid = F::HAS_REGIONS | F::HAS_PARAM | F::HAS_PLACEHOLDER | F::HAS_ALIAS | F::HAS_TY_OPAQUE
        | F::HAS_NON_REGION_INFER | F::HAS_BOUND_VARS;
    if depth > 8 { return false; }
    if !tys.flags(ty).intersects(closed_forbid) { return true; }
    match tys.kind(ty) {
        TyKind::Ref(_, inner, _) => !tys.flags(*inner).intersects(closed_forbid),
        TyKind::Tuple(ts) => tys.list(*ts).iter().all(|&t| ty_implies_no_bounds(tys, t, depth + 1)),
        TyKind::Array(t, _) | TyKind::Slice(t) | TyKind::Ptr(_, t) => ty_implies_no_bounds(tys, *t, depth + 1),
        _ => false,
    }
}

/// With no assumptions or tests, only the first edge of each retained path matters. Visit
/// starts, successors and deferred placeholder pairs in the same order as general elimination.
fn eliminate_small(outlives: &OutlivesConstraintSet, vars: RegionVid, vars_end: RegionVid, own: &[RegionVid],
    static_vid: RegionVid) -> OutlivesConstraintSet {
    let is_e = |v: RegionVid| (vars..vars_end).contains(&v) && !own.contains(&v);
    let mut starts = [0; 16];
    let mut n = 0;
    for e in &outlives.edges {
        if !is_e(e.sup) { starts[n] = e.sup; n += 1; }
    }
    starts[..n].sort_unstable();
    // Blame is read only for a constraint that survives.
    let mut kept = OutlivesConstraintSet::default();
    let mut push = |s, t, first: usize| {
        if !kept.edges.iter().any(|e| e.sup == s && e.sub == t) {
            kept.push_parts(OutlivesEdge { sup: s, sub: t, loc: outlives.edges[first].loc }, outlives.blame[first]);
        }
    };
    let mut placeholder_pairs = Vec::new();
    for i in 0..n {
        let s = starts[i];
        if i > 0 && s == starts[i - 1] { continue; }
        let mut stack = [(s, None); 16];
        let mut len = 1;
        let mut seen = 0u64;
        while len > 0 {
            len -= 1;
            let (node, first) = stack[len];
            for (j, e) in outlives.edges.iter().enumerate() {
                if e.sup != node { continue; }
                let t = e.sub;
                let first = first.unwrap_or(j);
                if is_e(t) {
                    let bit = 1u64 << (t - vars);
                    if seen & bit == 0 {
                        seen |= bit;
                        stack[len] = (t, Some(first));
                        len += 1;
                    }
                } else if s != t {
                    if !own.contains(&s) && !own.contains(&t) { push(s, t, first); }
                    else if s != static_vid { placeholder_pairs.push((s, t, first)); }
                }
            }
        }
    }
    for (s, t, first) in placeholder_pairs { push(s, t, first); }
    kept
}

fn eliminate_general(scope: &BinderScope, vars_end: RegionVid, own: &[RegionVid], static_vid: RegionVid,
    outside_constraints: &[OutlivesEdge], outlives: &OutlivesConstraintSet, tests: Vec<TypeTest>) -> (OutlivesConstraintSet, Vec<TypeTest>) {
    let local = |v| (scope.vars..vars_end).contains(&v);
    let is_p = |v| own.contains(&v);
    let is_e = |v| local(v) && !is_p(v);
    let mut outlives_graph = ProvenanceReachGraph::from_edges(&outlives.edges, is_e);
    let mut assumed_graph = None;
    let mut holds = |a, b| assumed_in(&mut assumed_graph, &scope.regions, own, static_vid, a, b);
    let mut kept = OutlivesConstraintSet::default();
    let mut done: HashSet<(RegionVid, RegionVid)> = HashSet::default();
    // `from` indexes `outlives`; its blame is read only for a constraint that survives.
    let mut push = |kept: &mut OutlivesConstraintSet, sup: RegionVid, sub: RegionVid, from: usize| {
        if sup != sub && done.insert((sup, sub)) {
            kept.push_parts(OutlivesEdge { sup, sub, loc: outlives.edges[from].loc }, outlives.blame[from]);
        }
    };
    let mut starts: Vec<RegionVid> = outlives.edges.iter().map(|e| e.sup).filter(|&v| !is_e(v)).collect();
    starts.sort_unstable(); starts.dedup();
    let mut placeholder_pairs: Vec<(RegionVid, RegionVid, usize)> = Vec::new();
    for s in starts {
        outlives_graph.reach(s, |t, i| {
            if s == t { return; }
            match (is_p(s), is_p(t)) {
                (false, false) => push(&mut kept, s, t, i),
                _ => if !holds(s, t) { placeholder_pairs.push((s, t, i)) },
            }
        });
    }
    // A relation of a placeholder and an outside region holds for every placeholder the assumptions allow
    // when the outside region outlives one of the placeholder's upper bounds (`n: p`), or one of its lower
    // bounds outlives it (`p: t`). Known: a path of the constraints outside the binder and of the ones above.
    // Else one bound is required (a sufficient choice); with none, the relation stays for the placeholder rules.
    // The outside regions the assumptions put above placeholder `p` (`c: p`), or below it (`p: c`).
    let mut bounds_of = |p: RegionVid, above: bool| -> Vec<RegionVid> {
        let mut found: Vec<RegionVid> = scope.regions.iter().filter_map(|&(sup, sub)| {
            let (this, other) = if above { (sub, sup) } else { (sup, sub) };
            (!local(other) && (this == p || if above { holds(this, p) } else { holds(p, this) })).then_some(other)
        }).collect();
        found.sort_unstable(); found.dedup();
        found
    };

    let mut outside_graph = None;
    for (s, t, from) in placeholder_pairs {
        if is_p(s) && is_p(t) { push(&mut kept, s, t, from); continue; }
        let (outside, candidates) = if is_p(t) { (s, bounds_of(t, true)) } else { (t, bounds_of(s, false)) };
        if candidates.is_empty() { push(&mut kept, s, t, from); continue; }
        let graph = outside_graph.get_or_insert_with(|| ReachGraph::from_edges(outside_constraints.len() + kept.len(),
            outside_constraints.iter().chain(&kept.edges).map(|e| (e.sup, e.sub)), None));
        let mut reaches = |a, b| a == static_vid || graph.reaches(a, b);
        let known = candidates.iter().any(|&c| if is_p(t) { reaches(outside, c) } else { reaches(c, outside) });
        if known { continue; }
        if is_p(t) { push(&mut kept, s, candidates[0], from) } else { push(&mut kept, candidates[0], t, from) }
    }
    let mut kept_tests: Vec<TypeTest> = Vec::new();
    let mut type_holds = |t, b| scope.types.iter().any(|&(s, r)| s == t && holds(r, b));
    for test in tests {
        let l = test.lower_bound;
        if !local(l) { kept_tests.push(test); continue; }
        if is_p(l) {
            if !type_holds(test.generic_kind, l) { kept_tests.push(test); }
            continue;
        }
        outlives_graph.reach(l, |t, _| {
            if !is_p(t) || !type_holds(test.generic_kind, t) {
                kept_tests.push(TypeTest { lower_bound: t, ..test.clone() });
            }
        });
    }
    (kept, kept_tests)
}

impl TypeChecker<'_> {
    pub(super) fn open_binder_scope(&mut self) -> BinderScope {
        BinderScope {
            vars: self.infcx.num_region_vars() as RegionVid,
            outlives: self.constraints.outlives_constraints.len(),
            type_tests: self.constraints.type_tests.len(),
            advisories: self.constraints.advisories.len(),
            rollback_token: self.infcx.region_rollback_token(),
            placeholders: self.constraints.placeholder_index_to_region.len(),
            own_end: None, regions: Vec::new(), types: Vec::new(), frame: false,
        }
    }

    /// The binder's placeholders are open: `tys`, its inputs and output instantiated with them, are assumed
    /// well formed (what `assumed_wf_types` gives a fn item with this signature).
    pub(super) fn assume_wf(&mut self, scope: &mut BinderScope, tys: &[TyId]) {
        scope.own_end = Some(self.constraints.placeholder_index_to_region.len());
        if !tys.iter().all(|&t| ty_implies_no_bounds(&self.tcx.tys, t, 0)) {
            let implied = ImpliedBounds::create(self.tcx, self.prog, &[], tys, &[], vec![]);
            for &(a, b) in &implied.outlives { scope.regions.push((self.infcx.to_region_vid(a), self.infcx.to_region_vid(b))); }
            for &(t, r) in &implied.type_outlives { scope.types.push((t, self.infcx.to_region_vid(r))); }
        }
        // Even a scope without alias assumptions must intercept obligations for an enclosing frame.
        if !scope.frame && (!self.constraints.binder_frames.is_empty()
            || scope.types.iter().any(|&(t, _)| matches!(self.tcx.tys.kind(t), TyKind::Alias(..)))) {
            self.constraints.binder_frames.push(BinderFrame::new(&self.tcx.tys, &scope.types));
            scope.frame = true;
        }
    }

    /// Replaces the constraints the binder added by ones without its regions (see the module doc).
    pub(super) fn close_binder_scope(&mut self, scope: BinderScope) {
        // The alias obligations the scope held: decided below, or submitted again against their own region where
        // the scope keeps its constraints as they are.
        let held = if scope.frame { self.constraints.binder_frames.pop().expect("an open binder frame").held } else { Vec::new() };
        let Some(own_end) = scope.own_end else { return };
        // A placeholder opened after this binder's own (a nested binder's, a type op's) that a constraint this
        // binder added still names stayed: its constraints stay as they are, and so do this binder's. A nested
        // binder that was eliminated names none (a fn pointer inside a fn signature: `find`'s closure over items
        // holding fn pointers), and this binder is eliminated as if it had not been there. Type tests naming one
        // stay through the check on the binder's regions below (placeholders are region variables there).
        let later: Vec<RegionVid> = self.constraints.placeholder_index_to_region[own_end..].iter().map(|&r| self.infcx.to_region_vid(r)).collect();
        let own: Vec<RegionVid> = self.constraints.placeholder_index_to_region[scope.placeholders..own_end].iter().map(|&r| self.infcx.to_region_vid(r)).collect();
        let vars_end = self.infcx.num_region_vars() as RegionVid;
        let names_later = |e: &OutlivesEdge| later.contains(&e.sup) || later.contains(&e.sub);
        // A nested relation's closed components are set aside (module doc); what is left decides.
        let mut aside = OutlivesConstraintSet::default();
        if self.constraints.outlives_constraints.edges[scope.outlives..].iter().any(names_later) {
            let free = |v: RegionVid| v >= scope.vars && v < vars_end && !own.contains(&v);
            let (mask, components) = set_aside(&self.constraints.outlives_constraints.edges[scope.outlives..], &free, &later, &self.scope_tied(&scope, &held));
            let raw = &self.constraints.outlives_constraints.edges[scope.outlives..];
            if raw.iter().zip(&mask).any(|(e, &m)| !m && names_later(e)) {
                count(KEPT_LATER, 1);
                self.resubmit_held(&held, &own_regions(&held));
                return;
            }
            let tail = self.constraints.outlives_constraints.split_off(scope.outlives);
            let (rest, set) = split_aside(tail, &mask);
            self.constraints.outlives_constraints.extend_from_set(rest);
            aside = set;
            count(SET_ASIDE, components as u64);
        }
        let is_e = |v: RegionVid| v >= scope.vars && v < vars_end && !own.contains(&v);
        let local = |v: RegionVid| v >= scope.vars && v < vars_end;
        let tcx = self.tcx;
        let tys = &tcx.tys;
        // A type test whose subject or bound names one of the binder's regions stays as it is, with the rest.
        let mentions_local = |t: TyId| {
            if !tys.flags(t).intersects(TypeFlags::HAS_FREE_REGIONS) { return false; }
            let found = std::cell::Cell::new(false);
            tys.map_regions(t, &|r, _| { if let RegionKind::ReVar(v) = tys.region_kind(r) { if local(v as RegionVid) { found.set(true); } } r }, 0);
            found.get()
        };
        let region_local = |r: RegionId| matches!(tys.region_kind(r), RegionKind::ReVar(v) if local(v as RegionVid));
        let names_scope = |tests: &[TypeTest]| tests.iter().any(|t| mentions_local(t.generic_kind) || bound_mentions(&t.verify_bound, &local, &region_local, &mentions_local));
        if names_scope(&self.constraints.type_tests[scope.type_tests..]) {
            count(KEPT_TEST, 1);
            self.resubmit_held(&held, &own_regions(&held));
            self.constraints.outlives_constraints.extend_from_set(aside);
            return;
        }
        let static_vid = self.infcx.to_region_vid(tys.intern_region(RegionKind::ReStatic));
        if !held.is_empty() {
            let constraints = &self.constraints;
            let infcx = &*self.infcx;
            let vid = |r: RegionId| -> Option<RegionVid> {
                match tys.region_kind(r) {
                    RegionKind::ReBound(..) => None,
                    RegionKind::RePlaceholder { .. } => (0..constraints.placeholder_indices.len())
                        .find(|&i| constraints.placeholder_indices.lookup_placeholder(i) == r)
                        .map(|i| infcx.to_region_vid(constraints.placeholder_index_to_region[i])),
                    _ => Some(infcx.to_region_vid(r)),
                }
            };
            let all = &constraints.outlives_constraints.edges;
            let owed = held_targets(tys, &held, &vid, &own, &is_e, &all[scope.outlives..], all, &scope.regions, &scope.types, static_vid);
            self.resubmit_held(&held, &owed);
            // What the rule emitted for them may be a type test naming the scope's regions: all stays as it is.
            if names_scope(&self.constraints.type_tests[scope.type_tests..]) {
                count(KEPT_TEST, 1);
                self.constraints.outlives_constraints.extend_from_set(aside);
                return;
            }
        }

        let outlives = self.constraints.outlives_constraints.split_off(scope.outlives);
        let tests = self.constraints.type_tests.split_off(scope.type_tests);
        let (kept, kept_tests) = if outlives.len() <= 16 && vars_end - scope.vars <= 64 && scope.regions.is_empty()
            && scope.types.is_empty() && held.is_empty() && aside.is_empty() && tests.is_empty() {
            (eliminate_small(&outlives, scope.vars, vars_end, &own, static_vid), Vec::new())
        } else {
            eliminate_general(&scope, vars_end, &own, static_vid, &self.constraints.outlives_constraints.edges, &outlives, tests)
        };
        let any_kept_local = kept.edges.iter().any(|e| local(e.sup) || local(e.sub)) || kept_tests.iter().any(|t| local(t.lower_bound));
        if !any_kept_local && aside.is_empty() && held.is_empty()
            && self.constraints.advisories.len() == scope.advisories
            && self.constraints.liveness_constraints.rows_len() <= scope.vars as usize
            && self.constraints.placeholder_index_to_region.len() == own_end
            && scope.rollback_token.is_some_and(|tok| self.infcx.can_rollback_region_vars(tok)) {
            self.constraints.placeholder_index_to_region.truncate(scope.placeholders);
            self.constraints.placeholder_indices.truncate(scope.placeholders);
            self.infcx.truncate_region_vars(scope.vars as usize);
            SCOPE_ROLLBACKS[0].fetch_add(1, Ordering::Relaxed);
        } else {
            SCOPE_ROLLBACKS[1].fetch_add(1, Ordering::Relaxed);
            for &p in &own {
                if !kept.edges.iter().chain(&aside.edges).any(|e| e.sup == p || e.sub == p) && !kept_tests.iter().any(|t| t.lower_bound == p) {
                    self.constraints.eliminated_placeholders.push(p);
                }
            }
        }
        // (elimination keeps no self-loop, so this is `push` of each)
        self.constraints.outlives_constraints.extend_from_set(kept);
        self.constraints.type_tests.extend(kept_tests);
        self.constraints.outlives_constraints.extend_from_set(aside);
        count(ELIMINATED, 1);
    }

    /// The scope's regions its type tests (lower bound, subject, bound) and held obligations (region, alias) name.
    fn scope_tied(&self, scope: &BinderScope, held: &[HeldAlias]) -> Vec<RegionVid> {
        let tys = &self.tcx.tys;
        let out = std::cell::RefCell::new(Vec::new());
        let region = |r: RegionId| { if let Some(v) = self.region_vid(r) { out.borrow_mut().push(v); } false };
        let ty = |t: TyId| { tys.map_regions(t, &|r, _| { region(r); r }, 0); false };
        let var = |v: RegionVid| { out.borrow_mut().push(v); false };
        for t in &self.constraints.type_tests[scope.type_tests..] {
            var(t.lower_bound);
            ty(t.generic_kind);
            bound_mentions(&t.verify_bound, &var, &region, &ty);
        }
        for h in held { region(h.region); ty(h.ty); }
        out.into_inner()
    }

    /// A region's variable: a placeholder's through its index; none for a bound region.
    fn region_vid(&self, r: RegionId) -> Option<RegionVid> {
        match self.tcx.tys.region_kind(r) {
            RegionKind::ReBound(..) => None,
            RegionKind::RePlaceholder { .. } => (0..self.constraints.placeholder_indices.len())
                .find(|&i| self.constraints.placeholder_indices.lookup_placeholder(i) == r)
                .map(|i| self.infcx.to_region_vid(self.constraints.placeholder_index_to_region[i])),
            _ => Some(self.infcx.to_region_vid(r)),
        }
    }

    /// Submits held alias obligations to the ordinary rule again, each `(held index, target)` of `owed` (`None`: its
    /// own region). This scope's frame is popped, so an enclosing scope may hold them.
    fn resubmit_held(&mut self, held: &[HeldAlias], owed: &[(usize, Option<RegionVid>)]) {
        let tys = &self.tcx.tys;
        for &(i, t) in owed {
            let h = &held[i];
            let region = t.map_or(h.region, |t| tys.intern_region(RegionKind::ReVar(t)));
            self.infcx.type_must_outlive(&mut self.constraints, h.ty, region, h.locations, h.span, h.outer, h.category);
        }
    }
}

/// Whether a verify bound names a region of the binder.
fn bound_mentions(bound: &super::super::region_infer::VerifyBound, local: &impl Fn(RegionVid) -> bool, region: &impl Fn(RegionId) -> bool,
    mentions: &impl Fn(TyId) -> bool) -> bool {
    use super::super::region_infer::VerifyBound;
    match bound {
        VerifyBound::IfEq { ty, bound } => mentions(*ty) || region(*bound),
        VerifyBound::IsEmpty => false,
        VerifyBound::OutlivedBy(v) => local(*v),
        VerifyBound::AnyBound(bs) | VerifyBound::AllBounds(bs) => bs.iter().any(|b| bound_mentions(b, local, region, mentions)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::borrowck::check::chk1_tests::{def, load, run};
    use crate::borrowck::mir_nll::{compute_regions, scope_tests::{item, placeholder}, MirRegionResult};
    use crate::borrowck::region_infer::RegionErrorKind;
    use crate::types::{BoundVar, BoundTy, BoundTyKind};

    fn check_scopes(tcx: &Tcx, prog: &Program, check: impl FnOnce(&mut TypeChecker<'_>)) -> MirRegionResult {
        let (mut infcx, body, mut mir) = item(tcx, prog, "f");
        let mut ck = TypeChecker { tcx, prog, infcx: &mut infcx, last_span: body.span, body: &body, promoted: &body.promoted,
            annotations: &body.user_type_annotations, defining: body.source.clone(), location_map: LocationMap::new(&body),
            reported_errors: vec![], constraints: mir.constraints, deferred_closure_requirements: vec![], errors: vec![],
            mir_bugs: vec![], tainted_by_errors: false };
        check(&mut ck);
        mir.constraints = ck.constraints;
        compute_regions(tcx, prog, &body, mir.into_region_input(&infcx), false)
    }

    fn edge(sup: RegionVid, sub: RegionVid, i: usize) -> OutlivesConstraint {
        OutlivesConstraint { sup, sub, category: if i % 2 == 0 { ConstraintCategory::Usage } else { ConstraintCategory::Assignment },
            location: (i % 3 != 0).then_some(i), span: Span { file: 0, lo: i as u32, hi: i as u32 + 1 }, from_closure: i % 3 == 1 }
    }
    /// The constraints as a set, as given (a self-loop included, which `push` would drop).
    fn set(cs: &[OutlivesConstraint]) -> OutlivesConstraintSet {
        let mut s = OutlivesConstraintSet::default();
        for c in cs {
            s.edges.push(OutlivesEdge { sup: c.sup, sub: c.sub, loc: OutlivesEdge::pack_loc(c.location) });
            s.blame.push(crate::borrowck::constraints::ConstraintBlame { span: c.span, category: c.category, from_closure: c.from_closure });
        }
        s
    }

    #[test]
    fn binder_scope_reach_in_large_cycle_and_sparse_vids_preserve_order_and_provenance() {
        use crate::borrowck::region_infer::VerifyBound;
        use crate::types::{AliasTy, AliasTyKind};
        let tcx = Tcx::new();
        let tys = &tcx.tys;
        let alias = |v| tys.intern(TyKind::Alias(crate::consts::IsRigid::No, AliasTy {
            kind: AliasTyKind::Opaque { def_id: DefId(7) }, args: tys.mk_list(&[]),
            regions: tys.intern_region_args(&[region(tys, v)]),
        }));
        let held = |arg, target| HeldAlias { ty: alias(arg), region: region(tys, target), outer: ConstraintCategory::Usage,
            category: ConstraintCategory::Usage, span: Span::default(), locations: Locations::All(Span::default()) };
        let vid = |r| match tys.region_kind(r) { RegionKind::ReVar(v) => Some(v), _ => None };
        let is_e = |v| (10..1034).contains(&v);
        let mut cycle: Vec<_> = (10..1034).map(|v| edge(v, if v == 1033 { 10 } else { v + 1 }, v as usize)).collect();
        cycle.extend([edge(500, 2, 0), edge(1000, 1, 1), edge(1001, 2, 2)]);
        let obligations = [held(7, 10), held(8, 10)];
        let cycle_edges = set(&cycle).edges;
        let owed = |all: &[OutlivesConstraint], types: &[(TyId, RegionVid)]|
            held_targets(tys, &obligations, &vid, &[2], &is_e, &cycle_edges, &set(all).edges, &[], types, 0);
        assert_eq!(owed(&cycle, &[]), [(0, Some(2)), (0, Some(1)), (1, Some(2)), (1, Some(1))]);
        let mut all = cycle.clone();
        all.push(edge(7, 8, 3));
        assert_eq!(owed(&all, &[(alias(8), 2)]), [(0, Some(2)), (0, Some(1)), (1, Some(1))], "one-way alias argument bound");
        all.push(edge(8, 7, 4));
        assert_eq!(owed(&all, &[(alias(8), 2)]), [(0, Some(1)), (1, Some(1))], "mutually reachable alias arguments");

        let sparse = [edge(1, 50_000, 10), edge(1, 50_001, 11), edge(50_001, 100_000, 12),
            edge(50_000, 100_000, 13), edge(50_000, 100_000, 14)];
        let existential = |v| (50_000..50_002).contains(&v);
        let sparse_set = set(&sparse);
        let raw_graph = ExistentialReachGraph::from_edges(&sparse_set.edges, &existential);
        assert!(matches!(raw_graph.nodes, NodeIndex::Sparse(_)));
        assert_eq!(held_targets(tys, &[held(7, 50_000)], &vid, &[], &existential, &sparse_set.edges, &sparse_set.edges, &[], &[], 0),
            [(0, Some(100_000))]);
        let scope = BinderScope { vars: 50_000, placeholders: 0, own_end: None, type_tests: 0, outlives: 0,
            advisories: 0, rollback_token: None, regions: vec![], types: vec![], frame: false };
        let spans = [10, 11].map(|lo| crate::borrowck::constraints::Span { lo, hi: lo + 1 });
        let tests = spans.into_iter().map(|span| TypeTest { lower_bound: 50_000, generic_kind: tys.i32_,
            span, verify_bound: VerifyBound::IsEmpty }).collect();
        let (kept, tests) = eliminate_general(&scope, 50_002, &[], 0, &[], &sparse_set, tests);
        assert_eq!(kept.len(), 1);
        let c = kept.get(0);
        let first = &sparse[1]; // LIFO explores 50_001 first, even though 50_000 was enqueued first.
        assert_eq!((c.sup, c.sub, c.location, c.span, c.category, c.from_closure),
            (1, 100_000, first.location, first.span, first.category, first.from_closure));
        assert_eq!(tests.iter().map(|t| (t.lower_bound, t.span)).collect::<Vec<_>>(),
            spans.map(|span| (100_000, span)), "one target per original test");
        let regions = [(1, 50_000), (50_000, 100_000), (100_000, 2)];
        let mut assumptions = None;
        let mut assumed = |a, b| assumed_in(&mut assumptions, &regions, &[50_000], 0, a, b);
        assert!(assumed(1, 100_000), "transitive through an own placeholder");
        assert!(!assumed(1, 2), "an outside region cannot be an intermediate step");
    }

    #[test]
    fn binder_scope_reach_graph_gen_wrap_resets_visited() {
        let edges = [(10, 11), (11, 12), (30, 31)];
        let mut g = ReachGraph::from_edges(edges.len(), edges.iter().copied(), None);
        assert!(g.reaches(10, 12)); // Leave an old stamp of 1 on the required intermediate node.
        g.gen = u32::MAX - 1;
        assert!(g.reaches(30, 31));
        assert!(g.reaches(10, 12), "wrap must clear the old mark on 11");
        assert!(!g.reaches(12, 10));
        assert_eq!(g.gen, 2);
    }

    #[test]
    fn small_scope_fast_path_matches_general_field_by_field() {
        let scope = BinderScope { vars: 3, placeholders: 0, own_end: None, type_tests: 0, outlives: 0,
            advisories: 0, rollback_token: None, regions: vec![], types: vec![], frame: false };
        // At the upper mask bit, an existential has two competing paths back to the same target.
        let edges = [(1, 66), (1, 5), (66, 6), (5, 6), (6, 66), (6, 2), (5, 4), (0, 3),
            (3, 5), (4, 3), (2, 2), (0, 6), (1, 66), (3, 4), (2, 1), (66, 3)];
        for rotation in 0..edges.len() {
            let raw: Vec<_> = edges.iter().cycle().skip(rotation).take(16).enumerate().map(|(i, &(s, t))| edge(s, t, i)).collect();
            for n in 0..=16 {
                let raw = set(&raw[..n]);
                let fast = eliminate_small(&raw, scope.vars, 67, &[3, 4], 0);
                let (general, _) = eliminate_general(&scope, 67, &[3, 4], 0, &[], &raw, vec![]);
                let fields = |c: OutlivesConstraint| (c.sup, c.sub, c.location, c.span, c.category, c.from_closure);
                assert_eq!(fast.iter().map(fields).collect::<Vec<_>>(), general.iter().map(fields).collect::<Vec<_>>(), "n={n} rotation={rotation}");
            }
        }
    }

    #[test]
    fn binder_scope_rollback_reclaims_vars_and_placeholders() {
        let (prog, tcx, _) = load(r#"
            fn f<T>() {}
            fn witness<'a, 'b>(_: &'a &'b (), x: &'b i32) -> &'a i32 { x }
            fn bad_hr<'x>() -> for<'a> fn(&'a &'static (), &'x i32) -> &'a i32 { witness }
            fn bad_mono<'x>() -> fn(&'static &'static (), &'x i32) -> &'static i32 { witness }
        "#, None);
        let tys = &tcx.tys;
        let mut initial = 0;
        let solved = check_scopes(&tcx, &prog, |ck| {
            let loc = Locations::All(ck.body.span);
            // The ascription of an underscore instantiates a fresh type variable before any binder opens.
            let ui = UniverseIndex::ROOT;
            let var = BoundVar(0);
            let user = CanonicalUserType { value: UserType::new(UserTypeKind::Ty(tys.intern(TyKind::Bound(0, BoundTy { var, kind: BoundTyKind::Anon })))),
                max_universe: ui, var_kinds: tcx.tys.mk_canonical_var_kinds(&[crate::next_solver::canonical::CanonicalVarKind::Ty { ui, sub_root: var }]) };
            let before = ck.infcx.region_rollback_token().unwrap();
            let user = ck.infcx.instantiate_canonical_user_type(ck.body.span, &user);
            ck.infcx.ascribe_user_type(&mut ck.constraints, tys.i32_, user, ck.body.span);
            assert!(ck.infcx.region_rollback_token().unwrap().ty_var_mutations > before.ty_var_mutations);
            let param = tys.intern(TyKind::Param(0));
            let ptr = |i| {
                let r = tys.intern_region(RegionKind::ReBound(0, BoundVar(i)));
                let t = tys.intern(TyKind::Ref(false, param, r));
                tys.intern(TyKind::FnPtr(tys.mk_list(&[t]), tys.unit, FnHeader::RUST, i + 1))
            };
            initial = ck.infcx.num_region_vars();
            for _ in 0..10 {
                let universe = ck.infcx.universe();
                ck.relate_types(ptr(1), V::Co, ptr(0), loc, ConstraintCategory::Usage).unwrap();
                assert!(ck.infcx.universe() > universe, "universe identities survive rollback");
                assert_eq!(ck.infcx.num_region_vars(), initial);
                assert!(ck.constraints.placeholder_index_to_region.is_empty());
                assert_eq!(ck.constraints.placeholder_indices.len(), 0);
            }
        });
        assert_eq!(solved.regioncx.definitions.len(), initial);
        assert!(solved.regioncx.errors.is_empty());
        assert!(!solved.regioncx.definitions.iter().any(|d| matches!(d.origin, NllRegionVariableOrigin::Placeholder(_))));
        assert!(scope_rollbacks()[0] > 0);
        // Both reifications would lengthen 'x. The higher-ranked target (#25860) and its
        // monomorphic specialization (#129021) must still require 'x: 'static.
        for name in ["bad_hr", "bad_mono"] {
            let (infcx, body, mir) = item(&tcx, &prog, name);
            let s = mir.universals.fr_static;
            let x = mir.universals.indices.iter().find(|(_, v)| *v != s).unwrap().1;
            let result = compute_regions(&tcx, &prog, &body, mir.into_region_input(&infcx), false);
            assert!(matches!(result.regioncx.errors.as_slice(),
                [RegionErrorKind::RegionError { longer_fr, shorter_fr, is_reported: true }] if *longer_fr == x && *shorter_fr == s),
                "{name}: {:?}", result.regioncx.errors);
        }
    }

    fn region(tys: &Types, v: RegionVid) -> RegionId { tys.intern_region(RegionKind::ReVar(v as u32)) }

    fn projection(ck: &TypeChecker<'_>) -> TyId {
        let tys = &ck.tcx.tys;
        tys.intern(TyKind::Alias(crate::consts::IsRigid::Yes, crate::types::AliasTy {
            kind: crate::types::AliasTyKind::Projection { def_id: def(ck.prog, "Item") },
            args: tys.mk_list(&[tys.intern(TyKind::Param(0))]), regions: tys.intern_region_args(&[]),
        }))
    }

    fn open_projection_scope(ck: &mut TypeChecker<'_>, alias: TyId) -> (BinderScope, RegionVid) {
        let mut scope = ck.open_binder_scope();
        let p = placeholder(ck.tcx, ck.infcx, &mut ck.constraints);
        let ty = ck.tcx.tys.intern(TyKind::Ref(false, alias, region(&ck.tcx.tys, p)));
        ck.assume_wf(&mut scope, &[ty]);
        assert!(scope.frame && scope.types.contains(&(alias, p)));
        (scope, p)
    }

    fn hold(ck: &mut TypeChecker<'_>, alias: TyId, target: RegionVid) {
        let category = ConstraintCategory::Usage;
        let span = ck.body.span;
        ck.infcx.type_must_outlive(&mut ck.constraints, alias, region(&ck.tcx.tys, target), Locations::All(span), span, category, category);
        assert_eq!(ck.constraints.binder_frames.last().unwrap().held.len(), 1);
    }

    #[test]
    fn binder_scope_rollback_skipped_when_enclosing_frame_captures_held_alias() {
        let (prog, tcx, _) = load("trait Family { type Item; } fn f<T: Family>() {}", None);
        let mut captured = None;
        let solved = check_scopes(&tcx, &prog, |ck| {
            let alias = projection(ck);
            let (outer, outer_p) = open_projection_scope(ck, alias);
            let mut inner = ck.open_binder_scope();
            let inner_p = placeholder(&tcx, ck.infcx, &mut ck.constraints);
            ck.assume_wf(&mut inner, &[tcx.tys.i32_]);
            assert!(inner.frame && inner.types.is_empty());
            hold(ck, alias, inner_p);
            let end = ck.infcx.num_region_vars();
            let token = inner.rollback_token.unwrap();
            captured = Some((inner_p, outer_p));
            ck.close_binder_scope(inner);
            assert!(ck.infcx.can_rollback_region_vars(token), "retaining the held target is independent of inference mutations");
            let frames = &ck.constraints.binder_frames;
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].held.len(), 1);
            assert_eq!(frames[0].held[0].region, region(&tcx.tys, inner_p));
            assert_eq!(ck.infcx.num_region_vars(), end, "the enclosing frame still names the inner placeholder");
            // Connect the captured target to the outer placeholder. It must remain distinct and
            // the nested placeholder's outgoing edge must still be rejected by the final solve.
            ck.constraints.outlives_constraints.push(edge(inner_p, outer_p, 1));
            ck.close_binder_scope(outer);
        });
        let (inner, outer) = captured.unwrap();
        let static_vid = solved.regioncx.universal_region_relations.universal_regions.fr_static;
        // The inner placeholder reaches the outer universe. Lowering records that edge's
        // blame and requires the inner placeholder to outlive 'static.
        assert!(solved.regioncx.outlives_constraints().iter().any(|c| c.sup == inner && c.sub == static_vid
            && c.category == ConstraintCategory::OutlivesUnnameablePlaceholder(outer)));
        assert_eq!(solved.type_tests[0].lower_bound, inner);
        assert!(matches!(solved.regioncx.errors.as_slice(), [RegionErrorKind::TypeTest { test: 0 },
            RegionErrorKind::PlaceholderOutlivesIllegalRegion { longer_fr, illegally_outlived_r }]
            if *longer_fr == inner && *illegally_outlived_r == static_vid), "{:?}", solved.regioncx.errors);
    }

    #[test]
    fn binder_scope_rollback_skipped_on_nested_dyn_and_held_alias() {
        let (prog, tcx, user) = load(r#"
            trait Family { type Item; }
            trait Tr<A> {}
            fn f<T: Family>() {}
            fn nested<T: Family>() {
                let _p: for<'b> fn(&'b T::Item, &'b dyn for<'a> Tr<&'a T>) = |_, _| {};
            }
        "#, None);
        let checked = run(&prog, &tcx, user, false);
        assert!(checked.codes("nested").is_empty(), "{:?}", checked.errors);
        let solved = check_scopes(&tcx, &prog, |ck| {
            let tys = &tcx.tys;
            let alias = projection(ck);
            let (scope, p) = open_projection_scope(ck, alias);
            hold(ck, alias, p);
            let object = |i| {
                let r = tys.intern_region(RegionKind::ReBound(0, BoundVar(i)));
                let t = tys.intern(TyKind::Ref(false, tys.intern(TyKind::Param(0)), r));
                tys.intern(TyKind::Dyn(def(&prog, "Tr"), tys.mk_list(&[t]), tys.mk_list(&[]), tys.intern_region_args(&[]),
                    region(tys, p), (i + 1) as u16, tys.mk_list(&[])))
            };
            ck.relate_types(object(0), V::Co, object(1), Locations::All(ck.body.span), ConstraintCategory::Usage).unwrap();
            let end = ck.infcx.num_region_vars();
            assert!(end > p as usize + 1 && ck.constraints.placeholder_index_to_region.len() > scope.own_end.unwrap());
            ck.close_binder_scope(scope);
            assert_eq!(ck.infcx.num_region_vars(), end);
            assert!(ck.constraints.outlives_constraints.edges.iter().any(|e| e.sup > p && e.sub > p), "retain the nested dyn component");
        });
        assert!(solved.regioncx.errors.is_empty(), "{:?}", solved.regioncx.errors);
    }
}
