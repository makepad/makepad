// ported from N:rustc_type_ir/src/search_graph/mod.rs @8d1a764
// ported from N:rustc_type_ir/src/search_graph/stack.rs @8d1a764
// ported from N:rustc_type_ir/src/search_graph/global_cache.rs @8d1a764
//! Concrete port of rustc_type_ir/src/search_graph/{mod,stack,global_cache}.rs.
//! Inputs and responses are interned IDs owned by the caller: equal canonical
//! inputs/responses must have equal IDs, including across fixpoint iterations.
use crate::fxhash::HashMap;
use crate::next_solver::scratch::{can_keep_buffer, push_pooled, recycle_map, recycle_vec, SearchGraphGuard};
use super::SolverDelegate;
use crate::codedb_types::CandidateUniverse;
use crate::query::DepNodeIndex;

/// rustc_type_ir/src/search_graph/mod.rs:122: forced ambiguity dominates;
/// otherwise a single coinductive step makes the whole path coinductive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathKind {
    Inductive,
    Unknown,
    Coinductive,
    ForcedAmbiguity,
}

impl PathKind {
    pub fn extend(self, rest: Self) -> Self {
        match (self, rest) {
            (Self::ForcedAmbiguity, _) | (_, Self::ForcedAmbiguity) => Self::ForcedAmbiguity,
            (Self::Coinductive, _) | (_, Self::Coinductive) => Self::Coinductive,
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            _ => Self::Inductive,
        }
    }
}

const PATHS: [PathKind; 4] = [
    PathKind::Inductive,
    PathKind::Unknown,
    PathKind::Coinductive,
    PathKind::ForcedAmbiguity,
];

/// mod.rs:272: normalization goals share the parent's depth budget.
#[derive(Debug, Clone, Copy)]
pub enum LowerAvailableDepth { Yes, No }

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequiredDepth(pub usize);

#[derive(Debug, Clone, Copy)]
pub struct SearchGraphConfig {
    pub recursion_limit: usize,
    pub fixpoint_step_limit: usize,
    pub divide_depth_on_overflow: usize,
}

impl Default for SearchGraphConfig {
    fn default() -> Self {
        // rustc_next_trait_solver/src/solve/{mod.rs:46,search_graph.rs:46}.
        Self {
            recursion_limit: 128,
            fixpoint_step_limit: 8,
            divide_depth_on_overflow: 4,
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct HeadUsages([u32; 4]);

impl HeadUsages {
    fn add_usage(&mut self, path: PathKind) {
        self.0[path as usize] += 1;
    }
    fn nested(self) -> Self {
        Self(self.0.map(|n| u32::from(n != 0)))
    }
    fn add_nested(&mut self, usages: Self) {
        self.add(usages.nested());
    }
    fn add(&mut self, usages: Self) {
        for i in 0..4 {
            self.0[i] += usages.0[i];
        }
    }
    fn ignore(&mut self, usages: Self) {
        for i in 0..4 {
            self.0[i] = self.0[i].checked_sub(usages.0[i]).unwrap();
        }
    }
    fn is_empty(self) -> bool {
        self.0 == [0; 4]
    }
    fn is_single(self, path: PathKind) -> bool {
        for i in 0..4 {
            if i != path as usize && self.0[i] != 0 {
                return false;
            }
        }
        true
    }
}

/// Cycle head indices in ascending stack order. Most goals never acquire a head.
#[derive(Debug, Clone, Default)]
enum SmallHeadMap<V: Copy> {
    #[default]
    Empty,
    One((u32, V)),
    Two([(u32, V); 2]),
    Many(Vec<(u32, V)>),
}

impl<V: Copy> SmallHeadMap<V> {
    fn is_empty(&self) -> bool { matches!(self, Self::Empty) }

    fn as_slice(&self) -> &[(u32, V)] {
        match self {
            Self::Empty => &[],
            Self::One(entry) => std::slice::from_ref(entry),
            Self::Two(entries) => entries,
            Self::Many(entries) => entries,
        }
    }

    fn first(&self) -> Option<&(u32, V)> { self.as_slice().first() }
    fn last(&self) -> Option<&(u32, V)> { self.as_slice().last() }

    fn pop_last(&mut self) -> Option<(u32, V)> {
        let (remaining, last) = match self {
            Self::Empty => return None,
            Self::One(a) => (Self::Empty, *a),
            Self::Two([a, b]) => (Self::One(*a), *b),
            Self::Many(entries) => {
                let last = entries.pop()?;
                if entries.len() != 2 { return Some(last); }
                (Self::Two([entries[0], entries[1]]), last)
            }
        };
        *self = remaining;
        Some(last)
    }

    fn get_mut(&mut self, key: u32) -> Option<&mut V> {
        match self {
            Self::One((k, v)) if *k == key => Some(v),
            Self::Two(entries) => entries.iter_mut().find(|e| e.0 == key).map(|e| &mut e.1),
            Self::Many(entries) => {
                let i = entries.binary_search_by_key(&key, |e| e.0).ok()?;
                Some(&mut entries[i].1)
            }
            _ => None,
        }
    }

    fn upsert(&mut self, key: u32, init: V, merge: impl FnOnce(&mut V)) {
        let new = (key, init);
        match self {
            Self::Empty => *self = Self::One(new),
            Self::One(a) => match key.cmp(&a.0) {
                std::cmp::Ordering::Equal => merge(&mut a.1),
                std::cmp::Ordering::Less => *self = Self::Two([new, *a]),
                std::cmp::Ordering::Greater => *self = Self::Two([*a, new]),
            },
            Self::Two(entries) => match entries.binary_search_by_key(&key, |e| e.0) {
                Ok(i) => merge(&mut entries[i].1),
                Err(i) => {
                    let mut spill = Vec::with_capacity(4);
                    spill.extend_from_slice(&entries[..i]);
                    spill.push(new);
                    spill.extend_from_slice(&entries[i..]);
                    *self = Self::Many(spill);
                }
            },
            Self::Many(entries) => match entries.binary_search_by_key(&key, |e| e.0) {
                Ok(i) => merge(&mut entries[i].1),
                Err(i) => entries.insert(i, new),
            },
        }
    }
}

#[derive(Debug, Default)]
pub struct CandidateHeadUsages {
    usages: SmallHeadMap<HeadUsages>,
}

impl CandidateHeadUsages {
    pub fn merge_usages(&mut self, other: Self) {
        if other.usages.is_empty() { return; }
        for &(head, usages) in other.usages.as_slice() {
            self.usages.upsert(head, usages, |old| old.add(usages));
        }
    }
}

/// Empty denotes the zero-length path, distinct from an inductive edge.
/// rustc_type_ir/src/search_graph/mod.rs:366.
#[derive(Debug, Clone, Copy)]
struct PathsToNested(u8);

impl PathsToNested {
    const EMPTY: Self = Self(1);
    fn from_path(path: PathKind) -> Self {
        Self(2 << path as u8)
    }
    fn contains(self, path: PathKind) -> bool {
        self.0 & Self::from_path(path).0 != 0
    }
    fn union(&mut self, other: Self) {
        self.0 |= other.0;
    }
    fn extend(self, path: PathKind) -> Self {
        let bit = Self::from_path(path).0;
        let weaker = bit - 1;
        if self.0 & weaker != 0 {
            Self((self.0 & !weaker) | bit)
        } else {
            self
        }
    }
    fn extend_paths(self, paths: Self) -> Self {
        let mut result = Self(0);
        for path in PATHS {
            if paths.contains(path) {
                result.union(self.extend(path));
            }
        }
        result
    }
}

#[derive(Debug, Clone, Copy)]
struct CycleHead {
    paths: PathsToNested,
    usages: HeadUsages,
}

#[derive(Debug, Default, Clone)]
struct CycleHeads(SmallHeadMap<CycleHead>);

impl CycleHeads {
    fn highest(&self) -> Option<usize> { self.0.last().map(|e| e.0 as usize) }
    fn lowest(&self) -> Option<usize> { self.0.first().map(|e| e.0 as usize) }
    fn insert(&mut self, index: u32, paths: PathsToNested, usages: HeadUsages) {
        self.0.upsert(index, CycleHead { paths, usages }, |head| {
            head.paths.union(paths);
            head.usages.add_nested(usages);
        });
    }
}

type NestedMap = HashMap<u32, PathsToNested>;

#[derive(Debug, Default)]
enum NestedGoals {
    #[default]
    Empty,
    Inline { len: u8, entries: [(u32, PathsToNested); 4] },
    Map(NestedMap),
}

impl NestedGoals {
    fn insert(&mut self, input: u32, paths: PathsToNested, free: &mut Vec<NestedMap>) {
        match self {
            Self::Empty => *self = Self::Inline { len: 1, entries: [(input, paths); 4] },
            Self::Inline { len, entries } => {
                let n = *len as usize;
                match entries[..n].binary_search_by_key(&input, |e| e.0) {
                    Ok(i) => entries[i].1.union(paths),
                    Err(i) if n < entries.len() => {
                        entries.copy_within(i..n, i + 1);
                        entries[i] = (input, paths);
                        *len += 1;
                    }
                    Err(_) => {
                        let mut map = free.pop().unwrap_or_else(|| crate::zone_alloc::kept_with(||
                            HashMap::with_capacity_and_hasher(5, Default::default())));
                        map.extend(entries.iter().copied());
                        map.insert(input, paths);
                        *self = Self::Map(map);
                    }
                }
            }
            Self::Map(map) => { map.entry(input).and_modify(|p| p.union(paths)).or_insert(paths); }
        }
    }

    fn as_ref(&self) -> NestedRef<'_> {
        match self {
            Self::Empty => NestedRef::Slice(&[]),
            Self::Inline { len, entries } => NestedRef::Slice(&entries[..*len as usize]),
            Self::Map(map) => NestedRef::Map(map),
        }
    }

    fn extend_child(&mut self, step: PathKind, nested: NestedRef<'_>, free: &mut Vec<NestedMap>) {
        match nested {
            NestedRef::Map(n) => for (&input, &paths) in n { self.insert(input, paths.extend(step), free); },
            NestedRef::Slice(n) => for &(input, paths) in n { self.insert(input, paths.extend(step), free); },
        }
    }

    fn compact(&self) -> Box<[(u32, PathsToNested)]> {
        match self.as_ref() {
            NestedRef::Slice(entries) => Box::from(entries),
            NestedRef::Map(map) => {
                let mut entries: Vec<_> = map.iter().map(|(&k, &p)| (k, p)).collect();
                entries.sort_unstable_by_key(|e| e.0);
                entries.into_boxed_slice()
            }
        }
    }

    fn recycle(self, free: &mut Vec<NestedMap>) {
        if let Self::Map(mut map) = self {
            if free.len() >= 16 { return; }
            // A spill has at least five entries. Its inline u32 key lies in the bucket allocation.
            let ptr = std::ptr::from_ref(map.keys().next().unwrap()).cast();
            if !can_keep_buffer(ptr, map.capacity(), 64) { return; }
            map.clear();
            push_pooled(free, map, 16);
        }
    }
}

#[derive(Clone, Copy)]
enum NestedRef<'a> { Map(&'a NestedMap), Slice(&'a [(u32, PathsToNested)]) }
impl NestedRef<'_> {
    fn is_empty(self) -> bool { matches!(self, Self::Slice([])) }
}

/// rustc_type_ir/src/search_graph/stack.rs:19: only the top entry is mutated;
/// child metadata is propagated when returning (including cache hits).
#[derive(Debug)]
struct StackEntry {
    input: u32,
    step: PathKind,
    available_depth: usize,
    min_reached_available_depth: usize,
    provisional_result: Option<u32>,
    heads: CycleHeads,
    encountered_overflow: bool,
    usages: Option<HeadUsages>,
    candidate_usages: Option<CandidateHeadUsages>,
    nested_goals: NestedGoals,
}

impl StackEntry {
    fn required_depth(&self) -> RequiredDepth { RequiredDepth(self.available_depth - self.min_reached_available_depth) }
}

#[derive(Debug)]
struct ProvisionalCacheEntry {
    encountered_overflow: bool,
    heads: CycleHeads,
    path_from_head: PathKind,
    result: u32,
}

struct EvaluationResult {
    encountered_overflow: bool,
    required_depth: RequiredDepth,
    heads: CycleHeads,
    nested_goals: NestedGoals,
    result: u32,
}

impl EvaluationResult {
    fn finalize(entry: StackEntry, encountered_overflow: bool, result: u32) -> Self {
        Self {
            encountered_overflow,
            required_depth: entry.required_depth(),
            heads: entry.heads,
            nested_goals: entry.nested_goals,
            result,
        }
    }
}

struct Tracked { result: u32, dep_node: DepNodeIndex }

struct CachedResult {
    required_depth: RequiredDepth,
    result: Tracked,
    // Acyclic, fully resolved goals have no path or module notes to replay.
    replay: Option<Box<Replay>>,
}

struct Replay {
    nested_goals: Box<[(u32, PathsToNested)]>,
    misses: Box<[(u32, String)]>,
}

impl CachedResult {
    fn nested(&self) -> &[(u32, PathsToNested)] {
        self.replay.as_ref().map_or(&[], |r| &r.nested_goals)
    }

    fn has_misses(&self) -> bool {
        self.replay.as_ref().is_some_and(|r| !r.misses.is_empty())
    }
}

#[derive(Default)]
struct CacheEntry {
    success: Option<CachedResult>,
    // overflow results are rare: allocated only when one exists
    with_overflow: Option<Box<Vec<(RequiredDepth, CachedResult)>>>,
}

/// rustc_type_ir/src/search_graph/global_cache.rs:19,80: success requires enough
/// depth; stack overflow requires exactly the same available depth.
#[derive(Default)]
pub(in crate::next_solver) struct GlobalCache {
    // The local input id indexes this shard directly (SolverCache::global_shard).
    // Page growth never copies earlier answers under the shard lock.
    pages: Vec<Option<Box<[CacheEntry]>>>,
    len: usize,
    // The declarations every answer here was proved from (None: the resident tables alone).
    universe: Option<CandidateUniverse>,
}

impl GlobalCache {
    const PAGE: usize = 256;

    /// Drops the answers of any other universe: a new declaration can turn each of them.
    pub(super) fn enter(&mut self, universe: Option<CandidateUniverse>) {
        if self.universe != universe {
            *self = Self { universe, ..Self::default() };
        }
    }

    fn get(&self, input: u32) -> Option<&CacheEntry> {
        let i = super::local_index(input);
        Some(&self.pages.get(i / Self::PAGE)?.as_ref()?[i % Self::PAGE])
    }

    fn entry(&mut self, input: u32) -> &mut CacheEntry {
        let i = super::local_index(input);
        let page = i / Self::PAGE;
        if page >= self.pages.len() { self.pages.resize_with(page + 1, || None); }
        let entries = self.pages[page].get_or_insert_with(|| (0..Self::PAGE).map(|_| CacheEntry::default()).collect());
        let e = &mut entries[i % Self::PAGE];
        if e.success.is_none() && e.with_overflow.is_none() { self.len += 1; }
        e
    }

    pub(super) fn mem_stats(&self) -> (usize, usize) {
        let mut b = self.pages.capacity() * std::mem::size_of::<Option<Box<[CacheEntry]>>>();
        let mut n = 0;
        for e in self.pages.iter().flatten().flat_map(|p| p.iter()) {
            b += std::mem::size_of::<CacheEntry>();
            if let Some(o) = &e.with_overflow { b += std::mem::size_of::<Vec<(RequiredDepth, CachedResult)>>() + o.capacity() * std::mem::size_of::<(RequiredDepth, CachedResult)>(); }
            let all = e.success.iter().chain(e.with_overflow.iter().flat_map(|o| o.iter().map(|x| &x.1)));
            for s in all {
                n += 1;
                if let Some(r) = &s.replay {
                    b += std::mem::size_of::<Replay>() + std::mem::size_of_val(&*r.nested_goals)
                        + std::mem::size_of_val(&*r.misses) + r.misses.iter().map(|(_, m)| m.capacity()).sum::<usize>();
                }
            }
        }
        (n, b)
    }
    pub(super) fn len(&self) -> usize {
        self.len
    }
    pub(super) fn remove_misses(&mut self) {
        self.len = 0;
        for e in self.pages.iter_mut().flatten().flat_map(|p| p.iter_mut()) {
            if e.success.as_ref().is_some_and(CachedResult::has_misses) { e.success = None; }
            if let Some(o) = &mut e.with_overflow {
                o.retain(|(_, v)| !v.has_misses());
                if o.is_empty() { e.with_overflow = None; }
            }
            self.len += usize::from(e.success.is_some() || e.with_overflow.is_some());
        }
    }
}

pub struct SearchGraph {
    config: SearchGraphConfig,
    stack: Vec<StackEntry>,
    provisional_cache: HashMap<u32, Vec<ProvisionalCacheEntry>>,
    prov_kept_cap: usize,
    free_nested: Vec<NestedMap>,
}

enum UpdateParent<'a> {
    Ordinary(NestedRef<'a>),
    CycleOnStack(u32),
    ProvisionalCacheHit,
}

#[derive(Clone, Copy)]
enum RebaseReason {
    NoCycleUsages,
    Ambiguity(crate::next_solver::Certainty),
    ReachedFixpoint(Option<PathKind>),
}

impl SearchGraph {
    pub fn recursion_limit(&self) -> usize { self.config.recursion_limit }
    #[inline]
    pub(crate) fn fast_path_depth_budget(&self) -> Option<usize> {
        match self.stack.last() {
            None => Some(self.config.recursion_limit),
            Some(parent) if parent.encountered_overflow => None,
            Some(parent) => parent.available_depth.checked_sub(1),
        }
    }

    #[inline]
    pub(crate) fn note_fast_path_depth(&mut self, needed_depth: usize) {
        if let Some(parent) = self.stack.last_mut() {
            debug_assert!(!parent.encountered_overflow && parent.available_depth > needed_depth);
            parent.min_reached_available_depth = parent.min_reached_available_depth
                .min(parent.available_depth - 1 - needed_depth);
        }
    }

    pub fn new(config: SearchGraphConfig) -> Self {
        assert!(config.fixpoint_step_limit > 0);
        assert!(config.divide_depth_on_overflow > 0);
        Self {
            config,
            stack: Vec::new(),
            provisional_cache: HashMap::default(),
            prov_kept_cap: 0,
            free_nested: Vec::new(),
        }
    }

    pub(crate) fn new_kept(config: SearchGraphConfig) -> Self {
        let mut graph = Self::new(config);
        graph.stack.reserve_exact(32);
        graph.provisional_cache.reserve(16);
        graph.prov_kept_cap = graph.provisional_cache.capacity();
        graph.free_nested.reserve_exact(8);
        graph
    }

    pub(crate) fn reset_for_pool(&mut self) {
        if !std::thread::panicking() { assert!(self.is_empty()); }
        recycle_vec(&mut self.stack, 256);
        recycle_map(&mut self.provisional_cache, self.prov_kept_cap);
        self.prov_kept_cap = self.provisional_cache.capacity();
    }

    pub(crate) fn set_config(&mut self, config: SearchGraphConfig) {
        assert!(config.fixpoint_step_limit > 0 && config.divide_depth_on_overflow > 0);
        self.config = config;
    }

    pub fn is_empty(&self) -> bool {
        if self.stack.is_empty() {
            assert!(self.provisional_cache.is_empty());
            true
        } else {
            false
        }
    }

    pub fn debug_current_depth(&self) -> usize {
        self.stack.len()
    }

    pub(in crate::next_solver) fn push_goal(&mut self, input: u32, step: PathKind, available_depth: usize) {
        self.stack.push(StackEntry {
            input,
            step,
            available_depth,
            min_reached_available_depth: available_depth,
            provisional_result: None,
            heads: CycleHeads::default(),
            encountered_overflow: false,
            usages: None,
            candidate_usages: None,
            nested_goals: NestedGoals::default(),
        });
    }

    fn cycle_path_kind(stack: &[StackEntry], step: PathKind, head: usize) -> PathKind {
        let mut path = step;
        for entry in &stack[head + 1..] {
            path = path.extend(entry.step);
        }
        path
    }

    /// rustc_type_ir/src/search_graph/mod.rs:619. A provisional hit intentionally
    /// carries no nested goals: its applicability is already deterministic.
    fn update_parent_goal(
        stack: &mut [StackEntry],
        free_nested: &mut Vec<NestedMap>,
        step: PathKind,
        min_reachable_available_depth: usize,
        heads: &CycleHeads,
        overflow: bool,
        context: UpdateParent<'_>,
    ) {
        let parent_index = match stack.len().checked_sub(1) {
            Some(i) => i,
            None => return,
        };
        let parent = &mut stack[parent_index];
        parent.min_reached_available_depth = parent.min_reached_available_depth.min(min_reachable_available_depth);
        parent.encountered_overflow |= overflow;
        for &(index, head) in heads.0.as_slice() {
            if let Some(candidate) = &mut parent.candidate_usages {
                let nested = head.usages.nested();
                candidate.usages.upsert(index, nested, |old| old.add(nested));
            }
            if (index as usize) < parent_index {
                parent.heads.insert(index, head.paths.extend(step), head.usages);
            } else {
                assert_eq!(index as usize, parent_index);
                parent.usages.get_or_insert_default().add_nested(head.usages);
            }
        }
        let depends_on_cycle = match context {
            UpdateParent::Ordinary(nested) => {
                parent.nested_goals.extend_child(step, nested, free_nested);
                !nested.is_empty()
            }
            UpdateParent::CycleOnStack(head) => {
                parent.nested_goals.insert(head, PathsToNested::from_path(step), free_nested);
                true
            }
            UpdateParent::ProvisionalCacheHit => true,
        };
        if depends_on_cycle {
            parent.nested_goals.insert(parent.input, PathsToNested::EMPTY, free_nested);
        }
    }

    pub fn enter_single_candidate(&mut self) {
        let previous = self
            .stack
            .last_mut()
            .unwrap()
            .candidate_usages
            .replace(CandidateHeadUsages::default());
        debug_assert!(previous.is_none());
        #[cfg(test)]
        {
            assert!(previous.is_none(), "candidate entered before previous candidate finished");
            CANDIDATE_PAIRS.with(|pairs| { let (enter, finish) = pairs.get(); pairs.set((enter + 1, finish)); });
        }
    }

    pub fn finish_single_candidate(&mut self) -> CandidateHeadUsages {
        let usages = self.stack.last_mut().unwrap().candidate_usages.take().unwrap();
        #[cfg(test)]
        CANDIDATE_PAIRS.with(|pairs| { let (enter, finish) = pairs.get(); pairs.set((enter, finish + 1)); });
        usages
    }

    /// Deliberately mirror rustc_type_ir/src/search_graph/mod.rs:721's copy
    /// semantics: self-head usages are kept; ancestor usages are removed.
    pub fn ignore_candidate_head_usages(&mut self, candidate: CandidateHeadUsages) {
        if candidate.usages.is_empty() { return; }
        let index = self.stack.len() - 1;
        let entry = &mut self.stack[index];
        for &(head_index, usages) in candidate.usages.as_slice() {
            if head_index as usize == index {
                entry.usages.unwrap().ignore(usages);
            } else {
                entry.heads.0.get_mut(head_index).unwrap().usages.ignore(usages);
            }
        }
    }

    /// Explicit paths support coherence's unknown steps and forced ambiguity.
    /// search_graph/mod.rs:774: inspect the root directly; nested goals use the
    /// ordinary search graph, while the root has its own dependency-tracked cache.
    pub(crate) fn evaluate_root_goal_for_proof_tree(delegate: &mut SolverDelegate<'_>, root_depth: usize, input: u32, inspect: &mut crate::next_solver::inspect::ProofTreeBuilder) -> (u32, RequiredDepth) {
        let mut graph = SearchGraphGuard::new(SearchGraphConfig { recursion_limit: root_depth, ..Default::default() });
        graph.push_goal(input, PathKind::Inductive, root_depth);
        let evaluation = graph.evaluate_goal_in_task(delegate, input, inspect);
        evaluation.nested_goals.recycle(&mut graph.free_nested);
        (evaluation.result, evaluation.required_depth)
    }

    /// rustc_type_ir/src/search_graph/mod.rs:759: depth, provisional cache,
    /// global cache, stack cycle, computation, then cache insertion in that order.
    pub(crate) fn evaluate_goal(
        &mut self,
        delegate: &mut SolverDelegate<'_>,
        input: u32,
        step: PathKind,
        lower_available_depth: LowerAvailableDepth,
        inspect: &mut crate::next_solver::inspect::ProofTreeBuilder,
    ) -> u32 {
        // RELAX_SOLVER_WORK_TRACE: each root goal with the goals its evaluation visited
        if self.stack.is_empty() && crate::solver_work::enabled() {
            crate::solver_work::count(crate::solver_work::ROOT_GOALS);
            let g0 = crate::solver_work::get(crate::solver_work::SEARCH_GOALS);
            let r = self.evaluate_goal_inner(delegate, input, step, lower_available_depth, inspect);
            let n = crate::solver_work::get(crate::solver_work::SEARCH_GOALS) - g0;
            super::goal_hist_note(delegate.prog, delegate.tcx, &delegate.query_input(input).canonical.value.goal.predicate, super::HIST_ROOT, n);
            return r;
        }
        self.evaluate_goal_inner(delegate, input, step, lower_available_depth, inspect)
    }

    fn evaluate_goal_inner(
        &mut self,
        delegate: &mut SolverDelegate<'_>,
        input: u32,
        step: PathKind,
        lower_available_depth: LowerAvailableDepth,
        inspect: &mut crate::next_solver::inspect::ProofTreeBuilder,
    ) -> u32 {
        crate::solver_work::count(crate::solver_work::SEARCH_GOALS);
        crate::preempt::point();
        // The root answers with the failed read, whatever is still proved here.
        if delegate.read_error.is_some() && inspect.is_noop() {
            return delegate.result_id((Err(crate::next_solver::NoSolution), Default::default()));
        }
        let available_depth = match self.stack.last() {
            None => self.config.recursion_limit,
            Some(parent) if matches!(lower_available_depth, LowerAvailableDepth::No) => parent.available_depth,
            Some(parent) if parent.available_depth == 0 => {
                let parent = self.stack.last_mut().unwrap();
                parent.encountered_overflow = true;
                parent.nested_goals.insert(parent.input, PathsToNested::EMPTY, &mut self.free_nested);
                return delegate.stack_overflow_result(input);
            }
            Some(parent) if parent.encountered_overflow => {
                parent.available_depth / self.config.divide_depth_on_overflow
            }
            Some(parent) => parent.available_depth - 1,
        };
        if let Some(result) = self.lookup_provisional_cache(input, step, available_depth) { crate::solver_work::count(crate::solver_work::PROVISIONAL_HITS); return result; }
        let cacheable = inspect.is_noop() && !super::super::adt_summary::in_verifier();
        let universe = delegate.tcx.candidate_universe();
        if cacheable {
            if let Some(result) = self.lookup_global_cache(delegate, universe, input, step, available_depth) { crate::solver_work::count(crate::solver_work::GLOBAL_HITS); return result; }
        }
        if let Some(result) = self.check_cycle_on_stack(delegate, input, step, available_depth) {
            return result;
        }
        debug_assert!(!self.stack.iter().any(|entry| entry.input == input));
        self.push_goal(input, step, available_depth);
        let engine = &delegate.tcx.queries.engine;
        let ((evaluation, misses), dep_node) = engine.with_anon_task(&mut || crate::type_queries::collect_misses(|| self.evaluate_goal_in_task(delegate, input, inspect)));
        Self::update_parent_goal(
            &mut self.stack,
            &mut self.free_nested,
            step,
            available_depth.checked_sub(evaluation.required_depth.0).unwrap(),
            &evaluation.heads,
            evaluation.encountered_overflow,
            UpdateParent::Ordinary(evaluation.nested_goals.as_ref()),
        );
        let result = evaluation.result;
        if evaluation.heads.0.is_empty() {
            // A failed read proves nothing, and declarations published meanwhile may have split the proof.
            if cacheable && delegate.read_error.is_none() && delegate.tcx.candidate_universe() == universe {
            let replay = (!misses.is_empty() || !evaluation.nested_goals.as_ref().is_empty())
                .then(|| Box::new(Replay { nested_goals: evaluation.nested_goals.compact(), misses: misses.into() }));
            let cached = CachedResult { result: delegate.mk_tracked(result, dep_node), required_depth: evaluation.required_depth, replay };
            let mut cache = delegate.tcx.queries.solver.global(input, universe);
            let entry = cache.entry(input);
            let previous = if evaluation.encountered_overflow {
                let o = entry.with_overflow.get_or_insert_with(Default::default);
                match o.iter_mut().find(|(d, _)| *d == evaluation.required_depth) {
                    Some((_, slot)) => Some(std::mem::replace(slot, cached)),
                    None => { o.push((evaluation.required_depth, cached)); None }
                }
            } else {
                entry.success.replace(cached)
            };
            if let Some(previous) = previous {
                // An answer that depends on a constant evaluation can differ between two evaluations
                // when that evaluation was a query cycle (E0391, reported once): the newest stands.
                debug_assert!(delegate.get_tracked(&previous.result) == result || delegate.tcx.dcx.has_errors());
            }
            }
        } else {
            crate::solver_work::count(crate::solver_work::CYCLE_RESULTS);
            if crate::solver_work::enabled() {
                let h = evaluation.heads.lowest().unwrap();
                super::goal_hist_note(delegate.prog, delegate.tcx, &delegate.query_input(self.stack[h].input).canonical.value.goal.predicate, super::HIST_HEAD, 1);
                super::goal_hist_add(super::HIST_HEAD_DEPTH, String::new(), format!("head at stack index {} (stack {})", h, self.stack.len().min(4)), 1);
            }
            let path_from_head =
                Self::cycle_path_kind(&self.stack, step, evaluation.heads.highest().unwrap());
            self.provisional_cache
                .entry(input)
                .or_default()
                .push(ProvisionalCacheEntry {
                    encountered_overflow: evaluation.encountered_overflow,
                    heads: evaluation.heads,
                    path_from_head,
                    result,
                });
            // Retain can leave tombstones when it removes the last entries.
            // Remember a resize now, before the effective capacity can fall.
            if self.provisional_cache.capacity() > self.prov_kept_cap {
                self.prov_kept_cap = 0;
            }
        }
        evaluation.nested_goals.recycle(&mut self.free_nested);
        result
    }

    fn check_cycle_on_stack(
        &mut self,
        delegate: &mut SolverDelegate<'_>,
        input: u32,
        step: PathKind,
        available_depth: usize,
    ) -> Option<u32> {
        let mut head_index = None;
        for i in 0..self.stack.len() {
            if self.stack[i].input == input {
                head_index = Some(i);
                break;
            }
        }
        let index = head_index?;
        let path = Self::cycle_path_kind(&self.stack, step, index);
        let mut usages = HeadUsages::default();
        usages.add_usage(path);
        let mut heads = CycleHeads::default();
        heads.insert(u32::try_from(index).expect("cycle head index exceeds u32"), PathsToNested::from_path(step), usages);
        Self::update_parent_goal(
            &mut self.stack,
            &mut self.free_nested,
            step,
            available_depth,
            &heads,
            false,
            UpdateParent::CycleOnStack(input),
        );
        Some(match self.stack[index].provisional_result {
            Some(result) => result,
            None => delegate.initial_provisional_result(path, input),
        })
    }

    fn lookup_provisional_cache(&mut self, input: u32, step: PathKind, available_depth: usize) -> Option<u32> {
        let entries = self.provisional_cache.get(&input)?;
        for entry in entries {
            let head_index = entry.heads.highest().unwrap();
            if entry.encountered_overflow {
                match self.stack.last().unwrap().heads.lowest() {
                    Some(lowest) if lowest <= head_index => {}
                    _ => continue,
                }
            }
            if entry.path_from_head == Self::cycle_path_kind(&self.stack, step, head_index) {
                Self::update_parent_goal(
                    &mut self.stack,
                    &mut self.free_nested,
                    step,
                    available_depth,
                    &entry.heads,
                    entry.encountered_overflow,
                    UpdateParent::ProvisionalCacheHit,
                );
                return Some(entry.result);
            }
        }
        None
    }

    /// rustc_type_ir/src/search_graph/mod.rs:1135: replaying a global entry must
    /// neither encounter a stack cycle nor use an applicable provisional entry.
    fn candidate_is_applicable(&self, step: PathKind, nested: &[(u32, PathsToNested)]) -> bool {
        if nested.is_empty() {
            return true;
        }
        for entry in &self.stack {
            if nested.binary_search_by_key(&entry.input, |e| e.0).is_ok() {
                return false;
            }
        }
        for &(input, paths) in nested {
            if let Some(entries) = self.provisional_cache.get(&input) {
                for entry in entries {
                    if entry.encountered_overflow {
                        continue;
                    }
                    let path = Self::cycle_path_kind(&self.stack, step, entry.heads.highest().unwrap());
                    if paths.extend(path).contains(entry.path_from_head) {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn lookup_global_cache(&mut self, delegate: &SolverDelegate<'_>, universe: Option<CandidateUniverse>, input: u32, step: PathKind, depth: usize) -> Option<u32> {
        let cache = delegate.tcx.queries.solver.global(input, universe);
        let entry = cache.get(input)?;
        let mut selected = None;
        if let Some(success) = &entry.success {
            if depth >= success.required_depth.0 && self.candidate_is_applicable(step, success.nested()) {
                selected = Some((success, false));
            }
        }
        if selected.is_none() {
            if let Some(overflow) = entry.with_overflow.as_ref().and_then(|o| o.iter().find(|(d, _)| *d == RequiredDepth(depth)).map(|e| &e.1)) {
                if self.candidate_is_applicable(step, overflow.nested()) {
                    selected = Some((overflow, true));
                }
            }
        }
        let (cached, overflow) = selected?;
        if let Some(r) = &cached.replay { crate::program::note_misses(&r.misses); }
        Self::update_parent_goal(
            &mut self.stack,
            &mut self.free_nested,
            step,
            depth.checked_sub(cached.required_depth.0).unwrap(),
            &CycleHeads::default(),
            overflow,
            UpdateParent::Ordinary(NestedRef::Slice(cached.nested())),
        );
        Some(delegate.get_tracked(&cached.result))
    }

    fn clear_dependent_provisional_results_for_rerun(&mut self) {
        let rerun_index = self.stack.len();
        self.provisional_cache.retain(|_, entries| {
            entries.retain(|entry| {
                let &(head, data) = entry.heads.0.last().unwrap();
                head as usize != rerun_index || data.usages.is_empty()
            });
            !entries.is_empty()
        });
    }

    /// rustc_type_ir/src/search_graph/mod.rs:962: rebase all dependencies onto
    /// the popped head's own heads, checking that every cycle keeps its kind.
    /// mod.rs:1100: retain dependent responses only when already ambiguous
    /// with the same ambiguity kind; never synthesize a replacement response.
    fn rebase_provisional_cache_entries(&mut self, delegate: &mut SolverDelegate<'_>, popped: &StackEntry, reason: RebaseReason) {
        let popped_index = self.stack.len();
        let stack = &self.stack;
        self.provisional_cache.retain(|_, entries| {
            entries.retain_mut(|entry| {
                if entry.heads.highest().unwrap() != popped_index {
                    assert!(entry.heads.highest().unwrap() < popped_index);
                    return true;
                }
                let (_, popped_head) = entry.heads.0.pop_last().unwrap();
                if popped_head.usages.is_empty() {
                    for &(index, _) in popped.heads.0.as_slice() {
                        entry
                            .heads
                            .insert(index, PathsToNested::EMPTY, HeadUsages::default());
                    }
                } else {
                    let ep = popped_head.paths;
                    for &(index, head) in popped.heads.0.as_slice() {
                        let ph = head.paths;
                        let hp = Self::cycle_path_kind(stack, popped.step, index as usize);
                        let he = hp.extend(entry.path_from_head);
                        for ph_path in PATHS {
                            if !ph.contains(ph_path) {
                                continue;
                            }
                            let hph = hp.extend(ph_path);
                            for ep_path in PATHS {
                                if !ep.contains(ep_path) {
                                    continue;
                                }
                                let heph = ep_path.extend(he).extend(ph_path);
                                if hph != heph {
                                    return false;
                                }
                            }
                        }
                        entry.heads.insert(index, ep.extend_paths(ph), head.usages);
                    }
                    match reason {
                        RebaseReason::NoCycleUsages => return false,
                        RebaseReason::Ambiguity(info) => {
                            if delegate.is_ambiguous_result(entry.result) != Some(info) { return false; }
                        }
                        RebaseReason::ReachedFixpoint(None) => {}
                        RebaseReason::ReachedFixpoint(Some(path)) => {
                            if !popped_head.usages.is_single(path) {
                                return false;
                            }
                        }
                    }
                }
                let Some(head) = entry.heads.highest() else {
                    return false;
                };
                entry.path_from_head =
                    entry
                        .path_from_head
                        .extend(Self::cycle_path_kind(stack, popped.step, head));
                true
            });
            !entries.is_empty()
        });
    }

    /// rustc_type_ir/src/search_graph/mod.rs:1314: rerun every cycle head, carry
    /// depth/nested-goal/dependency metadata across iterations, and reset usages.
    fn evaluate_goal_in_task(&mut self, delegate: &mut SolverDelegate<'_>, input: u32, inspect: &mut crate::next_solver::inspect::ProofTreeBuilder) -> EvaluationResult {
        let mut encountered_overflow = false;
        let mut iteration = 0;
        loop {
            let result = delegate.compute(self, input, inspect);
            let mut entry = self.stack.pop().unwrap();
            assert_eq!(entry.input, input);
            assert!(entry.candidate_usages.is_none(), "unfinished candidate");
            encountered_overflow |= entry.encountered_overflow;
            let Some(usages) = entry.usages else {
                return EvaluationResult::finalize(entry, encountered_overflow, result);
            };
            let fixpoint = match entry.provisional_result {
                Some(previous) if previous == result => Some(None),
                Some(_) => None,
                None => match delegate.is_initial_provisional_result(result) {
                    Some(path) if usages.is_single(path) => Some(Some(path)),
                    _ => None,
                },
            };
            let reason = if let Some(fixpoint) = fixpoint {
                Some(RebaseReason::ReachedFixpoint(fixpoint))
            } else if usages.is_empty() {
                Some(RebaseReason::NoCycleUsages)
            } else {
                delegate.is_ambiguous_result(result).map(RebaseReason::Ambiguity)
            };
            if let Some(reason) = reason {
                self.rebase_provisional_cache_entries(delegate, &entry, reason);
                return EvaluationResult::finalize(entry, encountered_overflow, result);
            }
            iteration += 1;
            crate::solver_work::count(crate::solver_work::RERUNS);
            if crate::solver_work::enabled() {
                let kind = match &delegate.result(result).0 { Ok(r) => { let ec = delegate.tcx.queries.solver.external_constraints(r.value.external_constraints); let rc: String = format!("{:?}", ec.region_constraints).chars().take(160).collect(); format!("{:?} id={} rc={} op={} ng={} vars={:?}", r.value.certainty, crate::next_solver::response_values_are_identity(&delegate.tcx.tys, r, false), rc, ec.opaque_types.len(), ec.normalization_nested_goals.len(), delegate.tcx.tys.list(r.var_kinds).len()) } Err(_) => "NoSolution".to_string() };
                let prev = entry.provisional_result.map_or("initial".to_string(), |p| if p == result { "same".into() } else { "changed".into() });
                let (_, l) = super::goal_label(delegate.prog, delegate.tcx, &delegate.query_input(input).canonical.value.goal.predicate);
                super::goal_hist_add(5, String::new(), format!("{} -> {} usages {:?}: {}", prev, kind, usages.0, l), 1);
            }
            if iteration >= self.config.fixpoint_step_limit {
                let result = delegate.fixpoint_overflow_result(input);
                let kind = delegate.is_ambiguous_result(result).expect("fixpoint overflow must be ambiguous");
                self.rebase_provisional_cache_entries(delegate, &entry, RebaseReason::Ambiguity(kind));
                return EvaluationResult::finalize(entry, encountered_overflow, result);
            }
            self.clear_dependent_provisional_results_for_rerun();
            entry.provisional_result = Some(result);
            entry.encountered_overflow = false;
            entry.usages = Some(HeadUsages::default());
            self.stack.push(entry);
        }
    }
}



impl SolverDelegate<'_> {
    fn mk_tracked(&self, result: u32, dep_node: DepNodeIndex) -> Tracked { Tracked { result, dep_node } }
    fn get_tracked(&self, tracked: &Tracked) -> u32 {
        self.tcx.queries.engine.read_index(tracked.dep_node);
        tracked.result
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static CANDIDATE_PAIRS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn instance_cache_retires_only_answers_with_misses() {
        let engine = crate::query::QueryEngine::new();
        let make = |result, missing: bool| {
            let (_, dep_node) = engine.with_anon_task(&mut || ());
            let replay = missing.then(|| Box::new(Replay {
                nested_goals: Box::default(), misses: Box::new([(0, "module".into())]),
            }));
            CachedResult { result: Tracked { result, dep_node }, required_depth: RequiredDepth(1), replay }
        };
        let mut cache = GlobalCache::default();
        let later = 2 * GlobalCache::PAGE as u32;
        cache.entry(0).success = Some(make(1, false));
        cache.entry(later).success = Some(make(2, true));
        assert!(cache.get(later / 2).is_none());
        cache.entry(later).with_overflow = Some(Box::new(vec![(RequiredDepth(1), make(3, false))]));
        cache.entry(later + 1).success = Some(make(4, true));
        assert_eq!(cache.len(), 3);
        cache.remove_misses();
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(0).unwrap().success.as_ref().unwrap().result.result, 1);
        let row = cache.get(later).unwrap();
        assert!(row.success.is_none());
        assert_eq!(row.with_overflow.as_ref().unwrap()[0].1.result.result, 3);
        assert!(cache.get(later + 1).unwrap().success.is_none());
    }

    #[test]
    fn small_head_map_empty_one_two_many_sorted_and_pop_last() {
        fn check(map: &SmallHeadMap<u32>, reference: &BTreeMap<u32, u32>) {
            let sorted: Vec<_> = reference.iter().map(|(&k, &v)| (k, v)).collect();
            assert_eq!(map.as_slice(), sorted);
            assert_eq!(map.first(), sorted.first());
            assert_eq!(map.last(), sorted.last());
            assert_eq!(map.is_empty(), sorted.is_empty());
            assert!(match map {
                SmallHeadMap::Empty => sorted.is_empty(),
                SmallHeadMap::One(_) => sorted.len() == 1,
                SmallHeadMap::Two(_) => sorted.len() == 2,
                SmallHeadMap::Many(_) => sorted.len() >= 3,
            });
        }
        for third in [1, 3, 5] {
            let mut map = SmallHeadMap::default();
            let mut reference = BTreeMap::new();
            check(&map, &reference);
            for k in [4, 4, 2, 4, 2, third, third, 0, u32::MAX] {
                map.upsert(k, 1, |v| *v += 1);
                *reference.entry(k).or_default() += 1;
                *map.get_mut(k).unwrap() += 10;
                *reference.get_mut(&k).unwrap() += 10;
                assert!(map.get_mut(999).is_none());
                check(&map, &reference);
            }
            while !reference.is_empty() {
                assert_eq!(map.pop_last(), reference.pop_last());
                check(&map, &reference);
            }
            assert_eq!(map.pop_last(), None);
        }
    }

    #[test]
    fn nested_goals_inline_to_map_spill_and_compact_deterministic() {
        let mut free = Vec::new();
        for n in [0, 1, 4, 5, 16, 5, 65] {
            let mut goals = NestedGoals::Empty;
            let mut reference = BTreeMap::<u32, u8>::new();
            let had_spill = !free.is_empty();
            for key in (0..n).rev() {
                for step in [PathKind::Inductive, PathKind::Coinductive] {
                    let paths = PathsToNested::from_path(step);
                    goals.insert(key, paths, &mut free);
                    *reference.entry(key).or_default() |= paths.0;
                }
            }
            assert!(matches!((&goals, n), (NestedGoals::Empty, 0) |
                (NestedGoals::Inline { .. }, 1..=4) | (NestedGoals::Map(_), 5..)));
            if n > 4 && had_spill { assert!(free.is_empty(), "spill must take the idle map"); }
            let expected: Vec<_> = reference.into_iter().collect();
            let compact = goals.compact();
            assert_eq!(compact.iter().map(|&(k, p)| (k, p.0)).collect::<Vec<_>>(), expected);
            let mut replay = NestedGoals::Empty;
            replay.extend_child(PathKind::Inductive, NestedRef::Slice(&compact), &mut free);
            assert_eq!(replay.compact().iter().map(|&(k, p)| (k, p.0)).collect::<Vec<_>>(), expected);
            goals.recycle(&mut free);
            if n == 5 { assert_eq!(free.len(), 1, "small spill must be returned"); }
            if n == 65 { assert!(free.is_empty(), "oversized spill must be dropped"); }
        }
    }
}
