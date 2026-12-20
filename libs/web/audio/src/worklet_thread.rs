//! A context's dedicated worklet thread. Control tasks and audio packets have
//! independent queues. Only the worker touches the (potentially non-Send) JS VM.
use crate::worklet_pipeline::{WorkerWaker, WorkletEndpoint};
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, sync_channel, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};

type Task<R> = Box<dyn FnOnce(&mut R, &mut Vec<(u64, WorkletEndpoint)>) + Send>;
type OnJoined = Box<dyn FnOnce() + Send>;
struct JoinRequest { worker: JoinHandle<()>, done: Option<OnJoined> }

pub struct WorkletThread<R> {
    commands: SyncSender<Task<R>>,
    deferred: Weak<Mutex<VecDeque<Task<R>>>>,
    worker: Option<JoinHandle<()>>,
    waker: WorkerWaker,
    stop: Arc<AtomicBool>,
    joiner: Arc<Sender<JoinRequest>>,
    on_joined: Option<OnJoined>,
}

// Close never waits for a processor to unwind on the UI thread. The joiner
// exits when the last context drops its sender and all joins finish.
fn joiner() -> io::Result<Arc<Sender<JoinRequest>>> {
    static SERVICE: Mutex<Weak<Sender<JoinRequest>>> = Mutex::new(Weak::new());
    let mut service = SERVICE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(tx) = service.upgrade() { return Ok(tx); }
    let (tx, rx) = channel::<JoinRequest>();
    thread::Builder::new().name("AudioWorkletJoin".into()).spawn(move || {
        for request in rx {
            let _ = request.worker.join();
            if let Some(done) = request.done {
                // A host wake hook can unwind. Other contexts still need their workers joined.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(done));
            }
        }
    })?;
    let tx = Arc::new(tx);
    *service = Arc::downgrade(&tx);
    Ok(tx)
}

impl<R: 'static> WorkletThread<R> {
    /// `tick` runs on every wake of the worker, rendering or not: the realm's event loop turn
    /// (its message ports deliver there while no quantum is due).
    pub fn spawn(
        command_capacity: usize,
        init: impl FnOnce(Arc<AtomicBool>) -> R + Send + 'static,
        render: impl Fn(&mut R, u64, &mut WorkletEndpoint) + Send + 'static,
        remove: impl Fn(&mut R, u64) + Send + 'static,
        tick: impl Fn(&mut R) + Send + 'static,
    ) -> io::Result<Self> {
        let joiner = joiner()?;
        let (commands, rx) = sync_channel::<Task<R>>(command_capacity.max(1));
        let overflow = Arc::new(Mutex::new(VecDeque::<Task<R>>::new()));
        let deferred = Arc::downgrade(&overflow);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let asleep = Arc::new(AtomicBool::new(false));
        let sleeping = asleep.clone();
        let worker = thread::Builder::new().name("AudioWorkletThread".into()).spawn(move || {
            let sleeper = WorkerWaker::new(thread::current(), sleeping);
            let mut realm = init(cancelled.clone());
            let mut nodes = Vec::new();
            while !cancelled.load(Ordering::Acquire) {
                let task = {
                    let mut pending = overflow.lock().unwrap_or_else(|e| e.into_inner());
                    rx.try_recv().ok().or_else(|| pending.pop_front())
                };
                let idle = task.is_none();
                if let Some(task) = task { task(&mut realm, &mut nodes); }
                tick(&mut realm);
                loop {
                    nodes.retain_mut(|(id, pipe)| {
                        if pipe.closed() { remove(&mut realm, *id); return false; }
                        true
                    });
                    if cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    let Some(idx) = WorkletEndpoint::prepare_next(&mut nodes) else { break };
                    let (id, ref mut pipe) = nodes[idx];
                    pipe.set_single_step(true);
                    render(&mut realm, id, pipe);
                    pipe.set_single_step(false);
                }
                if idle {
                    // A control task or a close leaves a park token behind.
                    sleeper.sleep_unless(|| nodes.iter().any(|(_, pipe)| pipe.has_work()));
                }
            }
        })?;
        let waker = WorkerWaker::new(worker.thread().clone(), asleep);
        Ok(Self { commands, deferred, worker: Some(worker), waker, stop, joiner, on_joined: None })
    }

    /// What the audio thread wakes this worker with.
    pub fn thread(&self) -> WorkerWaker { self.waker.clone() }

    /// Called by the joiner after the worker and its thread-local values have exited.
    pub fn on_joined(&mut self, done: impl FnOnce() + Send + 'static) {
        self.on_joined = Some(Box::new(done));
    }

    pub fn submit(&self, task: impl FnOnce(&mut R, &mut Vec<(u64, WorkletEndpoint)>) + Send + 'static) -> bool {
        let Some(deferred) = self.deferred.upgrade() else { return false };
        let mut pending = deferred.lock().unwrap_or_else(|e| e.into_inner());
        let task: Task<R> = Box::new(task);
        if pending.is_empty() {
            match self.commands.try_send(task) {
                Ok(()) => {}
                Err(TrySendError::Disconnected(_)) => return false,
                Err(TrySendError::Full(task)) => {
                    pending.push_back(task);
                    drop(pending);
                    eprintln!("AudioWorklet control queue full; retaining commands for the worker");
                    self.waker.unpark();
                    return true;
                }
            }
        } else {
            // Keep the accepted commands in FIFO order until the worker catches up.
            pending.push_back(task);
        }
        drop(pending);
        self.waker.unpark();
        true
    }
}

impl<R> Drop for WorkletThread<R> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            self.waker.unpark();
            let _ = self.joiner.send(JoinRequest { worker, done: self.on_joined.take() });
        }
    }
}

// Offline render calls stay on the page's rendering thread. Graph bridges are
// Send, but the interpreter's heap and its values must remain on their owner.
use crate::WorkletProcessorBridge;
use std::any::Any;
use std::cell::RefCell;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::atomic::AtomicU64;

thread_local! {
    static LOCAL_REALMS: RefCell<HashMap<u64, Box<dyn Any>>> = RefCell::default();
}

pub struct OfflineWorklet<R> {
    key: u64,
    realm: PhantomData<fn() -> R>,
}

fn with_realm<R: 'static, T>(key: u64, f: impl FnOnce(&mut R) -> T) -> Option<T> {
    LOCAL_REALMS.try_with(|realms| {
        realms.borrow_mut().get_mut(&key)?.downcast_mut::<R>().map(f)
    }).ok().flatten()
}

type Render<R> = fn(&mut R, u64, u64, &[&[&[f32]]], &mut [&mut [&mut [f32]]], &[(&str, &[f32])]) -> bool;

impl<R: 'static> OfflineWorklet<R> {
    pub fn new(realm: R) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let key = NEXT.fetch_add(1, Ordering::Relaxed);
        LOCAL_REALMS.with(|r| r.borrow_mut().insert(key, Box::new(realm)));
        Self { key, realm: PhantomData }
    }

    pub fn with<T>(&self, f: impl FnOnce(&mut R) -> T) -> Option<T> {
        with_realm(self.key, f)
    }

    pub fn processor(&self, id: u64, render: Render<R>, remove: fn(&mut R, u64)) -> Box<dyn WorkletProcessorBridge> {
        Box::new(OfflineProcessor { key: self.key, id, frame: 0, render, remove })
    }
}

impl<R> Drop for OfflineWorklet<R> {
    fn drop(&mut self) {
        let _ = LOCAL_REALMS.try_with(|r| r.borrow_mut().remove(&self.key));
    }
}

struct OfflineProcessor<R: 'static> {
    key: u64,
    id: u64,
    frame: u64,
    render: Render<R>,
    remove: fn(&mut R, u64),
}

impl<R: 'static> WorkletProcessorBridge for OfflineProcessor<R> {
    fn set_current_frame(&mut self, frame: u64) { self.frame = frame; }
    /// The return value is the active source flag. The processor stays in its realm until the
    /// node is dropped: a node with active inputs calls it again after it returned false.
    fn process(&mut self, inputs: &[&[&[f32]]], outputs: &mut [&mut [&mut [f32]]], params: &[(&str, &[f32])]) -> bool {
        with_realm(self.key, |realm| (self.render)(realm, self.id, self.frame, inputs, outputs, params))
            .unwrap_or(false)
    }
}

impl<R: 'static> Drop for OfflineProcessor<R> {
    fn drop(&mut self) {
        with_realm(self.key, |realm| (self.remove)(realm, self.id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn queued_control_tasks_stay_ordered_and_close_joins_the_realm() {
        let (start, wait) = channel();
        let (snapshot, received) = channel();
        let (joined, finished) = channel();
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = ticks.clone();
        let mut worker = WorkletThread::spawn(1, move |_| {
            wait.recv().unwrap();
            Vec::<u32>::new()
        }, |_, _, _| {}, |_, _| {}, move |_| { counter.fetch_add(1, Ordering::Relaxed); }).unwrap();
        for index in 0..4 {
            assert!(worker.submit(move |items, _| items.push(index)));
        }
        assert!(worker.submit(move |items, _| snapshot.send(items.clone()).unwrap()));
        start.send(()).unwrap();
        assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), [0, 1, 2, 3]);
        assert!(ticks.load(Ordering::Relaxed) >= 4, "the worker ticks its realm after every task");
        worker.on_joined(move || joined.send(()).unwrap());
        drop(worker);
        finished.recv_timeout(Duration::from_secs(2)).expect("worker should have exited");
    }
}
