// ported from N:rustc_next_trait_solver/src/solve/search_graph.rs @8d1a764
use super::*;
use super::canonical::*;
use super::eval_ctxt::EvalCtxt;
use crate::CachePadded;
use crate::program::Program;
mod graph;
pub use graph::{SearchGraph, SearchGraphConfig, PathKind, LowerAvailableDepth, CandidateHeadUsages, RequiredDepth};
use crate::tcx::Tcx;

// Kept audit design: rustc_type_ir/src/search_graph/global_cache.rs:47-72.
// Interned IDs preserve equality and dep-node reads; storage lives for this Tcx revision.
// Shared by every thread that type-checks (a parallel `makepad check`): interned inputs and
// results are append-only arenas read without a lock with sharded lookup maps, a lock only to
// intern a new one; the global cache is sharded by input. One Mutex over all of it was the top
// contended lock of the check after the region interner.
pub(crate) struct SolverCache {
    pub(super) proof_trees: crate::conc::ShardMap<(u32, usize), ProofTreeCacheEntry>,
    pub(super) adt_trait_summaries: crate::conc::ShardMap<(DefId, DefId), super::adt_summary::CachedSummary>,
    pub(super) verify: bool,
    inputs: InternTable<CanonicalQueryInput>,
    results: InternTable<(QueryResult, AccessedOpaques)>,
    external_constraints: InternTable<ExternalConstraintsData>,
    empty_constraints: ExternalConstraintsData,
    global_cache: Box<[CachePadded<relax_session::sync::Mutex<graph::GlobalCache>>]>,
}
/// hash -> arena index of an interned value: the value lives once, in its arena; a lookup
/// compares against the arena entry (rustc's interner shape). The types' open-addressing index
/// (slot: the hash's high half over the id + 1), read without a lock: a sharded RwLock map's
/// reader counts bounced between the check's cores on every goal.
struct IdIndex {
    index: crate::types::index::Index<u64>,
}
impl Default for IdIndex {
    fn default() -> Self { IdIndex { index: crate::types::index::Index::new() } }
}
impl IdIndex {
    fn hash_of<T: std::hash::Hash>(v: &T) -> u64 {
        use std::hash::Hasher;
        let mut h = crate::fxhash::FxHasher::default(); v.hash(&mut h); h.finish()
    }
    fn mem_stats(&self) -> (usize, usize) {
        (self.index.count(), self.index.bytes())
    }
    #[inline]
    fn get(&self, h: u64, is: impl Fn(u32) -> bool) -> Option<u32> {
        let h = (h >> 32) as u32;
        let s = self.index.find(h, |s| (s >> 32) as u32 == h, |s| is(s as u32 - 1))?;
        Some(s as u32 - 1)
    }
    /// Caller holds the intern lock and has seen `get` fail.
    fn insert(&self, h: u64, id: u32) {
        let h = (h >> 32) as u32;
        let slot = (h as u64) << 32 | (id as u64 + 1);
        let mut g = self.index.lock();
        self.index.claim(&mut g, h, slot, || self.index.table().filled().map(|s| ((s >> 32) as u32, s)).chain(std::iter::once((h, slot))));
    }
}
const INTERN_SHARDS: usize = 64;
const LOCAL_BITS: u32 = 26;
const SHARD_CAP: usize = 1 << 20;
const GLOBAL_SHARDS: usize = INTERN_SHARDS;
const SHARD_MIX: u32 = 0x9e37_79b9;
const _: () = assert!(INTERN_SHARDS == 1 << (u32::BITS - LOCAL_BITS) && SHARD_MIX % 2 == 1);

fn local_index(id: u32) -> usize { (id & ((1 << LOCAL_BITS) - 1)) as usize }

struct InternShard<T> {
    items: crate::conc::AppendVec<T>,
    ids: IdIndex,
    lock: relax_session::sync::Mutex<()>,
}
/// Padded: a shard's lock and lengths are written while other threads read its neighbours.
struct InternTable<T>(Box<[CachePadded<InternShard<T>>]>);

impl<T: Eq + std::hash::Hash> InternTable<T> {
    fn new() -> Self {
        Self((0..INTERN_SHARDS).map(|_| CachePadded::new(InternShard {
            items: crate::conc::AppendVec::with_capacity(SHARD_CAP),
            ids: Default::default(), lock: Default::default(),
        })).collect())
    }

    fn intern(&self, value: T, is_input: bool) -> u32 {
        let hash = IdIndex::hash_of(&value);
        let s = hash as usize & (INTERN_SHARDS - 1);
        let shard = &self.0[s];
        let tag = (s as u32) << LOCAL_BITS;
        let lookup = || {
            crate::solver_work::count(crate::solver_work::SOLVER_MAP_LOCKS);
            shard.ids.get(hash, |i| shard.items[i as usize] == value)
        };
        if let Some(i) = lookup() { return tag | i; }
        crate::solver_work::count(crate::solver_work::SOLVER_INTERN_LOCKS);
        let _lock = shard.lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = lookup() { return tag | i; }
        if is_input { crate::solver_work::count(crate::solver_work::NEW_INPUTS); }
        let i = shard.items.push(value) as u32;
        crate::solver_work::count(crate::solver_work::SOLVER_MAP_LOCKS);
        shard.ids.insert(hash, i);
        tag | i
    }

    fn get(&self, id: u32) -> &T {
        &self.0[(id >> LOCAL_BITS) as usize].items[local_index(id)]
    }
    fn len(&self) -> usize { self.0.iter().map(|s| s.items.len()).sum() }
    fn iter(&self) -> impl Iterator<Item = &T> { self.0.iter().flat_map(|s| s.items.iter()) }
    fn chunk_bytes(&self) -> usize {
        self.0.iter().map(|s| s.items.len().div_ceil(4096) * 4096 * std::mem::size_of::<T>()).sum()
    }
    fn index_stats(&self) -> (usize, usize) {
        self.0.iter().map(|s| s.ids.mem_stats()).fold((0, 0), |(n, b), (m, c)| (n + m, b + c))
    }
}
impl Default for SolverCache {
    fn default() -> Self {
        SolverCache { proof_trees: Default::default(), adt_trait_summaries: Default::default(),
            inputs: InternTable::new(), results: InternTable::new(), external_constraints: InternTable::new(),
            empty_constraints: ExternalConstraintsData::default(),
            verify: std::env::var_os("RELAX_SOLVER_VERIFY").as_deref() == Some(std::ffi::OsStr::new("1")),
            global_cache: (0..GLOBAL_SHARDS).map(|_| CachePadded::new(Default::default())).collect() }
    }
}

#[derive(Clone)]
pub(super) struct ProofTreeCacheEntry {
    pub result: u32, pub final_revision: std::sync::Arc<super::inspect::Probe>,
    pub required_depth: graph::RequiredDepth, pub dep_node: crate::query::DepNodeIndex,
    pub misses: crate::type_queries::Misses,
}
impl SolverCache {
    /// memory report (RELAX_MEM_REPORT): exact bytes per solver structure
    pub(crate) fn mem_lines(&self) -> Vec<(String, u64)> {
        use std::mem::size_of;
        let mut out: Vec<(String, u64)> = Vec::new();
        // (an input is plain words: its variable kinds and opaques are interned lists)
        let n = self.inputs.len();
        let chunks = self.inputs.chunk_bytes();
        out.push((format!("solver inputs AppendVec ({}; CanonicalQueryInput {} B; chunks {} B)", n, size_of::<CanonicalQueryInput>(), chunks), chunks as u64));
        let (m, b) = self.inputs.index_stats();
        out.push((format!("solver input_ids map ({})", m), b as u64));
        // (a result is plain words too)
        let n = self.results.len();
        let chunks = self.results.chunk_bytes();
        out.push((format!("solver results AppendVec ({}; entry {} B; chunks {} B)", n, size_of::<(QueryResult, AccessedOpaques)>(), chunks), chunks as u64));
        let (m, b) = self.results.index_stats();
        out.push((format!("solver result_ids map ({})", m), b as u64));
        let n = self.external_constraints.len();
        let chunks = self.external_constraints.chunk_bytes();
        let deep: usize = self.external_constraints.iter().map(|c| c.heap_bytes()).sum();
        out.push((format!("solver external constraints AppendVec ({}; entry {} B; chunks {} B + vecs)", n, size_of::<ExternalConstraintsData>(), chunks), (chunks + deep) as u64));
        let (m, b) = self.external_constraints.index_stats();
        out.push((format!("solver external_constraints_ids map ({})", m), b as u64));
        let (m, b) = self.proof_trees.mem_stats(|_, e| 2 * size_of::<usize>() + size_of::<inspect::Probe>() + inspect::probe_bytes(&e.final_revision));
        out.push((format!("solver proof_trees ({}; ProofTreeCacheEntry {} B + Probe tree; Probe {} B, ProbeStep {} B, CanonicalState {} B, canonical Response {} B)", m, size_of::<ProofTreeCacheEntry>(), size_of::<inspect::Probe>(), size_of::<inspect::ProbeStep>(), size_of::<inspect::CanonicalState>(), size_of::<canonical::Canonical<Response>>()), b as u64));
        let (m, b) = self.adt_trait_summaries.mem_stats(|_, (rule, misses, _)| {
            let deps = match rule { super::adt_summary::ParamRule::Deps { deps, .. } => std::mem::size_of_val(&**deps), _ => 0 };
            deps + misses.as_deref().map_or(0, |m| std::mem::size_of_val(m) + m.iter().map(|(_, n)| n.capacity()).sum::<usize>())
        });
        out.push((format!("solver ADT trait summaries ({m})"), b as u64));
        let (mut ge, mut gb) = (0usize, 0usize);
        for g in self.global_cache.iter() { let g = g.lock().unwrap_or_else(|e| e.into_inner()); let (a, b) = g.mem_stats(); ge += a; gb += b; }
        out.push((format!("solver global_cache ({} results)", ge), gb as u64));
        out
    }
    /// `EMPTY` for no constraints; else the id after the table's (ids stay below 2^32 - 1:
    /// a shard holds at most `SHARD_CAP` entries).
    pub(crate) fn intern_external_constraints(&self, data: ExternalConstraintsData) -> ExternalConstraintsId {
        if data.is_empty() { return ExternalConstraintsId::EMPTY; }
        debug_assert!(!data.has_scratch(), "relax: scratch id in interned external constraints: {data:?}");
        ExternalConstraintsId(self.external_constraints.intern(data, false) + 1)
    }
    #[inline]
    pub(crate) fn external_constraints(&self, id: ExternalConstraintsId) -> &ExternalConstraintsData {
        if id.is_empty() { return &self.empty_constraints; }
        self.external_constraints.get(id.0 - 1)
    }
    pub(crate) fn len(&self) -> usize { self.inputs.len() + self.proof_trees.len() + self.adt_trait_summaries.len() }
    /// Drops the proof trees (each is read while one diagnostic or opaque type is worked out; a
    /// reader holds the shared root until it finishes). Returns how many went.
    pub(crate) fn clear_proof_trees(&self) -> usize {
        let n = self.proof_trees.len();
        if n != 0 { self.proof_trees.clear(); }
        n
    }
    /// Roughly the heap bytes of the cache, from its counts alone (no walk of its entries, unlike
    /// `mem_lines`): the interned inputs and results with their index tables and a typical
    /// entry's own vectors, the proof trees and the global cache. A check's cap is compared with it.
    pub(crate) fn approx_bytes(&self) -> usize {
        use std::mem::size_of;
        let inputs = self.inputs.len() * (size_of::<CanonicalQueryInput>() + 48);
        let results = self.results.len() * size_of::<(QueryResult, AccessedOpaques)>();
        let constraints = self.external_constraints.len() * (size_of::<ExternalConstraintsData>() + 64);
        let index = self.inputs.index_stats().1 + self.results.index_stats().1 + self.external_constraints.index_stats().1;
        let trees = self.proof_trees.len() * (size_of::<ProofTreeCacheEntry>() + 5 * size_of::<inspect::Probe>());
        let global: usize = self.global_cache.iter().map(|g| g.lock().unwrap_or_else(|e| e.into_inner()).len()).sum::<usize>() * 96;
        inputs + results + constraints + index + trees + global + self.adt_trait_summaries.len() * size_of::<super::adt_summary::CachedSummary>()
    }
    #[cfg(test)]
    pub(crate) fn global_shard_alignment(&self) -> usize {
        std::mem::align_of_val(&self.global_cache[0])
    }
    /// For a fixed local index, adding a tag adds tag * SHARD_MIX to
    /// the high bits modulo GLOBAL_SHARDS. The odd multiplier permutes
    /// the tags, so the local index alone is unique within each shard.
    fn global_shard(input: u32) -> usize {
        (input.wrapping_mul(SHARD_MIX) >> (u32::BITS - GLOBAL_SHARDS.ilog2())) as usize
    }
    fn global(&self, input: u32, universe: Option<crate::codedb_types::CandidateUniverse>) -> relax_session::sync::MutexGuard<'_, graph::GlobalCache> {
        crate::solver_work::count(crate::solver_work::SOLVER_GLOBAL_LOCKS);
        let mut cache = self.global_cache[Self::global_shard(input)].lock().unwrap_or_else(|e| e.into_inner());
        cache.enter(universe);
        cache
    }
    pub(crate) fn cached_len(&self) -> usize {
        self.global_cache.iter().map(|g| g.lock().unwrap_or_else(|e| e.into_inner()).len()).sum::<usize>() + self.proof_trees.len() + self.adt_trait_summaries.len()
    }
    pub(crate) fn remove_misses(&mut self) {
        for g in self.global_cache.iter_mut() { g.get_mut().unwrap_or_else(|e| e.into_inner()).remove_misses(); }
        self.proof_trees.retain(|_, entry| entry.misses.is_none());
        self.adt_trait_summaries.retain(|_, (_, misses, _)| misses.is_none());
    }
}
/// Whether a canonical response names a scratch id (a cached result must name none; its external
/// constraints are checked when they are interned).
fn result_has_scratch(result: &QueryResult) -> bool {
    result.is_ok_and(|r| r.var_kinds.is_scratch() || r.value.var_values.is_scratch())
}
pub struct SolverDelegate<'a> {
    pub limit: crate::tcx::RecursionLimit,
    pub tcx: &'a Tcx,
    pub prog: &'a Program,
    pub cause: super::fulfill::ObligationCause,
    // A failed nested probe cannot prove absence, even if another probe succeeds.
    pub(super) read_error: Option<crate::codedb_types::ReadError>,
}
impl<'a> SolverDelegate<'a> {
    pub fn new(tcx: &'a Tcx, prog: &'a Program) -> Self { Self { tcx, prog, limit: Default::default(), cause: Default::default(), read_error: None } }
    pub(super) fn read_failed(&mut self, error: crate::codedb_types::ReadError) -> NoSolution {
        self.read_error.get_or_insert(error);
        NoSolution
    }
    pub fn input(&mut self, input: CanonicalQueryInput) -> u32 {
        debug_assert!(!input.has_scratch(), "relax: scratch id in a cached solver input: {input:?}");
        self.tcx.queries.solver.inputs.intern(input, true)
    }
    fn result_id(&mut self, result: (QueryResult, AccessedOpaques)) -> u32 {
        debug_assert!(!result_has_scratch(&result.0), "relax: scratch id in a cached solver result: {:?}", result.0);
        self.tcx.queries.solver.results.intern(result, false)
    }
    // Entries are immutable and live for the borrowed Tcx, including across nested evaluations.
    pub fn result(&self, id: u32) -> &'a (QueryResult, AccessedOpaques) { crate::solver_work::count(crate::solver_work::RESULT_READS); self.tcx.queries.solver.results.get(id) }
    pub(crate) fn query_input(&self, id: u32) -> &'a CanonicalQueryInput { self.tcx.queries.solver.inputs.get(id) }
    fn unconstrained(&mut self, input: u32, certainty: Certainty) -> u32 {
        let input = self.query_input(input);
        let response = response_no_constraints_raw(&self.tcx.tys, input.canonical.max_universe,
            input.canonical.var_kinds, certainty);
        self.result_id((Ok(response), Default::default()))
    }
}
impl SolverDelegate<'_> {
    fn initial_provisional_result(&mut self, kind: PathKind, input: u32) -> u32 {
        let certainty = match kind {
            PathKind::Coinductive => Certainty::Yes,
            PathKind::Unknown | PathKind::ForcedAmbiguity => Certainty::overflow(false),
            // An unproductive cycle is no solution; coherence keeps it ambiguous (the
            // implementation is not trusted for negative reasoning there yet).
            PathKind::Inductive => if matches!(self.query_input(input).typing_mode.0, crate::tcx::TypingMode::Coherence) {
                Certainty::overflow(false)
            } else {
                return self.result_id((Err(NoSolution), Default::default()));
            },
        };
        self.unconstrained(input, certainty)
    }
    fn is_initial_provisional_result(&self, result: u32) -> Option<PathKind> {
        match &self.result(result).0 {
            Ok(response) if has_no_inference_or_external_constraints(&self.tcx.tys, &response) => {
                if response.value.certainty == Certainty::Yes { Some(PathKind::Coinductive) }
                else if response.value.certainty == Certainty::overflow(false) { Some(PathKind::Unknown) }
                else { None }
            }
            Err(NoSolution) => Some(PathKind::Inductive),
            _ => None,
        }
    }
    fn stack_overflow_result(&mut self, input: u32) -> u32 { self.unconstrained(input, Certainty::overflow(true)) }
    fn fixpoint_overflow_result(&mut self, input: u32) -> u32 { self.unconstrained(input, Certainty::overflow(false)) }
    fn is_ambiguous_result(&self, result: u32) -> Option<Certainty> {
        let response = self.result(result).0.as_ref().ok()?;
        if !has_no_inference_or_external_constraints(&self.tcx.tys, &response) { return None; }
        match response.value.certainty {
            Certainty::Yes => None,
            certainty @ Certainty::Maybe(_) => Some(certainty),
        }
    }
    fn compute(&mut self, graph: &mut SearchGraph, input: u32, inspect: &mut super::inspect::ProofTreeBuilder) -> u32 {
        let input = self.query_input(input);
        if crate::solver_work::enabled() { goal_hist_note(self.prog, self.tcx, &input.canonical.value.goal.predicate, HIST_COMPUTED, 1); }
        // Append-only publication preserves this cache only when no existing impl set
        // changes. Entries with deferred misses (including nested hits) are evicted.
        // rustc search_graph.rs compute_goal: nested goals recurse once per level
        let result = crate::stack::ensure_sufficient_stack(|| EvalCtxt::enter_canonical(self, graph, &input, inspect));
        self.result_id(result)
    }
}

impl SolverDelegate<'_> {
    pub(super) fn evaluate_root_goal_for_proof_tree_raw_provider(&mut self, input: u32, root_depth: usize) -> ProofTreeCacheEntry {
        let cached = self.tcx.queries.solver.proof_trees.get(&(input, root_depth));
        if let Some(cached) = cached { if let Some(misses) = &cached.misses { crate::program::note_misses(misses); } self.tcx.queries.engine.read_index(cached.dep_node); return cached; }
        let engine = &self.tcx.queries.engine;
        let (((result, final_revision, required_depth), misses), dep_node) = engine.with_anon_task(&mut || crate::type_queries::with_misses(|| {
            let mut inspect = super::inspect::ProofTreeBuilder::new();
            let (id, required_depth) = SearchGraph::evaluate_root_goal_for_proof_tree(self, root_depth, input, &mut inspect);
            let (_, accessed_opaques) = self.result(id); assert!(!accessed_opaques.might_rerun());
            let mut tree = inspect.unwrap(); tree.prune_unreachable();
            (id, std::sync::Arc::new(tree), required_depth)
        }));
        let entry = ProofTreeCacheEntry { result, final_revision, required_depth, dep_node, misses };
        self.tcx.queries.solver.proof_trees.insert((input, root_depth), entry.clone()); entry
    }
}

#[cfg(test)]
pub(crate) use graph::CANDIDATE_PAIRS;

/// RELAX_SOLVER_WORK_TRACE histograms, printed at the first present (goal_hist_report):
/// computed goals by kind+trait and by kind+trait+self type (which 0), root goals weighted by the
/// goals their evaluation visited (1), the cycle heads of goals left out of the global cache (2),
/// the head index of those (3).
pub const HIST_COMPUTED: usize = 0;
pub const HIST_ROOT: usize = 1;
pub const HIST_HEAD: usize = 2;
pub const HIST_HEAD_DEPTH: usize = 3;
static GOAL_HIST: std::sync::Mutex<Option<[std::collections::HashMap<String, u64>; 6]>> = std::sync::Mutex::new(None);
pub(crate) fn goal_label(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, p: &super::Predicate) -> (String, String) {
    use super::{PredicateKind, ClauseKind, AliasTerm};
    let ty = |t| { let mut s = crate::typeck::ty_to_string(false, prog, tcx, t); if s.len() > 160 { let mut i = 160; while !s.is_char_boundary(i) { i -= 1; } s.truncate(i); s.push_str(".."); } s };
    match &p.kind {
        PredicateKind::Clause(ClauseKind::Trait(t)) => {
            let h = format!("trait {}", prog.def_path(t.trait_ref.def_id));
            let s = match tcx.tys.list(t.trait_ref.args).first() { Some(crate::consts::GenericArg::Type(s)) => ty(*s), _ => String::new() };
            (h.clone(), format!("{} for {}", h, s))
        }
        PredicateKind::NormalizesTo(n) => match &n.alias { AliasTerm::Ty(t) => { let s = ty(*t); (format!("normalizes-to {}", s.split('<').next().unwrap_or("")), format!("normalizes-to {}", s)) } _ => ("normalizes-to const".into(), "normalizes-to const".into()) },
        PredicateKind::Clause(ClauseKind::Projection(pc)) => match &pc.projection_term { AliasTerm::Ty(t) => ("projection".into(), format!("projection {}", ty(*t))), _ => ("projection".into(), "projection const".into()) },
        k => { let s = format!("{:?}", k); let h: String = s.chars().take(60).collect(); (h.clone(), h) }
    }
}
pub(crate) fn goal_hist_note(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, p: &super::Predicate, which: usize, weight: u64) {
    let (head, full) = goal_label(prog, tcx, p);
    goal_hist_add(which, head, full, weight);
}
pub(crate) fn goal_hist_add(which: usize, head: String, full: String, weight: u64) {
    let mut g = GOAL_HIST.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(Default::default);
    if which == HIST_COMPUTED { *m[0].entry(head).or_default() += weight; *m[4].entry(full).or_default() += weight; }
    else { *m[which].entry(full).or_default() += weight; }
}
pub fn goal_hist_report() {
    let g = GOAL_HIST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(m) = g.as_ref() else { return };
    for (name, i, n) in [("computed-head", 0usize, 30usize), ("computed-full", 4, 30), ("root-weighted", 1, 30), ("cycle-head", 2, 30), ("cycle-head-index", 3, 12), ("rerun", 5, 40)] {
        let mut v: Vec<_> = m[i].iter().collect(); v.sort_unstable_by(|x, y| y.1.cmp(x.1).then_with(|| x.0.cmp(y.0)));
        eprintln!("relax goal-hist {}: {} distinct, {} total", name, v.len(), v.iter().map(|x| *x.1).sum::<u64>());
        for (k, c) in v.into_iter().take(n) { eprintln!("relax goal-hist {} {:>9} {}", name, c, k); }
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&GOAL_HIST, std::sync::Mutex::new(None));
}

#[cfg(test)]
mod intern_tests {
    use super::*;
    use crate::mir::build::pattern::tests::{named, program};
    use crate::tcx::TypingMode;
    use crate::types::{RegionArgsId, TyKind};

    #[test]
    fn cached_results_are_copied_and_external_constraints_interned_once() {
        use std::mem::{needs_drop, size_of};
        assert_eq!(size_of::<Response>(), 12, "Response size");
        assert_eq!(size_of::<AccessedOpaques>(), 8, "AccessedOpaques size");
        assert_eq!(size_of::<(QueryResult, AccessedOpaques)>(), 28, "cached result size");
        assert!(!needs_drop::<(QueryResult, AccessedOpaques)>(), "a cached result needs drop");

        let t = Tcx::new();
        let cache = &t.queries.solver;
        assert_eq!(ExternalConstraintsId::EMPTY.0, 0);
        assert_eq!(cache.intern_external_constraints(Default::default()), ExternalConstraintsId::EMPTY);
        assert!(cache.external_constraints(ExternalConstraintsId::EMPTY).is_empty());
        assert_eq!(cache.external_constraints.len(), 0, "the empty set takes no entry");

        let region = t.tys.intern_region(crate::types::RegionKind::ReStatic);
        let data = |i: u32| ExternalConstraintsData {
            region_constraints: vec![(RegionConstraint::TypeOutlives(t.tys.mk_array(t.tys.u8_, t.tys.const_usize(i as u64 / 2)), region), i % 2 == 0)],
            ..Default::default()
        };
        let start = std::sync::Barrier::new(8);
        let ids = std::thread::scope(|s| {
            let workers: Vec<_> = (0..8).map(|_| s.spawn(|| {
                start.wait();
                (0..200).map(|i| {
                    let id = cache.intern_external_constraints(data(i));
                    assert!(!id.is_empty());
                    assert_eq!(*cache.external_constraints(id), data(i));
                    id
                }).collect::<Vec<_>>()
            })).collect();
            workers.into_iter().map(|w| w.join().unwrap()).collect::<Vec<_>>()
        });
        assert!(ids.iter().all(|v| *v == ids[0]), "equal data has one id on every thread");
        assert_eq!(ids[0].iter().map(|id| id.0).collect::<std::collections::HashSet<_>>().len(), 200);
        assert_eq!(cache.external_constraints.len(), 200);
    }

    #[test]
    fn instance_solver_cache_local_index_is_unique_per_shard() {
        for local in [0, 1, 255, 256, 4095, 4096, (1 << LOCAL_BITS) - 1] {
            let mut seen = [false; GLOBAL_SHARDS];
            for tag in 0..INTERN_SHARDS as u32 {
                let shard = SolverCache::global_shard((tag << LOCAL_BITS) | local);
                assert!(!std::mem::replace(&mut seen[shard], true));
            }
        }
    }

    #[test]
    fn solver_cache_64_shards_concurrent_intern_roundtrip() {
        let mut shards = [false; GLOBAL_SHARDS];
        for tag in 0..INTERN_SHARDS as u32 {
            let first = SolverCache::global_shard(tag << LOCAL_BITS);
            assert!(!shards[first], "first inputs from two interners share a global shard");
            shards[first] = true;
            let second = SolverCache::global_shard((tag << LOCAL_BITS) + 1);
            assert!(first.abs_diff(second) > 1, "consecutive local inputs use neighboring shards");
        }
        let (p, t) = program("trait Mark {} struct Wrap<T>(T);");
        let wrap = named(&p, "Wrap");
        let tr = named(&p, "Mark");
        let cx = crate::infer::InferCtxt::new(&t, TypingMode::PostAnalysis, Default::default());
        let mut ty = t.tys.u8_;
        let mut inputs = Vec::new();
        for _ in 0..96 {
            let g = Goal { param_env: ParamEnvId::EMPTY, predicate: collect::trait_predicate(&t.tys, tr, &[GenericArg::Type(ty)]) };
            inputs.push(canonicalize_goal(&cx, &g, &[], TypingMode::PostAnalysis).1);
            ty = t.tys.intern(TyKind::Adt(wrap, t.tys.mk_list(&[ty]), RegionArgsId::EMPTY));
        }
        let start = std::sync::Barrier::new(16);
        let ids = std::thread::scope(|s| {
            let table = &t.queries.solver.inputs;
            let workers: Vec<_> = (0..16).map(|_| s.spawn(|| {
                start.wait();
                inputs.iter().map(|q| {
                    let id = table.intern(q.clone(), true);
                    assert_eq!(table.get(id), q);
                    id
                }).collect::<Vec<_>>()
            })).collect();
            workers.into_iter().map(|w| w.join().unwrap()).collect::<Vec<_>>()
        });
        assert!(ids.iter().all(|v| v == &ids[0]));
        assert!(ids[0].iter().any(|id| id >> LOCAL_BITS != ids[0][0] >> LOCAL_BITS));
    }
}
