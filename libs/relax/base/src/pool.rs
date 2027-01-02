//! Fork/join sections on persistent worker threads (a drop-in for `std::thread::scope`).
//!
//! The front end forks short sections all through a cold start (demand planning, outline
//! discovery, derive pre-expansion, build scripts): ~1,100 `thread::scope` threads per cold
//! run, each with a thread start, a stack, and its own 2 MB arena chunk to commit and decommit
//! (1.6 GB committed against 192 MB live, 571k minor faults). Here a section's tasks run on
//! cached workers instead: `spawn` hands the task to an idle worker, or starts a new one when
//! none is idle, so every task starts at once exactly as it did on its own thread (tasks may
//! wait for each other, a section may nest in a task) and the number of workers is the peak
//! number of tasks in flight, which is the `jobs` setting for the sections that size themselves
//! by it. A worker keeps its thread, its arena chunks and its thread-local caches between tasks.
//!
//! The borrows stay sound the way `std::thread::scope` keeps them: `scope` does not return
//! (also not when its closure panics) before every task it spawned has finished and dropped
//! what it captured, so tasks may borrow the caller's locals.
//!
//! A section's own bookkeeping (its `ScopeData`, each task's box and result packet) is kept
//! memory, and a task counts as finished only once its worker handed its chunks back and is
//! idle again: when `scope` returns, nothing of the section touches the compiler generation any
//! more, so the caller may destroy it, and `retire_idle` then ends every worker that ran it.
use crate::zone_alloc;
use relax_session::sync::{Condvar, Mutex};
use std::any::Any;
use std::marker::PhantomData;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use makepad_cpu_budget as budget;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, AtomicU8};

static THREAD_START: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Installed by the compiler before front-end scopes start.
pub fn thread_start(start: fn()) { let _ = THREAD_START.set(start); }

static JOB_SLEEPS: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Installed by the JIT's queue in a granted run: called when a job falls asleep on other work
/// (`suspend`). It must not wait or lock: the sleeper may hold the lock it waits under.
pub fn on_job_sleep(sleeps: fn()) { let _ = JOB_SLEEPS.set(sleeps); }

/// Compiler-owned queue policy; cache threads drain it alongside start-at-once scopes.
pub trait Source: Sync {
    fn run(&'static self);
}

/// Starts a queue drain on the same cache used by scopes. The source decides which jobs
/// run and how many drains to start.
/// Err: no idle worker, and the OS refused a new thread (a memory limit counts each worker's
/// stack): the source decides what its drains do without it.
pub fn drain(source: &'static dyn Source) -> std::io::Result<()> {
    let parent = current_job();
    let task: Task = zone_alloc::kept_with(|| Box::new(move || {
        // A queue can install a separate CurrentJob for each item it picks.
        let _job = parent.map(|p| CurrentJob::inherited(p, "queue drain"));
        source.run();
        Done(None)
    }));
    dispatch(&POOL, task).map_err(|(_, error)| error)
}

/// A waiter can change the class of a job and its section tasks.
pub struct JobClass {
    desired: AtomicU8,
    /// the job's threads asleep on other work now (`suspend`)
    asleep: AtomicU32,
    label: &'static str,
    priority: Mutex<Priority>,
}

// Lower class numbers run first. Keep reclassification separate from boosts
// so dropping a guard never undoes a waiter's concurrent change.
struct Priority {
    base: u8,
    inherited: u8,
    boosts: [usize; 2],
    children: Vec<std::sync::Weak<JobClass>>,
}
impl Priority {
    fn boost(&self) -> u8 {
        if self.boosts[0] != 0 { budget::INTERACTIVE }
        else if self.boosts[1] != 0 { self.inherited.min(budget::VISIBLE) }
        else { self.inherited }
    }
}
impl JobClass {
    fn new(base: u8, inherited: u8, label: &'static str) -> Arc<Self> {
        Arc::new(Self {
            desired: AtomicU8::new(base.min(inherited)), asleep: AtomicU32::new(0), label,
            priority: Mutex::new(Priority { base, inherited, boosts: [0; 2], children: Vec::new() }),
        })
    }
    pub fn class(&self) -> u8 { self.desired.load(Ordering::Acquire) }
    /// The job waits for other work (`suspend`): it uses no CPU meanwhile.
    pub fn asleep(&self) -> bool { self.asleep.load(Ordering::Acquire) != 0 }
    pub fn reclass(&self, class: u8) {
        self.publish(&mut self.priority.lock().unwrap_or_else(|e| e.into_inner()), Some(class));
        if class < budget::BACKGROUND && URGENT_ACTIVE.load(Ordering::Relaxed) != 0 {
            wake_checkpoints();
        }
        apply_current_class();
    }
    // The only nested locks go from parent to child. Registration under
    // the same lock cannot miss a change, nor can two updates overtake one
    // another on the way down. No callbacks or scheduler calls under a lock.
    fn publish(&self, p: &mut Priority, base: Option<u8>) {
        if let Some(class) = base { p.base = class; }
        let boost = p.boost();
        self.desired.store(p.base.min(boost), Ordering::Release);
        p.children.retain(|weak| {
            let Some(child) = weak.upgrade() else { return false };
            let mut c = child.priority.lock().unwrap_or_else(|e| e.into_inner());
            c.inherited = boost;
            child.publish(&mut c, base);
            true
        });
    }

    /// Raise this job and all its sections until the guard drops. Overlapping
    /// guards may end in any order. Background is a no-op.
    pub fn boost(self: &Arc<Self>, class: u8) -> UrgencyGuard {
        assert!(class <= budget::BACKGROUND);
        let guard = UrgencyGuard { job: self.clone(), class };
        if class < budget::BACKGROUND {
            let mut p = self.priority.lock().unwrap_or_else(|e| e.into_inner());
            p.boosts[class as usize] += 1;
            self.publish(&mut p, None);
            drop(p);
            if URGENT_ACTIVE.fetch_add(1, Ordering::Release) != 0 {
                // This job itself may be parked behind another boost.
                wake_checkpoints();
            }
            apply_current_class();
        }
        guard
    }
}

static URGENT_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static URGENT_LOCK: Mutex<()> = Mutex::new(());
static URGENT_DONE: Condvar = Condvar::new();

fn wake_checkpoints() {
    // Pair with the predicate check under the lock: no lost last wake.
    let _g = URGENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    URGENT_DONE.notify_all();
}

#[must_use]
pub struct UrgencyGuard {
    job: Arc<JobClass>,
    class: u8,
}
impl Drop for UrgencyGuard {
    fn drop(&mut self) {
        if self.class == budget::BACKGROUND { return; }
        let mut p = self.job.priority.lock().unwrap_or_else(|e| e.into_inner());
        p.boosts[self.class as usize] -= 1;
        self.job.publish(&mut p, None);
        drop(p);
        if URGENT_ACTIVE.fetch_sub(1, Ordering::AcqRel) == 1 {
            wake_checkpoints();
        }
        apply_current_class();
    }
}

/// Boost the current job, or give a caller outside the pool a scoped job
/// whose urgency its sections can inherit.
#[cfg(test)]
pub fn with_urgency<R>(class: u8, f: impl FnOnce() -> R) -> R {
    let mut root = None;
    let job = current_job().unwrap_or_else(|| {
        root.insert(CurrentJob::new(class, "urgent")).control()
    });
    let _guard = job.boost(class);
    f()
}

fn apply_current_class() {
    if let Some(job) = current_job() {
        let class = job.class();
        if budget::thread_class() != Some(class) { budget::set_thread_class(class); }
    }
}
thread_local! {
    static CURRENT: RefCell<Option<Arc<JobClass>>> = const { RefCell::new(None) };
}

/// The job this thread runs: a drain's, a section task's, or the one the owner serves.
pub fn current_job() -> Option<Arc<JobClass>> {
    CURRENT.try_with(|c| c.borrow().clone()).ok().flatten()
}
pub struct JobContext {
    old: Option<Arc<JobClass>>,
}
/// Follow the requester's job class while the owner executes its request.
pub fn enter_job(job: Option<Arc<JobClass>>) -> JobContext {
    let class = job.as_ref().map_or(budget::INTERACTIVE, |j| j.class());
    budget::set_thread_class(class);
    JobContext { old: CURRENT.with(|c| c.replace(job)) }
}
impl Drop for JobContext {
    fn drop(&mut self) {
        let old = self.old.take();
        budget::set_thread_class(old.as_ref().map_or(budget::INTERACTIVE, |j| j.class()));
        CURRENT.with(|c| c.replace(old));
    }
}

pub fn current_class() -> u8 {
    CURRENT.try_with(|c| c.borrow().as_ref().map_or(budget::INTERACTIVE, |j| j.class())).unwrap_or(budget::INTERACTIVE)
}

pub fn current_job_label() -> Option<&'static str> {
    CURRENT.try_with(|c| c.borrow().as_ref().map(|job| job.label)).ok().flatten()
}

pub struct CurrentJob { old: Option<Arc<JobClass>>, job: Arc<JobClass>, old_class: u8 }
impl CurrentJob {
    pub fn new(class: u8, label: &'static str) -> Self {
        Self::enter(zone_alloc::kept_with(|| JobClass::new(class, budget::BACKGROUND, label)))
    }
    fn enter(job: Arc<JobClass>) -> Self {
        let old_class = budget::thread_class().unwrap_or(budget::INTERACTIVE);
        let old = CURRENT.with(|c| c.replace(Some(job.clone())));
        budget::set_thread_class(job.class());
        Self { old, job, old_class }
    }
    /// Section tasks follow their parent's class, including later changes.
    fn inherited(parent: Arc<JobClass>, label: &'static str) -> Self {
        let _kept = zone_alloc::kept();
        let job = {
            let mut p = parent.priority.lock().unwrap_or_else(|e| e.into_inner());
            let job = JobClass::new(p.base, p.boost(), label);
            p.children.retain(|child| child.strong_count() != 0);
            p.children.push(Arc::downgrade(&job));
            job
        };
        Self::enter(job)
    }
    pub fn control(&self) -> Arc<JobClass> { self.job.clone() }
}
impl Drop for CurrentJob {
    fn drop(&mut self) {
        let class = self.old.as_ref().map_or(self.old_class, |job| job.class());
        CURRENT.with(|c| { c.replace(self.old.take()); });
        if !budget::thread_idle() { budget::set_thread_class(class); }
    }
}

/// At a pass boundary give urgent work a head start. Bound each park so
/// urgent work depending on this very job can always make progress.
#[inline]
pub fn checkpoint() {
    if URGENT_ACTIVE.load(Ordering::Relaxed) == 0 { return; }
    checkpoint_urgent();
}

#[cold]
fn checkpoint_urgent() {
    let Some(job) = current_job() else { return };
    let class = job.class();
    budget::set_thread_class(class);
    if class != budget::BACKGROUND || relax_session::sync::held_lock().0 != 0 { return; }
    let g = URGENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let timeout = std::time::Duration::from_millis(2);
    #[cfg(test)]
    let timeout = tests::PARKING.with(|slot| match slot.take() {
        Some(tx) => {
            tx.send(()).unwrap();
            std::time::Duration::from_secs(5)
        }
        None => timeout,
    });
    drop(URGENT_DONE.wait_timeout_while(g, timeout, |_| {
        URGENT_ACTIVE.load(Ordering::Acquire) != 0 && job.class() == budget::BACKGROUND
    }));
    budget::set_thread_class(job.class());
}

pub struct Suspended { lent: bool, job: Option<Arc<JobClass>> }

/// Around a wait for other work. A JIT job holds no token, so it has nothing to give up: it is
/// asleep (`JobClass::asleep`, which a granted run's queue counts out of its width) until the guard
/// drops. A program thread asleep on the JIT lends its app token (`budget::lend`), so its pool's
/// next job runs meanwhile, and takes it back without a wait when the guard drops. Neither waits
/// for anything.
pub fn suspend() -> Suspended {
    match current_job() {
        Some(job) => {
            if job.asleep.fetch_add(1, Ordering::AcqRel) == 0 {
                if let Some(sleeps) = JOB_SLEEPS.get() { sleeps(); }
            }
            Suspended { lent: false, job: Some(job) }
        }
        None => Suspended { lent: budget::lend(), job: None },
    }
}
impl Drop for Suspended {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() { job.asleep.fetch_sub(1, Ordering::AcqRel); }
        if self.lent { budget::take_back(); }
    }
}

pub fn wait<'a, T>(cv: &Condvar, mutex: &'a Mutex<T>, guard: relax_session::sync::MutexGuard<'a, T>)
    -> std::sync::LockResult<relax_session::sync::MutexGuard<'a, T>>
{
    // a task of this thread's section that got no thread (`Scope::spawn`): what this thread waits
    // for may be that task, so it runs it here first; the caller then checks again, as after any
    // wakeup
    if let Some(task) = refused_here() {
        drop(guard);
        // (the thread runs the task: a JIT job stays awake, a program thread lends its token)
        let paused = Suspended { lent: current_job().is_none() && budget::lend(), job: None };
        run_refused(task);
        drop(paused);
        return mutex.lock();
    }
    let paused = suspend();
    let result = cv.wait(guard);
    drop(result);
    drop(paused);
    mutex.lock()
}

type Task = Box<dyn FnOnce() -> Done + Send + 'static>;

/// A task's completion, handed from the task to its worker: dropping it finishes the task in its
/// section (`ScopeData::finish_one`), also when it is dropped by an unwind.
struct Done(Option<Arc<ScopeData>>);

impl Drop for Done {
    fn drop(&mut self) {
        if let Some(data) = &self.0 { data.finish_one(); }
    }
}

enum Slot {
    /// Waiting for a task.
    Idle,
    Task(Task),
    /// Ends the worker.
    Retire,
}

struct Worker {
    slot: Mutex<Slot>,
    wake: Condvar,
    /// Set by the spawner right after the thread starts; taken to join the worker when it retires
    /// (a native join also waits for the thread's TLS destructors, which walk the caches of the
    /// generation it last ran in).
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The pool the worker idles in.
    pool: &'static Pool,
}

thread_local! {
    /// The task that just ran on this worker panicked: the worker does not take another task, so
    /// no thread-local state of a half-run task (a flag set without a restoring guard) carries over.
    static TASK_PANICKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct Pool {
    /// Workers waiting for a task, most recently idle last. Only touched in the kept phase: the
    /// list outlives every compiler generation.
    idle: Mutex<Vec<Arc<Worker>>>,
    /// Workers that ended after a panicking task, not yet joined (`retire_idle` joins them).
    dying: Mutex<Vec<Arc<Worker>>>,
    started: AtomicUsize,
    alive: AtomicUsize,
    /// Starts worker `id`'s thread (`start_thread`).
    start: fn(usize, Arc<Worker>) -> std::io::Result<std::thread::JoinHandle<()>>,
}

/// A worker's thread, on the compiler's stack.
fn start_thread(id: usize, w: Arc<Worker>) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name(format!("run-jit-{id}")).stack_size(crate::run_threads::COMPILER_STACK).spawn(move || worker_main(w))
}

impl Pool {
    const fn new() -> Pool {
        Pool::starting(start_thread)
    }
    const fn starting(start: fn(usize, Arc<Worker>) -> std::io::Result<std::thread::JoinHandle<()>>) -> Pool {
        Pool { idle: Mutex::new(Vec::new()), dying: Mutex::new(Vec::new()), started: AtomicUsize::new(0), alive: AtomicUsize::new(0), start }
    }
    /// (workers started, workers alive) so far.
    fn stats(&self) -> (usize, usize) {
        (self.started.load(Ordering::Relaxed), self.alive.load(Ordering::Relaxed))
    }
}

/// The process's pool (`scope`, `retire_idle`, `stats`).
static POOL: Pool = Pool::new();

/// (workers started, workers alive) so far.
pub fn stats() -> (usize, usize) {
    POOL.stats()
}

impl Worker {
    fn give(&self, what: Slot) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = what;
        self.wake.notify_one();
    }
}

fn worker_main(w: Arc<Worker>) {
    let _z = zone_alloc::compiler_thread();
    crate::waits::mark_jit_thread();
    if let Some(start) = THREAD_START.get() { start(); }
    loop {
        let task = {
            let mut s = w.slot.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                match std::mem::replace(&mut *s, Slot::Idle) {
                    Slot::Task(t) => break Some(t),
                    Slot::Retire => break None,
                    Slot::Idle => s = w.wake.wait(s).unwrap_or_else(|e| e.into_inner()),
                }
            }
        };
        let Some(task) = task else { break };
        // the task catches its own panics; a panic that escapes it (a result dropped in the task
        // itself) is handled the same way (its `Done` finished the task while unwinding)
        let done = std::panic::catch_unwind(AssertUnwindSafe(task)).ok();
        // tasks of the same section the OS refused a thread for: this worker runs them before it
        // idles, while none panics (its section cannot end meanwhile: this task is not finished)
        while !TASK_PANICKED.with(|p| p.get()) {
            match done.as_ref().and_then(|d| d.0.as_ref()).and_then(|data| data.take_refused()) {
                Some(t) => run_refused(t),
                None => break,
            }
        }
        // (a thread the task left at the OS's idle policy cannot leave it: the next task, one a
        // section waits for, would run below every other thread)
        if done.is_none() || TASK_PANICKED.with(|p| p.replace(false)) || budget::thread_idle() {
            // end this worker: a fresh thread has none of the half-run task's thread-local state
            {
                let _k = zone_alloc::kept();
                w.pool.dying.lock().unwrap_or_else(|e| e.into_inner()).push(w.clone());
            }
            drop(done);
            break;
        }
        // what the worker left in its chunks is for every thread to reuse, not held for its next task
        zone_alloc::compiler_hand_back();
        {
            let _k = zone_alloc::kept();
            w.pool.idle.lock().unwrap_or_else(|e| e.into_inner()).push(w.clone());
        }
        // only now the section may end (and its caller destroy the generation): this worker
        // holds nothing of it and is idle, so a `retire_idle` after the section ends it
        drop(done);
    }
    w.pool.alive.fetch_sub(1, Ordering::Relaxed);
}

fn dispatch(pool: &'static Pool, task: Task) -> Result<(), (Task, std::io::Error)> {
    #[cfg(any(test, feature = "test-points"))]
    if crate::test_points::workers_refused() {
        return Err((task, std::io::ErrorKind::WouldBlock.into()));
    }
    let idle = {
        let _k = zone_alloc::kept();
        pool.idle.lock().unwrap_or_else(|e| e.into_inner()).pop()
    };
    if let Some(w) = idle {
        w.give(Slot::Task(task));
        return Ok(());
    }
    // no idle worker: a new one, which starts with the task
    let _k = zone_alloc::kept();
    let (w, spawned) = {
        let w = Arc::new(Worker { slot: Mutex::new(Slot::Task(task)), wake: Condvar::new(), handle: Mutex::new(None), pool });
        let id = pool.started.fetch_add(1, Ordering::Relaxed);
        pool.alive.fetch_add(1, Ordering::Relaxed);
        let spawned = (pool.start)(id, w.clone());
        (w, spawned)
    };
    match spawned {
        Ok(h) => {
            *w.handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(h);
            Ok(())
        }
        Err(e) => {
            pool.alive.fetch_sub(1, Ordering::Relaxed);
            let task = match std::mem::replace(&mut *w.slot.lock().unwrap_or_else(|e| e.into_inner()), Slot::Idle) {
                Slot::Task(t) => t,
                _ => unreachable!("the new worker never started"),
            };
            Err((task, e))
        }
    }
}

/// Waits for a worker's thread to end completely (TLS destructors included).
fn join_worker(w: &Worker) {
    let _k = zone_alloc::kept();
    loop {
        let h = w.handle.lock().unwrap_or_else(|e| e.into_inner()).take();
        match h {
            Some(h) => {
                let _ = h.join();
                return;
            }
            // the spawner has not stored the handle yet (it does so right after the spawn)
            None => std::thread::yield_now(),
        }
    }
}

/// Ends the workers that are idle now and joins them, and the ones that ended after a panic: when
/// this returns they are gone, TLS destructors included (each hands its arena chunks back as it
/// goes). A worker that is running a task idles afterwards: call again. Returns how many ended.
pub fn retire_idle() -> usize {
    retire_idle_in(&POOL)
}

fn retire_idle_in(pool: &'static Pool) -> usize {
    let (idle, dying) = {
        let _k = zone_alloc::kept();
        (
            std::mem::take(&mut *pool.idle.lock().unwrap_or_else(|e| e.into_inner())),
            std::mem::take(&mut *pool.dying.lock().unwrap_or_else(|e| e.into_inner())),
        )
    };
    let n = idle.len() + dying.len();
    for w in &idle {
        w.give(Slot::Retire);
    }
    for w in idle.iter().chain(dying.iter()) {
        join_worker(w);
    }
    let _k = zone_alloc::kept();
    drop(idle);
    drop(dying);
    n
}

struct ScopeData {
    pending: AtomicUsize,
    /// A task panicked and nobody joined it.
    panicked: AtomicBool,
    lock: Mutex<()>,
    done: Condvar,
    /// Tasks the OS refused a thread for (a thread limit, or a data limit the program set, which
    /// counts each worker's stack): the section's waiting threads and its workers run them.
    refused: Mutex<std::collections::VecDeque<(usize, Task)>>,
}

/// Whether the OS refusing a worker thread was said (once a run).
static REFUSAL_SAID: AtomicBool = AtomicBool::new(false);

/// What this module holds of a run, as a fresh process has it (`run_end`): the next run in place
/// says a refused thread again, in its own output. (POOL's idle workers end in retire_idle.)
pub(crate) unsafe fn reset_statics() {
    relax_session::reset_static(&REFUSAL_SAID, AtomicBool::new(false));
    relax_session::reset_static(&URGENT_ACTIVE, AtomicUsize::new(0));
    relax_session::reset_static(&URGENT_LOCK, Mutex::new(()));
    relax_session::reset_static(&URGENT_DONE, Condvar::new());
}

thread_local! {
    /// The innermost section this thread opened or runs a task of: the one `wait` helps.
    static INNERMOST: RefCell<Option<Arc<ScopeData>>> = const { RefCell::new(None) };
}

/// Makes `data` this thread's innermost section until dropped (then the one before is again).
struct Innermost(Option<Arc<ScopeData>>);
impl Innermost {
    fn enter(data: &Arc<ScopeData>) -> Innermost {
        Innermost(INNERMOST.try_with(|c| c.replace(Some(data.clone()))).ok().flatten())
    }
}
impl Drop for Innermost {
    fn drop(&mut self) {
        let before = self.0.take();
        let _ = INNERMOST.try_with(|c| *c.borrow_mut() = before);
    }
}

/// A refused task of this thread's innermost section.
fn refused_here() -> Option<Task> {
    INNERMOST.try_with(|c| c.borrow().as_ref().and_then(|data| data.take_refused())).ok().flatten()
}

/// Runs a refused task on this thread, as a worker runs its task: it catches its own panic (its
/// `Done` finishes it in its section either way).
fn run_refused(task: Task) {
    drop(std::panic::catch_unwind(AssertUnwindSafe(task)));
}

impl ScopeData {
    /// The oldest refused task.
    fn take_refused(&self) -> Option<Task> {
        let mut q = self.refused.lock().unwrap_or_else(|e| e.into_inner());
        if q.is_empty() { None } else { q.pop_front().map(|(_, t)| t) }
    }
    /// The refused task of the handle with packet `id`, when no thread took it yet.
    fn take_refused_of(&self, id: usize) -> Option<Task> {
        let mut q = self.refused.lock().unwrap_or_else(|e| e.into_inner());
        let i = q.iter().position(|(p, _)| *p == id)?;
        q.remove(i).map(|(_, t)| t)
    }

    fn finish_one(&self) {
        if self.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
            // under the lock, so the waiter is either before its check (and sees 0) or asleep
            let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            self.done.notify_all();
        }
    }
    fn wait_all(&self) {
        let mut g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        while self.pending.load(Ordering::Acquire) != 0 {
            g = wait(&self.done, &self.lock, g).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct Packet<T> {
    result: Mutex<Option<std::thread::Result<T>>>,
    ready: Condvar,
    scope: Arc<ScopeData>,
}

impl<T> Drop for Packet<T> {
    fn drop(&mut self) {
        // a panic nobody asked for through `join`
        if matches!(self.result.get_mut().unwrap_or_else(|e| e.into_inner()), Some(Err(_))) {
            self.scope.panicked.store(true, Ordering::Release);
        }
    }
}

/// Like `std::thread::Scope`.
pub struct Scope<'scope, 'env: 'scope> {
    data: Arc<ScopeData>,
    pool: &'static Pool,
    scope: PhantomData<&'scope mut &'scope ()>,
    env: PhantomData<&'env mut &'env ()>,
    class: u8,
    parent: Option<Arc<JobClass>>,
}

/// Like `std::thread::ScopedJoinHandle`.
pub struct ScopedJoinHandle<'scope, T> {
    packet: Arc<Packet<T>>,
    scope: PhantomData<&'scope ()>,
}

/// Runs `f`, whose spawned tasks run on pool workers, and returns when all of them are done.
/// Panics (after the tasks are done) if a task panicked and its handle was not joined.
pub fn scope<'env, F, T>(f: F) -> T
where
    F: for<'scope> FnOnce(&'scope Scope<'scope, 'env>) -> T,
{
    scope_in(&POOL, f)
}

fn scope_in<'env, F, T>(pool: &'static Pool, f: F) -> T
where
    F: for<'scope> FnOnce(&'scope Scope<'scope, 'env>) -> T,
{
    // kept: a worker's last touch of a task's section comes after the section may have ended
    let data = zone_alloc::kept_with(|| Arc::new(ScopeData {
        pending: AtomicUsize::new(0),
        panicked: AtomicBool::new(false),
        lock: Mutex::new(()),
        done: Condvar::new(),
        refused: Mutex::new(std::collections::VecDeque::new()),
    }));
    let scope = Scope { pool, data, scope: PhantomData, env: PhantomData, class: current_class(), parent: current_job() };
    let innermost = Innermost::enter(&scope.data);
    let result = catch_unwind(AssertUnwindSafe(|| f(&scope)));
    scope.data.wait_all();
    drop(innermost);
    match result {
        Err(e) => resume_unwind(e),
        Ok(_) if scope.data.panicked.load(Ordering::Acquire) => panic!("a scoped thread panicked"),
        Ok(r) => r,
    }
}

impl<'scope, 'env> Scope<'scope, 'env> {
    /// Starts a thread for `f` on an idle worker (or a new one) and returns at once.
    /// Tasks follow the scope's class. Use `wait` or `suspend` for blocking waits.
    pub fn spawn<F, T>(&'scope self, f: F) -> ScopedJoinHandle<'scope, T>
    where
        F: FnOnce() -> T + Send + 'scope,
        T: Send + 'scope,
    {
        let packet = zone_alloc::kept_with(|| Arc::new(Packet { result: Mutex::new(None), ready: Condvar::new(), scope: self.data.clone() }));
        self.data.pending.fetch_add(1, Ordering::Relaxed);
        let (p, data) = (packet.clone(), self.data.clone());
        let class = self.class;
        let parent = self.parent.clone().or_else(current_job);
        let transient = zone_alloc::transient_active();
        let source = crate::vfs::source();
        let main = move || {
            // finishes the task whatever happens below, also when dropping a result panics; on a
            // normal return the worker drops it once it is idle again
            let innermost = Innermost::enter(&data);
            let done = Done(Some(data));
            // An unjoined result may release the last block when the worker
            // drops its packet. Return the shard after that, before Done.
            let _transient = transient.then(|| zone_alloc::burst_job("front section", true));
            let r = catch_unwind(AssertUnwindSafe(|| {
                let _source = source.map(crate::vfs::bind_source);
                let _job = match parent {
                    Some(parent) => Some(CurrentJob::inherited(parent, "front section")),
                    // a section of a thread that runs no job (the UI thread, the owner between
                    // requests, the load before main): its tasks are that thread's own work, in its class
                    None => { budget::set_thread_class(class); None }
                };
                f()
            }));
            if r.is_err() {
                TASK_PANICKED.with(|t| t.set(true));
            }
            *p.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
            p.ready.notify_all();
            // everything the task borrowed or returned is released before the scope may end
            drop(p);
            drop(innermost);
            done
        };
        let boxed: Box<dyn FnOnce() -> Done + Send + 'scope> = zone_alloc::kept_with(|| Box::new(main));
        // SAFETY: `scope` waits for `pending` to reach zero before it returns, also on a panic of
        // its closure, and the task's `Done` decrements it only after `main` dropped `f`'s result
        // handle; the erased lifetime is never used past that point.
        let task: Task = unsafe { std::mem::transmute::<Box<dyn FnOnce() -> Done + Send + 'scope>, Task>(boxed) };
        if let Err((task, e)) = dispatch(self.pool, task) {
            // no idle worker and the OS refused a new thread: the task waits for a thread of its
            // section (a worker done with its task, or one that waits, `wait`); slower, never lost
            if !REFUSAL_SAID.swap(true, Ordering::Relaxed) {
                eprintln!("relax: the OS refused the JIT a worker thread ({e}): its work runs on the JIT's other threads");
            }
            let _k = zone_alloc::kept();
            self.data.refused.lock().unwrap_or_else(|e| e.into_inner()).push_back((Arc::as_ptr(&packet) as usize, task));
        }
        ScopedJoinHandle { packet, scope: PhantomData }
    }
}

impl<'scope, T> ScopedJoinHandle<'scope, T> {
    /// Waits for the task; `Err` is its panic.
    pub fn join(self) -> Result<T, Box<dyn Any + Send + 'static>> {
        // its task got no thread and none took it yet: it runs here, now (what this thread does
        // after the join cannot be what the task waits for, as with a thread of its own)
        if let Some(task) = self.packet.scope.take_refused_of(Arc::as_ptr(&self.packet) as usize) {
            run_refused(task);
        }
        let mut r = self.packet.result.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(v) = r.take() {
                return v;
            }
            r = wait(&self.packet.ready, &self.packet.result, r).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use budget::{BACKGROUND, INTERACTIVE, VISIBLE};
    use std::sync::atomic::AtomicU64;

    #[test]
    fn live_reclass_and_boost_reach_two_levels_of_sections() {
        let _s = zone_alloc::test_serial();
        let root = CurrentJob::new(BACKGROUND, "parent");
        let control = root.control();
        let (ready, children) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        scope(|s| {
            let outer = s.spawn(move || {
                let child = current_job().unwrap();
                scope(|s| {
                    s.spawn(move || {
                        ready.send((child, current_job().unwrap())).unwrap();
                        wait.recv().unwrap();
                        current_class()
                    }).join().unwrap()
                })
            });
            let (child, grandchild) = children.recv().unwrap();
            let classes = || (child.class(), grandchild.class());
            let initial = classes();
            control.reclass(VISIBLE);
            let upgraded = classes();
            let boost = control.boost(INTERACTIVE);
            let boosted = classes();
            control.reclass(BACKGROUND);
            let still_boosted = classes();
            drop(boost);
            let restored = classes();
            control.reclass(INTERACTIVE);
            release.send(()).unwrap();
            assert_eq!(outer.join().unwrap(), INTERACTIVE);
            assert_eq!(initial, (BACKGROUND, BACKGROUND));
            assert_eq!(upgraded, (VISIBLE, VISIBLE));
            assert_eq!(boosted, (INTERACTIVE, INTERACTIVE));
            assert_eq!(still_boosted, boosted);
            assert_eq!(restored, initial);
        });
    }

    #[test]
    fn overlapping_boosts_and_unwind_restore_the_job() {
        let _s = zone_alloc::test_serial();
        let root = CurrentJob::new(BACKGROUND, "prewarm");
        let job = root.control();
        let outer = job.boost(VISIBLE);
        let inner = job.boost(INTERACTIVE);
        drop(outer);
        assert_eq!(current_class(), INTERACTIVE);
        assert_eq!(URGENT_ACTIVE.load(Ordering::Acquire), 1);
        drop(inner);
        assert_eq!(current_class(), BACKGROUND);
        let panic = catch_unwind(AssertUnwindSafe(|| with_urgency(VISIBLE, || {
            with_urgency(INTERACTIVE, || {
                let _weaker = job.boost(VISIBLE);
                assert_eq!(current_class(), INTERACTIVE);
                panic!("interrupted hydration");
            })
        })));
        assert_eq!(panic.unwrap_err().downcast_ref::<&str>(), Some(&"interrupted hydration"));
        assert_eq!(job.class(), BACKGROUND);
        assert_eq!(budget::thread_class(), Some(BACKGROUND));
        assert_eq!(URGENT_ACTIVE.load(Ordering::Acquire), 0);
        drop(root);
        with_urgency(VISIBLE, || scope(|s| {
            assert_eq!(s.spawn(current_class).join().unwrap(), VISIBLE);
        }));
        assert!(current_job().is_none());
        assert_eq!(URGENT_ACTIVE.load(Ordering::Acquire), 0);
    }

    thread_local! {
        pub(super) static PARKING: std::cell::Cell<Option<std::sync::mpsc::Sender<()>>> = const { std::cell::Cell::new(None) };
    }

    #[test]
    fn last_guard_wakes_background_checkpoint() {
        let _s = zone_alloc::test_serial();
        let root = CurrentJob::new(BACKGROUND, "prewarm");
        let other = JobClass::new(BACKGROUND, BACKGROUND, "edit");
        let urgent = other.boost(INTERACTIVE);
        let (parking, parked) = std::sync::mpsc::channel();
        let (done, resumed) = std::sync::mpsc::channel();
        scope(|s| {
            // A dependency must still be able to finish while urgent work waits for it.
            let (send, receive) = std::sync::mpsc::channel();
            s.spawn(move || {
                checkpoint();
                send.send(()).unwrap();
            });
            let limit = std::time::Duration::from_secs(1);
            receive.recv_timeout(limit).unwrap();
            s.spawn(move || {
                // Signal under the wait mutex. A long test deadline distinguishes
                // a notification from the production timeout on a busy machine.
                PARKING.with(|slot| slot.set(Some(parking)));
                checkpoint();
                done.send(current_class()).unwrap();
            });
            parked.recv_timeout(limit).unwrap();
            assert!(resumed.try_recv().is_err());
            drop(urgent);
            assert_eq!(resumed.recv_timeout(limit).unwrap(), BACKGROUND);
        });
        assert_eq!(URGENT_ACTIVE.load(Ordering::Acquire), 0);
        assert_eq!(root.control().class(), BACKGROUND);
    }

    #[test]
    fn tasks_borrow_the_callers_locals_and_the_scope_waits() {
        let _s = crate::zone_alloc::test_serial();
        let mut data = vec![1u64; 64];
        let total = AtomicU64::new(0);
        scope(|s| {
            for chunk in data.chunks_mut(8) {
                let total = &total;
                s.spawn(move || {
                    for x in chunk.iter_mut() {
                        *x += 1;
                    }
                    total.fetch_add(chunk.iter().sum::<u64>(), Ordering::Relaxed);
                });
            }
        });
        assert!(data.iter().all(|&x| x == 2));
        assert_eq!(total.load(Ordering::Relaxed), 128);
    }

    /// No thread for a task (EAGAIN under a thread or data limit the program set, relax issue 231):
    /// the section still runs every task, where `spawn` panicked. A joined task runs on its joiner,
    /// the others on a thread that waits (`wait`, the section's end) or a worker done with its own;
    /// a task waiting for a later one, and the section's thread waiting for a task, get it run.
    #[test]
    fn tasks_the_os_refuses_a_thread_for_still_run() {
        let _s = crate::zone_alloc::test_serial();
        fn refuse(_: usize, _: Arc<Worker>) -> std::io::Result<std::thread::JoinHandle<()>> {
            Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
        }
        static FIRST: AtomicUsize = AtomicUsize::new(0);
        fn one_then_refuse(id: usize, w: Arc<Worker>) -> std::io::Result<std::thread::JoinHandle<()>> {
            if FIRST.fetch_add(1, Ordering::Relaxed) == 0 { start_thread(id, w) } else { refuse(id, w) }
        }
        static NONE: Pool = Pool::starting(refuse);
        static ONE: Pool = Pool::starting(one_then_refuse);
        for (pool, label) in [(&NONE, "no thread at all"), (&ONE, "one worker, then none")] {
            let mut data = vec![1u64; 64];
            let ready = (Mutex::new(None::<u64>), Condvar::new());
            let made = (Mutex::new(None::<u64>), Condvar::new());
            let (first, joined, waited) = scope_in(pool, |s| {
                // the first task waits for a later one's value
                let first = s.spawn(|| {
                    let mut g = ready.0.lock().unwrap();
                    while g.is_none() {
                        g = wait(&ready.1, &ready.0, g).unwrap();
                    }
                    g.unwrap() * 2
                });
                for chunk in data.chunks_mut(8) {
                    s.spawn(move || chunk.iter_mut().for_each(|x| *x += 1));
                }
                s.spawn(|| {
                    *ready.0.lock().unwrap() = Some(21);
                    ready.1.notify_all();
                });
                let joined = s.spawn(|| 40 + 2).join().unwrap();
                // the section's own thread waits for a task's value
                s.spawn(|| {
                    *made.0.lock().unwrap() = Some(7);
                    made.1.notify_all();
                });
                let waited = {
                    let mut g = made.0.lock().unwrap();
                    while g.is_none() {
                        g = wait(&made.1, &made.0, g).unwrap();
                    }
                    g.unwrap()
                };
                (first.join().unwrap(), joined, waited)
            });
            assert!(data.iter().all(|&x| x == 2), "{label}: every chunk task ran");
            assert_eq!(joined, 42, "{label}: a joined task ran");
            assert_eq!(first, 42, "{label}: the waiting task got the later task's value");
            assert_eq!(waited, 7, "{label}: the section's thread got its task's value");
        }
        retire_idle_in(&ONE);
    }

    #[test]
    fn join_returns_the_value_or_the_panic() {
        let _s = crate::zone_alloc::test_serial();
        let (a, b) = scope(|s| {
            let ok = s.spawn(|| 40 + 2);
            let bad = s.spawn(|| -> u32 { panic!("boom") });
            (ok.join(), bad.join())
        });
        assert_eq!(a.unwrap(), 42);
        assert!(b.is_err());
    }

    #[test]
    #[should_panic(expected = "a scoped thread panicked")]
    fn an_unjoined_panic_panics_the_scope_after_the_tasks_ended() {
        let _s = crate::zone_alloc::test_serial();
        let done = AtomicBool::new(false);
        let r = std::panic::catch_unwind(AssertUnwindSafe(|| {
            scope(|s| {
                s.spawn(|| panic!("boom"));
                s.spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    done.store(true, Ordering::SeqCst);
                });
            })
        }));
        assert!(done.load(Ordering::SeqCst), "the scope waited for the slow task");
        std::panic::resume_unwind(r.unwrap_err());
    }

    #[test]
    fn a_panic_of_the_closure_still_waits_for_the_tasks() {
        let _s = crate::zone_alloc::test_serial();
        let done = AtomicBool::new(false);
        let r = std::panic::catch_unwind(AssertUnwindSafe(|| {
            scope(|s| {
                s.spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    done.store(true, Ordering::SeqCst);
                });
                panic!("closure");
            })
        }));
        assert!(r.is_err());
        assert!(done.load(Ordering::SeqCst));
    }

    #[test]
    fn tasks_that_wait_for_each_other_all_run_at_once() {
        let _s = crate::zone_alloc::test_serial();
        // a barrier of 6: with fewer than 6 running tasks this would never end
        let barrier = std::sync::Barrier::new(6);
        scope(|s| {
            for _ in 0..6 {
                s.spawn(|| {
                    // Use suspend around a blocking wait in a section.
                    let _wait = suspend();
                    barrier.wait();
                });
            }
        });
    }

    #[test]
    fn sections_nest_in_tasks() {
        let _s = crate::zone_alloc::test_serial();
        let n = AtomicUsize::new(0);
        scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    scope(|inner| {
                        for _ in 0..4 {
                            inner.spawn(|| {
                                n.fetch_add(1, Ordering::Relaxed);
                            });
                        }
                    });
                });
            }
        });
        assert_eq!(n.load(Ordering::Relaxed), 32);
    }

    #[test]
    fn workers_are_reused_across_sections() {
        let _s = crate::zone_alloc::test_serial();
        // a pool of its own: the tests running at the same time use the process pool
        let pool: &'static Pool = Box::leak(Box::new(Pool::new()));
        for _ in 0..500 {
            scope_in(pool, |s| {
                for _ in 0..4 {
                    s.spawn(|| std::thread::yield_now());
                }
            });
            // a section ends only once the workers that ran its tasks are idle again (the zone
            // swap's `retire_idle` right after a section ends them all)
            assert_eq!(pool.idle.lock().unwrap_or_else(|e| e.into_inner()).len(), pool.stats().1);
        }
        // 2000 tasks in sections of 4 never need more than 4 workers (fewer when a task of the
        // first section ended before the next spawn of that section)
        let (started, alive) = pool.stats();
        assert!((1..=4).contains(&started) && alive == started, "started {started}, alive {alive}");
        assert_eq!(retire_idle_in(pool), started);
        assert_eq!(pool.stats(), (started, 0));
    }

    #[test]
    fn sections_from_many_threads_at_once() {
        let _s = crate::zone_alloc::test_serial();
        let total = AtomicUsize::new(0);
        std::thread::scope(|ts| {
            for _ in 0..8 {
                ts.spawn(|| {
                    for _ in 0..200 {
                        scope(|s| {
                            for _ in 0..3 {
                                s.spawn(|| {
                                    total.fetch_add(1, Ordering::Relaxed);
                                });
                            }
                        });
                    }
                });
            }
        });
        assert_eq!(total.load(Ordering::Relaxed), 8 * 200 * 3);
    }

    #[test]
    fn retired_workers_end_and_new_tasks_still_run() {
        let _s = crate::zone_alloc::test_serial();
        scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {});
            }
        });
        // a worker may still be on its way to idle: retire until none is left idle
        let t0 = std::time::Instant::now();
        while retire_idle() == 0 && t0.elapsed() < std::time::Duration::from_secs(2) {
            std::thread::yield_now();
        }
        let ran = AtomicUsize::new(0);
        scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    ran.fetch_add(1, Ordering::Relaxed);
                });
            }
        });
        assert_eq!(ran.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn a_worker_that_ran_a_panicking_task_ends_and_retire_joins_it() {
        let _s = crate::zone_alloc::test_serial();
        thread_local! { static MARK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
        let survived = AtomicUsize::new(0);
        for _ in 0..20 {
            scope(|s| {
                let h = s.spawn(|| {
                    MARK.with(|m| m.set(true));
                    panic!("boom");
                });
                let _ = h.join();
            });
            // later tasks never see the mark of the panicked one
            scope(|s| {
                s.spawn(|| {
                    if MARK.with(|m| m.get()) {
                        survived.fetch_add(1, Ordering::Relaxed);
                    }
                });
            });
        }
        assert_eq!(survived.load(Ordering::Relaxed), 0);
        retire_idle();
    }

    #[test]
    fn scope_propagates_vfs_source_without_leaking() {
        struct View(&'static [u8]);
        impl crate::vfs::ScopedVfs for View {
            fn root(&self) -> &str { "/pool-scoped-test" }
            fn identity(&self) -> String { "pool-test".into() }
            fn read(&self, rel: &str) -> std::io::Result<Arc<[u8]>> {
                if rel == "build.rs" { Ok(Arc::from(self.0)) } else { Err(std::io::Error::from(std::io::ErrorKind::NotFound)) }
            }
            fn metadata(&self, rel: &str) -> std::io::Result<crate::vfs::Metadata> {
                let b = self.read(rel)?;
                Ok(crate::vfs::Metadata { len: b.len() as u64, is_file: true, is_dir: false, is_symlink: false, modified: std::time::UNIX_EPOCH })
            }
            fn list(&self, _: &str) -> std::io::Result<Vec<(String, bool)>> { Ok(vec![("build.rs".into(), false)]) }
        }
        let _s = crate::zone_alloc::test_serial();
        let hits = AtomicUsize::new(0);
        {
            let _guard = crate::vfs::bind_source(Arc::new(View(b"fn main() {}")));
            scope(|s| {
                for _ in 0..4 {
                    s.spawn(|| {
                        if crate::vfs::read("/pool-scoped-test/build.rs").ok().as_deref() == Some(b"fn main() {}") {
                            hits.fetch_add(1, Ordering::Relaxed);
                        }
                    });
                }
                let panicking = s.spawn(|| {
                    assert!(crate::vfs::source().is_some());
                    panic!("scoped panic");
                });
                assert!(panicking.join().is_err());
            });
        }
        assert_eq!(hits.load(Ordering::Relaxed), 4);
        let leaked = AtomicUsize::new(0);
        scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    if crate::vfs::source().is_some() {
                        leaked.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(leaked.load(Ordering::Relaxed), 0);
        retire_idle();
    }
}
