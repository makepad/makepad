// ported from N:rustc_middle/src/dep_graph/graph.rs @8d1a764
//! Demand-driven, revisioned queries. Providers are ordinary functions; typed values
//! and key interners live in `QueryTable`, while this engine sees only `QueryId`.
//! The caller's force function dispatches a kind and its interned key back to a query.
//! rustc_middle/src/dep_graph/dep_node.rs:160 uses a per-kind force vtable.
//!
//! One engine owns one set of tables. Input registration and edits need `&mut` access
//! to the engine, so no query can overlap an edit. The owning context must update its
//! input values under that same exclusive borrow. Providers must propagate query errors
//! and must read all result-affecting state through queries or registered inputs.

#![cfg_attr(any(relax, relax_unwind), relax(hot))]

mod dep_graph;
mod job;
mod once;
mod table;

pub use dep_graph::{DepKind, DepNode, DepNodeColor, DepNodeIndex, Fingerprint};
pub use table::{QueryTable, RECOMPUTED_VALUES, RETIRED_VALUES};
pub use job::{set_wait_hook, WaitHook};
pub use once::init_once;
pub use dep_graph::{context_ptr, swap_context};

use crate::fxhash::HashMap;
use dep_graph::{AnonIndex, DepGraph, TaskDeps, TaskGuard, TaskPool};
use job::{ActiveJob, Claim, Jobs};
use std::sync::atomic::{AtomicU64, Ordering};
use relax_session::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct QueryId {
    pub kind: u16,
    pub key: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cycle {
    /// The first query is repeated at the end to show the closing edge.
    pub stack: Vec<QueryId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryError {
    Cycle(Cycle),
    MissingInput(QueryId),
    MissingQuery(QueryId),
    IdentityConflict(QueryId),
    KindConflict(u16),
    WrongEngine,
    ForceDidNotComplete(QueryId),
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Default)]
struct State {
    graph: DepGraph,
    // Zero denotes an input kind; other owners are typed table identities.
    kinds: HashMap<u16, u64>,
}

pub struct QueryEngine {
    id: u64,
    revision: u64,
    incremental: bool,
    state: Mutex<State>,
    // Apart from `state`: a one-shot compilation computes its queries without the graph's lock.
    // Lock order: waits, a job shard, `state`.
    jobs: Jobs,
    task_reads: TaskPool,
    empty_anon: std::sync::OnceLock<DepNodeIndex>,
    anon_index: std::sync::OnceLock<AnonIndex>,
}

thread_local! {
    /// The input nodes this thread read (index, fingerprint), for one engine at one revision:
    /// every query reads inputs, so taking `state` for each read serialised the parallel
    /// `makepad check`, and one map shared by its threads bounced its lock between their cores.
    /// Inputs change only through `set_input` (`&mut self`), which starts a revision when one
    /// changes.
    static INPUTS_SEEN: std::cell::RefCell<(u64, u64, HashMap<QueryId, (DepNodeIndex, Fingerprint)>)> =
        std::cell::RefCell::new((0, 0, HashMap::default()));
}

impl Default for QueryEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl QueryEngine {
    pub fn new() -> Self {
        Self {
            id: next_id(),
            revision: 1,
            incremental: true,
            state: Mutex::new(State::default()),
            jobs: Jobs::new(),
            task_reads: TaskPool::new(),
            empty_anon: Default::default(),
            anon_index: Default::default(),
        }
    }

    /// A one-shot compilation only reuses values within the same revision.
    /// This is irreversible: after any input change even queries computed
    /// before the switch can transitively depend on an unrecorded read.
    pub fn disable_incremental(&mut self) {
        self.incremental = false;
    }

    pub fn incremental(&self) -> bool { self.incremental }

    /// Exact backing capacities for the graph's compact stores. Called by the
    /// opt-in memory report, never on the query hit path.
    pub fn mem_lines(&self) -> Vec<(String, u64)> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut lines = state.graph.mem_lines();
        // A cold anon insertion takes its shard lock before it takes state.
        drop(state);
        self.jobs.mem_lines(&mut lines);
        let (nodes, bytes) = self.anon_index.get().map_or((0, 0), AnonIndex::mem_stats);
        lines.push((format!("query graph anon ({nodes})"), bytes as u64));
        for (name, bytes) in &mut lines { name.push_str(&format!("; bytes={bytes}")); }
        lines
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn claim_kind(&self, kind: u16, owner: u64) -> Result<(), QueryError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&existing) = state.kinds.get(&kind) {
            if existing != owner {
                return Err(QueryError::KindConflict(kind));
            }
        } else {
            state.kinds.insert(kind, owner);
        }
        Ok(())
    }

    fn intern(&self, query: QueryId, key: Fingerprint, eval_always: bool) -> Result<DepNodeIndex, QueryError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let index = state.graph.intern(query, key, eval_always)?;
        Ok(index)
    }

    /// The owner assigns an input key index and supplies its stable identity separately.
    pub fn register_input(&mut self, kind: u16, key: u32, stable_key: Fingerprint) -> Result<(), QueryError> {
        self.claim_kind(kind, 0)?;
        self.intern(QueryId { kind, key }, stable_key, true)?;
        Ok(())
    }

    /// Each changed input starts a revision. Equal fingerprints leave the revision alone.
    /// Inputs are eval_always roots (rustc_middle/src/dep_graph/graph.rs:334,921).
    pub fn set_input(&mut self, kind: u16, key: u32, fingerprint: Fingerprint) -> Result<(), QueryError> {
        let query = QueryId { kind, key };
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        let index = state.graph.find(query).ok_or(QueryError::MissingInput(query))?;
        if !state.graph.eval_always(index) {
            return Err(QueryError::KindConflict(kind));
        }
        if state.graph.fingerprint(index) == Some(fingerprint) {
            return Ok(());
        }
        self.revision = self.revision.checked_add(1).expect("query revision limit");
        if let Some(anon) = self.anon_index.get_mut() {
            anon.clear_for_new_revision();
        }
        state.graph.set_fingerprint(index, self.revision, fingerprint);
        state.graph.compact();
        Ok(())
    }

    pub fn input(&self, kind: u16, key: u32) -> Result<Fingerprint, QueryError> {
        let query = QueryId { kind, key };
        // (a query run by a thread-local destructor reads past the map's own teardown)
        let seen = INPUTS_SEEN.try_with(|c| {
            let c = c.borrow();
            if c.0 == self.id && c.1 == self.revision { c.2.get(&query).copied() } else { None }
        }).ok().flatten();
        let (index, fingerprint) = match seen {
            Some(x) => x,
            None => {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let index = state.graph.find(query).ok_or(QueryError::MissingInput(query))?;
                if !state.graph.eval_always(index) {
                    return Err(QueryError::KindConflict(kind));
                }
                let x = (index, state.graph.fingerprint(index).ok_or(QueryError::MissingInput(query))?);
                drop(state);
                let _ = INPUTS_SEEN.try_with(|c| {
                    // the system heap: the map outlives any one compile on this thread
                    let _k = crate::zone_alloc::kept();
                    let mut c = c.borrow_mut();
                    if c.0 != self.id || c.1 != self.revision {
                        *c = (self.id, self.revision, HashMap::default());
                    }
                    c.2.insert(query, x);
                });
                x
            }
        };
        self.read_index(index);
        Ok(fingerprint)
    }

    /// rustc_middle/src/ty/context/tls.rs:49-58: an independent context owns
    /// its task stack. Nested compiler invocations restore the enclosing query.
    pub fn enter_context<R>(&self, op: impl FnOnce() -> R) -> R {
        if dep_graph::in_context(self.id) { return op(); }
        let frame = TaskDeps::new(self.id, None, false);
        let _guard = TaskGuard::enter(&frame, &self.task_reads);
        op()
    }

    /// Every value read, including a memo hit, passes here (graph.rs:450 in rustc).
    pub fn read_index(&self, index: DepNodeIndex) {
        if self.incremental { dep_graph::read_index(self.id, index, &self.task_reads); }
    }

    fn empty_anon(&self) -> DepNodeIndex {
        *self.empty_anon.get_or_init(|| {
            crate::solver_work::count(crate::solver_work::ANON_LOCKS);
            let (key, _) = dep_graph::anon_fingerprint(0, &[]);
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.graph.push_anon(0, key, &[])
        })
    }

    /// graph.rs:347-365,405-481: retain the task's ordered reads and record
    /// its node in the caller. Cached consumers must call read_index again.
    pub fn with_anon_task<R>(&self, op: &mut dyn FnMut() -> R) -> (R, DepNodeIndex) {
        crate::solver_work::count(crate::solver_work::ANON_TASKS);
        if !self.incremental { return (op(), self.empty_anon()); }
        let frame = TaskDeps::new(self.id, dep_graph::current_job(self.id), true);
        let task = TaskGuard::enter(&frame, &self.task_reads);
        let result = op();
        let mut index = None;
        task.with_reads(&mut |reads| {
            index = Some(match reads {
                [only] => DepNodeIndex(*only),
                [] => self.empty_anon(),
                _ => self.anon_index.get_or_init(AnonIndex::new).intern(self.revision, reads, |key| {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.graph.push_anon(self.revision, key, reads)
                }),
            });
        });
        drop(task);
        let index = index.unwrap();
        self.read_index(index);
        (result, index)
    }

    /// Registers this thread as the runner of `query`, or says why it need not run it.
    fn claim(&self, query: QueryId, index: DepNodeIndex, parent: Option<QueryId>) -> Result<Claim, QueryError> {
        let mut shard = self.jobs.shard(query);
        if let Some(error) = shard.error(query, self.revision) { return Err(error.clone()); }
        if let Some(wait) = shard.wait(query) { return Ok(wait); }
        let mut validate = false;
        if self.incremental {
            // Under the shard's lock: `finish` publishes to the graph before it retires the job, so
            // a query with no job here is either complete in the graph or nobody's.
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.graph.revision(index, false) == self.revision { return Ok(Claim::Done); }
            // A new node has no earlier reads to validate. Only its active
            // job can publish a fingerprint while this revision is live.
            validate = state.graph.nodes[index.0 as usize].has_fingerprint();
        }
        shard.start(query, parent);
        Ok(Claim::Run { validate })
    }

    fn with_task(
        &self,
        query: QueryId,
        index: DepNodeIndex,
        compute: &mut dyn FnMut() -> Result<Fingerprint, QueryError>,
        force: &dyn Fn(QueryId) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        loop {
            let parent = dep_graph::current_job(self.id);
            let validate = match self.claim(query, index, parent)? {
                Claim::Done => return Ok(()),
                Claim::Run { validate } => validate,
                Claim::Wait { latch, runner } => {
                    let completion = {
                        let _blocked = parent.map(|parent| self.jobs.block(parent, query, &latch)).transpose()?;
                        latch.wait(runner)
                    };
                    match completion {
                        job::Completion::Value(result) => return result,
                        job::Completion::Retry => { crate::preempt::point(); continue; },
                    }
                }
            };
            let job = ActiveJob { engine: self, query, index };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // Validation must not leak forced dependencies into the caller's read set.
                let frame = TaskDeps::new(self.id, Some(query), false);
                let task = TaskGuard::enter(&frame, &self.task_reads);
                let computed = (|| {
                    if validate && self.try_mark_green(index, force)? { return Ok(None); }
                    if self.incremental { task.record(); }
                    compute().map(Some)
                })();
                let mut wake = None;
                task.with_reads(&mut |reads| wake = job.finish(&computed, reads));
                (computed.map(|_| ()), wake)
            }));
            match result {
                Ok((result, wake)) => {
                    // Wake after releasing the engine's locks and restoring the caller's task.
                    if let Some(latch) = wake { latch.complete(job::Completion::Value(result.clone())); }
                    return result;
                }
                Err(payload) => {
                    // The task/read frame has already dropped, before waiters may retry.
                    job.cancel();
                    std::panic::resume_unwind(payload);
                }
            }
        }
    }

    /// Walk previous reads in order, stopping at the first changed dependency.
    /// rustc_middle/src/dep_graph/graph.rs:897,921,938 (try_mark_previous_green).
    /// Compare change revisions against this node's verification revision, not just
    /// this revision's color: lazy nodes may have missed intermediate revisions.
    fn try_mark_green(&self, index: DepNodeIndex, force: &dyn Fn(QueryId) -> Result<(), QueryError>) -> Result<bool, QueryError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.graph.nodes[index.0 as usize].has_fingerprint() { return Ok(false); }
        let verified_at = state.graph.revision(index, false);
        let edges = state.graph.read_edges(index);
        for edge in 0..edges.len() {
            // Keep validation's critical sections short even for large read sets.
            // Common small tasks inspect their current dependencies with one lock;
            // larger tasks release it periodically, and forcing always runs unlocked.
            if edge != 0 && edge % 16 == 0 {
                drop(state);
                state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            }
            let dep = DepNodeIndex(edges.get(&state.graph, edge));
            if state.graph.eval_always(dep) || state.graph.revision(dep, false) == self.revision {
                if state.graph.revision(dep, true) > verified_at { return Ok(false); }
                continue;
            }
            let query = state.graph.query(dep);
            drop(state);
            let Some(query) = query else {
                if !self.try_mark_green(dep, force)? { return Ok(false); }
                state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                continue;
            };
            force(query)?;
            state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.graph.revision(dep, false) != self.revision {
                return Err(QueryError::ForceDidNotComplete(query));
            }
            if state.graph.revision(dep, true) > verified_at { return Ok(false); }
        }
        state.graph.set_revision(index, false, self.revision);
        Ok(true)
    }

    pub fn dep_node(&self, query: QueryId) -> Option<DepNode> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let index = state.graph.find(query)?;
        Some(state.graph.identity(index))
    }

    pub fn dependencies(&self, query: QueryId) -> Vec<QueryId> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut result = Vec::new();
        if let Some(index) = state.graph.find(query) {
            for &edge in state.graph.reads(index) {
                if let Some(query) = state.graph.query(DepNodeIndex(edge)) { result.push(query); }
            }
        }
        result
    }

    pub fn color(&self, query: QueryId) -> DepNodeColor {
        if self.jobs.error(query, self.revision).is_some() { return DepNodeColor::Red; }
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(index) = state.graph.find(query) else { return DepNodeColor::Unknown };
        let node = &state.graph.nodes[index.0 as usize];
        if !node.has_fingerprint() || (!state.graph.eval_always(index) && state.graph.revision(index, false) != self.revision) {
            DepNodeColor::Unknown
        } else if state.graph.revision(index, true) == self.revision {
            DepNodeColor::Red
        } else {
            DepNodeColor::Green
        }
    }
}

#[cfg(test)]
mod tests;

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    table::reset_statics();
}
