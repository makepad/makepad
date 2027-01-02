//! The order pipelines compile in. Metal compiles what it is handed in an order of its own, and
//! nothing can be moved ahead once it has it: one a frame draws may come out last. So only as many
//! pipelines are with it as keep it busy and the rest wait here, where those a frame draws go
//! first.

use super::device::AllocJob;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

/// Submits one pipeline's compile to Metal. The slot is released once its base state is made or
/// failed.
type Job = Box<dyn FnOnce(Arc<CompileSlot>) + Send>;

pub struct Compiles {
    queue: Mutex<Queue>,
    /// the most pipelines with Metal at once
    limit: usize,
}

struct Queue {
    /// the allocator thread, which makes the driver calls; none once stopped
    worker: Option<SyncSender<AllocJob>>,
    running: usize,
    /// jobs a frame draws, in the order they were wanted
    wanted: VecDeque<(usize, Job)>,
    jobs: VecDeque<(usize, Job)>,
}

impl Compiles {
    pub fn new(worker: SyncSender<AllocJob>, limit: usize) -> Arc<Compiles> {
        let queue = Queue { worker: Some(worker), running: 0, wanted: VecDeque::new(), jobs: VecDeque::new() };
        Arc::new(Compiles { queue: Mutex::new(queue), limit })
    }

    /// Queues `job` under `key` (what [`Compiles::hurry`] names it by). Dropped once stopped.
    pub fn push(self: &Arc<Self>, key: usize, job: impl FnOnce(Arc<CompileSlot>) + Send + 'static) {
        {
            let mut q = crate::lock(&self.queue);
            if q.worker.is_none() { return; }
            q.jobs.push_back((key, Box::new(job)));
        }
        self.start();
    }

    /// A frame draws what the job queued under `key` compiles: it goes ahead of every job no
    /// frame asked for. Nothing when it is with Metal or done.
    pub fn hurry(&self, key: usize) {
        let mut q = crate::lock(&self.queue);
        if let Some(job) = q.jobs.iter().position(|(k, _)| *k == key).and_then(|at| q.jobs.remove(at)) {
            q.wanted.push_back(job);
        }
    }

    /// Drops the jobs still queued and lets go of the allocator thread, which ends once its last
    /// sender is gone. The device ends or is replaced: its pipelines compile again on the new one.
    pub fn stop(&self) {
        let dropped = {
            let mut q = crate::lock(&self.queue);
            q.worker = None;
            (std::mem::take(&mut q.wanted), std::mem::take(&mut q.jobs))
        };
        // the jobs hold Metal objects: released outside the lock
        drop(dropped);
    }

    /// Hands jobs to the allocator thread while Metal has room. Its queue full, the job runs here.
    fn start(self: &Arc<Self>) {
        loop {
            let (job, worker) = {
                let mut q = crate::lock(&self.queue);
                if q.running >= self.limit { return; }
                let Some(worker) = q.worker.clone() else { return };
                let next = match q.wanted.pop_front() {
                    Some(job) => Some(job),
                    None => q.jobs.pop_front(),
                };
                let Some((_, job)) = next else { return };
                q.running += 1;
                (job, worker)
            };
            let slot = Arc::new(CompileSlot { compiles: self.clone(), released: AtomicBool::new(false) });
            if let Err(TrySendError::Full(AllocJob::Compile(run)) | TrySendError::Disconnected(AllocJob::Compile(run))) =
                worker.try_send(AllocJob::Compile(Box::new(move || job(slot))))
            {
                run();
            }
        }
    }
}

/// One pipeline's place with Metal. Released once: by the handler that settles the pipeline, or
/// as the last holder drops it (a job that ends early, a handler Metal never calls).
pub struct CompileSlot {
    compiles: Arc<Compiles>,
    released: AtomicBool,
}

impl CompileSlot {
    pub fn release(&self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            crate::lock(&self.compiles.queue).running -= 1;
            self.compiles.start();
        }
    }
}

impl Drop for CompileSlot {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{sync_channel, Receiver};

    type Begun = Arc<Mutex<Vec<(usize, Arc<CompileSlot>)>>>;

    /// Keys 0..count queued with room for two; each job that begins is noted with its slot.
    fn queued(count: usize, depth: usize) -> (Arc<Compiles>, Receiver<AllocJob>, Begun) {
        let (tx, rx) = sync_channel(depth);
        let compiles = Compiles::new(tx, 2);
        let begun = Begun::default();
        for key in 0..count {
            let begun = begun.clone();
            compiles.push(key, move |slot| begun.lock().unwrap().push((key, slot)));
        }
        (compiles, rx, begun)
    }

    fn work(rx: &Receiver<AllocJob>) {
        while let Ok(AllocJob::Compile(run)) = rx.try_recv() { run(); }
    }

    fn keys(begun: &Begun) -> Vec<usize> {
        begun.lock().unwrap().iter().map(|(key, _)| *key).collect()
    }

    #[test]
    fn a_wanted_pipeline_is_the_next_to_compile() {
        let (compiles, rx, begun) = queued(6, 16);
        work(&rx);
        assert_eq!(keys(&begun), [0, 1], "two are with Metal, the others wait");
        compiles.hurry(4);
        compiles.hurry(3);
        compiles.hurry(0); // already with Metal
        for done in 0..4 {
            let slot = begun.lock().unwrap()[done].1.clone();
            slot.release();
            slot.release(); // a second release gives no second place
            work(&rx);
            assert_eq!(begun.lock().unwrap().len(), done + 3, "one more begins for each that ends");
        }
        assert_eq!(keys(&begun), [0, 1, 4, 3, 2, 5]);
    }

    #[test]
    fn a_job_that_ends_early_gives_its_place_back() {
        let (tx, rx) = sync_channel(16);
        let compiles = Compiles::new(tx, 1);
        let ran = Arc::new(Mutex::new(Vec::new()));
        for key in 0..5 {
            let ran = ran.clone();
            compiles.push(key, move |_slot| ran.lock().unwrap().push(key));
        }
        work(&rx);
        assert_eq!(*ran.lock().unwrap(), [0, 1, 2, 3, 4]);
    }

    #[test]
    fn a_full_worker_queue_loses_no_job() {
        let (_compiles, rx, begun) = queued(3, 1);
        assert_eq!(keys(&begun), [1], "the worker had room for one: the second ran on the caller");
        let slot = begun.lock().unwrap()[0].1.clone();
        slot.release();
        assert_eq!(keys(&begun), [1, 2]);
        work(&rx);
        assert_eq!(keys(&begun), [1, 2, 0]);
    }

    #[test]
    fn a_stop_drops_the_queue_and_lets_the_worker_end() {
        let (compiles, rx, begun) = queued(6, 16);
        work(&rx);
        compiles.stop();
        begun.lock().unwrap().clear(); // the two with Metal end after the stop
        compiles.push(9, |_| panic!("queued after the stop"));
        assert!(matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected)), "no sender keeps the worker alive");
        assert!(keys(&begun).is_empty());
    }
}
