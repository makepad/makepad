use super::{dep_graph, Cycle, DepNodeIndex, Fingerprint, QueryEngine, QueryError, QueryId};
use crate::fxhash::HashMap;
use crate::CachePadded;
use std::sync::Arc;
use relax_session::sync::{Condvar, Mutex, MutexGuard};

/// Only live jobs occupy storage; a latch is allocated only on contention.
/// rustc_middle/src/query/job.rs:17,35 uses the same lazy latch ownership.
pub(super) struct QueryJob {
    /// the thread running it (WaitHook::me; 0 without a hook)
    pub runner: u64,
    /// The job that runs this one synchronously and so waits for it.
    pub parent: Option<QueryId>,
    pub latch: Option<Arc<QueryLatch>>,
}

/// What a caller of a query does about it (`QueryEngine::claim`).
pub(super) enum Claim {
    Done,
    /// The caller is the query's runner now.
    Run { validate: bool },
    Wait { latch: Arc<QueryLatch>, runner: u64 },
}

const JOB_SHARDS: usize = 64;

#[derive(Default)]
pub(super) struct JobShard {
    /// The running queries: a job is here from `start` until it is retired.
    pub jobs: HashMap<QueryId, QueryJob>,
    /// The revision a query failed in, and how.
    pub errors: HashMap<QueryId, (u64, QueryError)>,
}

impl JobShard {
    pub fn error(&self, query: QueryId, revision: u64) -> Option<&QueryError> {
        self.errors.get(&query).filter(|(at, _)| *at == revision).map(|(_, error)| error)
    }

    pub fn wait(&mut self, query: QueryId) -> Option<Claim> {
        let job = self.jobs.get_mut(&query)?;
        let latch = Arc::clone(job.latch.get_or_insert_with(|| Arc::new(QueryLatch::new())));
        Some(Claim::Wait { latch, runner: job.runner })
    }

    pub fn start(&mut self, query: QueryId, parent: Option<QueryId>) {
        let previous = self.jobs.insert(query, QueryJob { runner: runner_id(), parent, latch: None });
        debug_assert!(previous.is_none());
    }
}

/// A job blocked on another thread's: `waiter` waits for the run of `target` that `latch` ends.
struct Blocked {
    waiter: QueryId,
    target: QueryId,
    latch: Arc<QueryLatch>,
}

/// The running queries, sharded by id: starting and finishing one takes its shard's lock only.
/// Every thread that blocks on another's query takes `waits` first.
pub(super) struct Jobs {
    shards: Box<[CachePadded<Mutex<JobShard>>]>,
    waits: Mutex<Vec<Blocked>>,
}

impl Jobs {
    pub fn new() -> Self {
        Self {
            shards: (0..JOB_SHARDS).map(|_| CachePadded::new(Mutex::new(JobShard::default()))).collect(),
            waits: Mutex::new(Vec::new()),
        }
    }

    pub fn shard(&self, query: QueryId) -> MutexGuard<'_, JobShard> {
        let shard = (dep_graph::hash(&query) >> 48) as usize % JOB_SHARDS;
        self.shards[shard].lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn error(&self, query: QueryId, revision: u64) -> Option<QueryError> {
        self.shard(query).error(query, revision).cloned()
    }

    pub fn has_errors(&mut self) -> bool {
        self.shards.iter_mut().any(|shard| !shard.get_mut().unwrap_or_else(|e| e.into_inner()).errors.is_empty())
    }

    #[cfg(test)]
    pub fn waiting(&self) -> usize { self.waits.lock().unwrap().len() }

    pub fn mem_lines(&self, lines: &mut Vec<(String, u64)>) {
        let (mut jobs, mut errors) = ((0, 0), (0, 0));
        for shard in &self.shards {
            let shard = shard.lock().unwrap_or_else(|e| e.into_inner());
            jobs = (jobs.0 + shard.jobs.len(), jobs.1 + dep_graph::map_bytes(&shard.jobs));
            errors = (errors.0 + shard.errors.len(), errors.1 + dep_graph::map_bytes(&shard.errors));
        }
        lines.push((format!("query jobs ({} active)", jobs.0), jobs.1 + std::mem::size_of_val(&*self.shards) as u64));
        lines.push((format!("query graph errors ({})", errors.0), errors.1));
    }

    /// Records that `waiter` blocks until `latch` ends this run of `target`, or finds the cycle
    /// that wait would close. The check and the record share the `waits` lock, so of the threads
    /// closing a cycle the last sees the others' waits. rustc_query_impl/src/job.rs:119,131,159.
    ///
    /// The walk goes from `waiter` to the jobs waiting for it: the parent that runs a job, and the
    /// jobs blocked on it. None of them can finish while it is waited for, so they hold still.
    pub fn block(&self, waiter: QueryId, target: QueryId, latch: &Arc<QueryLatch>) -> Result<BlockedGuard<'_>, QueryError> {
        let mut waits = self.waits.lock().unwrap_or_else(|e| e.into_inner());
        // each job reached, with the job it waits for
        let mut waits_for: HashMap<QueryId, QueryId> = HashMap::default();
        waits_for.insert(waiter, target);
        let mut reached = vec![waiter];
        while let Some(query) = reached.pop() {
            let (parent, current) = match self.shard(query).jobs.get(&query) {
                Some(job) => (job.parent, job.latch.clone()),
                None => continue,
            };
            // A latch names one run: a wait for an earlier run of the same query is over.
            let same_run = |latch: &Arc<QueryLatch>| current.as_ref().is_some_and(|current| Arc::ptr_eq(current, latch));
            if query == target && same_run(latch) {
                let mut stack = vec![waiter];
                let mut next = target;
                while next != waiter {
                    stack.push(next);
                    next = waits_for[&next];
                }
                stack.push(waiter);
                return Err(QueryError::Cycle(Cycle { stack }));
            }
            let blocked = waits.iter().filter(|b| b.target == query && same_run(&b.latch)).map(|b| b.waiter);
            for next in parent.into_iter().chain(blocked) {
                waits_for.entry(next).or_insert_with(|| {
                    reached.push(next);
                    query
                });
            }
        }
        waits.push(Blocked { waiter, target, latch: Arc::clone(latch) });
        Ok(BlockedGuard { jobs: self, waiter, latch: Arc::as_ptr(latch) })
    }
}

pub(super) struct BlockedGuard<'a> {
    jobs: &'a Jobs,
    waiter: QueryId,
    latch: *const QueryLatch,
}

impl Drop for BlockedGuard<'_> {
    fn drop(&mut self) {
        let mut waits = self.jobs.waits.lock().unwrap_or_else(|e| e.into_inner());
        // (a drop during unwinding must not panic)
        if let Some(i) = waits.iter().position(|b| b.waiter == self.waiter && Arc::as_ptr(&b.latch) == self.latch) {
            waits.swap_remove(i);
        }
    }
}

#[derive(Clone)]
pub(super) enum Completion {
    Value(Result<(), QueryError>),
    Retry,
}

/// How a waiting thread waits, when it is the JIT's owner thread (set once by the JIT): the owner
/// never blocks on another thread; it serves requests while it waits (`pump`), and the latch's
/// completion wakes it (`wake`).
pub struct WaitHook {
    pub on_owner: fn() -> bool,
    /// waits for `done` serving requests; the first argument is the thread running the query
    pub pump: fn(u64, &dyn Fn() -> bool),
    pub wake: fn(),
    /// this thread's id (the runner recorded with an active query)
    pub me: fn() -> u64,
}

/// This thread's id as the wait hook names threads (0: no hook).
pub(super) fn runner_id() -> u64 {
    WAIT_HOOK.get().map_or(0, |h| (h.me)())
}

pub(super) static WAIT_HOOK: std::sync::OnceLock<WaitHook> = std::sync::OnceLock::new();

pub fn set_wait_hook(hook: WaitHook) {
    let _ = WAIT_HOOK.set(hook);
}

pub(super) struct QueryLatch {
    result: Mutex<Option<Completion>>,
    ready: Condvar,
}

impl QueryLatch {
    pub fn new() -> Self {
        Self { result: Mutex::new(None), ready: Condvar::new() }
    }

    pub fn wait(&self, runner: u64) -> Completion {
        let mut result = self.result.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hook) = WAIT_HOOK.get().filter(|h| result.is_none() && (h.on_owner)()) {
            drop(result);
            (hook.pump)(runner, &|| self.result.lock().unwrap_or_else(|e| e.into_inner()).is_some());
            return self.result.lock().unwrap_or_else(|e| e.into_inner()).as_ref().unwrap().clone();
        }
        let _w = (result.is_none()).then(|| crate::waits::begin(crate::waits::Kind::Query, 0, runner, "query"));
        let _budget = result.is_none().then(crate::pool::suspend);
        while result.is_none() {
            drop(result);
            crate::preempt::point();
            result = self.result.lock().unwrap_or_else(|e| e.into_inner());
            if result.is_none() {
                result = self.ready.wait_timeout(result, std::time::Duration::from_millis(5)).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
        result.as_ref().unwrap().clone()
    }

    pub fn complete(&self, result: Completion) {
        *self.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
        self.ready.notify_all();
        if let Some(hook) = WAIT_HOOK.get() {
            (hook.wake)();
        }
    }
}

/// The query a thread runs now. It ends with a result, or cancelled: an unwind (a preemption, any
/// other cancellation, a panic) is no result. rustc_query_impl/src/execution.rs:154,190,220 poisons
/// the job on a panic, since an ICE ends its process. Here the process is a running app and the
/// panic may be a background check's: the job goes away, its waiters retry, and whoever asks next
/// runs the query itself. If that panics as well, the panic is that caller's own.
pub(super) struct ActiveJob<'a> {
    pub engine: &'a QueryEngine,
    pub query: QueryId,
    pub index: DepNodeIndex,
}

impl ActiveJob<'_> {
    pub fn cancel(self) {
        let latch = self.engine.jobs.shard(self.query).jobs.remove(&self.query).unwrap().latch;
        if let Some(latch) = latch { latch.complete(Completion::Retry); }
    }

    /// Publish the result, then retire the job: whoever finds no job finds the result (`claim`).
    /// A green node keeps its earlier reads.
    pub fn finish(&self, result: &Result<Option<Fingerprint>, QueryError>, reads: &[u32]) -> Option<Arc<QueryLatch>> {
        let engine = self.engine;
        if let Some(fp) = result.as_ref().ok().copied().flatten().filter(|_| engine.incremental) {
            engine.state.lock().unwrap_or_else(|e| e.into_inner()).graph.complete(self.index, engine.revision, fp, reads);
        }
        let mut shard = engine.jobs.shard(self.query);
        match result {
            Err(error) => { shard.errors.insert(self.query, (engine.revision, error.clone())); }
            Ok(_) => { shard.errors.remove(&self.query); }
        }
        shard.jobs.remove(&self.query).unwrap().latch
    }
}
