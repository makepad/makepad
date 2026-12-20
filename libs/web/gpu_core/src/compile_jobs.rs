//! WebGL shader compiles that run off the thread that asked for them.

use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use makepad_web_gpu_shader::CompiledWebGlProgram;
use makepad_web_types::GpuError;

/// Deeply nested expressions recurse, as on the threads that run pages.
const STACK_BYTES: usize = 4 * 1024 * 1024;

/// One compile. Whichever thread claims it first runs it, so a caller that needs a result
/// no worker has begun computes it itself.
pub(crate) struct CompileJob<T> {
    work: Mutex<Option<Box<dyn FnOnce() -> Result<T, GpuError> + Send>>>,
    result: OnceLock<Result<T, GpuError>>,
}

impl<T> CompileJob<T> {
    pub(crate) fn wait(&self) -> &Result<T, GpuError> {
        self.run();
        self.result.wait()
    }
}

impl<T: Clone> CompileJob<T> {
    pub(crate) fn take(self: Arc<Self>) -> Result<T, GpuError> {
        self.wait();
        match Arc::try_unwrap(self) {
            Ok(job) => job.result.into_inner().unwrap(),
            Err(shared) => shared.wait().clone(),
        }
    }
}

trait Run: Send + Sync {
    fn run(&self);
}

impl<T> CompileJob<T> {
    fn run(&self) {
        // Only the claimant takes the closure. Release the slot before compiling or waiting on dependencies.
        let Some(work) = self.work.try_lock().ok().and_then(|mut slot| slot.take()) else { return };
        // A waiter must get an answer even when the compiler fails on its input.
        let result = catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|panic: Box<dyn Any + Send>| {
            let reason = panic.downcast_ref::<&str>().copied()
                .or_else(|| panic.downcast_ref::<String>().map(String::as_str)).unwrap_or("internal error");
            Err(GpuError::ShaderCompile(format!("the shader compiler stopped: {reason}")))
        });
        let _ = self.result.set(result);
    }
}

impl<T: Send + Sync> Run for CompileJob<T> {
    fn run(&self) { CompileJob::run(self) }
}

/// The compiles a device has begun and nobody has collected.
#[derive(Clone)]
pub(crate) enum PendingCompile {
    Shader(Arc<CompileJob<()>>),
    Program(Arc<CompileJob<CompiledWebGlProgram>>),
}

/// Long-lived worker threads, started as compiles first need them and shared by every
/// device of a backend.
pub(crate) struct CompilePool {
    queue: Sender<Weak<dyn Run>>,
    /// Only workers wait on this lock. Sending never takes it.
    jobs: Arc<Mutex<Receiver<Weak<dyn Run>>>>,
    /// Jobs sent and not yet finished.
    load: Arc<AtomicUsize>,
    workers: AtomicUsize,
    max_workers: usize,
}

impl CompilePool {
    pub(crate) fn new() -> Self {
        let (queue, jobs) = channel();
        // Pages leave the rest of the cores to their own threads, and a compile of the largest
        // source allowed takes over a gigabyte.
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        Self { queue, jobs: Arc::new(Mutex::new(jobs)), load: Arc::default(), workers: AtomicUsize::new(0), max_workers: cores.div_ceil(2).min(4) }
    }

    /// Queues `work`. The queue does not keep it alive: a job its device dropped is skipped.
    pub(crate) fn spawn<T: Send + Sync + 'static>(&self, work: impl FnOnce() -> Result<T, GpuError> + Send + 'static) -> Arc<CompileJob<T>> {
        let job = Arc::new(CompileJob { work: Mutex::new(Some(Box::new(work))), result: OnceLock::new() });
        let load = self.load.fetch_add(1, Ordering::AcqRel) + 1;
        let grow = self.workers.try_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < load.min(self.max_workers)).then_some(n + 1));
        if grow.is_ok() && !self.start_worker() && self.workers.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.load.fetch_sub(1, Ordering::AcqRel);
            job.run();
            return job;
        }
        let weak: Weak<CompileJob<T>> = Arc::downgrade(&job);
        let _ = self.queue.send(weak);
        job
    }

    fn start_worker(&self) -> bool {
        let (jobs, load) = (self.jobs.clone(), self.load.clone());
        std::thread::Builder::new().name("webgl-compile".into()).stack_size(STACK_BYTES).spawn(move || loop {
            // The queue closes with the pool.
            let Ok(next) = jobs.lock().unwrap_or_else(|e| e.into_inner()).recv() else { return };
            if let Some(job) = next.upgrade() { job.run(); }
            load.fetch_sub(1, Ordering::AcqRel);
        }).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_run_once_wherever_they_are_first_needed() {
        let mut pool = CompilePool::new();
        pool.max_workers = 1;
        let runs = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(OnceLock::new());
        let (open, count) = (gate.clone(), runs.clone());
        let first = pool.spawn(move || { open.wait(); count.fetch_add(1, Ordering::Relaxed); Ok(1) });
        // The only worker is busy, so this one runs on the waiting thread.
        let (count, after) = (runs.clone(), runs.clone());
        let second = pool.spawn(move || Ok(count.fetch_add(10, Ordering::Relaxed)));
        let dropped = pool.spawn(move || { after.fetch_add(100, Ordering::Relaxed); Ok(()) });
        assert!(first.result.get().is_none() && second.result.get().is_none());
        assert_eq!(second.wait(), &Ok(0));
        drop(dropped);
        let dependent = pool.spawn({ let first = first.clone(); move || first.wait().clone().map(|n| n + 1) });
        gate.set(()).unwrap();
        assert_eq!(dependent.take(), Ok(2));
        assert_eq!(first.take(), Ok(1));
        let failed = pool.spawn(|| -> Result<(), _> { panic!("bad input") });
        assert_eq!(failed.take(), Err(GpuError::ShaderCompile("the shader compiler stopped: bad input".into())));
        assert_eq!(runs.load(Ordering::Relaxed), 11, "each job ran once, and the dropped one never did");
    }

    #[test]
    fn finished_jobs_release_inputs_and_report_owned_panics() {
        let pool = CompilePool::new();
        let source = Arc::new(String::from("shader"));
        let weak = Arc::downgrade(&source);
        let job = pool.spawn(move || Ok(source.len()));
        assert_eq!(job.wait(), &Ok(6));
        assert!(weak.upgrade().is_none());
        assert_eq!(job.take(), Ok(6));
        let failed = pool.spawn(|| -> Result<(), _> { std::panic::panic_any(String::from("bad shader")) });
        assert_eq!(failed.take(), Err(GpuError::ShaderCompile("the shader compiler stopped: bad shader".into())));
    }
}
