//! Cross-platform thread runtime.
//!
//! Background work runs on ONE mechanism on every target: the runtime-owned
//! [`TaskPool`] (`Cx::task_pool()`), whose workers are created once at
//! start-up and stay warm. A job is submitted from any thread and
//! its result comes back through a [`TaskHandle`] polled with `try_take`
//! (never a blocking join on the UI thread) or over whatever channel the job
//! carries. A `submit` completion raises the UI signal, so the handle can be
//! polled on `Event::Signal`; makepad's own jobs use `submit_internal`, whose
//! completion only wakes the runtime. Three FIFO classes share the process CPU
//! budget. Cooperative checkpoints give higher classes room.
//!
//! [`ThreadSpawner::spawn_worker`] creates a dedicated long-lived thread — an
//! audio, decode or network loop fed over a channel — once at start-up. It is
//! never the mechanism for a job: on the web a Web Worker takes hundreds of
//! milliseconds to come up, on desktop it is churn.
//!
//! Deadlines are Makepad monotonic seconds; no `Instant` crosses the wasm
//! boundary.

pub mod ui_hang;
pub use ui_hang::{ui_event_phase, ui_idle, ui_phase, UiIdleGuard, UiPhase, UiPhaseGuard};

use {
    crate::{
        cx::Cx,
        cx_api::CxThreadPriority,
        event::{Event, Timer},
    },
    makepad_cpu_budget::BudgetHandle,
    relax_attr::relax,
    std::{
        any::Any,
        collections::{HashMap, VecDeque},
        fmt,
        future::Future,
        num::NonZeroUsize,
        ops::Range,
        panic::{catch_unwind, AssertUnwindSafe},
        pin::Pin,
        sync::{
            atomic::{
                AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering,
            },
            Arc, Condvar, Mutex, OnceLock, Weak,
        },
        task::{Context, Poll, Waker},
        thread::ThreadId,
        time::Duration,
    },
};

pub use makepad_network::{
    to_ui_bounded, to_ui_oneshot, wake_ui_loop, FromUIReceiver, FromUISender, ReceiverAlreadyTaken,
    SignalFromUI, SignalToUI, ToUIOneshotReceiver, ToUIOneshotSender, ToUIReceiver, ToUISender,
    UiWaker,
};

pub(crate) fn wake_ui_event_loop() {
    #[cfg(target_arch = "wasm32")]
    unsafe {
        js_wake_ui();
    }

    #[cfg(not(target_arch = "wasm32"))]
    crate::os::wake_ui_event_loop();
}

#[cfg(target_arch = "wasm32")]
#[link(wasm_import_module = "env")]
extern "C" {
    fn js_wake_ui();
}

/// The manual-stack web worker default. It is intentionally 2 MiB.
pub const DEFAULT_WEB_THREAD_STACK_SIZE: usize = 2 * 1024 * 1024;
pub const MIN_THREAD_STACK_SIZE: usize = 64 * 1024;
pub const MAX_THREAD_STACK_SIZE: usize = 128 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub struct ThreadOptions {
    pub name: Option<Arc<str>>,
    pub stack_size: Option<usize>,
    pub priority: CxThreadPriority,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpawnError {
    Unsupported,
    RuntimeClosed,
    ResourceLimit,
    InvalidStackSize { requested: usize },
    Backend(Arc<str>),
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => write!(f, "thread spawning is unsupported on this target"),
            Self::RuntimeClosed => write!(f, "thread runtime is closed"),
            Self::ResourceLimit => write!(f, "thread resource limit reached"),
            Self::InvalidStackSize { requested } => {
                write!(f, "invalid thread stack size {requested}")
            }
            Self::Backend(message) => write!(f, "thread backend error: {message}"),
        }
    }
}

impl std::error::Error for SpawnError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanicReport {
    pub message: Arc<str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskError {
    Spawn(SpawnError),
    Cancelled,
    Panicked(PanicReport),
    WorkerLost,
    WouldBlockUi,
}

impl fmt::Display for TaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(error) => write!(f, "task spawn failed: {error}"),
            Self::Cancelled => write!(f, "task cancelled"),
            Self::Panicked(report) => write!(f, "task panicked: {}", report.message),
            Self::WorkerLost => write!(f, "task worker was lost"),
            Self::WouldBlockUi => write!(f, "joining would block the UI thread"),
        }
    }
}

impl std::error::Error for TaskError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PriorityStatus {
    Pending,
    Applied,
    BestEffortUnsupported,
    Failed,
}

impl PriorityStatus {
    fn load(state: &AtomicU8) -> Self {
        match state.load(Ordering::Acquire) {
            0 => Self::Pending,
            1 => Self::Applied,
            2 => Self::BestEffortUnsupported,
            _ => Self::Failed,
        }
    }
}

fn priority_state(status: PriorityStatus) -> Arc<AtomicU8> {
    Arc::new(AtomicU8::new(status as u8))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    DeadlineReached,
    Cancelled,
}

#[derive(Clone, Default)]
pub struct CancellationToken {
    inner: Arc<CancellationInner>,
}

#[derive(Default)]
struct CancellationInner {
    cancelled: AtomicBool,
    waiters: AtomicPtr<CancellationWaiter>,
}

struct CancellationWaiter {
    thread: std::thread::Thread,
    next: *mut CancellationWaiter,
}

impl Drop for CancellationInner {
    fn drop(&mut self) {
        let mut next = *self.waiters.get_mut();
        while !next.is_null() {
            // The last token is gone: no caller can traverse or register.
            let waiter = unsafe { Box::from_raw(next) };
            next = waiter.next;
        }
    }
}

impl fmt::Debug for CancellationToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancellationToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        if !self.inner.cancelled.swap(true, Ordering::SeqCst) {
            let mut next = self.inner.waiters.load(Ordering::SeqCst);
            while !next.is_null() {
                // Nodes are immutable and live as long as this token's Arc.
                let waiter = unsafe { &*next };
                waiter.thread.unpark();
                next = waiter.next;
            }
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    /// Park a worker until cancellation or a `Cx::monotonic_now()` deadline.
    // The std condvar deadline clock is unavailable in wasm workers.
    pub fn wait_until(&self, deadline: f64) -> WaitOutcome {
        #[cfg(target_arch = "wasm32")]
        {
            while !self.is_cancelled() {
                let remaining = deadline - Cx::monotonic_now();
                if remaining <= 0.0 {
                    return WaitOutcome::DeadlineReached;
                }
                unsafe { js_worker_wait((remaining.min(0.01) * 1_000.0).ceil()) };
            }
            return WaitOutcome::Cancelled;
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.is_cancelled() {
                return WaitOutcome::Cancelled;
            }
            let thread = std::thread::current();
            let mut head = self.inner.waiters.load(Ordering::SeqCst);
            let mut next = head;
            let mut registered = false;
            while !next.is_null() {
                let waiter = unsafe { &*next };
                if waiter.thread.id() == thread.id() {
                    registered = true;
                    break;
                }
                next = waiter.next;
            }
            if !registered {
                let node = Box::into_raw(Box::new(CancellationWaiter { thread, next: head }));
                loop {
                    unsafe {
                        (*node).next = head;
                    }
                    match self.inner.waiters.compare_exchange(
                        head,
                        node,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    ) {
                        Ok(_) => break,
                        Err(current) => head = current,
                    }
                }
            }
            // SeqCst registration/flag pairs with cancel's flag/list loads:
            // cancellation either sees this waiter or we see cancellation.
            loop {
                if self.inner.cancelled.load(Ordering::SeqCst) {
                    return WaitOutcome::Cancelled;
                }
                let remaining = deadline - Cx::monotonic_now();
                if remaining <= 0.0 {
                    return WaitOutcome::DeadlineReached;
                }
                std::thread::park_timeout(Duration::from_secs_f64(remaining));
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[link(wasm_import_module = "env")]
extern "C" {
    fn js_worker_wait(timeout_ms: f64);
}

struct TaskState<T> {
    finished: AtomicBool,
    result: Mutex<Option<Result<T, TaskError>>>,
    wake: Condvar,
}

impl<T> Default for TaskState<T> {
    fn default() -> Self {
        Self {
            finished: AtomicBool::new(false),
            result: Mutex::new(None),
            wake: Condvar::new(),
        }
    }
}

impl<T> TaskState<T> {
    fn complete(&self, result: Result<T, TaskError>) -> bool {
        let mut slot = self.result.lock().unwrap();
        if self.finished.load(Ordering::Acquire) || slot.is_some() {
            return false;
        }
        *slot = Some(result);
        // Publish completion only after releasing the payload slot. In
        // particular, a UI poll that observes `finished` must not race the
        // producer while it still owns the mutex.
        drop(slot);
        self.finished.store(true, Ordering::Release);
        self.wake.notify_all();
        true
    }
}

/// A submitted job's class can rise while it is queued, running, or parked at a checkpoint.
#[derive(Clone)]
pub struct TaskClass {
    raised: Arc<Raised>,
    token: CancellationToken,
    pool: Weak<PoolInner>,
}

impl TaskClass {
    /// Raises the job to `class` if it is more urgent than the job's current class.
    pub fn raise(&self, class: Class) {
        if !self.raised.raise(class) {
            return;
        }
        let Some(pool) = self.pool.upgrade() else { return };
        let mut state = pool.state.lock().unwrap();
        // Another raise may have overtaken this one before we took the queue lock.
        let class = Class::of_budget(self.raised.class.load(Ordering::Relaxed));
        if pool.raise(&mut state, &self.token, class) {
            let wake = pool.idle_candidates(&state);
            drop(state);
            pool.wake_one(wake);
        }
    }
}

#[must_use = "dropping a task handle detaches the task; call detach() when that is intentional"]
pub struct TaskHandle<T> {
    state: Arc<TaskState<T>>,
    token: CancellationToken,
    class: Option<TaskClass>,
    ui_thread: ThreadId,
    priority_status: Arc<AtomicU8>,
    #[cfg(not(target_arch = "wasm32"))]
    native_join: Option<std::thread::JoinHandle<()>>,
}

impl<T> fmt::Debug for TaskHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskHandle")
            .field("finished", &self.is_finished())
            .field("cancelled", &self.token.is_cancelled())
            .field("priority_status", &self.priority_status())
            .finish()
    }
}

impl<T> TaskHandle<T> {
    pub fn is_finished(&self) -> bool {
        self.state.finished.load(Ordering::Acquire)
    }

    pub fn try_take(&mut self) -> Option<Result<T, TaskError>> {
        if !self.is_finished() {
            return None;
        }
        // This method is polled by the browser UI thread. A contended wasm
        // Mutex::lock lowers to Atomics.wait, which is forbidden there, so
        // leave the result on the worker and retry on the next UI frame.
        let result = match self.state.result.try_lock() {
            Ok(mut slot) => slot.take(),
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner().take(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        #[cfg(not(target_arch = "wasm32"))]
        if result.is_some() {
            // Payload publication precedes actual thread exit, including TLS
            // destructors. Polling never joins, even an apparently finished
            // native thread; an explicit worker-side join owns that wait.
            self.native_join.take();
        }
        result
    }

    #[allow(unused_mut)]
    pub fn join(mut self) -> Result<T, TaskError> {
        if std::thread::current().id() == self.ui_thread {
            return Err(TaskError::WouldBlockUi);
        }
        let result = {
            let mut slot = self.state.result.lock().unwrap();
            while slot.is_none() {
                slot = self.state.wake.wait(slot).unwrap();
            }
            slot.take().unwrap()
        };
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(join) = self.native_join.take() {
            if join.join().is_err() && result.is_ok() {
                return Err(TaskError::WorkerLost);
            }
        }
        result
    }

    pub fn detach(self) {}

    /// Returns the class control for a job submitted to a task pool. A strand raises its
    /// own jobs, and a dedicated worker thread has no pool class.
    pub fn class(&self) -> Option<TaskClass> {
        self.class.clone()
    }

    /// Raises the job's class when this handle has a class control.
    pub fn raise(&self, class: Class) {
        if let Some(control) = &self.class {
            control.raise(class);
        }
    }

    pub fn cancel(&self) {
        self.token.cancel();
    }

    pub fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    pub fn priority_status(&self) -> PriorityStatus {
        PriorityStatus::load(&self.priority_status)
    }
}

const FRAME_JOBS_INLINE: bool = cfg!(all(target_arch = "wasm32", not(target_feature = "atomics")));

struct FrameTurns {
    frame: u64,
    ran: bool,
    previous_wait: u64,
    longest_wait: u64,
}

impl FrameTurns {
    fn take(&mut self, last_turn: &mut Option<u64>) -> bool {
        let last = last_turn.get_or_insert(self.frame.wrapping_sub(1));
        let waited = self.frame.wrapping_sub(*last);
        // Last frame's oldest refused job has now waited one more frame.
        // A repeat poll of this frame's winner has waited zero.
        if !self.ran && waited > self.previous_wait {
            self.ran = true;
            *last = self.frame;
            true
        } else {
            self.longest_wait = self.longest_wait.max(waited);
            false
        }
    }
}

std::thread_local! {
    static FRAME_TURNS: std::cell::RefCell<FrameTurns> = const {
        std::cell::RefCell::new(FrameTurns { frame: 0, ran: false, previous_wait: 0, longest_wait: 0 })
    };
}

/// Begin a display frame for inline frame jobs on this thread. The web
/// platform calls this at every animation frame.
pub fn frame_jobs_new_frame() {
    FRAME_TURNS.with_borrow_mut(|turns| {
        turns.frame = turns.frame.wrapping_add(1);
        turns.ran = false;
        turns.previous_wait = std::mem::take(&mut turns.longest_wait);
    });
}

/// A one-shot or stepped job with [`TaskHandle`]'s polling. On a page without
/// workers or a pool configured for inline frame jobs, poll it from a
/// frame-driven path. Across all inline jobs on that thread, the first eligible
/// `try_take` or `is_finished` poll runs one step per display frame
/// ([`frame_jobs_new_frame`]).
#[must_use = "dropping a frame job cancels or detaches it"]
pub struct FrameJob<T> {
    inner: FrameJobInner<T>,
}

enum FrameJobInner<T> {
    /// A pool task (natively and in a threaded web build).
    Task { task: TaskHandle<T>, cancel_on_drop: bool },
    /// Created and polled on the thread driving the inline frames.
    Later {
        future: Option<Pin<Box<dyn Future<Output = T>>>>,
        last_turn: Option<u64>,
        result: Option<Result<T, TaskError>>,
        token: CancellationToken,
    },
}

impl<T> fmt::Debug for FrameJob<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.inner {
            FrameJobInner::Task { task, .. } => task.fmt(f),
            FrameJobInner::Later { future, .. } => f.debug_struct("FrameJob").field("finished", &future.is_none()).finish(),
        }
    }
}

impl<T> FrameJob<T> {
    fn later<Fut>(start: impl FnOnce() -> Fut + Send + 'static) -> Self
    where
        Fut: Future<Output = T> + 'static,
    {
        Self {
            inner: FrameJobInner::Later {
                future: Some(Box::pin(async move { start().await })),
                last_turn: None,
                result: None,
                token: CancellationToken::new(),
            },
        }
    }

    fn later_once(f: impl FnOnce() -> T + Send + 'static) -> Self where T: 'static {
        Self::later(move || async move { f() })
    }

    /// Run one deferred step here when this frame's turn is free.
    fn run_due(&mut self) {
        let FrameJobInner::Later { future, last_turn, result, token } = &mut self.inner else { return };
        let Some(next) = future.as_mut() else { return };
        let answer = if token.is_cancelled() {
            Err(TaskError::Cancelled)
        } else {
            if !FRAME_TURNS.with_borrow_mut(|turns| turns.take(last_turn)) {
                return;
            }
            match catch_unwind(AssertUnwindSafe(|| next.as_mut().poll(&mut Context::from_waker(Waker::noop())))) {
                Ok(Poll::Pending) => return,
                Ok(Poll::Ready(value)) => Ok(value),
                Err(payload) => Err(TaskError::Panicked(panic_report(payload))),
            }
        };
        *future = None;
        *result = Some(answer);
    }

    /// Whether the result is there (a deferred job runs here if it may).
    pub fn is_finished(&mut self) -> bool {
        self.run_due();
        match &self.inner {
            FrameJobInner::Task { task, .. } => task.is_finished(),
            FrameJobInner::Later { future, .. } => future.is_none(),
        }
    }

    /// The result once it is there, taken once (as [`TaskHandle::try_take`]).
    pub fn try_take(&mut self) -> Option<Result<T, TaskError>> {
        self.run_due();
        match &mut self.inner {
            FrameJobInner::Task { task, .. } => task.try_take(),
            FrameJobInner::Later { result, .. } => result.take(),
        }
    }

    pub fn cancel(&self) {
        match &self.inner {
            FrameJobInner::Task { task, .. } => task.cancel(),
            FrameJobInner::Later { token, .. } => token.cancel(),
        }
    }

    pub fn token(&self) -> CancellationToken {
        match &self.inner {
            FrameJobInner::Task { task, .. } => task.token(),
            FrameJobInner::Later { token, .. } => token.clone(),
        }
    }
}

impl<T> Drop for FrameJob<T> {
    fn drop(&mut self) {
        if let FrameJobInner::Task { task, cancel_on_drop: true } = &self.inner {
            if !task.is_finished() { task.cancel(); }
        }
    }
}

fn panic_report(payload: Box<dyn Any + Send>) -> PanicReport {
    let message: Arc<str> = if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).into()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str().into()
    } else {
        "non-string panic payload".into()
    };
    PanicReport { message }
}

/// Creates dedicated, long-lived threads.
///
/// This is NOT the way to run a job. A job (a decode, a fetch, a scan, an
/// encode — anything with an end) goes to [`Cx::task_pool`], whose workers
/// already exist and are warm on every target. `spawn_worker` exists for the
/// handful of threads an app creates ONCE at start-up and then feeds over a
/// channel for its whole life: an audio engine, a decode loop, a network or
/// websocket pump, a file watcher. On the web every call here boots a fresh
/// Web Worker (hundreds of milliseconds); on desktop it is an OS thread.
#[derive(Clone)]
pub struct ThreadSpawner {
    ui_thread: ThreadId,
    parallelism: NonZeroUsize,
    runtime_open: Arc<AtomicBool>,
    workers: Arc<Mutex<RuntimeWorkers>>,
}

#[derive(Default)]
struct RuntimeWorkers {
    // Weak inners do not count as pool handles or keep completed workers alive.
    pools: Vec<Weak<PoolInner>>,
    tokens: Vec<Weak<CancellationInner>>,
}

impl fmt::Debug for ThreadSpawner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadSpawner")
            .field("parallelism", &self.parallelism)
            .finish_non_exhaustive()
    }
}

impl ThreadSpawner {
    pub(crate) fn for_current_thread(parallelism: usize) -> Self {
        Self {
            ui_thread: std::thread::current().id(),
            parallelism: NonZeroUsize::new(parallelism.max(1)).unwrap(),
            runtime_open: Arc::new(AtomicBool::new(true)),
            workers: Arc::new(Mutex::new(RuntimeWorkers::default())),
        }
    }

    pub(crate) fn with_parallelism(&self, parallelism: usize) -> Self {
        Self {
            ui_thread: self.ui_thread,
            parallelism: NonZeroUsize::new(parallelism.max(1)).unwrap(),
            runtime_open: self.runtime_open.clone(),
            workers: self.workers.clone(),
        }
    }

    /// Create one dedicated long-lived thread. Call it once at start-up for a
    /// loop that is fed over a channel; never per job — jobs go to
    /// [`TaskPool::submit`]. The handle reports the thread's terminal result;
    /// `detach()` it when nobody waits for that.
    pub fn spawn_worker<F, T>(
        &self,
        options: ThreadOptions,
        f: F,
    ) -> Result<TaskHandle<T>, SpawnError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.spawn_worker_or_lost(options, f, || {})
    }

    /// [`Self::spawn_worker`], and `lost` called if the thread is lost without unwinding (a
    /// Web Worker that trapped): `f`'s captures are then never dropped. A native thread
    /// unwinds, or takes the process with it.
    pub(crate) fn spawn_worker_or_lost<F, T>(
        &self,
        options: ThreadOptions,
        f: F,
        lost: impl FnOnce() + Send + 'static,
    ) -> Result<TaskHandle<T>, SpawnError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        if !self.runtime_open.load(Ordering::Acquire) {
            return Err(SpawnError::RuntimeClosed);
        }
        validate_stack_size(options.stack_size)?;
        let token = CancellationToken::new();
        {
            let mut workers = self.workers.lock().unwrap();
            if !self.runtime_open.load(Ordering::Acquire) {
                return Err(SpawnError::RuntimeClosed);
            }
            workers.tokens.retain(|token| token.strong_count() != 0);
            workers.tokens.push(Arc::downgrade(&token.inner));
        }
        let state = Arc::new(TaskState::default());
        let run_state = state.clone();
        let run_token = token.clone();
        let run = move || {
            if run_token.is_cancelled() {
                run_state.complete(Err(TaskError::Cancelled));
                return;
            }
            let result = catch_unwind(AssertUnwindSafe(f))
                .map_err(|payload| TaskError::Panicked(panic_report(payload)));
            run_state.complete(result);
        };

        #[cfg(not(target_arch = "wasm32"))]
        {
            drop(lost);
            let mut builder = std::thread::Builder::new();
            if let Some(name) = &options.name {
                builder = builder.name(name.to_string());
            }
            if let Some(stack_size) = options.stack_size {
                builder = builder.stack_size(stack_size);
            }
            let priority = options.priority;
            let priority_status = priority_state(PriorityStatus::Pending);
            let applied_status = priority_status.clone();
            let native_join = builder
                .spawn(move || {
                    applied_status
                        .store(Cx::set_thread_priority(priority) as u8, Ordering::Release);
                    run();
                })
                .map_err(map_spawn_io_error)?;
            Ok(TaskHandle {
                state,
                token,
                class: None,
                ui_thread: self.ui_thread,
                priority_status,
                native_join: Some(native_join),
            })
        }

        #[cfg(all(target_arch = "wasm32", not(target_feature = "atomics")))]
        {
            let _ = (options, run, state, token, lost);
            Err(SpawnError::Unsupported)
        }

        #[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
        {
            spawn_web_task(self.ui_thread, options, state, token, run, Box::new(lost))
        }
    }

    pub fn available_parallelism(&self) -> NonZeroUsize {
        self.parallelism
    }

    pub fn worker_count(&self, reserve_for_ui: usize, cap: usize) -> NonZeroUsize {
        worker_count_from(self.parallelism, reserve_for_ui, cap)
    }

    pub fn scheduler(&self) -> Result<Scheduler, SpawnError> {
        Scheduler::new(self.clone())
    }

    pub(crate) fn close_runtime(&self) {
        let workers = {
            let mut workers = self.workers.lock().unwrap();
            self.runtime_open.store(false, Ordering::Release);
            std::mem::take(&mut *workers)
        };
        // The process's pool is not this runtime's, whichever Cx happened to start it: other Cx
        // run on it (`Cx::close_task_pool`). No registry lock spans cancellation, job drops or
        // waking a worker.
        let shared = app_pool().lock().unwrap().clone();
        for pool in workers.pools.into_iter().filter(|pool| !pool.ptr_eq(&shared)).filter_map(|pool| pool.upgrade()) {
            pool.close(ShutdownMode::CancelPending);
        }
        for inner in workers.tokens.into_iter().filter_map(|token| token.upgrade()) {
            CancellationToken { inner }.cancel();
        }
    }

    fn register_pool(&self, pool: &Arc<PoolInner>) -> Result<(), SpawnError> {
        let mut workers = self.workers.lock().unwrap();
        if !self.runtime_open.load(Ordering::Acquire) {
            return Err(SpawnError::RuntimeClosed);
        }
        workers.pools.retain(|pool| pool.strong_count() != 0);
        workers.pools.push(Arc::downgrade(pool));
        Ok(())
    }
}

fn validate_stack_size(stack_size: Option<usize>) -> Result<(), SpawnError> {
    if let Some(requested) = stack_size {
        if !(MIN_THREAD_STACK_SIZE..=MAX_THREAD_STACK_SIZE).contains(&requested)
            || requested % 16 != 0
        {
            return Err(SpawnError::InvalidStackSize { requested });
        }
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn map_spawn_io_error(error: std::io::Error) -> SpawnError {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::WouldBlock | ErrorKind::OutOfMemory => SpawnError::ResourceLimit,
        _ => SpawnError::Backend(error.to_string().into()),
    }
}

/// The machine's cores ([`makepad_cpu_budget::machine_cores`]: what the OS shows the process, or
/// the machine its run was told, `MAKEPAD_MACHINE_CORES`, where a CPU quota at its start would
/// size it for its whole life; on the web, what the page reported at `ToWasmInit`).
pub fn available_parallelism() -> NonZeroUsize {
    NonZeroUsize::new(makepad_cpu_budget::machine_cores()).unwrap_or(NonZeroUsize::new(1).unwrap())
}

pub fn worker_count(reserve_for_ui: usize, cap: usize) -> NonZeroUsize {
    worker_count_from(available_parallelism(), reserve_for_ui, cap)
}

/// Physical topology available to this process, detected once at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MachineTopology {
    pub logical: usize,
    pub physical: usize,
    pub performance: usize,
    pub efficiency: usize,
    pub source: &'static str,
}

impl MachineTopology {
    pub fn homogeneous(physical: usize) -> Self {
        let physical = physical.max(1);
        Self {
            logical: physical,
            physical,
            performance: physical,
            efficiency: 0,
            source: "homogeneous",
        }
    }


    #[cfg(not(target_arch = "wasm32"))]
    fn limited_to(mut self, logical: usize) -> Self {
        self.logical = self.logical.min(logical.max(1));
        self.physical = self.physical.min(self.logical).max(1);
        self.performance = self.performance.min(self.physical).max(1);
        self.efficiency = self.efficiency.min(self.physical - self.performance);
        self
    }
}

pub fn machine_topology() -> MachineTopology {
    static TOPOLOGY: OnceLock<MachineTopology> = OnceLock::new();
    *TOPOLOGY.get_or_init(|| detect_machine_topology(available_parallelism().get()))
}

#[cfg(target_vendor = "apple")]
fn detect_machine_topology(logical: usize) -> MachineTopology {
    fn count(name: &[u8]) -> Option<usize> {
        unsafe extern "C" {
            fn sysctlbyname(
                name: *const std::ffi::c_char,
                old: *mut std::ffi::c_void,
                size: *mut usize,
                new: *mut std::ffi::c_void,
                new_size: usize,
            ) -> i32;
        }
        let mut value = 0u32;
        let mut size = std::mem::size_of_val(&value);
        let result = unsafe {
            sysctlbyname(
                name.as_ptr().cast(),
                (&mut value as *mut u32).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (result == 0 && size == 4 && value > 0).then_some(value as usize)
    }
    let physical = count(b"hw.physicalcpu\0");
    let performance = count(b"hw.perflevel0.physicalcpu\0");
    let physical = physical.unwrap_or(1);
    let performance = performance.unwrap_or(physical).min(physical);
    MachineTopology {
        logical,
        physical,
        performance,
        efficiency: physical - performance,
        source: "sysctl-physical",
    }
    .limited_to(logical)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn detect_machine_topology(logical: usize) -> MachineTopology {
    use std::{
        collections::{BTreeMap, BTreeSet},
        fs,
    };
    let cpu_list = |list: &str| -> BTreeSet<usize> {
        list.trim()
            .split(',')
            .flat_map(|range| {
                let mut bounds = range.split('-');
                let first = bounds.next().and_then(|n| n.parse::<usize>().ok());
                let last = bounds
                    .next()
                    .and_then(|n| n.parse::<usize>().ok())
                    .or(first);
                first
                    .zip(last)
                    .into_iter()
                    .flat_map(|(first, last)| first..=last)
            })
            .collect()
    };
    // Intel hybrid PMUs identify core classes directly. cpu_capacity can
    // differ even within one class (e.g. a preferred boost core), so equality
    // with the highest capacity must not reduce four P cores to one worker.
    let performance_cpus = cpu_list(
        &fs::read_to_string("/sys/bus/event_source/devices/cpu_core/cpus").unwrap_or_default(),
    );
    let efficiency_cpus = cpu_list(
        &fs::read_to_string("/sys/bus/event_source/devices/cpu_atom/cpus").unwrap_or_default(),
    );
    // Respect affinity/cpuset restrictions, and deduplicate SMT siblings.
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let allowed = status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"));
    let mut cores = BTreeMap::new();
    if let Some(allowed) = allowed {
        for cpu in cpu_list(allowed) {
            let base = format!("/sys/devices/system/cpu/cpu{cpu}");
            let siblings = fs::read_to_string(format!("{base}/topology/thread_siblings_list"));
            let Ok(siblings) = siblings else { continue };
            let capacity = fs::read_to_string(format!("{base}/cpu_capacity"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok());
            let performance = if performance_cpus.contains(&cpu) {
                Some(true)
            } else if efficiency_cpus.contains(&cpu) {
                Some(false)
            } else {
                None
            };
            cores
                .entry(siblings.trim().to_string())
                .or_insert((capacity, performance));
        }
    }
    if cores.is_empty() {
        return MachineTopology {
            source: "physical-unavailable-conservative",
            logical,
            ..MachineTopology::homogeneous(1)
        };
    }
    let physical = cores.len();
    let pmu_classes = cores.values().all(|(_, class)| class.is_some());
    let performance = if pmu_classes {
        let count = cores
            .values()
            .filter(|(_, class)| *class == Some(true))
            .count();
        // An affinity mask containing only efficiency cores is homogeneous
        // for this process; these are its fastest available cores.
        if count == 0 {
            physical
        } else {
            count
        }
    } else if cores.values().all(|(capacity, _)| capacity.is_some()) {
        let max = cores.values().filter_map(|(capacity, _)| *capacity).max();
        cores
            .values()
            .filter(|(capacity, _)| *capacity == max)
            .count()
    } else {
        physical
    };
    MachineTopology {
        logical,
        physical,
        performance,
        efficiency: physical - performance,
        source: if pmu_classes {
            "sysfs-pmu-affinity-physical"
        } else {
            "sysfs-affinity-physical"
        },
    }
    .limited_to(logical)
}

#[cfg(target_os = "windows")]
fn detect_machine_topology(logical: usize) -> MachineTopology {
    // Query RelationProcessorCore. Each variable-size record is one physical
    // core, regardless of the number of SMT bits in its group masks.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLogicalProcessorInformationEx(
            relationship: u32,
            buffer: *mut u8,
            length: *mut u32,
        ) -> i32;
    }
    let mut bytes = 0u32;
    unsafe {
        GetLogicalProcessorInformationEx(0, std::ptr::null_mut(), &mut bytes);
    }
    let mut classes = Vec::new();
    if bytes > 0 {
        let mut buffer = vec![0u8; bytes as usize];
        if unsafe { GetLogicalProcessorInformationEx(0, buffer.as_mut_ptr(), &mut bytes) } != 0 {
            let mut offset = 0;
            while offset + 32 <= bytes as usize {
                let relationship =
                    u32::from_ne_bytes(buffer[offset..offset + 4].try_into().unwrap());
                let size =
                    u32::from_ne_bytes(buffer[offset + 4..offset + 8].try_into().unwrap()) as usize;
                if size < 32 || offset + size > bytes as usize {
                    break;
                }
                if relationship == 0 {
                    classes.push(buffer[offset + 9]);
                }
                offset += size;
            }
        }
    }
    if classes.is_empty() {
        return MachineTopology {
            source: "physical-unavailable-conservative",
            logical,
            ..MachineTopology::homogeneous(1)
        };
    }
    let max = classes.iter().copied().max().unwrap();
    let performance = classes.iter().filter(|c| **c == max).count();
    MachineTopology {
        logical,
        physical: classes.len(),
        performance,
        efficiency: classes.len() - performance,
        source: "windows-physical",
    }
    .limited_to(logical)
}

#[cfg(not(any(
    target_vendor = "apple",
    target_os = "linux",
    target_os = "android",
    target_os = "windows"
)))]
fn detect_machine_topology(logical: usize) -> MachineTopology {
    MachineTopology {
        logical,
        source: "physical-unavailable-conservative",
        ..MachineTopology::homogeneous(1)
    }
}

fn worker_count_from(parallelism: NonZeroUsize, reserve_for_ui: usize, cap: usize) -> NonZeroUsize {
    let available = parallelism.get().saturating_sub(reserve_for_ui).max(1);
    NonZeroUsize::new(available.min(cap.max(1))).unwrap()
}

impl Cx {
    pub fn thread_spawner(&self) -> ThreadSpawner {
        self.thread_spawner.with_parallelism(self.cpu_cores.max(1))
    }

    /// The runtime's background executor: created once (at `Event::Startup`,
    /// or on first use), sized to the machine, workers warm on every target.
    /// The returned handle is a cheap clone that any thread may submit on.
    pub fn task_pool(&self) -> TaskPool {
        self.task_pool
            .get_or_init(|| {
                let spawner = self.thread_spawner();
                match TaskPool::shared(spawner) {
                    Ok(pool) => pool,
                    Err(error) => {
                        crate::log!("task pool unavailable ({error}); background jobs are refused");
                        TaskPool::closed()
                    }
                }
            })
            .clone()
    }

    /// From now on this Cx runs as a target without worker threads does
    /// (wasm without atomics): its pool is [`TaskPool::closed`], so every
    /// submit is refused and callers take their synchronous path. The shared
    /// pool other Cx use stays open, and jobs this Cx submitted to it before
    /// run on.
    pub fn use_closed_task_pool(&mut self) {
        self.task_pool = std::cell::OnceCell::from(TaskPool::closed());
    }

    /// From now on this Cx's pool is one of its own whose one worker has not started, as a
    /// browser's Web Workers are for their first moments: it takes jobs and runs none. The
    /// returned call fails its worker as a Web Worker fails to start, which closes the pool
    /// and cancels what it queued (tests of callers' inline fallbacks).
    #[doc(hidden)]
    pub fn use_unstarted_task_pool(&mut self) -> impl FnOnce() {
        let pool = PoolInner::unspawned(self.thread_spawner.ui_thread, 1, 0, 0, 0, BudgetHandle::of_cores(2));
        let inner = pool.inner.clone();
        self.task_pool = std::cell::OnceCell::from(pool);
        move || drop(PoolWorkerExit(inner, 0))
    }

    /// Configure this Cx before taking pool handles to drive their frame jobs inline. Call
    /// [`frame_jobs_new_frame`] at the start of each display frame.
    pub fn use_inline_frame_jobs(&mut self) {
        self.task_pool = std::cell::OnceCell::from(self.task_pool().with_inline_frame_jobs());
    }

    /// From now on this Cx's pool is one of its own: one worker on a CPU budget of its own, so
    /// what it reads of its pool (`/settled`) is its own jobs alone. The process's app pool is
    /// every Cx's, and so every test's in one process.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn use_own_task_pool(&mut self) {
        let pool = TaskPool::create(self.thread_spawner(), 1, BudgetHandle::of_cores(2)).expect("a pool of its own");
        self.task_pool = std::cell::OnceCell::from(pool);
    }

    pub(crate) fn warm_task_pool(&self) {
        let status = Cx::set_thread_priority(CxThreadPriority::UserInteractive);
        crate::trace!("pool", "UI thread priority UserInteractive: {status:?}");
        let _ = self.task_pool();
    }

    /// The app pool's backlog once it has started (`/settled`).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn task_pool_backlog(&self) -> Option<PoolBacklog> {
        self.task_pool.get().map(TaskPool::backlog)
    }

    /// Shared CPU budget plus app worker and queue counts.
    pub fn task_pool_summary(&self) -> String {
        match self.task_pool.get() {
            Some(pool) => pool.summary(),
            None => "pool: not started".to_string(),
        }
    }

    /// This Cx's end: the jobs it submitted stop and it submits no more. The process's pool goes
    /// on for the other Cx, and closes with its last handle.
    pub(crate) fn close_task_pool(&self) {
        if let Some(pool) = self.task_pool.get() {
            crate::trace!("pool", "{}", pool.summary());
            pool.close(ShutdownMode::CancelPending);
        }
    }

    /// One dedicated long-lived thread (see [`ThreadSpawner::spawn_worker`]).
    pub fn spawn_worker<F, T>(&self, f: F) -> Result<TaskHandle<T>, SpawnError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let result = self
            .thread_spawner()
            .spawn_worker(ThreadOptions::default(), f);
        log_unsupported_spawn_once(&result);
        result
    }

    pub fn spawn_worker_with<F, T>(
        &self,
        options: ThreadOptions,
        f: F,
    ) -> Result<TaskHandle<T>, SpawnError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let result = self.thread_spawner().spawn_worker(options, f);
        log_unsupported_spawn_once(&result);
        result
    }
}

fn log_unsupported_spawn_once<T>(result: &Result<TaskHandle<T>, SpawnError>) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    match result {
        Err(SpawnError::Unsupported) if !LOGGED.swap(true, Ordering::AcqRel) => {
            crate::error!("Cx::spawn_worker is unsupported on wasm without atomics");
        }
        Err(error) if !matches!(error, SpawnError::Unsupported) => {
            crate::error!("Cx::spawn_worker failed: {error}");
        }
        _ => {}
    }
}

/// Scheduling priority. Ordering puts Interactive above Visible above Background.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    Background,
    Visible,
    Interactive,
}
impl Class {
    fn budget(self) -> u8 {
        match self {
            Self::Interactive => makepad_cpu_budget::INTERACTIVE,
            Self::Visible => makepad_cpu_budget::VISIBLE,
            Self::Background => makepad_cpu_budget::BACKGROUND,
        }
    }
    fn of_budget(class: u8) -> Self {
        match class {
            makepad_cpu_budget::INTERACTIVE => Self::Interactive,
            makepad_cpu_budget::VISIBLE => Self::Visible,
            _ => Self::Background,
        }
    }
}

#[derive(Debug)]
pub struct Stale;
impl fmt::Display for Stale {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("superseded or cancelled")
    }
}
impl std::error::Error for Stale {}

#[derive(Clone, Default)]
pub struct Version(Arc<AtomicU64>);
impl Version {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn next(&self) -> Ticket {
        let value = self.0.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        Ticket {
            version: Some(self.0.clone()),
            value,
        }
    }
    pub fn bump(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}
#[derive(Clone)]
pub struct Ticket {
    version: Option<Arc<AtomicU64>>,
    value: u64,
}
impl Ticket {
    pub fn none() -> Self {
        Self {
            version: None,
            value: 0,
        }
    }
    pub fn is_stale(&self) -> bool {
        self.version
            .as_ref()
            .is_some_and(|v| v.load(Ordering::Acquire) != self.value)
    }
}

#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

// Web workers get their monotonic clock from the host.
#[cfg(target_arch = "wasm32")]
struct Instant(f64);
#[cfg(target_arch = "wasm32")]
impl Instant {
    fn now() -> Self {
        Self(Cx::monotonic_now())
    }

    fn elapsed(&self) -> Duration {
        Duration::from_secs_f64((Cx::monotonic_now() - self.0).max(0.0))
    }
}

const CHECKPOINT_QUANTUM: Duration = Duration::from_millis(10);

struct JobContext {
    budget: BudgetHandle,
    permit: Option<u32>,
    checkpoint_at: Instant,
    class: Class,
    label: &'static str,
    ticket: Ticket,
    token: CancellationToken,
    parents: Vec<(Ticket, CancellationToken)>,
    helper: bool,
    /// The group of jobs it takes its turns with ([`worker_wanted`]).
    share: Option<Arc<Share>>,
    /// The class requested through a task handle or by a job queued behind this one on a strand.
    raised: Option<Arc<Raised>>,
}
impl JobContext {
    fn should_yield(&self) -> bool {
        self.permit.is_some_and(|permit| self.budget.should_yield(permit))
    }

    /// Takes on the class the job was raised to: a job whose permit is out now follows it there.
    fn follow_raise(&mut self) {
        let Some(raised) = &self.raised else { return };
        let class = Class::of_budget(raised.class.load(Ordering::Relaxed));
        if class.budget() < self.class.budget() {
            self.class = class;
            if let Some(permit) = self.permit {
                self.budget.reclass(permit, class.budget());
                makepad_cpu_budget::set_thread_class(class.budget());
            }
        }
    }
}
/// The most urgent class requested for a job.
struct Raised {
    class: AtomicU8,
    /// The thread running the job, set when it takes its worker.
    wake: OnceLock<makepad_cpu_budget::Wake>,
    /// The checkpoint's budget and ticket while it waits. Guards the yield, each poll and raises.
    waits: Mutex<Option<(BudgetHandle, u64)>>,
}
impl Raised {
    fn raise(&self, class: Class) -> bool {
        let rose = self.class.fetch_min(class.budget(), Ordering::Relaxed) > class.budget();
        if rose {
            if let Some((budget, ticket)) = self.waits.lock().unwrap().as_ref() {
                budget.raise_waiter(*ticket, self.class.load(Ordering::Relaxed));
            }
            if let Some(wake) = self.wake.get() {
                wake.unpark();
            }
        }
        rose
    }
}
thread_local! {
    static JOB: std::cell::RefCell<Option<JobContext>> = const { std::cell::RefCell::new(None) };
    /// The physical worker, including while it runs a nested job on another budget.
    static WORKER_POOL: std::cell::RefCell<Option<(Arc<PoolInner>, usize)>> = const { std::cell::RefCell::new(None) };
}
pub fn current_class() -> Option<Class> {
    JOB.with(|j| j.borrow().as_ref().map(|j| j.class))
}

/// A job that takes task after task (a crew's helper) gives its worker back at its next task
/// boundary when a higher class waits in its pool or for a CPU permit, or the budget is over its
/// cores. A scope's job also gives way if another job of its class waits while its scope holds
/// more than its share of the workers.
/// Fan-out helpers leave at an item boundary so the next job can use this thread.
pub fn worker_wanted() -> bool {
    let Some((class, should_yield)) = JOB.with(|j| j.borrow().as_ref().map(|j| (j.class, j.should_yield()))) else {
        return false;
    };
    should_yield || higher_queued_in_pool(class) || over_share_in_pool()
}

/// The pool's half of [`worker_wanted`]: a job of a higher class than `class` waits in the calling
/// worker's pool. The permit's half answers for the job's budget.
fn higher_queued_in_pool(class: Class) -> bool {
    WORKER_POOL.with(|p| p.borrow().as_ref().is_some_and(|(pool, _)| pool.higher_queued(class)))
}

/// The calling job's group holds more than its part of its pool's workers while another job of
/// its class waits ([`PoolInner::over_share`]).
fn over_share_in_pool() -> bool {
    let Some(share) = JOB.with(|j| j.borrow().as_ref().and_then(|j| j.share.clone())) else {
        return false;
    };
    WORKER_POOL.with(|p| p.borrow().as_ref().is_some_and(|(pool, _)| pool.over_share(&share)))
}

/// A job that yields its CPU permit frees its worker's place until it is admitted again.
pub fn checkpoint() -> Result<(), Stale> {
    JOB.with(|cell| {
        let mut context = cell.borrow_mut();
        let Some(job) = context.as_mut() else {
            return Ok(());
        };
        if job.ticket.is_stale()
            || job.token.is_cancelled()
            || job
                .parents
                .iter()
                .any(|(ticket, token)| ticket.is_stale() || token.is_cancelled())
        {
            // The quantum does not restart: every later poll reports the stale job too, so a
            // caller that ignores one `Stale` (a pacing hook) never hides it from the next.
            return Err(Stale);
        }
        job.checkpoint_at = Instant::now();
        if let Some(permit) = job.permit {
            // A helper observes should_yield at its item boundary and leaves.
            // Calling the parking operation here would race a newly arriving
            // waiter even after should_yield returned false.
            if !job.helper {
                #[cfg(relax)]
                let (held, location) = std::relax::held_lock();
                #[cfg(not(relax))]
                let (held, location): (
                    u32,
                    Option<&std::panic::Location<'static>>,
                ) = (0, None);
                let site = location.map(|l| format!("{}:{}", l.file(), l.line()));
                let site = site.as_deref().unwrap_or("");
                let mut admission = job.budget.admission();
                let raised = job.raised.clone();
                let lock_waits = || raised.as_ref().map(|r| r.waits.lock().unwrap());
                {
                    let waits = lock_waits();
                    job.follow_raise();
                    job.permit = admission.checkpoint(permit, held, site);
                    if let (None, Some(mut waits)) = (job.permit, waits) {
                        *waits = Some((job.budget.clone(), admission.ticket().expect("a yielded job has a ticket")));
                    }
                }
                if job.permit.is_none() {
                    let _parked = ParkedWorker::park_if(|_| true);
                    loop {
                        let waits = lock_waits();
                        let class = raised.as_ref().map_or(job.class.budget(), |r| r.class.load(Ordering::Relaxed));
                        if let Some(permit) = admission.poll(class, makepad_cpu_budget::APP, job.label) {
                            if let Some(mut waits) = waits { *waits = None; }
                            job.permit = Some(permit);
                            job.class = Class::of_budget(class);
                            break;
                        }
                        drop(waits);
                        makepad_cpu_budget::park_admission(class);
                    }
                }
            }
        }
        Ok(())
    })
}

fn checkpoint_due() -> bool {
    JOB.with(|j| {
        j.borrow().as_ref().is_some_and(|job| job.checkpoint_at.elapsed() >= CHECKPOINT_QUANTUM)
    })
}

/// Poll from a loop whose iterations take microseconds. A full [`checkpoint`] takes the
/// budget lock and records the stretch since the previous checkpoint, which can cost more
/// than the iteration. The first poll after a scheduling quantum calls that checkpoint.
/// Outside a pool job this returns `Ok(())`.
pub fn checkpoint_when_due() -> Result<(), Stale> {
    if checkpoint_due() { checkpoint() } else { Ok(()) }
}

/// The calling thread is a pool's own worker, whose OS class (macOS QoS, Linux nice and scheduling
/// policy) follows the job it runs. A thread the pool does not own (an app's long-lived thread, a
/// tool's, a test's) that fans out or runs a claimed job keeps its own priority while it is in the
/// job (`JobGuard`): its share runs at that priority, its helpers at the job's class. A Linux thread
/// cannot climb back from Background, and a thread outside the pool's jobs has no class to go back
/// to, so its first Background fan-out used to demote it for good.
fn on_pool_worker() -> bool {
    WORKER_POOL.with(|p| p.borrow().is_some())
}

// On the same budget a nested job borrows the caller's row, which a checkpoint can replace.
// Across budgets the caller keeps its row and lends its token until the nested guard drops.
// A thread `set_ui_thread` marked (the UI's, the JIT owner's) takes no row: it is outside
// admission, and its wait for a token would stall the UI, or every thread waiting on the JIT.
struct JobGuard {
    previous: Option<JobContext>,
    borrowed: bool,
    /// on a thread outside the pool: whether it kept its priority before this job
    kept: Option<bool>,
}
impl JobGuard {
    fn enter(
        class: Class,
        label: &'static str,
        ticket: Ticket,
        token: CancellationToken,
        permit: Option<u32>,
        raised: Option<Arc<Raised>>,
        budget: &BudgetHandle,
    ) -> Self {
        // before admission, which applies the job's class to the admitted thread
        let kept = (!on_pool_worker()).then(|| makepad_cpu_budget::set_thread_keeps_priority(true));
        let mut previous = JOB.with(|j| j.borrow_mut().take());
        let borrowed_permit = previous.as_mut().and_then(|job| {
            let row = job.permit?;
            if job.budget.id() == budget.id() {
                debug_assert!(permit.is_none());
                budget.reclass(row, class.budget());
                job.permit.take()
            } else {
                job.budget.lend_permit(row);
                None
            }
        });
        let borrowed = borrowed_permit.is_some();
        let permit = match borrowed_permit.or(permit) {
            Some(row) => Some(row),
            None if makepad_cpu_budget::on_ui_thread() => None,
            None => Some(budget.admit(class.budget(), makepad_cpu_budget::APP, label)),
        };
        makepad_cpu_budget::set_thread_class(class.budget());
        let parents = previous
            .as_ref()
            .map(|p| {
                let mut parents = p.parents.clone();
                parents.push((p.ticket.clone(), p.token.clone()));
                parents
            })
            .unwrap_or_default();
        JOB.with(|j| {
            *j.borrow_mut() = Some(JobContext {
                budget: budget.clone(),
                permit,
                checkpoint_at: Instant::now(),
                class,
                label,
                ticket,
                token,
                parents,
                helper: false,
                share: None,
                raised: raised.or_else(|| if borrowed { previous.as_ref().and_then(|p| p.raised.clone()) } else { None }),
            })
        });
        Self { previous, borrowed, kept }
    }
}
impl Drop for JobGuard {
    fn drop(&mut self) {
        let job = JOB.with(|j| j.borrow_mut().take()).unwrap();
        if let Some(permit) = job.permit {
            if self.borrowed {
                let previous = self.previous.as_mut().unwrap();
                if let Some(raised) = &previous.raised {
                    previous.class = Class::of_budget(raised.class.load(Ordering::Relaxed));
                }
                job.budget.reclass(permit, previous.class.budget());
                previous.permit = Some(permit);
            } else {
                job.budget.release(permit);
            }
        }
        if let Some(JobContext { budget, permit: Some(row), class, .. }) = &self.previous {
            if !self.borrowed {
                budget.take_back_permit(*row);
            }
            makepad_cpu_budget::set_thread_class(class.budget());
        }
        JOB.with(|j| *j.borrow_mut() = self.previous.take());
        if let Some(kept) = self.kept {
            makepad_cpu_budget::set_thread_keeps_priority(kept);
        }
    }
}
/// Runs `f`, which waits for other jobs, without the calling job's CPU permit: waiting never
/// retains one. The job is admitted again once `f` returns (or unwinds). Hold no lock across it
/// that a job admitted meanwhile needs: admission may wait for one of them.
/// The waiting job frees its place for a spare worker through its re-admission.
pub fn without_permit<R>(f: impl FnOnce() -> R) -> R {
    struct Restore {
        released: bool,
        // Fields drop after Restore::drop re-admits the job, including on unwind.
        _parked: Option<ParkedWorker>,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            if self.released {
                JOB.with(|j| {
                    let mut context = j.borrow_mut();
                    let job = context.as_mut().unwrap();
                    job.permit = Some(match &job.raised {
                        Some(raised) => {
                            let permit = job.budget.admit_following(raised.class.as_ptr(), makepad_cpu_budget::APP, job.label);
                            job.class = Class::of_budget(raised.class.load(Ordering::Relaxed));
                            permit
                        }
                        None => job.budget.admit(job.class.budget(), makepad_cpu_budget::APP, job.label),
                    });
                });
            }
        }
    }
    let released = JOB.with(|j| {
        let mut context = j.borrow_mut();
        let Some(job) = context.as_mut() else { return false };
        let Some(permit) = job.permit.take() else { return false };
        job.budget.release(permit);
        true
    });
    let mut restore = Restore { released, _parked: None };
    if released {
        restore._parked = ParkedWorker::park_if(|_| true);
    }
    let result = f();
    drop(restore);
    result
}

/// Gives the calling job's CPU permit back and asks for it again behind every job that waits for
/// one: a fresh FIFO ticket, where a [`checkpoint`] keeps the job's first. A long job of short
/// steps calls it between them so that a job of its class queued meanwhile runs first. Otherwise
/// the oldest job keeps its class's last permit to its end, which on a small budget (one Background
/// permit at four cores) holds every other job of that class. With nothing waiting, it goes on at
/// once. Outside a pool job it does nothing.
pub fn yield_to_waiting() {
    without_permit(|| ());
}

/// Waits the UI thread made through [`makepad_core_util::blocking`], for every pool: the platform
/// test asserts it stays put.
static UI_THREAD_WAITS: AtomicUsize = AtomicUsize::new(0);

/// [`makepad_core_util::blocking`]'s hook, installed with the first pool: a pool job waiting for
/// another thread's work (a [`makepad_core_util::once::ComputeOnce`] another job computes) holds
/// no CPU permit while it waits ([`without_permit`]), so the job it waits for can pace. A UI
/// thread must not wait so; one that does is counted and logged once per waited-for type, and
/// still waits: a wait is better than a crash. Runs only on a contended wait, never per frame.
fn blocking_wait(wait: &mut dyn FnMut(), what: &'static str) {
    if makepad_core_util::ui_thread::is_ui_thread() {
        UI_THREAD_WAITS.fetch_add(1, Ordering::Relaxed);
        static LOGGED: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
        let mut logged = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
        if !logged.contains(&what) {
            logged.push(what);
            drop(logged);
            crate::log!("the UI thread waited for another thread to compute a {what}: read it with `get` and ask a job for it");
        }
    }
    without_permit(|| wait())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueOrder {
    Fifo,
    Lifo,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownMode {
    Drain,
    CancelPending,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmitError {
    Closed,
}
impl fmt::Display for SubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("task pool closed")
    }
}
impl std::error::Error for SubmitError {}

struct PoolJob {
    class: Class,
    label: &'static str,
    submitted_at: f64,
    ticket: Ticket,
    token: CancellationToken,
    /// The work, then its handle's answer: it counts the job in `completed` between the two.
    run: Option<Box<dyn FnOnce(&AtomicU64) + Send>>,
    cancel: Option<Box<dyn FnOnce() + Send>>,
    /// Its handle's answer should its worker be lost while it runs ([`RunningJob`]); none for
    /// a scope's job, whose answer borrows the scope.
    lost: Option<Box<dyn FnOnce() + Send>>,
    /// Its place in the jobs of the handle it was submitted through (`JobSet`): left once it
    /// ran or was dropped, after its handle is answered.
    member: Option<SetMember>,
    /// Shared with the submitted job's handle or with the strand running it.
    raised: Option<Arc<Raised>>,
}
impl PoolJob {
    /// Runs the job and counts it in `completed` before its handle is answered.
    fn run(mut self, completed: &AtomicU64) {
        if self.ticket.is_stale() || self.token.is_cancelled() {
            completed.fetch_add(1, Ordering::Relaxed);
            // the drop answers the handle (cancelled)
            return;
        }
        self.cancel.take();
        if let Some(run) = self.run.take() {
            run(completed);
        }
    }
}
impl Drop for PoolJob {
    fn drop(&mut self) {
        if self.run.is_some() {
            self.token.cancel();
            struct CancelOnDrop(Option<Box<dyn FnOnce() + Send>>);
            impl Drop for CancelOnDrop {
                fn drop(&mut self) {
                    if let Some(cancel) = self.0.take() { cancel(); }
                }
            }
            let _complete = CancelOnDrop(self.cancel.take());
            self.run.take();
        }
    }
}
fn task_job<F, T>(
    ui_thread: ThreadId,
    class: Class,
    label: &'static str,
    ticket: Ticket,
    f: F,
    internal: bool,
) -> (PoolJob, TaskHandle<T>)
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    task_job_with_token(
        ui_thread, class, label, ticket, CancellationToken::new(), move || Ok(f()), internal,
    )
}

fn task_job_with_token<F, T>(
    ui_thread: ThreadId,
    class: Class,
    label: &'static str,
    ticket: Ticket,
    token: CancellationToken,
    f: F,
    internal: bool,
) -> (PoolJob, TaskHandle<T>)
where
    F: FnOnce() -> Result<T, TaskError> + Send + 'static,
    T: Send + 'static,
{
    let state = Arc::new(TaskState::default());
    let run_state = state.clone();
    let cancel_state = state.clone();
    let lost_state = state.clone();
    let priority_status = priority_state(PriorityStatus::Pending);
    let status = priority_status.clone();
    let job = PoolJob {
        class,
        label,
        submitted_at: Cx::monotonic_now(),
        ticket,
        token: token.clone(),
        run: Some(Box::new(move |completed: &AtomicU64| {
            // (the class it runs at: a strand's job may have been raised since it was queued)
            status.store(
                if on_pool_worker() && makepad_cpu_budget::set_thread_class(current_class().unwrap_or(class).budget()) {
                    PriorityStatus::Applied
                } else {
                    // refused, or run by a thread outside the pool, which keeps its own priority
                    PriorityStatus::BestEffortUnsupported
                } as u8,
                Ordering::Release,
            );
            let result = catch_unwind(AssertUnwindSafe(f))
                .unwrap_or_else(|p| Err(TaskError::Panicked(panic_report(p))));
            completed.fetch_add(1, Ordering::Relaxed);
            run_state.complete(result);
            signal_completion(internal);
        })),
        cancel: Some(Box::new(move || {
            cancel_state.complete(Err(TaskError::Cancelled));
            signal_completion(internal);
        })),
        lost: Some(Box::new(move || {
            lost_state.complete(Err(TaskError::WorkerLost));
            signal_completion(internal);
        })),
        member: None,
        raised: None,
    };
    (
        job,
        TaskHandle {
            state,
            token,
            class: None,
            ui_thread,
            priority_status,
            #[cfg(not(target_arch = "wasm32"))]
            native_join: None,
        },
    )
}

/// The jobs submitted through one pool handle and its clones (each `Cx::task_pool` handle has
/// its own): what that handle's [`TaskPool::close`] and [`TaskPool::shutdown`] act on. The pool
/// the handles share (the process's pool: every Cx's) is closed by no handle: it closes when
/// its last handle drops.
#[derive(Default)]
struct JobSet {
    state: Mutex<JobSetState>,
}
#[derive(Default)]
struct JobSetState {
    closed: u8,
    next: u64,
    /// the set's jobs that have not yet run or been dropped, by number
    live: HashMap<u64, CancellationToken>,
    /// what the set's shutdown handles wait on: completed once it is closed and empty
    done: Option<Arc<TaskState<()>>>,
}
impl JobSet {
    /// A place in the set for a job with `token`; None once the set is closed.
    fn join(self: &Arc<Self>, token: &CancellationToken) -> Option<SetMember> {
        let mut state = self.state.lock().unwrap();
        if state.closed != POOL_OPEN {
            return None;
        }
        let id = state.next;
        state.next += 1;
        state.live.insert(id, token.clone());
        Some(SetMember { set: self.clone(), id })
    }
    /// Refuses the set's new jobs; `CancelPending` also cancels the ones it holds (a queued
    /// one is dropped when its turn comes, a running one sees its token). The state completes
    /// once none is left.
    fn close(&self, mode: ShutdownMode) -> Arc<TaskState<()>> {
        let (cancel, done, empty) = {
            let mut state = self.state.lock().unwrap();
            state.closed = state.closed.max(match mode {
                ShutdownMode::Drain => POOL_DRAINING,
                ShutdownMode::CancelPending => POOL_CANCELLED,
            });
            let cancel: Vec<CancellationToken> = if state.closed == POOL_CANCELLED { state.live.values().cloned().collect() } else { Vec::new() };
            (cancel, state.done.get_or_insert_with(Default::default).clone(), state.live.is_empty())
        };
        for token in cancel {
            token.cancel();
        }
        if empty {
            done.complete(Ok(()));
        }
        done
    }
    fn is_open(&self) -> bool {
        self.state.lock().unwrap().closed == POOL_OPEN
    }
}
/// A job's place in its set: leaving it ends a closed set that it leaves empty.
struct SetMember {
    set: Arc<JobSet>,
    id: u64,
}
impl Drop for SetMember {
    fn drop(&mut self) {
        let done = {
            let mut state = self.set.state.lock().unwrap();
            state.live.remove(&self.id);
            (state.closed != POOL_OPEN && state.live.is_empty()).then(|| state.done.clone()).flatten()
        };
        if let Some(done) = done {
            done.complete(Ok(()));
        }
    }
}

/// The [`Share`]s of one class of a pool: how many have a job on a worker or queued, and all
/// their jobs on a worker and queued.
#[derive(Default)]
struct ClassShares {
    groups: AtomicUsize,
    workers: AtomicUsize,
    queued: AtomicUsize,
}

/// One class's jobs that work together: a fan-out's caller and helpers, or a scope's jobs. A
/// class's workers are shared between these groups ([`PoolInner::over_share`]).
struct Share {
    class: usize,
    of: Arc<ClassShares>,
    /// Its jobs on a worker or queued.
    jobs: AtomicUsize,
    /// Its jobs on a worker.
    workers: AtomicUsize,
    /// Its jobs queued.
    queued: AtomicUsize,
}

impl Share {
    fn new(pool: &PoolInner, class: Class) -> Arc<Share> {
        let index = class.budget() as usize;
        Arc::new(Share { class: index, of: pool.shares[index].clone(), jobs: AtomicUsize::new(0), workers: AtomicUsize::new(0), queued: AtomicUsize::new(0) })
    }
    fn joined(&self) {
        if self.jobs.fetch_add(1, Ordering::Relaxed) == 0 {
            self.of.groups.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn left(&self) {
        if self.jobs.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.of.groups.fetch_sub(1, Ordering::Relaxed);
        }
    }
    fn add_worker(&self) {
        self.workers.fetch_add(1, Ordering::Relaxed);
        self.of.workers.fetch_add(1, Ordering::Relaxed);
    }
    fn sub_queued(&self) {
        self.queued.fetch_sub(1, Ordering::Relaxed);
        self.of.queued.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A job counted in its [`Share`], from its queueing or its start to its end. Dropped before it
/// started, it left the queue unrun.
struct ShareJob {
    share: Arc<Share>,
    on_worker: bool,
}

impl ShareJob {
    /// The job calling this, already on a worker.
    fn running(share: Arc<Share>) -> Self {
        share.joined();
        share.add_worker();
        ShareJob { share, on_worker: true }
    }
    fn queued(share: Arc<Share>) -> Self {
        share.joined();
        share.queued.fetch_add(1, Ordering::Relaxed);
        share.of.queued.fetch_add(1, Ordering::Relaxed);
        ShareJob { share, on_worker: false }
    }
    fn start(&mut self) {
        self.share.add_worker();
        self.share.sub_queued();
        self.on_worker = true;
    }
}

impl Drop for ShareJob {
    fn drop(&mut self) {
        if self.on_worker {
            self.share.workers.fetch_sub(1, Ordering::Relaxed);
            self.share.of.workers.fetch_sub(1, Ordering::Relaxed);
        } else {
            self.share.sub_queued();
        }
        self.share.left();
    }
}

#[derive(Default)]
struct PoolState {
    queues: [VecDeque<PoolJob>; 3],
    waiting: [bool; 3],
    closed: u8,
    running: Vec<Option<RunningJob>>,
    starts: HashMap<&'static str, u64>,
    /// All-class workers reserved for or running Visible and Background jobs, excluding parked jobs.
    active: usize,
    parked: usize,
    /// All-class workers with neither an admission request nor a job.
    free: usize,
    slots: Vec<WorkerCount>,
    /// Episodes with no spare worker for queued work, reported per stretch, not per episode.
    no_spare: NoSpare,
    /// The stretch reports a worker writes outside the lock.
    pending_log: Vec<SpareReport>,
}
/// A job on a worker: its token, which the pool's close cancels, and its handle's answer should
/// the worker be lost on it (a trapped Web Worker never returns to answer it).
struct RunningJob {
    token: CancellationToken,
    lost: Option<Box<dyn FnOnce() + Send>>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkerCount {
    Free,
    Interactive,
    Active,
    Parked,
    /// Exited, never started or lost: it holds no place.
    Gone,
}
impl WorkerCount {
    fn for_class(class: usize) -> Self {
        if class == makepad_cpu_budget::INTERACTIVE as usize { Self::Interactive } else { Self::Active }
    }
}
/// How far apart two no-spare episodes may be and still belong to one stretch. A stretch is
/// reported as it begins, with the queues then, and once after this long without an episode, with
/// its episodes counted; an app that runs out of spares many times a second logs two lines, not
/// one per episode (13,703 of an app's 13,757 lines, 11-26).
const NO_SPARE_QUIET_S: f64 = 1.0;

/// The pool's stretch of no-spare episodes: an episode begins when queued lower-class work finds
/// no free all-class worker and a parked one, and ends when a worker next goes idle. Times are
/// monotonic seconds.
#[derive(Default)]
struct NoSpare {
    /// When the stretch began, while one lasts.
    since: Option<f64>,
    /// When the running episode began.
    episode: Option<f64>,
    /// When the stretch's last episode ended, while none runs.
    ended: Option<f64>,
    episodes: u64,
    longest: f64,
}
#[derive(Debug, PartialEq)]
enum SpareReport {
    Began { queued: [usize; 3], parked: usize },
    Ended { lasted: f64, episodes: u64, longest: f64 },
}
impl SpareReport {
    fn log(self) {
        match self {
            Self::Began { queued: [i, v, b], parked } => crate::log!(
                "pool: no spare worker free, queued I{i} V{v} B{b}, {parked} parked; further waits are counted until there is a spare for {NO_SPARE_QUIET_S} s"
            ),
            Self::Ended { lasted, episodes, longest } => crate::log!(
                "pool: a spare worker again after {:.0} ms with {episodes} wait(s) for one, the longest {:.0} ms",
                lasted * 1e3, longest * 1e3
            ),
        }
    }
}
impl NoSpare {
    /// An episode begins at `now` unless one runs; the first of a stretch is reported.
    fn begin(&mut self, now: impl FnOnce() -> f64, queued: [usize; 3], parked: usize, reports: &mut Vec<SpareReport>) {
        if self.episode.is_some() {
            return;
        }
        let now = now();
        self.episode = Some(now);
        self.ended = None;
        self.episodes += 1;
        if self.since.is_none() {
            self.since = Some(now);
            reports.push(SpareReport::Began { queued, parked });
        }
    }
    /// A worker went idle: the running episode, if any, ends at `now`.
    fn end_episode(&mut self, now: impl FnOnce() -> f64) {
        if let Some(began) = self.episode.take() {
            let now = now();
            self.longest = self.longest.max(now - began);
            self.ended = Some(now);
        }
    }
    /// The stretch ends once no episode has run for [`NO_SPARE_QUIET_S`] (or, `closing`, now).
    fn end_stretch_if_quiet(&mut self, now: impl FnOnce() -> f64, closing: bool, reports: &mut Vec<SpareReport>) {
        let (Some(since), None) = (self.since, self.episode) else { return };
        let Some(ended) = self.ended else { return };
        if !closing && now() - ended < NO_SPARE_QUIET_S {
            return;
        }
        reports.push(SpareReport::Ended { lasted: ended - since, episodes: self.episodes, longest: self.longest });
        *self = Self::default();
    }
}
/// Only the outermost park of the physical worker owns its return to the count.
struct ParkedWorker {
    pool: Arc<PoolInner>,
    index: usize,
}
impl ParkedWorker {
    fn park_if(should_park: impl FnOnce(&PoolInner) -> bool) -> Option<Self> {
        WORKER_POOL.with(|worker| {
            let worker = worker.borrow();
            let (pool, index) = worker.as_ref()?;
            if *index >= pool.all_class || !should_park(pool) {
                return None;
            }
            let (guard, wake) = pool.with_worker_state(|state| {
                if state.slots.get(*index) != Some(&WorkerCount::Active) {
                    return None;
                }
                state.set_slot(*index, WorkerCount::Parked);
                state.record_exhaustion();
                Some((Self { pool: pool.clone(), index: *index }, pool.idle_candidates(state)))
            })?;
            pool.wake_one(wake);
            Some(guard)
        })
    }
}
impl Drop for ParkedWorker {
    fn drop(&mut self) {
        self.pool.with_worker_state(|state| state.set_slot(self.index, WorkerCount::Active));
    }
}
impl PoolState {
    fn needs_worker(&self, class: usize) -> bool {
        !self.waiting[class] && !self.queues[class].is_empty()
    }
    fn set_slot(&mut self, index: usize, next: WorkerCount) {
        // Only the all-class workers have places to lend. The reserve is independent.
        let Some(slot) = self.slots.get_mut(index) else { return };
        if *slot == next {
            return;
        }
        match *slot {
            WorkerCount::Active => self.active -= 1,
            WorkerCount::Parked => self.parked -= 1,
            WorkerCount::Free => self.free -= 1,
            WorkerCount::Interactive | WorkerCount::Gone => {}
        }
        match next {
            WorkerCount::Active => self.active += 1,
            WorkerCount::Parked => self.parked += 1,
            WorkerCount::Free => self.free += 1,
            WorkerCount::Interactive | WorkerCount::Gone => {}
        }
        *slot = next;
    }
    /// An unclaimed lower-class job with no free all-class thread begins a no-spare episode
    /// ([`NoSpare`]). A worker writes a stretch's report outside the lock.
    fn record_exhaustion(&mut self) {
        if self.free == 0 && self.parked != 0 && self.no_spare.episode.is_none()
            && (1..3).any(|i| self.queues[i].len() > usize::from(self.waiting[i]))
        {
            let queued = self.queues.each_ref().map(VecDeque::len);
            self.no_spare.begin(Cx::monotonic_now, queued, self.parked, &mut self.pending_log);
        }
    }
}
/// Where a worker is before it takes jobs ([`WorkerSlot::stage`]).
const WORKER_LIVE: u8 = 0;
/// No thread yet: the pool starts one once queued work finds no idle worker.
#[cfg(not(target_arch = "wasm32"))]
const WORKER_UNSTARTED: u8 = 1;
/// Its thread has yet to look at the queues, and will.
#[cfg(not(target_arch = "wasm32"))]
const WORKER_STARTING: u8 = 2;

struct WorkerSlot {
    thread: OnceLock<std::thread::Thread>,
    stage: AtomicU8,
    idle: AtomicBool,
    /// The worker's native park token, and the class it waits for a permit of with it (its budget
    /// index + 1; 0: none, [`PoolInner::admit`]): work of a higher class, or the pool closing,
    /// wakes it to look again.
    wake: OnceLock<makepad_cpu_budget::Wake>,
    admitting: AtomicU8,
    /// Number of classes it takes, from Interactive through Visible to Background.
    takes: usize,
    /// The worker is gone and counted in `exited` ([`PoolInner::worker_exited`]).
    gone: AtomicBool,
}
struct PoolInner {
    budget: BudgetHandle,
    state: Mutex<PoolState>,
    /// Jobs queued per class (as `state.queues`, read without the lock).
    queued: [AtomicUsize; 3],
    /// The groups of jobs each class's workers are shared between.
    shares: [Arc<ClassShares>; 3],
    /// The classes a worker waits for a permit of (as `state.waiting`, one bit per class, read
    /// without the lock): work of a class no worker waits for wakes one waiting for a lower class.
    waiting: AtomicU8,
    /// Workers in wake order: general, spare, Visible reserve, Interactive reserve.
    workers: Vec<WorkerSlot>,
    /// Limit for new all-class worker reservations below Interactive, and width for work splits.
    general: usize,
    /// End of the general and spare workers in `workers`. Only these have counted slots.
    all_class: usize,
    /// End of the Visible reserve, where the Interactive-only workers begin.
    visible_end: usize,
    started: AtomicUsize,
    exited: AtomicUsize,
    /// Jobs the workers ran, each counted before its handle is answered: whoever has a job's
    /// result sees it here.
    completed: AtomicU64,
    /// Jobs the workers took off the queues with their permits, so far.
    taken: AtomicU64,
    handles: AtomicUsize,
    shutdown_state: Arc<TaskState<()>>,
    ui_thread: ThreadId,
}
/// What a job's time from its submit to its start was, for the CPU budget's report.
enum Turn {
    /// waiting for a worker and a permit: the pool's wait
    Pool,
    /// a strand's job: until `at` it waited behind the strand's earlier jobs; from `at` its
    /// strand's wrapper waited for a worker, and reported that as the pool's
    Strand { at: f64 },
}
const POOL_OPEN: u8 = 0;
const POOL_DRAINING: u8 = 1;
const POOL_CANCELLED: u8 = 2;
impl PoolInner {
    /// Worker-side transitions also deliver any exhaustion report captured by a submitter.
    fn with_worker_state<T>(&self, f: impl FnOnce(&mut PoolState) -> T) -> T {
        let mut guard = self.state.lock().unwrap();
        let result = f(&mut guard);
        let state = &mut *guard;
        state.no_spare.end_stretch_if_quiet(Cx::monotonic_now, false, &mut state.pending_log);
        let reports = std::mem::take(&mut state.pending_log);
        drop(guard);
        for report in reports {
            report.log();
        }
        result
    }
    fn enqueue(self: &Arc<Self>, job: PoolJob) -> Result<(), SubmitError> {
        let mut state = self.state.lock().unwrap();
        if state.closed != POOL_OPEN {
            return Err(SubmitError::Closed);
        }
        self.push(&mut state, job);
        let wake = self.idle_candidates(&state);
        drop(state);
        self.wake_one(wake);
        Ok(())
    }
    /// Moves the job to `class` if it is still queued at a lower class.
    // A worker can take the job before the first promotion reaches the queue.
    #[relax(keep_reachable)]
    fn raise(&self, state: &mut PoolState, token: &CancellationToken, class: Class) -> bool {
        for from in class.budget() as usize + 1..state.queues.len() {
            if let Some(at) = state.queues[from].iter().position(|job| Arc::ptr_eq(&job.token.inner, &token.inner)) {
                let mut job = state.queues[from].remove(at).expect("the job is queued");
                self.budget.queued(job.class.budget(), makepad_cpu_budget::APP, -1);
                self.queued[from].fetch_sub(1, Ordering::Relaxed);
                job.class = class;
                self.push(state, job);
                return true;
            }
        }
        false
    }
    fn push(&self, state: &mut PoolState, job: PoolJob) {
        let index = job.class.budget() as usize;
        self.budget.queued(job.class.budget(), makepad_cpu_budget::APP, 1);
        self.queued[index].fetch_add(1, Ordering::Relaxed);
        state.queues[index].push_back(job);
        state.record_exhaustion();
    }
    /// A job of a higher class than `class` waits to start in this pool.
    fn higher_queued(&self, class: Class) -> bool {
        self.queued[..class.budget() as usize].iter().any(|q| q.load(Ordering::Relaxed) > 0)
    }
    /// The calling thread is one of this pool's workers.
    fn on_worker(&self) -> bool {
        WORKER_POOL.with(|p| p.borrow().as_ref().is_some_and(|(pool, _)| std::ptr::eq(Arc::as_ptr(pool), self)))
    }
    /// A job of `share` should give its worker back at its next boundary: another job of its class
    /// waits (every worker is busy, or that job would have one) and `share` holds more than its
    /// part of the general width. The groups and any waiting ungrouped work share that width.
    /// With only grouped work waiting, the groups divide what they hold up to that width.
    /// Its own queued jobs wait for nothing it holds. A group at its part stays, so groups
    /// at rest do not trade workers; its queued job starts when another group's work thins out.
    fn over_share(&self, share: &Share) -> bool {
        let queued = self.queued[share.class].load(Ordering::Relaxed);
        if queued <= share.queued.load(Ordering::Relaxed) {
            return false;
        }
        let groups = share.of.groups.load(Ordering::Relaxed).max(1);
        let width = self.workers_of(share.class);
        let part = if queued > share.of.queued.load(Ordering::Relaxed) {
            width.div_ceil(groups + 1)
        } else {
            share.of.workers.load(Ordering::Relaxed).min(width).div_ceil(groups)
        };
        share.workers.load(Ordering::Relaxed) > part
    }
    /// Every class splits by the general width. The reserves keep threads available for new jobs.
    fn workers_of(&self, _class: usize) -> usize {
        self.general
    }
    /// Snapshot under the queue lock, so the submitter can wake outside it. An empty range
    /// for Visible can still mean a Background admission needs to switch its request.
    fn idle_candidates(&self, state: &PoolState) -> Option<Range<usize>> {
        if state.needs_worker(makepad_cpu_budget::INTERACTIVE as usize) {
            return Some(0..self.workers.len());
        }
        let room = state.active < self.general;
        if state.needs_worker(makepad_cpu_budget::VISIBLE as usize) {
            let start = if room { 0 } else { self.all_class };
            return Some(start..self.visible_end);
        }
        (room && state.needs_worker(makepad_cpu_budget::BACKGROUND as usize)).then_some(0..self.all_class)
    }
    fn wake_one(self: &Arc<Self>, candidates: Option<Range<usize>>) {
        let Some(candidates) = candidates else { return };
        for index in candidates.clone() {
            let worker = &self.workers[index];
            if worker.idle.swap(false, Ordering::SeqCst) {
                if let Some(t) = worker.thread.get() {
                    t.unpark();
                }
                if index >= self.all_class {
                    self.wake_admitting(false);
                }
                return;
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.grow(candidates);
        self.wake_admitting(false);
    }
    /// Work for one of `candidates` found none of them idle. One whose thread is on its way looks
    /// at the queues when it arrives, and passes on what it leaves; else the first without a
    /// thread gets one. Costs one thread start per worker in a pool's life.
    #[cfg(not(target_arch = "wasm32"))]
    fn grow(self: &Arc<Self>, candidates: Range<usize>) {
        // (after the job was queued: a worker leaves this stage before it takes the queues' lock)
        if self.workers[candidates.clone()].iter().any(|w| w.stage.load(Ordering::SeqCst) == WORKER_STARTING) {
            return;
        }
        for index in candidates {
            if self.claim_unstarted(index, WORKER_STARTING) && self.start_worker(index).is_ok() {
                return;
            }
        }
    }
    /// Whether worker `index` had no thread, and is the caller's to start or to count out.
    #[cfg(not(target_arch = "wasm32"))]
    fn claim_unstarted(&self, index: usize, next: u8) -> bool {
        self.workers[index].stage.compare_exchange(WORKER_UNSTARTED, next, Ordering::SeqCst, Ordering::SeqCst).is_ok()
    }
    /// A refused worker is counted out: its thread's closure holds its [`PoolWorkerExit`].
    #[cfg(not(target_arch = "wasm32"))]
    fn start_worker(self: &Arc<Self>, index: usize) -> Result<(), SpawnError> {
        let inner = self.clone();
        let exit = PoolWorkerExit(inner.clone(), index);
        std::thread::Builder::new()
            .name(format!("makepad-pool-{index}"))
            .spawn(move || {
                let _exit = exit;
                pool_worker(inner, index);
            })
            .map(|_| ())
            .map_err(map_spawn_io_error)
    }
    /// Workers waiting for a permit look at the queues again ([`PoolInner::admit`]): `all`, or
    /// those whose class is below work that queues with no worker waiting for its class.
    // An idle worker can take the job before the submitter reaches this path.
    #[relax(keep_reachable)]
    fn wake_admitting(&self, all: bool) {
        let waiting = self.waiting.load(Ordering::SeqCst);
        let unclaimed = |h: usize| self.queued[h].load(Ordering::SeqCst) > 0 && waiting & (1 << h) == 0;
        for worker in &self.workers {
            let class = match worker.admitting.load(Ordering::SeqCst) {
                0 => continue,
                at => (at - 1) as usize,
            };
            if all || (0..class).any(unclaimed) {
                if let Some(wake) = worker.wake.get() {
                    wake.unpark();
                }
            }
        }
    }
    fn unpark_all(&self) {
        for worker in &self.workers {
            if let Some(t) = worker.thread.get() {
                t.unpark();
            }
        }
        self.wake_admitting(true);
    }
    /// A worker waits for a permit of `class`, or no longer.
    fn set_waiting(&self, state: &mut PoolState, class: usize, on: bool) {
        state.waiting[class] = on;
        if on {
            self.waiting.fetch_or(1 << class, Ordering::SeqCst);
        } else {
            self.waiting.fetch_and(!(1 << class), Ordering::SeqCst);
        }
    }
    fn eligible_classes(&self, state: &PoolState, index: usize) -> usize {
        if index >= self.all_class || state.active < self.general || state.slots[index] == WorkerCount::Active {
            self.workers[index].takes
        } else {
            1 // Interactive always has access to the worker.
        }
    }
    /// A permit for worker `index`, asked for at `class` (`state.waiting` set for it, the class's
    /// head job `label`). While it waits, a higher class whose work no worker waits for takes the
    /// request over (it keeps its place in the budget's queue): a worker never waits in a lower
    /// class's admission while higher-class work queues with no worker free for it. None: the
    /// queues it takes from emptied meanwhile (the pool closed, or other workers took their jobs).
    fn admit(self: &Arc<Self>, index: usize, class: &mut usize, label: &mut &'static str) -> Option<u32> {
        let worker = &self.workers[index];
        let mut admission = self.budget.admission();
        // (before the queues are read: whoever queues higher work after that read wakes it)
        worker.admitting.store(*class as u8 + 1, Ordering::SeqCst);
        let permit = loop {
            let (wake, any) = self.with_worker_state(|state| {
                let takes = self.eligible_classes(state, index);
                let any = state.queues[..takes].iter().any(|q| !q.is_empty());
                let higher = (0..*class).find(|&i| state.needs_worker(i));
                if !any || higher.is_some() {
                    self.set_waiting(state, *class, false);
                }
                if !any {
                    // With a reservation, every queue this worker takes must be empty here.
                    state.set_slot(index, WorkerCount::Free);
                }
                if let Some(higher) = higher {
                    self.set_waiting(state, higher, true);
                    if higher == makepad_cpu_budget::INTERACTIVE as usize {
                        state.set_slot(index, WorkerCount::Interactive);
                    }
                    state.record_exhaustion();
                    *class = higher;
                    *label = state.queues[higher].front().unwrap().label;
                    worker.admitting.store(higher as u8 + 1, Ordering::SeqCst);
                }
                (higher.and_then(|_| self.idle_candidates(state)), any)
            });
            if !any {
                break None;
            }
            // The class it left may now have work and no worker waiting for it.
            self.wake_one(wake);
            if let Some(permit) = admission.poll(*class as u8, makepad_cpu_budget::APP, label) {
                break Some(permit);
            }
            makepad_cpu_budget::park_admission(*class as u8);
        };
        worker.admitting.store(0, Ordering::SeqCst);
        permit
    }
    /// One more handle on a pool that is open and still held. The last
    /// handle's drop closes the pool, and its workers keep the inner alive
    /// while they wind down, so a pool with no handle left (or a closed one)
    /// is on its way out and a new user must not join it.
    fn add_live_handle(&self) -> bool {
        if self.state.lock().unwrap().closed != POOL_OPEN {
            return false;
        }
        let mut held = self.handles.load(Ordering::Acquire);
        while held > 0 {
            match self.handles.compare_exchange_weak(held, held + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(now) => held = now,
            }
        }
        false
    }
    fn close(self: &Arc<Self>, mode: ShutdownMode) {
        let mut state = self.state.lock().unwrap();
        state.closed = state.closed.max(match mode {
            ShutdownMode::Drain => POOL_DRAINING,
            ShutdownMode::CancelPending => POOL_CANCELLED,
        });
        #[cfg(not(target_arch = "wasm32"))]
        let drains = state.closed == POOL_DRAINING && state.queues.iter().any(|q| !q.is_empty());
        let (discarded, running) = if state.closed == POOL_CANCELLED {
            (std::mem::take(&mut state.queues), state.running.iter().flatten().map(|job| job.token.clone()).collect::<Vec<_>>())
        } else {
            (std::array::from_fn(|_| VecDeque::new()), Vec::new())
        };
        drop(state);
        for token in running {
            token.cancel();
        }
        for (class, queue) in discarded.into_iter().enumerate() {
            for job in queue {
                self.budget.queued(class as u8, makepad_cpu_budget::APP, -1);
                self.queued[class].fetch_sub(1, Ordering::Relaxed);
                drop(job);
            }
        }
        // A worker without a thread is done, unless jobs still to run may each park on another.
        #[cfg(not(target_arch = "wasm32"))]
        for index in 0..self.workers.len() {
            if drains {
                if self.claim_unstarted(index, WORKER_STARTING) {
                    let _ = self.start_worker(index);
                }
            } else if self.claim_unstarted(index, WORKER_LIVE) {
                self.worker_exited(index);
            }
        }
        self.unpark_all();
    }
    fn summary(&self) -> String {
        use std::fmt::Write;
        let (queued, closed, active, parked, mut starts) = {
            let state = self.state.lock().unwrap();
            let starts: Vec<_> = state.starts.iter().map(|(&label, &count)| (std::cmp::Reverse(count), label)).collect();
            (state.queues.each_ref().map(VecDeque::len), state.closed != POOL_OPEN, state.active, state.parked, starts)
        };
        starts.sort_unstable();
        let mut summary = format!(
            "{}pool: general={} spares={} visible_reserve={} interactive_reserve={} active={active} parked={parked} started={} exited={} queued={}/{}/{} taken={} completed={} closed={}\nstarts:",
            self.budget.report_string(),
            self.general,
            self.all_class - self.general,
            self.visible_end - self.all_class,
            self.workers.len() - self.visible_end,
            self.started.load(Ordering::Acquire),
            self.exited.load(Ordering::Acquire),
            queued[0],
            queued[1],
            queued[2],
            self.taken.load(Ordering::Relaxed),
            self.completed.load(Ordering::Relaxed),
            closed
        );
        for (std::cmp::Reverse(count), label) in starts {
            write!(summary, " {label}={count}").unwrap();
        }
        summary.push('\n');
        summary
    }
    /// One line of the pool's timeline ([`trace_timeline`]): its workers on a job (including
    /// the parked subset), idle, or admitting one; the jobs queued per class; the budget's
    /// running tokens and its waiters per class; who holds a permit, by class and label (`~`: lent by a thread
    /// asleep on other work); and what is queued, by class and label. A worker on a job with no
    /// permit waits for other jobs.
    #[cfg(not(target_arch = "wasm32"))]
    fn timeline(&self) -> String {
        let (on_jobs, parked, queued, queued_labels) = {
            let state = self.state.lock().unwrap();
            let mut labels: Vec<(usize, &str, usize)> = Vec::new();
            for (c, q) in state.queues.iter().enumerate() {
                for job in q {
                    let label = job.label.split('<').next().unwrap_or(job.label);
                    match labels.iter_mut().find(|e| e.0 == c && e.1 == label) {
                        Some(e) => e.2 += 1,
                        None => labels.push((c, label, 1)),
                    }
                }
            }
            (state.running.iter().filter(|r| r.is_some()).count(), state.parked, state.queues.each_ref().map(VecDeque::len), labels)
        };
        let idle = self.workers.iter().filter(|w| w.idle.load(Ordering::Relaxed)).count();
        let tokens = self.budget.tokens();
        let mut waiting = [0usize; 3];
        for w in &tokens.waiting {
            waiting[w.class as usize] += 1;
        }
        let mut held: Vec<(u8, bool, &str, usize)> = Vec::new();
        for h in &tokens.holders {
            let label = h.label.as_str();
            match held.iter_mut().find(|e| e.0 == h.class && e.1 == h.lent && e.2 == label) {
                Some(e) => e.3 += 1,
                None => held.push((h.class, h.lent, label, 1)),
            }
        }
        held.sort_by(|a, b| (a.0, a.1, std::cmp::Reverse(a.3)).cmp(&(b.0, b.1, std::cmp::Reverse(b.3))));
        let class = |c: u8| ["I", "V", "B"][c as usize];
        // on Linux, the workers the kernel has on a CPU or ready for one: a permit held by a
        // worker that is not is held by a thread asleep (on a lock, a condition)
        #[cfg(target_os = "linux")]
        let on_cpu = std::fs::read_dir("/proc/self/task").map_or(0, |dir| {
            dir.filter_map(Result::ok)
                .filter_map(|task| std::fs::read_to_string(task.path().join("stat")).ok())
                .filter(|stat| {
                    stat.split_once('(').and_then(|(_, rest)| rest.rsplit_once(')')).is_some_and(|(name, rest)| {
                        name.starts_with("makepad-pool-") && rest.trim_start().starts_with('R')
                    })
                })
                .count()
        });
        #[cfg(not(target_os = "linux"))]
        let on_cpu = "?";
        let mut line = format!(
            "pool timeline t={:.3} workers {}+{}+{}+{}: {on_jobs} on jobs, {parked} parked, {idle} idle, {on_cpu} on a CPU | queued I{} V{} B{} | cpu {}/{} running, waiting I{} V{} B{} |",
            Cx::monotonic_now(),
            self.general,
            self.all_class - self.general,
            self.visible_end - self.all_class,
            self.workers.len() - self.visible_end,
            queued[0],
            queued[1],
            queued[2],
            tokens.running,
            tokens.limits[1],
            waiting[0],
            waiting[1],
            waiting[2],
        );
        for (c, lent, label, n) in held {
            line.push_str(&format!(" {}{} {label} x{n},", class(c), if lent { "~" } else { "" }));
        }
        if !queued_labels.is_empty() {
            line.push_str(" queued:");
            for (c, label, n) in queued_labels {
                line.push_str(&format!(" {} {label} x{n},", class(c as u8)));
            }
        }
        line
    }
    fn run_job(&self, mut job: PoolJob, permit: Option<u32>, turn: Turn) {
        if let Some(raised) = &job.raised {
            let _ = raised.wake.set(makepad_cpu_budget::Wake::current());
        }
        let class = job.class;
        let label = job.label;
        let _context = JobGuard::enter(class, label, job.ticket.clone(), job.token.clone(), permit, job.raised.take(), &self.budget);
        JOB.with(|j| j.borrow_mut().as_mut().unwrap().follow_raise());
        let ns = |secs: f64| (secs.max(0.0) * 1e9) as u64;
        match turn {
            Turn::Pool => self.budget.waited(
                class.budget(),
                makepad_cpu_budget::APP,
                ns(Cx::monotonic_now() - job.submitted_at),
                label,
            ),
            Turn::Strand { at } => {
                self.budget.strand_waited(class.budget(), ns(at - job.submitted_at), label)
            }
        }
        #[cfg(any(target_vendor = "apple", target_os = "linux"))]
        let traced = ui_hang::relax_timeline::hooks()
            .inspect(|h| (h.begin)(label.as_ptr(), label.len()))
            .is_some();
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| job.run(&self.completed))) {
            crate::error!("pool job cleanup panicked: {}", panic_report(panic).message);
        }
        #[cfg(any(target_vendor = "apple", target_os = "linux"))]
        if traced {
            if let Some(h) = ui_hang::relax_timeline::hooks() {
                (h.end)(label.as_ptr(), label.len());
            }
        }
    }
}
fn pool_worker(inner: Arc<PoolInner>, index: usize) {
    enum Next {
        Stop,
        Idle(Option<Range<usize>>),
        Admit(usize, &'static str),
    }
    let _ = inner.workers[index].thread.set(std::thread::current());
    let _ = inner.workers[index].wake.set(makepad_cpu_budget::Wake::current());
    WORKER_POOL.with(|p| *p.borrow_mut() = Some((inner.clone(), index)));
    inner.started.fetch_add(1, Ordering::AcqRel);
    inner.workers[index].stage.store(WORKER_LIVE, Ordering::SeqCst);
    let takes = inner.workers[index].takes;
    loop {
        let next = inner.with_worker_state(|state| {
            if state.closed != POOL_OPEN && state.queues[..takes].iter().all(VecDeque::is_empty) {
                // a stretch still open is reported as the pool closes
                state.no_spare.end_episode(Cx::monotonic_now);
                state.no_spare.end_stretch_if_quiet(Cx::monotonic_now, true, &mut state.pending_log);
                return Next::Stop;
            }
            let eligible = inner.eligible_classes(state, index);
            let candidate = (0..eligible).find(|&i| state.needs_worker(i));
            if let Some(i) = candidate {
                inner.set_waiting(state, i, true);
                state.set_slot(index, WorkerCount::for_class(i));
                state.record_exhaustion();
                inner.workers[index].idle.store(false, Ordering::SeqCst);
                Next::Admit(i, state.queues[i].front().unwrap().label)
            } else {
                // A parked job may have reclaimed the last place since this worker was woken.
                // Pass unclaimed Visible work to its reserve or a lower admission.
                let wake = if eligible < takes { inner.idle_candidates(state) } else { None };
                state.no_spare.end_episode(Cx::monotonic_now);
                inner.workers[index].idle.store(true, Ordering::SeqCst);
                Next::Idle(wake)
            }
        });
        let (mut waiting, mut label) = match next {
            Next::Stop => break,
            Next::Idle(wake) => {
                inner.wake_one(wake);
                std::thread::park();
                continue;
            }
            Next::Admit(class, label) => (class, label),
        };
        // Only one worker per class waits for a permit. Others remain available to
        // submit a higher-class request.
        let Some(permit) = inner.admit(index, &mut waiting, &mut label) else {
            continue;
        };
        let (job, wake) = inner.with_worker_state(|state| {
            inner.set_waiting(state, waiting, false);
            let eligible = inner.eligible_classes(state, index);
            let mut job = state.queues[..eligible].iter_mut().find_map(VecDeque::pop_front);
            if let Some(job) = &mut job {
                state.set_slot(index, WorkerCount::for_class(job.class.budget() as usize));
                inner.budget.queued(job.class.budget(), makepad_cpu_budget::APP, -1);
                inner.queued[job.class.budget() as usize].fetch_sub(1, Ordering::Relaxed);
                inner.taken.fetch_add(1, Ordering::Relaxed);
                *state.starts.entry(job.label).or_default() += 1;
                state.running[index] = Some(RunningJob { token: job.token.clone(), lost: job.lost.take() });
                state.record_exhaustion();
            } else {
                state.set_slot(index, WorkerCount::Free);
            }
            (job, inner.idle_candidates(state))
        });
        inner.wake_one(wake);
        if let Some(job) = job {
            if job.class.budget() != waiting as u8 {
                inner.budget.reclass(permit, job.class.budget());
            }
            inner.run_job(job, Some(permit), Turn::Pool);
            // (its answer goes outside the lock: it may hold the last reference to a result)
            let (wake, _ran) = inner.with_worker_state(|state| {
                let ran = state.running[index].take();
                let counted = state.slots.get(index) == Some(&WorkerCount::Active);
                state.set_slot(index, WorkerCount::Free);
                (if counted { inner.idle_candidates(state) } else { None }, ran)
            });
            inner.wake_one(wake);
        } else {
            inner.budget.release(permit);
        }
    }
    WORKER_POOL.with(|p| *p.borrow_mut() = None);
}
/// Worker `index`'s exit, held by its thread's closure: it drops as the worker returns, and
/// also when the closure never runs (a Web Worker that failed to start).
struct PoolWorkerExit(Arc<PoolInner>, usize);
impl Drop for PoolWorkerExit {
    fn drop(&mut self) {
        self.0.worker_exited(self.1);
    }
}
impl PoolInner {
    /// Worker `index` is gone, counted once: it returned, never ran, or was lost without
    /// unwinding (a trapped Web Worker). Workers leave an open pool only the last two ways.
    /// With no worker that takes every class left, nothing would take its Background work:
    /// the pool closes and cancels its queued jobs, so callers run their work themselves.
    fn worker_exited(self: &Arc<Self>, index: usize) {
        if self.workers[index].gone.swap(true, Ordering::AcqRel) {
            return;
        }
        let exited = self.exited.fetch_add(1, Ordering::AcqRel) + 1;
        let (lost_on, stranded) = {
            let mut state = self.state.lock().unwrap();
            state.set_slot(index, WorkerCount::Gone);
            // (a pool closed first drains as it was asked: its reserves finish their jobs)
            let stranded = state.closed == POOL_OPEN
                && self.workers[..self.all_class].iter().all(|worker| worker.gone.load(Ordering::Acquire));
            (state.running[index].take(), stranded)
        };
        // A worker lost on a job never answers it: the pool answers for it.
        if let Some(lost) = lost_on.and_then(|job| job.lost) {
            lost();
        }
        if stranded {
            self.close(ShutdownMode::CancelPending);
        }
        self.unpark_all();
        if exited == self.workers.len() {
            self.shutdown_state.complete(Ok(()));
        }
    }
}

/// What a pool holds back ([`TaskPool::backlog`]): the jobs that wait for a worker and its CPU
/// permit, per class; the jobs on its workers; and the jobs its workers have taken so far (a
/// count that only grows: queued jobs and no new ones taken is a starved pool).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct PoolBacklog {
    pub(crate) queued: [usize; 3],
    pub(crate) running: usize,
    pub(crate) taken: u64,
}

/// A handle on a pool of workers. Clones share the pool and the handle's jobs (`JobSet`):
/// closing or shutting down a handle acts on the jobs submitted through it and its clones,
/// never on those of another handle of the same pool.
pub struct TaskPool {
    inner: Arc<PoolInner>,
    set: Arc<JobSet>,
    inline_frame_jobs: bool,
}
impl Clone for TaskPool {
    fn clone(&self) -> Self {
        self.inner.handles.fetch_add(1, Ordering::AcqRel);
        Self {
            inner: self.inner.clone(),
            set: self.set.clone(),
            inline_frame_jobs: self.inline_frame_jobs,
        }
    }
}
impl Drop for TaskPool {
    fn drop(&mut self) {
        if self.inner.handles.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.inner.close(ShutdownMode::CancelPending);
        }
    }
}
impl fmt::Debug for TaskPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskPool")
            .field("workers", &self.worker_count())
            .finish()
    }
}
/// The app pool's workers that take only Interactive work. A parked job frees its place but
/// keeps a thread for its stack. With every spare occupied, Interactive work (a view's tiles,
/// a pick) would still have a permit and no thread. The budget gives Interactive every core
/// and the other classes `limit` of them. The reserve covers the difference. At one core
/// there are none between, and one worker still waits for the permit, so that the lower class's
/// next checkpoint yields it. Parked until Interactive work queues with no other worker idle,
/// they cost nothing per frame. (The web keeps one of each: [`TaskPool::shared`].)
#[cfg(not(target_arch = "wasm32"))]
fn interactive_reserve(budget: &BudgetHandle) -> usize {
    budget.cores().saturating_sub(budget.limit()).max(1) as usize
}
/// Workers that take Interactive and Visible work. They give Visible a thread for each
/// token Background leaves free, even when every general and spare worker is occupied.
/// When the limits coincide, one worker asks for Visible so Background yields at a checkpoint.
#[cfg(not(target_arch = "wasm32"))]
fn visible_reserve(budget: &BudgetHandle) -> usize {
    (budget.limit() - budget.background_limit()).max(1) as usize
}
/// How many of the app pool's `general` workers start with it. The rest of the pool, its spares
/// and reserves, get their threads as work asks for them. A small machine's cores are what the
/// app's own start-up wants, so there it begins with four.
fn first_workers(cores: usize, general: usize) -> usize {
    if cores <= 6 { general.min(4) } else { general }
}
fn app_pool() -> &'static Mutex<Weak<PoolInner>> {
    static POOL: OnceLock<Mutex<Weak<PoolInner>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(Weak::new()))
}
/// `MAKEPAD_TRACE=pool.timeline`: the app's pool logs a line of its state every 25 ms
/// ([`PoolInner::timeline`]) for as long as it is up, so a window where cores sit idle while work
/// waits shows what holds them: no work offered, work queued for a permit, or permits held by
/// threads that do not run.
#[cfg(not(target_arch = "wasm32"))]
fn trace_timeline(pool: Weak<PoolInner>) {
    let sampler = std::thread::Builder::new().name("makepad-timeline".into()).spawn(move || {
        while let Some(inner) = pool.upgrade() {
            let line = inner.timeline();
            drop(inner);
            crate::log!("{line}");
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    });
    if let Err(error) = sampler {
        crate::log!("pool timeline: no sampler thread: {error}");
    }
}
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn cpu_summary() -> String {
    let pool = app_pool().lock().unwrap().upgrade();
    pool.map_or_else(
        || format!("{}pool: not started\n", BudgetHandle::process().report_string()),
        |p| p.summary(),
    )
}
impl TaskPool {
    /// The pool whose worker runs the caller, when one does: work deep inside a job (a library's
    /// bake, a loader's decode) spreads over the job's own pool ([`TaskPool::fan_out`]) without a
    /// handle carried down to it. `None` on any other thread (the UI's, a tool's, a test's, a
    /// thread outside the pool that runs a claimed job) and once the pool is closing: such a
    /// caller runs its work itself.
    pub fn of_current_worker() -> Option<TaskPool> {
        WORKER_POOL.with(|p| {
            let p = p.borrow();
            let (inner, _) = p.as_ref()?;
            inner.add_live_handle().then(|| TaskPool { inner: inner.clone(), set: Arc::default(), inline_frame_jobs: FRAME_JOBS_INLINE })
        })
    }

    fn shared(spawner: ThreadSpawner) -> Result<Self, SpawnError> {
        let mut global = app_pool().lock().unwrap();
        if let Some(inner) = global.upgrade().filter(|inner| inner.add_live_handle()) {
            return Ok(Self { inner, set: Arc::default(), inline_frame_jobs: FRAME_JOBS_INLINE });
        }
        let budget = BudgetHandle::process();
        // (the budget's limit at its long-lived pools' cores, [`makepad_cpu_budget::pool_cores`]:
        // a live test session's call charge, not its box, which its JIT keeps) and one spare per
        // general worker
        #[cfg(not(target_arch = "wasm32"))]
        let (general, spares, visible, interactive) = {
            let general = (budget.pool_cores() as usize).saturating_sub(1).clamp(1, budget.limit() as usize);
            (general, general, visible_reserve(&budget), interactive_reserve(&budget))
        };
        // On the web every worker is a Web Worker: a browser isolate and a 2 MiB wasm stack in
        // the page's heap. So at most six general ones (all but the UI thread's core), two
        // spares and one of each reserve: 10 on an 8-core desktop.
        #[cfg(target_arch = "wasm32")]
        let (general, spares, visible, interactive) = {
            let general = spawner.available_parallelism().get().saturating_sub(1).clamp(1, 6);
            (general, general.min(2), 1, 1)
        };
        let first = first_workers(budget.cores() as usize, general);
        let pool = PoolInner::create_growing(spawner, general, spares, visible, interactive, budget, first)?;
        *global = Arc::downgrade(&pool.inner);
        #[cfg(not(target_arch = "wasm32"))]
        if crate::makepad_error_log::trace_enabled("pool.timeline") {
            trace_timeline(Arc::downgrade(&pool.inner));
        }
        Ok(pool)
    }
    /// A pool of `worker_len` workers that take every class, and no reserve.
    fn create(spawner: ThreadSpawner, worker_len: usize, budget: BudgetHandle) -> Result<Self, SpawnError> {
        PoolInner::create_with(spawner, worker_len, 0, 0, 0, budget)
    }
}
impl PoolInner {
    /// General and spare workers take every class. A spare runs queued work while a job is
    /// parked, at the cost of a parked thread's stack and nothing per frame. The reserves
    /// serve Visible and higher work ([`visible_reserve`]) or Interactive alone ([`interactive_reserve`]).
    fn create_with(
        spawner: ThreadSpawner, general: usize, spares: usize, visible_reserve: usize,
        interactive_reserve: usize, budget: BudgetHandle,
    ) -> Result<TaskPool, SpawnError> {
        Self::create_growing(spawner, general, spares, visible_reserve, interactive_reserve, budget, usize::MAX)
    }
    /// [`PoolInner::create_with`], with threads for the first `first` workers only; the others
    /// get theirs once work queues that no idle worker can take ([`PoolInner::grow`]). On the web
    /// all start at once: a Web Worker is far from ready when the work that needs it is.
    fn create_growing(
        spawner: ThreadSpawner, general: usize, spares: usize, visible_reserve: usize,
        interactive_reserve: usize, budget: BudgetHandle, first: usize,
    ) -> Result<TaskPool, SpawnError> {
        let pool = Self::unspawned(spawner.ui_thread, general, spares, visible_reserve, interactive_reserve, budget);
        let inner = &pool.inner;
        let worker_len = inner.workers.len();
        makepad_core_util::blocking::install(blocking_wait);
        spawner.register_pool(inner)?;
        #[cfg(not(target_arch = "wasm32"))]
        for (index, worker) in inner.workers.iter().enumerate() {
            worker.stage.store(if index < first { WORKER_STARTING } else { WORKER_UNSTARTED }, Ordering::SeqCst);
        }
        #[cfg(target_arch = "wasm32")]
        let first = first.max(worker_len);
        for index in 0..worker_len.min(first) {
            #[cfg(not(target_arch = "wasm32"))]
            let spawned = inner.start_worker(index);
            #[cfg(target_arch = "wasm32")]
            let spawned = {
                let worker_inner = inner.clone();
                let exit = PoolWorkerExit(inner.clone(), index);
                let lost = inner.clone();
                spawner
                    .spawn_worker_or_lost(
                        ThreadOptions {
                            name: Some(format!("makepad-pool-{index}").into()),
                            ..Default::default()
                        },
                        move || {
                            let _exit = exit;
                            pool_worker(worker_inner, index);
                        },
                        move || lost.worker_exited(index),
                    )
                    .map(TaskHandle::detach)
            };
            if let Err(error) = spawned {
                // (the refused worker's closure is dropped: it counted itself)
                inner.close(ShutdownMode::CancelPending);
                for missing in index + 1..worker_len {
                    inner.worker_exited(missing);
                }
                return Err(error);
            }
        }
        if worker_len == 0 {
            inner.shutdown_state.complete(Ok(()));
        }
        Ok(pool)
    }
    /// The pool's state and its first handle, before any worker is spawned.
    fn unspawned(
        ui_thread: ThreadId, general: usize, spares: usize, visible_reserve: usize,
        interactive_reserve: usize, budget: BudgetHandle,
    ) -> TaskPool {
        let all_class = general + spares;
        let visible_end = all_class + visible_reserve;
        let worker_len = visible_end + interactive_reserve;
        let inner = Arc::new(Self {
            budget,
            state: Mutex::new(PoolState {
                running: (0..worker_len).map(|_| None).collect(),
                free: all_class,
                slots: vec![WorkerCount::Free; all_class],
                ..Default::default()
            }),
            queued: Default::default(),
            shares: Default::default(),
            waiting: AtomicU8::new(0),
            workers: (0..worker_len)
                .map(|index| WorkerSlot {
                    thread: OnceLock::new(),
                    stage: AtomicU8::new(WORKER_LIVE),
                    idle: AtomicBool::new(false),
                    wake: OnceLock::new(),
                    admitting: AtomicU8::new(0),
                    takes: if index < all_class { 3 } else if index < visible_end { 2 } else { 1 },
                    gone: AtomicBool::new(false),
                })
                .collect(),
            general,
            all_class,
            visible_end,
            started: AtomicUsize::new(0),
            exited: AtomicUsize::new(0),
            completed: AtomicU64::new(0),
            taken: AtomicU64::new(0),
            handles: AtomicUsize::new(1),
            shutdown_state: Arc::new(TaskState::default()),
            ui_thread,
        });
        TaskPool { inner, set: Arc::default(), inline_frame_jobs: FRAME_JOBS_INLINE }
    }
}
impl TaskPool {
    /// Drive frame jobs submitted through this handle and its future clones
    /// inline, sharing one turn per [`frame_jobs_new_frame`] on the polling thread.
    pub fn with_inline_frame_jobs(mut self) -> Self {
        self.inline_frame_jobs = true;
        self
    }

    /// A pool of its own with no workers that refuses every job, as a target
    /// without threads has (wasm without atomics): callers take their
    /// synchronous path. The shared pool other users hold is not touched.
    pub fn closed() -> Self {
        let pool = Self::create(ThreadSpawner::for_current_thread(1), 0, BudgetHandle::process()).unwrap();
        pool.inner.close(ShutdownMode::CancelPending);
        pool
    }
    pub(crate) fn budget(&self) -> &BudgetHandle {
        &self.inner.budget
    }
    /// Whether a job submitted through this handle is taken: the pool and the handle's jobs open.
    pub(crate) fn is_open(&self) -> bool {
        self.inner.state.lock().unwrap().closed == POOL_OPEN && self.set.is_open()
    }
    /// General-worker width used to split work. Spares and reserves serve queued jobs. Zero
    /// once the pool or this handle is closed (its workers gone, as a Web Worker that failed to
    /// start leaves it): a job submitted through it is refused, and callers work inline.
    pub fn worker_count(&self) -> usize {
        if self.is_open() { self.inner.general } else { 0 }
    }
    /// The jobs of `class` or a higher one that wait for a worker, besides those submitted under
    /// the label `besides` and the helpers of work already running (a fan-out's, a scope's: they
    /// wait on a job that has its worker). A job that could go on with the next of a stream of its
    /// kind's jobs on its worker (each submitted under `besides`) leaves it for one of these, and
    /// not for its kind's: those would trade workers job by job, each waiting on every other.
    pub fn waiting(&self, class: Class, besides: &str) -> usize {
        let at = ..=class.budget() as usize;
        let state = self.inner.state.lock().unwrap();
        let jobs = state.queues[at].iter().flatten().filter(|job| job.label != besides).count();
        let helpers: usize = self.inner.shares[at].iter().map(|s| s.queued.load(Ordering::Relaxed)).sum();
        jobs.saturating_sub(helpers)
    }
    pub fn summary(&self) -> String {
        self.inner.summary()
    }
    /// What the pool holds back now (`/settled`, a test's idle rule).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn backlog(&self) -> PoolBacklog {
        let queued = self.inner.queued.each_ref().map(|q| q.load(Ordering::Relaxed));
        let running = self.inner.state.lock().unwrap().running.iter().filter(|r| r.is_some()).count();
        PoolBacklog { queued, running, taken: self.inner.taken.load(Ordering::Relaxed) }
    }
    pub fn submit<F, T>(&self, class: Class, f: F) -> Result<TaskHandle<T>, SubmitError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.submit_named(class, std::any::type_name::<F>(), f)
    }
    pub fn submit_named<F, T>(
        &self,
        class: Class,
        label: &'static str,
        f: F,
    ) -> Result<TaskHandle<T>, SubmitError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.submit_at(class, label, Ticket::none(), f)
    }
    pub fn submit_at<F, T>(
        &self,
        class: Class,
        label: &'static str,
        ticket: Ticket,
        f: F,
    ) -> Result<TaskHandle<T>, SubmitError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.submit_with(class, label, ticket, f, false)
    }
    fn submit_with<F, T>(
        &self,
        class: Class,
        label: &'static str,
        ticket: Ticket,
        f: F,
        internal: bool,
    ) -> Result<TaskHandle<T>, SubmitError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let (mut job, mut handle) = task_job(self.inner.ui_thread, class, label, ticket, f, internal);
        let raised = Arc::new(Raised {
            class: AtomicU8::new(job.class.budget()),
            wake: OnceLock::new(),
            waits: Mutex::new(None),
        });
        job.raised = Some(raised.clone());
        handle.class = Some(TaskClass { raised, token: job.token.clone(), pool: Arc::downgrade(&self.inner) });
        self.enqueue_task(job)?;
        Ok(handle)
    }
    fn enqueue_task(&self, mut job: PoolJob) -> Result<(), SubmitError> {
        job.member = Some(self.set.join(&job.token).ok_or(SubmitError::Closed)?);
        self.inner.enqueue(job)
    }
    pub fn submit_internal<F, T>(&self, class: Class, f: F) -> Result<TaskHandle<T>, SubmitError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.submit_internal_named(class, std::any::type_name::<F>(), f)
    }
    /// [`Self::submit_internal`] under `label`, as [`Self::submit_named`] names a job: the name
    /// the pool's summary, the CPU budget's holders and [`Self::waiting`] tell it by (a boxed
    /// closure's type name is every boxed job's).
    pub fn submit_internal_named<F, T>(
        &self,
        class: Class,
        label: &'static str,
        f: F,
    ) -> Result<TaskHandle<T>, SubmitError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.submit_with(class, label, Ticket::none(), f, true)
    }
    pub fn submit_frame_job<F, T>(&self, class: Class, f: F) -> Result<FrameJob<T>, SubmitError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        if self.inline_frame_jobs {
            return Ok(FrameJob::later_once(f));
        }
        self.submit_worker_frame_future(class, std::any::type_name::<F>(), move || async move { f() }, false)
    }

    /// Submit long, resumable work. Each poll does a bounded slice of the
    /// caller's choosing. The driver polls again after [`Poll::Pending`],
    /// without waiting for a wake or limiting the number of polls.
    ///
    /// A worker calls `start` once and polls the future on that thread until
    /// ready or cancelled, so the future may hold thread-local state. Inline,
    /// the first due frame calls `start` and polls once. Dropping the handle
    /// stops further polls after any poll already in flight.
    pub fn submit_stepped_frame_job<Fut, T>(
        &self,
        class: Class,
        start: impl FnOnce() -> Fut + Send + 'static,
    ) -> Result<FrameJob<T>, SubmitError>
    where
        Fut: Future<Output = T> + 'static,
        T: Send + 'static,
    {
        if self.inline_frame_jobs {
            return Ok(FrameJob::later(start));
        }
        self.submit_worker_frame_future(class, std::any::type_name::<Fut>(), start, true)
    }

    fn submit_worker_frame_future<Fut, T>(
        &self,
        class: Class,
        label: &'static str,
        start: impl FnOnce() -> Fut + Send + 'static,
        stepped: bool,
    ) -> Result<FrameJob<T>, SubmitError>
    where
        Fut: Future<Output = T> + 'static,
        T: Send + 'static,
    {
        let token = CancellationToken::new();
        let worker_token = token.clone();
        let run = move || {
            let mut future = std::pin::pin!(start());
            let mut cx = Context::from_waker(Waker::noop());
            while !worker_token.is_cancelled() {
                if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
                    // A one-shot that has started publishes its result even if cancelled in flight.
                    if stepped && worker_token.is_cancelled() { break; }
                    return Ok(value);
                }
            }
            Err(TaskError::Cancelled)
        };
        let (job, task) = task_job_with_token(
            self.inner.ui_thread,
            class,
            label,
            Ticket::none(),
            token,
            run,
            false,
        );
        self.enqueue_task(job)?;
        Ok(FrameJob { inner: FrameJobInner::Task { task, cancel_on_drop: stepped } })
    }
    /// Refuses this handle's (and its clones') new jobs; `CancelPending` also cancels the
    /// ones it submitted that have not finished. The pool and its other handles go on.
    pub fn close(&self, mode: ShutdownMode) {
        self.set.close(mode);
    }
    /// [`Self::close`], and a handle that finishes once every job this handle and its clones
    /// submitted has run or been cancelled.
    pub fn shutdown(&self, mode: ShutdownMode) -> TaskHandle<()> {
        TaskHandle {
            state: self.set.close(mode),
            token: CancellationToken::new(),
            class: None,
            ui_thread: self.inner.ui_thread,
            priority_status: priority_state(PriorityStatus::Applied),
            #[cfg(not(target_arch = "wasm32"))]
            native_join: None,
        }
    }
    #[cfg(test)]
    fn shutdown_pool(&self, mode: ShutdownMode) -> TaskHandle<()> {
        self.inner.close(mode);
        self.shutdown_handle()
    }
    /// Finishes once the pool's workers have exited.
    #[cfg(test)]
    fn shutdown_handle(&self) -> TaskHandle<()> {
        TaskHandle {
            state: self.inner.shutdown_state.clone(),
            token: CancellationToken::new(),
            class: None,
            ui_thread: self.inner.ui_thread,
            priority_status: priority_state(PriorityStatus::Applied),
            #[cfg(not(target_arch = "wasm32"))]
            native_join: None,
        }
    }
}

struct BatchState {
    running: usize,
    queued: bool,
    closed: bool,
    panic: Option<Box<dyn Any + Send>>,
}
struct FanOutShared {
    f: *const (),
    call: unsafe fn(*const (), usize),
    next: AtomicUsize,
    len: usize,
    stopped: AtomicBool,
    /// Helpers inside an item, or about to claim one. The caller's `finish` waits for these
    /// only: a helper that is queued, waiting for a permit or at a checkpoint has no borrow.
    active: AtomicUsize,
    state: Mutex<BatchState>,
    wake: Condvar,
    pool: Weak<PoolInner>,
    class: Class,
    parents: Vec<(Ticket, CancellationToken)>,
    share: Arc<Share>,
    /// The helpers it takes at most, its caller aside.
    helpers: usize,
}
// Only dereferenced as &F (F: Sync), while the caller's completion guard lives.
unsafe impl Send for FanOutShared {}
unsafe impl Sync for FanOutShared {}
unsafe fn fan_out_call<F: Fn(usize) + Sync>(f: *const (), index: usize) {
    (*(f as *const F))(index);
}
impl FanOutShared {
    fn enqueue(self: &Arc<Self>) {
        let Some(pool) = self.pool.upgrade() else {
            return;
        };
        {
            let mut state = self.state.lock().unwrap();
            if state.closed
                || state.queued
                || state.running >= pool.workers_of(self.class.budget() as usize).saturating_sub(1).min(self.helpers)
                || self.next.load(Ordering::Relaxed) >= self.len
            {
                return;
            }
            state.queued = true;
        }
        let shared = self.clone();
        let mut member = ShareJob::queued(self.share.clone());
        let (job, handle) = task_job(
            pool.ui_thread,
            self.class,
            "fan_out",
            Ticket::none(),
            move || {
                member.start();
                shared.helper()
            },
            true,
        );
        handle.detach();
        if pool.enqueue(job).is_err() {
            self.state.lock().unwrap().queued = false;
        }
    }
    fn helper(self: &Arc<Self>) {
        {
            let mut state = self.state.lock().unwrap();
            state.queued = false;
            // Admitted after the caller closed the fan-out, or after the last index was
            // claimed: there is nothing to help with.
            if state.closed || self.next.load(Ordering::Relaxed) >= self.len {
                return;
            }
            state.running += 1;
        }
        self.enqueue();
        JOB.with(|j| {
            let mut context = j.borrow_mut();
            let job = context.as_mut().unwrap();
            job.parents.extend(self.parents.iter().cloned());
            job.helper = true;
            job.share = Some(self.share.clone());
        });
        let result = catch_unwind(AssertUnwindSafe(|| self.work(true)));
        {
            let mut state = self.state.lock().unwrap();
            state.running -= 1;
            if let Err(panic) = result {
                if state.panic.is_none() {
                    state.panic = Some(panic);
                }
                state.closed = true;
                self.stopped.store(true, Ordering::SeqCst);
                // The item unwound past its own `leave_item`: the panic is stored first,
                // so the caller that waits for this helper finds it.
                self.active.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.wake.notify_all();
        self.enqueue();
    }
    // Every index runs exactly once. A fan-out has no partial result, so a stale or
    // cancelled job still runs its remaining indices; skipping work is the closure's own
    // decision (its caller's cancel check).
    // A helper leaves at an item boundary when a higher class waits for its permit, or for
    // its thread: a higher-class job queued while every worker is busy (none can admit it
    // until one leaves), or a job of its own class while this fan-out holds more than its
    // part of the workers (over_share). It queues a helper again as it leaves.
    fn work(&self, helper: bool) {
        // One upgrade per helper, not one per item (the workers share the pool's count).
        let pool = if helper { self.pool.upgrade() } else { None };
        loop {
            // No index left (or the fan-out is closed): leave before the checkpoint, which
            // can wait for a permit. Nothing waits for a helper that has no item.
            if self.stopped.load(Ordering::Acquire) || self.next.load(Ordering::Relaxed) >= self.len {
                break;
            }
            let _ = checkpoint();
            if helper
                && (JOB.with(|j| j.borrow().as_ref().is_some_and(JobContext::should_yield))
                    || pool.as_ref().is_some_and(|p| p.higher_queued(self.class) || p.over_share(&self.share)))
            {
                break;
            }
            // A helper is counted before it looks: the caller, which stores `stopped` and then
            // reads the count, either sees this helper or this helper sees `stopped`.
            if helper {
                self.active.fetch_add(1, Ordering::SeqCst);
            }
            if self.stopped.load(Ordering::SeqCst) {
                if helper {
                    self.leave_item();
                }
                break;
            }
            let index = self.next.fetch_add(1, Ordering::Relaxed);
            if index >= self.len {
                if helper {
                    self.leave_item();
                }
                break;
            }
            unsafe {
                (self.call)(self.f, index);
            }
            if helper {
                self.leave_item();
            }
        }
    }
    /// A helper is out of its item. The caller sleeps on `wake` only once it has stored
    /// `stopped`, so the lock is taken only then.
    fn leave_item(&self) {
        if self.active.fetch_sub(1, Ordering::SeqCst) == 1 && self.stopped.load(Ordering::SeqCst) {
            // (taken and let go: the caller looked at the count under it before its sleep)
            drop(self.state.lock().unwrap());
            self.wake.notify_all();
        }
    }
    // The fan-out ends when its items are done: the caller waits for the helpers that are
    // inside an item (they borrow the closure), never for one that is queued, waiting for a
    // permit or at a checkpoint. Those find the fan-out closed and leave without touching it.
    fn finish(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        if self.active.load(Ordering::SeqCst) != 0 {
            // Asleep for them, the caller keeps its permit and lends its token to the budget;
            // awake, it takes the token back at once. Given up, the permit took a new admission
            // behind its class's waiters (95-150 ms each time). Never another thread's permit:
            // a permit is a row of its own thread, which lends it whenever that thread sleeps
            // (a helper's handed to the caller was lent by the helper's sleeps while the caller
            // ran on it, and a checkpoint that yielded it then counted it twice: a box's visible
            // tokens leaked one by one until no pool thread was admitted).
            let permit = JOB.with(|j| {
                let context = j.borrow();
                let job = context.as_ref()?;
                let permit = job.permit?;
                job.budget.lend_permit(permit);
                Some(permit)
            });
            while self.active.load(Ordering::SeqCst) != 0 {
                state = self.wake.wait(state).unwrap();
            }
            drop(state);
            if let Some(permit) = permit {
                JOB.with(|j| {
                    let mut context = j.borrow_mut();
                    let job = context.as_mut().unwrap();
                    job.budget.take_back_permit(permit);
                    if let Some(raised) = &job.raised {
                        job.class = Class::of_budget(raised.class.load(Ordering::Relaxed));
                        job.budget.reclass(permit, job.class.budget());
                    }
                });
            }
        }
    }
}
struct FanOutParent<'a>(&'a FanOutShared);
impl Drop for FanOutParent<'_> {
    fn drop(&mut self) {
        self.0.finish();
    }
}
impl TaskPool {
    /// Spread indices over the pool while the caller helps. The caller's job takes the
    /// enclosing job's static label, so a long item in the CPU budget's report names the work
    /// it belongs to (the caller checkpoints before every item). Helpers stay `fan_out`: they
    /// give their permit back by leaving at an item boundary, never through the budget's
    /// checkpoint, so their reported span is how long they helped, not how long an item ran.
    /// A fan-out shares its class's workers: it holds them all only while no other job of the
    /// class waits.
    pub fn fan_out<F: Fn(usize) + Sync>(&self, len: usize, f: F) {
        self.fan_out_on(usize::MAX, len, f);
    }

    /// [`TaskPool::fan_out`] on `most` workers at most, its caller among them. An index is where a
    /// helper can leave: for work the caller can split, one for each piece, however few workers
    /// it is to run on.
    pub fn fan_out_on<F: Fn(usize) + Sync>(&self, most: usize, len: usize, f: F) {
        self.fan_out_as(Class::Background, most, len, f);
    }

    /// [`TaskPool::fan_out_on`] from a thread outside the pool's jobs at the class it names: a
    /// long-lived thread of the app's own (one that steps a simulation the user watches, say)
    /// spreads at the class of what it does for the user, where `fan_out_on` from it runs at
    /// Background. A job's spread runs at its job's class whatever it names.
    pub fn fan_out_as<F: Fn(usize) + Sync>(&self, class: Class, most: usize, len: usize, f: F) {
        if len == 0 {
            return;
        }
        if std::thread::current().id() == self.inner.ui_thread {
            // a closed pool (TaskPool::closed: tests, targets without threads) runs every spread inline by design
            debug_assert!(!self.is_open(), "TaskPool::fan_out on the UI thread would block it on an open pool's helpers (a closed pool runs inline)");
            for i in 0..len {
                f(i);
            }
            return;
        }
        let class = current_class().unwrap_or(class);
        let (label, ticket, token) = JOB.with(|j| {
            j.borrow()
                .as_ref()
                .map(|j| (Some(j.label), j.ticket.clone(), j.token.clone()))
                .unwrap_or_else(|| (None, Ticket::none(), CancellationToken::new()))
        });
        let _context = JobGuard::enter(class, label.unwrap_or("fan_out caller"), ticket, token, None, None, self.budget());
        let share = Share::new(&self.inner, class);
        let _member = self.inner.on_worker().then(|| ShareJob::running(share.clone()));
        let shared = Arc::new(FanOutShared {
            f: &f as *const F as *const (),
            call: fan_out_call::<F>,
            next: AtomicUsize::new(0),
            len,
            stopped: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            state: Mutex::new(BatchState {
                running: 0,
                queued: false,
                closed: false,
                panic: None,
            }),
            wake: Condvar::new(),
            pool: Arc::downgrade(&self.inner),
            class,
            parents: JOB.with(|j| j.borrow().as_ref().unwrap().parents.clone()),
            share,
            helpers: most.saturating_sub(1),
        });
        let parent = FanOutParent(&shared);
        // One item is the caller's own: no helper is asked for.
        if len > 1 {
            shared.enqueue();
        }
        shared.work(false);
        drop(parent);
        let panic = shared.state.lock().unwrap().panic.take();
        if let Some(panic) = panic {
            std::panic::resume_unwind(panic);
        }
    }
}

// A scoped closure can be claimed either by a worker or by its caller. The
// pool's queue only owns this container, never an unguarded borrowed closure.
struct ScopedJob {
    job: Mutex<Option<PoolJob>>,
    finished: Arc<TaskState<()>>,
    panicked: Arc<AtomicBool>,
    joined: AtomicBool,
}
struct ScopedFinished(Arc<TaskState<()>>);
impl Drop for ScopedFinished {
    fn drop(&mut self) {
        self.0.complete(Ok(()));
    }
}
impl ScopedJob {
    fn run(&self, pool: &PoolInner) {
        let job = self.job.lock().unwrap().take();
        if let Some(job) = job {
            let _finished = ScopedFinished(self.finished.clone());
            pool.run_job(job, None, Turn::Pool);
        }
    }
    fn cancel(&self) {
        let job = self.job.lock().unwrap().take();
        if let Some(job) = job {
            // Publish only after every borrowed capture has been destroyed.
            let _finished = ScopedFinished(self.finished.clone());
            drop(job);
        }
    }
}
struct ScopedQueued(Arc<ScopedJob>);
impl ScopedQueued {
    fn run(&self, pool: &PoolInner) {
        self.0.run(pool);
    }
}
impl Drop for ScopedQueued {
    fn drop(&mut self) {
        self.0.cancel();
    }
}
pub struct TaskScope<'scope, 'env: 'scope> {
    pool: &'env TaskPool,
    class: Class,
    share: Arc<Share>,
    jobs: Mutex<Vec<Arc<ScopedJob>>>,
    scope: std::marker::PhantomData<&'scope mut &'scope ()>,
    env: std::marker::PhantomData<&'env mut &'env ()>,
}
pub struct ScopedTaskHandle<'scope, T> {
    task: TaskHandle<T>,
    job: Arc<ScopedJob>,
    pool: &'scope TaskPool,
    scope: std::marker::PhantomData<&'scope mut &'scope ()>,
}
impl<T> ScopedTaskHandle<'_, T> {
    pub fn join(self) -> Result<T, TaskError> {
        if std::thread::current().id() == self.task.ui_thread {
            return Err(TaskError::WouldBlockUi);
        }
        self.job.run(&self.pool.inner);
        let result = without_permit(|| self.task.join());
        self.job.joined.store(true, Ordering::Release);
        result
    }
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
    pub fn cancel(&self) {
        self.task.cancel();
    }
}
impl<'scope, 'env> TaskScope<'scope, 'env> {
    pub fn spawn<F, T>(&'scope self, f: F) -> ScopedTaskHandle<'scope, T>
    where
        F: FnOnce() -> T + Send + 'scope,
        T: Send + 'scope,
    {
        let state = Arc::new(TaskState::default());
        let result_state = state.clone();
        let cancel_state = state.clone();
        let token = CancellationToken::new();
        let finished = Arc::new(TaskState::default());
        let panicked = Arc::new(AtomicBool::new(false));
        let run_panicked = panicked.clone();
        let share = self.share.clone();
        let run: Box<dyn FnOnce(&AtomicU64) + Send + 'scope> = Box::new(move |completed: &AtomicU64| {
            JOB.with(|j| j.borrow_mut().as_mut().unwrap().share = Some(share));
            let result =
                catch_unwind(AssertUnwindSafe(f)).map_err(|p| TaskError::Panicked(panic_report(p)));
            run_panicked.store(result.is_err(), Ordering::Release);
            completed.fetch_add(1, Ordering::Relaxed);
            result_state.complete(result);
        });
        let cancel: Box<dyn FnOnce() + Send + 'scope> = Box::new(move || {
            cancel_state.complete(Err(TaskError::Cancelled));
        });
        // scope drains/joins every ScopedJob even on unwind; queued wrappers
        // can outlive it only after their borrowed job has been taken away.
        let (run, cancel) = unsafe {
            (
                std::mem::transmute::<
                    Box<dyn FnOnce(&AtomicU64) + Send + 'scope>,
                    Box<dyn FnOnce(&AtomicU64) + Send>,
                >(run),
                std::mem::transmute::<Box<dyn FnOnce() + Send + 'scope>, Box<dyn FnOnce() + Send>>(
                    cancel,
                ),
            )
        };
        let job = Arc::new(ScopedJob {
            job: Mutex::new(Some(PoolJob {
                class: self.class,
                label: std::any::type_name::<F>(),
                submitted_at: Cx::monotonic_now(),
                ticket: Ticket::none(),
                token: token.clone(),
                run: Some(run),
                cancel: Some(cancel),
                lost: None,
                // borrowing jobs end inside their scope: its caller waits for them
                member: None,
                raised: None,
            })),
            finished,
            panicked,
            joined: AtomicBool::new(false),
        });
        self.jobs.lock().unwrap().push(job.clone());
        let queued = ScopedQueued(job.clone());
        let pool = self.pool.inner.clone();
        let mut member = ShareJob::queued(self.share.clone());
        // If the pool is closed, dropping this closure completes the scoped job.
        if let Ok(handle) = self.pool.submit_internal(self.class, move || {
            member.start();
            queued.run(&pool)
        }) {
            handle.detach();
        }
        ScopedTaskHandle {
            task: TaskHandle {
                state,
                token,
                class: None,
                ui_thread: self.pool.inner.ui_thread,
                priority_status: priority_state(PriorityStatus::Pending),
                #[cfg(not(target_arch = "wasm32"))]
                native_join: None,
            },
            job,
            pool: self.pool,
            scope: std::marker::PhantomData,
        }
    }
    fn finish(&self) -> bool {
        let mut panicked = false;
        loop {
            let jobs = std::mem::take(&mut *self.jobs.lock().unwrap());
            if jobs.is_empty() {
                break;
            }
            // Run all still-queued children before waiting for any running one.
            for job in &jobs {
                // Cleanup of a cancelled closure can itself unwind. Finish
                // every other borrow before allowing the scope to return.
                panicked |= catch_unwind(AssertUnwindSafe(|| job.run(&self.pool.inner))).is_err();
            }
            without_permit(|| {
                for job in jobs {
                    let mut result = job.finished.result.lock().unwrap();
                    while result.is_none() {
                        result = job.finished.wake.wait(result).unwrap();
                    }
                    panicked |=
                        job.panicked.load(Ordering::Acquire) && !job.joined.load(Ordering::Acquire);
                }
            });
        }
        panicked
    }
}
impl TaskPool {
    pub fn scope<'env, F, R>(&'env self, f: F) -> R
    where
        F: for<'scope> FnOnce(&'scope TaskScope<'scope, 'env>) -> R,
    {
        assert_ne!(
            std::thread::current().id(),
            self.inner.ui_thread,
            "TaskPool::scope on the UI thread would block it"
        );
        let class = current_class().unwrap_or(Class::Background);
        let share = Share::new(&self.inner, class);
        // its caller waits on its worker for what it spawned, so that worker is the scope's too
        let _member = self.inner.on_worker().then(|| ShareJob::running(share.clone()));
        let scope = TaskScope {
            pool: self,
            class,
            share,
            jobs: Mutex::new(Vec::new()),
            scope: std::marker::PhantomData,
            env: std::marker::PhantomData,
        };
        let result = catch_unwind(AssertUnwindSafe(|| f(&scope)));
        let panicked = scope.finish();
        match result {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(value) => {
                assert!(!panicked, "a scoped task panicked");
                value
            }
        }
    }
}

struct StrandState<S> {
    value: Option<S>,
    jobs: VecDeque<(Ticket, PoolJob)>,
    scheduled: bool,
    /// The wrapper while it waits in the pool for a worker: its token and class, the most urgent
    /// of the jobs queued. One more urgent queued behind it raises it (`submit`): the jobs before
    /// run first, so they take its class, never leaving it to wait for what a lower class may take.
    waiting: Option<(CancellationToken, Class)>,
    /// The job that left the queue for a worker, until it ends.
    running: Option<Arc<Raised>>,
}
struct StrandInner<S> {
    pool: TaskPool,
    label: &'static str,
    state: Mutex<StrandState<S>>,
}
/// Serial owner jobs. Tickets replace queued work; once started, a job
/// finishes with its state intact. Use checkpoints to yield its CPU budget.
pub struct Strand<S = ()> {
    inner: Arc<StrandInner<S>>,
}
impl Strand {
    pub fn new(pool: &TaskPool, label: &'static str) -> Self {
        Self::with_state(pool, label, ())
    }
}
impl<S: Send + 'static> Strand<S> {
    pub fn with_state(pool: &TaskPool, label: &'static str, value: S) -> Self {
        Self {
            inner: Arc::new(StrandInner {
                pool: pool.clone(),
                label,
                state: Mutex::new(StrandState {
                    value: Some(value),
                    jobs: VecDeque::new(),
                    scheduled: false,
                    waiting: None,
                    running: None,
                }),
            }),
        }
    }
    pub fn submit<F, T>(&self, class: Class, ticket: Ticket, f: F) -> TaskHandle<T>
    where
        F: FnOnce(&mut S) -> T + Send + 'static,
        T: Send + 'static,
    {
        let inner = self.inner.clone();
        let (job, handle) = task_job(
            self.inner.pool.inner.ui_thread,
            class,
            self.inner.label,
            Ticket::none(),
            move || {
                // Move the owner state out: checkpoints in user code must never
                // see a strand lock held, including when the job unwinds.
                let mut value = inner.state.lock().unwrap().value.take().unwrap();
                let result = catch_unwind(AssertUnwindSafe(|| f(&mut value)));
                inner.state.lock().unwrap().value = Some(value);
                match result {
                    Ok(value) => value,
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            },
            false,
        );
        let mut job = job;
        let Some(member) = self.inner.pool.set.join(&job.token) else {
            drop(job);
            return handle;
        };
        job.member = Some(member);
        let (schedule, wake) = {
            let mut pool = self.inner.pool.inner.state.lock().unwrap();
            if pool.closed != POOL_OPEN {
                drop(pool);
                drop(job);
                return handle;
            }
            let mut state = self.inner.state.lock().unwrap();
            state.jobs.push_back((ticket, job));
            let schedule = !state.scheduled;
            state.scheduled = true;
            let raise = state.waiting.as_mut().filter(|(_, waiting)| class.budget() < waiting.budget());
            let moved = raise.is_some_and(|(token, waiting)| {
                *waiting = class;
                self.inner.pool.inner.raise(&mut pool, token, class)
            });
            let wake = if moved { self.inner.pool.inner.idle_candidates(&pool) } else { None };
            if let Some(running) = &state.running {
                running.raise(class);
            }
            (schedule, wake)
        };
        if schedule {
            self.inner.schedule();
        } else {
            self.inner.pool.inner.wake_one(wake);
        }
        handle
    }
}
struct StrandQueued<S> {
    strand: Arc<StrandInner<S>>,
    armed: bool,
}
impl<S> Drop for StrandQueued<S> {
    fn drop(&mut self) {
        if self.armed {
            let jobs = {
                let mut state = self.strand.state.lock().unwrap();
                state.scheduled = false;
                std::mem::take(&mut state.jobs)
            };
            drop(jobs);
        }
    }
}
impl<S: Send + 'static> StrandInner<S> {
    fn schedule(self: &Arc<Self>) {
        // The pool's lock first, as `submit` takes them: the wrapper is in the pool's queue by
        // the time a job submitted behind it may raise it.
        let mut pool = self.pool.inner.state.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        // The front job runs first, at the class of the most urgent job queued.
        let Some(class) = state.jobs.iter().map(|(_, job)| job.class).min_by_key(|class| class.budget()) else {
            state.scheduled = false;
            return;
        };
        let mut queued = StrandQueued {
            strand: self.clone(),
            armed: true,
        };
        // The front job's turn: its wait for a worker is this wrapper's, from here.
        let at = Cx::monotonic_now();
        let (job, handle) = task_job(
            self.pool.inner.ui_thread,
            class,
            self.label,
            Ticket::none(),
            move || {
                let job = {
                    let mut state = queued.strand.state.lock().unwrap();
                    // the class it was raised to, by a job behind the one it runs
                    let class = state.waiting.take().map_or(class, |(_, class)| class);
                    state.jobs.pop_front().map(|(ticket, mut job)| {
                        if class.budget() < job.class.budget() {
                            job.class = class;
                        }
                        let raised = Arc::new(Raised {
                            class: AtomicU8::new(job.class.budget()),
                            wake: OnceLock::new(),
                            waits: Mutex::new(None),
                        });
                        state.running = Some(raised.clone());
                        job.raised = Some(raised);
                        (ticket, job)
                    })
                };
                if let Some((ticket, job)) = job {
                    if ticket.is_stale() {
                        drop(job);
                    } else {
                        queued.strand.pool.inner.run_job(job, None, Turn::Strand { at });
                    }
                    queued.strand.state.lock().unwrap().running = None;
                }
                queued.armed = false;
                queued.strand.schedule();
            },
            false,
        );
        handle.detach();
        // Strand heads were accepted before close. Drain includes their successors.
        if pool.closed == POOL_CANCELLED {
            // Dropped without the locks: an armed wrapper takes the strand's lock to drop its jobs.
            drop(state);
            drop(pool);
            drop(job);
            return;
        }
        state.waiting = Some((job.token.clone(), class));
        drop(state);
        self.pool.inner.push(&mut pool, job);
        let wake = self.pool.inner.idle_candidates(&pool);
        drop(pool);
        self.pool.inner.wake_one(wake);
    }
}

fn signal_completion(internal: bool) {
    #[cfg(test)]
    let _ = internal;
    #[cfg(not(test))]
    if internal {
        SignalToUI::set_internal_signal();
    } else {
        SignalToUI::set_ui_signal();
    }
}

/// A UI-owned staging queue in front of the pool for work that needs
/// per-key replacement, newest-first order or pruning of what has not started
/// yet (map tiles, image decodes, archive reads).
///
/// Nothing here locks: the queue lives on the thread that owns it, hands at
/// most `in_flight_limit` jobs to the pool at a time and keeps the rest where
/// `retain`/replace can still reach them. Call [`pump`](Self::pump) after
/// pushes and on every `Event::Signal` (each pool completion raises it) so
/// freed slots are refilled.
pub struct TaskQueue<K> {
    class: Class,
    in_flight_limit: usize,
    in_flight: Arc<AtomicUsize>,
    staged: VecDeque<(K, Box<dyn FnOnce() + Send>)>,
}

impl<K> fmt::Debug for TaskQueue<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskQueue")
            .field("class", &self.class)
            .field("staged", &self.staged.len())
            .field("in_flight", &self.in_flight.load(Ordering::Relaxed))
            .field("in_flight_limit", &self.in_flight_limit)
            .finish()
    }
}

struct InFlightGuard(Arc<AtomicUsize>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl<K: PartialEq> TaskQueue<K> {
    /// `in_flight_limit` is how many jobs may sit with the pool at once —
    /// the pool's worker count keeps every worker busy while the staging
    /// order still rules everything else.
    pub fn new(class: Class, in_flight_limit: usize, capacity: usize) -> Self {
        Self {
            class,
            in_flight_limit: in_flight_limit.max(1),
            in_flight: Arc::new(AtomicUsize::new(0)),
            staged: VecDeque::with_capacity(capacity),
        }
    }

    pub fn class(&self) -> Class {
        self.class
    }

    /// Resize the in-flight window, typically to the pool's worker count
    /// once it is known. Zero holds everything in staging until the next
    /// `pump` with a wider window.
    pub fn set_in_flight_limit(&mut self, limit: usize) {
        self.in_flight_limit = limit;
    }

    pub fn staged_len(&self) -> usize {
        self.staged.len()
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    pub fn is_idle(&self) -> bool {
        self.staged.is_empty() && self.in_flight() == 0
    }

    /// Stage a job and hand over what fits. With `replace_queued` a staged
    /// job with the same key is dropped first. `Lifo` makes this job the
    /// next to run.
    pub fn push<F>(
        &mut self,
        pool: &TaskPool,
        key: K,
        replace_queued: bool,
        order: QueueOrder,
        job: F,
    ) -> Result<(), SubmitError>
    where
        F: FnOnce() + Send + 'static,
    {
        if !pool.is_open() {
            return Err(SubmitError::Closed);
        }
        if replace_queued {
            self.staged.retain(|(staged_key, _)| *staged_key != key);
        }
        let job: Box<dyn FnOnce() + Send> = Box::new(job);
        match order {
            QueueOrder::Fifo => self.staged.push_back((key, job)),
            QueueOrder::Lifo => self.staged.push_front((key, job)),
        }
        self.pump(pool);
        Ok(())
    }

    /// Hand staged jobs to the pool while the in-flight window has room.
    pub fn pump(&mut self, pool: &TaskPool) {
        while !self.staged.is_empty()
            && self.in_flight.load(Ordering::Acquire) < self.in_flight_limit
        {
            if !pool.is_open() { break; }
            let Some((_, job)) = self.staged.pop_front() else {
                break;
            };
            self.in_flight.fetch_add(1, Ordering::AcqRel);
            let guard = InFlightGuard(self.in_flight.clone());
            if let Ok(handle) = pool.submit(self.class, move || {
                let _guard = guard;
                job();
            }) { handle.detach(); }
        }
    }

    /// Drop staged jobs whose key fails `keep`; returns the dropped keys.
    /// Jobs already with the pool are not affected.
    pub fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) -> Vec<K>
    where
        K: Clone,
    {
        let mut dropped = Vec::new();
        self.staged.retain(|(key, _)| {
            if keep(key) {
                true
            } else {
                dropped.push(key.clone());
                false
            }
        });
        dropped
    }

    pub fn contains(&self, key: &K) -> bool {
        self.staged.iter().any(|(staged_key, _)| staged_key == key)
    }

    pub fn clear(&mut self) {
        self.staged.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MissedTick {
    Skip,
    CoalesceOne,
}

enum TimerCallback {
    Once(Option<Box<dyn FnOnce() + Send>>),
    Interval(Box<dyn FnMut() + Send>),
}

struct TimerEntry {
    deadline: f64,
    period: Option<f64>,
    missed: MissedTick,
    external_token: CancellationToken,
    handle_token: CancellationToken,
    callback: TimerCallback,
}

struct SchedulerState {
    inner: Mutex<SchedulerInner>,
    next_id: AtomicU32,
}

struct SchedulerInner {
    entries: Vec<TimerEntry>,
    armed: Option<(Timer, f64)>,
}

static SCHEDULER_STATE: OnceLock<Arc<SchedulerState>> = OnceLock::new();

#[derive(Clone)]
/// Deadline scheduler backed by one re-armed Makepad platform timer. Callbacks
/// run during timer dispatch; blocking work should be submitted to a pool.
pub struct Scheduler {
    state: Arc<SchedulerState>,
    runtime_open: Arc<AtomicBool>,
}

#[must_use = "dropping a timer handle cancels the timer"]
pub struct TimerHandle {
    id: u64,
    token: CancellationToken,
}

impl TimerHandle {
    pub fn cancel(&self) {
        self.token.cancel();
        wake_scheduler_ui();
    }

    pub fn id(&self) -> u64 {
        self.id
    }
}

impl Drop for TimerHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Scheduler {
    pub fn new(spawner: ThreadSpawner) -> Result<Self, SpawnError> {
        if !spawner.runtime_open.load(Ordering::Acquire) {
            return Err(SpawnError::RuntimeClosed);
        }
        let new_state = || {
            Arc::new(SchedulerState {
                inner: Mutex::new(SchedulerInner {
                    entries: Vec::new(),
                    armed: None,
                }),
                next_id: AtomicU32::new(1),
            })
        };
        #[cfg(not(test))]
        let state = SCHEDULER_STATE.get_or_init(new_state).clone();
        #[cfg(test)]
        let state = new_state();
        Ok(Self {
            state,
            runtime_open: spawner.runtime_open,
        })
    }

    pub fn interval<F>(
        &self,
        period: Duration,
        missed: MissedTick,
        token: CancellationToken,
        job: F,
    ) -> Result<TimerHandle, SpawnError>
    where
        F: FnMut() + Send + 'static,
    {
        if period.is_zero() {
            return Err(SpawnError::Backend("timer period must be non-zero".into()));
        }
        self.insert(
            Cx::monotonic_now() + period.as_secs_f64(),
            Some(period.as_secs_f64()),
            missed,
            token,
            TimerCallback::Interval(Box::new(job)),
        )
    }

    pub fn at<F>(
        &self,
        deadline: f64,
        token: CancellationToken,
        job: F,
    ) -> Result<TimerHandle, SpawnError>
    where
        F: FnOnce() + Send + 'static,
    {
        self.insert(
            deadline,
            None,
            MissedTick::Skip,
            token,
            TimerCallback::Once(Some(Box::new(job))),
        )
    }

    fn insert(
        &self,
        deadline: f64,
        period: Option<f64>,
        missed: MissedTick,
        external_token: CancellationToken,
        callback: TimerCallback,
    ) -> Result<TimerHandle, SpawnError> {
        if !self.runtime_open.load(Ordering::Acquire) {
            return Err(SpawnError::RuntimeClosed);
        }
        if !deadline.is_finite() {
            return Err(SpawnError::Backend("timer deadline must be finite".into()));
        }
        let id = self.state.next_id.fetch_add(1, Ordering::Relaxed).max(1) as u64;
        let handle_token = CancellationToken::new();
        self.state.inner.lock().unwrap_or_else(|e| e.into_inner()).entries.push(TimerEntry {
            deadline,
            period,
            missed,
            external_token,
            handle_token: handle_token.clone(),
            callback,
        });
        wake_scheduler_ui();
        Ok(TimerHandle {
            id,
            token: handle_token,
        })
    }
}

fn wake_scheduler_ui() {
    // The app signal, not the internal one: `service_scheduler` re-arms the
    // platform timer from `call_event_handler`, which only the app half runs.
    #[cfg(not(test))]
    SignalToUI::set_ui_signal();
}

fn run_scheduler_due(state: &Arc<SchedulerState>, now: f64) {
    let mut due = Vec::new();
    {
        let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.retain(|entry| {
            !entry.external_token.is_cancelled() && !entry.handle_token.is_cancelled()
        });
        let mut index = 0;
        while index < inner.entries.len() {
            if inner.entries[index].deadline <= now {
                due.push(inner.entries.swap_remove(index));
            } else {
                index += 1;
            }
        }
    }

    for mut entry in due {
        if entry.external_token.is_cancelled() || entry.handle_token.is_cancelled() {
            continue;
        }
        match &mut entry.callback {
            TimerCallback::Once(callback) => {
                if let Some(callback) = callback.take() {
                    let _ = catch_unwind(AssertUnwindSafe(callback));
                }
            }
            TimerCallback::Interval(callback) => {
                let _ = catch_unwind(AssertUnwindSafe(&mut **callback));
                if entry.external_token.is_cancelled() || entry.handle_token.is_cancelled() {
                    continue;
                }
                let period = entry.period.unwrap();
                let after = Cx::monotonic_now().max(now);
                entry.deadline = match entry.missed {
                    MissedTick::Skip => after + period,
                    MissedTick::CoalesceOne => {
                        let next = entry.deadline + period;
                        if next <= after {
                            after + period
                        } else {
                            next
                        }
                    }
                };
                state.inner.lock().unwrap_or_else(|e| e.into_inner()).entries.push(entry);
            }
        }
    }
}

/// Drive the global scheduler from Makepad's single platform timer source.
/// Insertion/cancellation only wakes the UI so this function can re-arm that
/// source; no worker or polling loop exists between deadlines.
pub(crate) fn service_scheduler(cx: &mut Cx, event: &Event) {
    let Some(state) = SCHEDULER_STATE.get().cloned() else {
        return;
    };
    if matches!(event, Event::Shutdown) {
        let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((timer, _)) = inner.armed.take() {
            cx.stop_timer(timer);
        }
        inner.entries.clear();
        return;
    }

    let fired = match event {
        Event::Timer(timer) => Some(timer.timer_id),
        _ => None,
    };
    {
        let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.armed.is_some_and(|(timer, _)| Some(timer.0) == fired) {
            inner.armed = None;
        }
    }

    let now = Cx::monotonic_now();
    run_scheduler_due(&state, now);

    let mut inner = state.inner.lock().unwrap_or_else(|e| e.into_inner());
    inner
        .entries
        .retain(|entry| !entry.external_token.is_cancelled() && !entry.handle_token.is_cancelled());
    let next = inner
        .entries
        .iter()
        .map(|entry| entry.deadline)
        .min_by(f64::total_cmp);
    if inner.armed.map(|(_, deadline)| deadline) != next {
        if let Some((timer, _)) = inner.armed.take() {
            cx.stop_timer(timer);
        }
        if let Some(deadline) = next {
            let timer = cx.start_timeout((deadline - now).max(0.000_001));
            inner.armed = Some((timer, deadline));
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WebWorkerStage {
    Requested,
    Started,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WebWorkerTerminal {
    Finished,
    Trapped,
    FailedToStart,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Default)]
pub(crate) struct WebWorkerBookkeeping {
    requests: HashMap<u32, WebWorkerStage>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl WebWorkerBookkeeping {
    pub(crate) fn request(&mut self, id: u32) -> bool {
        self.requests
            .insert(id, WebWorkerStage::Requested)
            .is_none()
    }

    pub(crate) fn started(&mut self, id: u32) -> bool {
        match self.requests.get_mut(&id) {
            Some(stage @ WebWorkerStage::Requested) => {
                *stage = WebWorkerStage::Started;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn terminal(&mut self, id: u32, terminal: WebWorkerTerminal) -> bool {
        let valid = matches!(
            (self.requests.get(&id), terminal),
            (
                Some(WebWorkerStage::Requested),
                WebWorkerTerminal::FailedToStart
            ) | (Some(WebWorkerStage::Started), WebWorkerTerminal::Finished)
                | (Some(WebWorkerStage::Started), WebWorkerTerminal::Trapped)
        );
        if valid {
            self.requests.remove(&id);
        }
        valid
    }

    pub(crate) fn len(&self) -> usize {
        self.requests.len()
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
type WebClosure = Box<dyn FnOnce() + Send + 'static>;

#[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
trait WebCompletion: Send + Sync {
    fn complete_error(&self, error: TaskError);
}

#[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
impl<T: Send + 'static> WebCompletion for TaskState<T> {
    fn complete_error(&self, error: TaskError) {
        self.complete(Err(error));
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
struct WebRequest {
    context_ptr: u32,
    completion: Arc<dyn WebCompletion>,
    stage: WebWorkerStage,
    /// Called if the worker traps: the closure it took is never dropped.
    lost: Box<dyn FnOnce() + Send>,
}

#[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
fn web_requests() -> &'static Mutex<HashMap<u32, WebRequest>> {
    static REQUESTS: OnceLock<Mutex<HashMap<u32, WebRequest>>> = OnceLock::new();
    REQUESTS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
fn spawn_web_task<T: Send + 'static>(
    ui_thread: ThreadId,
    options: ThreadOptions,
    state: Arc<TaskState<T>>,
    token: CancellationToken,
    run: impl FnOnce() + Send + 'static,
    lost: Box<dyn FnOnce() + Send>,
) -> Result<TaskHandle<T>, SpawnError> {
    static NEXT_REQUEST: AtomicU32 = AtomicU32::new(1);
    let request_id = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed).max(1);
    let closure: WebClosure = Box::new(run);
    let context_ptr = Box::into_raw(Box::new(closure)) as u32;
    web_requests().lock().unwrap_or_else(|e| e.into_inner()).insert(
        request_id,
        WebRequest {
            context_ptr,
            completion: state.clone(),
            stage: WebWorkerStage::Requested,
            lost,
        },
    );
    let stack_size = options.stack_size.unwrap_or(DEFAULT_WEB_THREAD_STACK_SIZE) as u32;
    let name = options.name.as_deref().unwrap_or("");
    let accepted = unsafe {
        js_spawn_thread(
            request_id,
            context_ptr,
            stack_size,
            name.as_ptr(),
            name.len(),
        )
    };
    if accepted == 0 {
        let request = web_requests().lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id);
        if let Some(request) = request {
            unsafe { drop(Box::from_raw(request.context_ptr as *mut WebClosure)) };
        }
        return Err(SpawnError::Unsupported);
    }
    Ok(TaskHandle {
        state,
        token,
        class: None,
        ui_thread,
        priority_status: priority_state(PriorityStatus::BestEffortUnsupported),
    })
}

#[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
#[link(wasm_import_module = "env")]
extern "C" {
    fn js_spawn_thread(
        request_id: u32,
        context_ptr: u32,
        stack_size: u32,
        name_ptr: *const u8,
        name_len: usize,
    ) -> u32;
}

#[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
#[export_name = "wasm_thread_entrypoint"]
pub unsafe extern "C" fn wasm_thread_entrypoint(_request_id: u32, closure_ptr: u32) {
    let closure = Box::from_raw(closure_ptr as *mut WebClosure);
    closure();
    // JavaScript posts `finished` after this returns and that UI callback
    // removes the request. Duplicating cleanup here only creates a
    // worker/UI mutex race when the UI starts the next task.
    crate::web_alloc::thread_exit();
}

#[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
#[export_name = "wasm_thread_started"]
pub extern "C" fn wasm_thread_started(request_id: u32) {
    if let Some(request) = web_requests().lock().unwrap_or_else(|e| e.into_inner()).get_mut(&request_id) {
        request.stage = WebWorkerStage::Started;
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
#[export_name = "wasm_thread_failed_to_start"]
pub unsafe extern "C" fn wasm_thread_failed_to_start(request_id: u32) {
    // The closure drops outside the lock: a pool worker's exit can close its pool and drop
    // the jobs it queued.
    let request = web_requests().lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id);
    if let Some(request) = request {
        drop(Box::from_raw(request.context_ptr as *mut WebClosure));
        request
            .completion
            .complete_error(TaskError::Spawn(SpawnError::Backend(
                "web worker failed to start".into(),
            )));
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
#[export_name = "wasm_thread_worker_lost"]
pub extern "C" fn wasm_thread_worker_lost(request_id: u32) {
    let request = web_requests().lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id);
    if let Some(request) = request {
        request.completion.complete_error(TaskError::WorkerLost);
        (request.lost)();
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
#[export_name = "wasm_thread_finished"]
pub extern "C" fn wasm_thread_finished(request_id: u32) {
    web_requests().lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id);
}

#[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
#[export_name = "wasm_thread_alloc_tls_and_stack"]
pub extern "C" fn wasm_thread_alloc_tls_and_stack(words: u32) -> u32 {
    let allocation = vec![0_u64; words as usize].into_boxed_slice();
    Box::into_raw(allocation) as *mut u64 as u32
}

#[cfg(all(target_arch = "wasm32", target_feature = "atomics"))]
#[export_name = "wasm_thread_dealloc_tls_and_stack"]
pub unsafe extern "C" fn wasm_thread_dealloc_tls_and_stack(ptr: u32, words: u32) {
    let slice = std::ptr::slice_from_raw_parts_mut(ptr as *mut u64, words as usize);
    drop(Box::from_raw(slice));
}

#[cfg(test)]
#[path = "thread_tests.rs"]
mod tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod growing_pool_tests {
    use super::*;
    use std::sync::mpsc;

    /// Two general workers, a spare and a reserve of each kind; the first general one starts.
    fn growing() -> TaskPool {
        PoolInner::create_growing(ThreadSpawner::for_current_thread(6), 2, 1, 1, 1, BudgetHandle::of_cores(8), 1).unwrap()
    }

    fn threads(pool: &TaskPool) -> usize {
        pool.inner.workers.iter().filter(|w| w.stage.load(Ordering::SeqCst) != WORKER_UNSTARTED).count()
    }

    fn wait_idle(pool: &TaskPool, index: usize) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !pool.inner.workers[index].idle.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < until, "worker {index} must go idle");
            std::thread::yield_now();
        }
    }

    fn join<T>(mut handle: TaskHandle<T>) -> T {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            if let Some(result) = handle.try_take() { return result.unwrap(); }
            assert!(std::time::Instant::now() < until, "the job must finish");
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_pool_starts_threads_only_for_work_no_idle_worker_takes() {
        let pool = growing();
        assert_eq!((threads(&pool), pool.worker_count()), (1, 2), "work is split by the full width");
        for n in 0..5 {
            wait_idle(&pool, 0);
            assert_eq!(join(pool.submit(Class::Visible, move || n).unwrap()), n);
        }
        wait_idle(&pool, 0);
        assert_eq!(threads(&pool), 1, "one job at a time needs one thread");
        // Each job waits for the last one to start: all five workers have to run at once.
        let (started, starts) = mpsc::channel();
        let gates: Vec<_> = [Class::Background, Class::Background, Class::Visible, Class::Interactive, Class::Interactive].into_iter().map(|class| {
            let (open, gate) = mpsc::channel::<()>();
            let started = started.clone();
            let job = pool.submit(class, move || without_permit(|| {
                started.send(()).unwrap();
                let _ = gate.recv();
            })).unwrap();
            starts.recv_timeout(std::time::Duration::from_secs(20)).expect("a parked worker's place goes to a new thread");
            (open, job)
        }).collect();
        assert_eq!(threads(&pool), 5);
        for (open, job) in gates {
            drop(open);
            join(job);
        }
        join(pool.shutdown_pool(ShutdownMode::Drain));
        assert_eq!(pool.inner.exited.load(Ordering::Acquire), 5);
    }

    #[test]
    fn closing_counts_out_the_workers_that_never_started() {
        for mode in [ShutdownMode::Drain, ShutdownMode::CancelPending] {
            let pool = growing();
            wait_idle(&pool, 0);
            join(pool.shutdown_pool(mode));
            assert_eq!((pool.inner.exited.load(Ordering::Acquire), pool.inner.started.load(Ordering::Acquire)), (5, 1));
            assert!(matches!(pool.submit(Class::Visible, || ()), Err(SubmitError::Closed)));
        }
    }

    #[test]
    fn a_small_machine_starts_with_four_workers_at_most() {
        assert_eq!([(1, 1), (4, 3), (6, 5), (8, 7)].map(|(cores, general)| first_workers(cores, general)), [1, 3, 4, 7]);
    }
}
