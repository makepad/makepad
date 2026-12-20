//! Two independent workers. A slot stays occupied until the UI takes its
//! completion, so each worker always has room to return a result, even a
//! stale one. Saturation leaves the latest selection on the UI side.
use makepad_widgets::{Cx, makepad_platform::thread::{SignalToUI, ThreadOptions}};
use std::{
    fmt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender, TrySendError},
        Arc,
    },
};

use crate::PreviewPayload;

const WORKERS: usize = 2;

struct Slot<K> {
    tx: SyncSender<(u64, K)>,
    busy: bool,
}

struct Done<K, V> {
    slot: usize,
    generation: u64,
    key: K,
    value: Option<V>,
}

// A detached worker can outlive a removed widget. Let the UI action
// queue retire that last result as well, without logging file contents.
impl<K, V> fmt::Debug for Done<K, V> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("Retired preview")
    }
}

pub(crate) struct Pool<K, V> {
    generation: Arc<AtomicU64>,
    slots: Vec<Slot<K>>,
    done: Receiver<Done<K, V>>,
}

impl<K, V> Drop for Pool<K, V> {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::Release);
    }
}

impl<K: Send + 'static, V: Send + 'static> Pool<K, V> {
    pub fn new(cx: &Cx, process: impl Fn(&K, &dyn Fn() -> bool) -> V + Send + Sync + 'static) -> Self {
        Self::with_signal(cx, process, SignalToUI::set_ui_signal)
    }

    fn with_signal(
        cx: &Cx,
        process: impl Fn(&K, &dyn Fn() -> bool) -> V + Send + Sync + 'static,
        signal: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let spawner = cx.thread_spawner();
        let signal = Arc::new(signal);
        let process = Arc::new(process);
        let generation = Arc::new(AtomicU64::new(0));
        let (finished, done) = sync_channel(WORKERS);
        let mut slots = Vec::new();
        for _ in 0..WORKERS {
            let slot = slots.len();
            let (tx, rx) = sync_channel::<(u64, K)>(1);
            let send = finished.clone();
            let current = generation.clone();
            let run = process.clone();
            let notify = signal.clone();
            let options = ThreadOptions { name: Some("file-preview".into()), ..Default::default() };
            match spawner.spawn_worker(options, move || {
                while let Ok((generation, key)) = rx.recv() {
                    let stale = || generation != current.load(Ordering::Acquire);
                    let value = (!stale()).then(|| run(&key, &stale));
                    let item = Done { slot, generation, key, value };
                    if let Err(error) = send.send(item) {
                        Cx::post_action(error.0);
                        break;
                    }
                    notify();
                }
            }) {
                Ok(handle) => {
                    handle.detach();
                    slots.push(Slot { tx, busy: false });
                }
                Err(error) => makepad_widgets::error!("Preview worker unavailable: {error:?}"),
            }
        }
        Self { generation, slots, done }
    }

    pub fn cancel(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn available(&self) -> bool {
        !self.slots.is_empty()
    }

    pub fn submit(&mut self, mut key: K) -> Result<(), K> {
        let generation = self.generation.load(Ordering::Acquire);
        for slot in &mut self.slots {
            if slot.busy { continue; }
            match slot.tx.try_send((generation, key)) {
                Ok(()) => {
                    slot.busy = true;
                    return Ok(());
                }
                Err(TrySendError::Full((_, k)) | TrySendError::Disconnected((_, k))) => key = k,
            }
        }
        Err(key)
    }

    pub fn drain(&mut self, mut accept: impl FnMut(u64, K, V)) {
        while let Ok(item) = self.done.try_recv() {
            self.slots[item.slot].busy = false;
            if item.generation == self.generation.load(Ordering::Acquire) {
                if let Some(value) = item.value {
                    accept(item.generation, item.key, value);
                }
            }
        }
    }
}

pub struct PreviewResult {
    pub generation: u64,
    pub path: PathBuf,
    pub payload: Arc<PreviewPayload>,
}

pub struct PreviewWorker {
    pool: Pool<PathBuf, Arc<PreviewPayload>>,
    pending: Option<PathBuf>,
}

impl PreviewWorker {
    pub fn new(cx: &Cx) -> Self {
        let pool = Pool::new(cx, |path: &PathBuf, stale| {
            Arc::new(crate::load(path, stale).unwrap_or_else(PreviewPayload::error))
        });
        Self { pool, pending: None }
    }

    /// Enqueue a selection without stat, I/O, waiting or spawning a thread.
    pub fn request(&mut self, path: impl AsRef<Path>) -> u64 {
        let generation = self.cancel();
        self.pending = self.pool.submit(path.as_ref().to_owned()).err();
        if !self.pool.available() { SignalToUI::set_ui_signal(); }
        generation
    }

    pub fn cancel(&mut self) -> u64 {
        self.pending = None;
        self.pool.cancel()
    }

    /// Call on Event::Signal, including while a closed sheet is hidden.
    pub fn drain(&mut self) -> Option<PreviewResult> {
        let mut result = None;
        self.pool.drain(|generation, path, payload| {
            result = Some(PreviewResult { generation, path, payload });
        });
        if let Some(path) = self.pending.take() {
            if !self.pool.available() {
                let payload = Arc::new(PreviewPayload::error("No preview worker available"));
                return Some(PreviewResult {
                    generation: self.pool.generation.load(Ordering::Acquire), path, payload,
                });
            }
            self.pending = self.pool.submit(path).err();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Barrier, time::Duration};

    #[test]
    fn slow_result_is_retired_on_ui_after_new_selection() {
        let cx = Cx::new(Box::new(|_, _| {}));
        let (started, wait) = sync_channel(1);
        let (notify, ready) = sync_channel(WORKERS);
        let gate = Arc::new(Barrier::new(2));
        let worker_gate = gate.clone();
        let pool = Pool::with_signal(&cx, move |path: &PathBuf, stale| {
            let payload = Arc::new(PreviewPayload::error(path.display()));
            if path == Path::new("slow") {
                started.send(Arc::downgrade(&payload)).unwrap();
                worker_gate.wait();
                assert!(stale());
            }
            payload
        }, move || notify.send(()).unwrap());
        let mut worker = PreviewWorker { pool, pending: None };
        let timeout = Duration::from_secs(2);
        worker.request("slow");
        let stale = wait.recv_timeout(timeout).unwrap();
        let new = worker.request("fast");
        ready.recv_timeout(timeout).unwrap();
        let first = worker.drain().unwrap();
        assert_eq!((first.generation, first.path), (new, PathBuf::from("fast")));
        worker.request("next");
        worker.request("superseded");
        let last = worker.request("last");
        assert_eq!(worker.pending.as_deref(), Some(Path::new("last")));
        ready.recv_timeout(timeout).unwrap();
        assert!(worker.drain().is_none());
        ready.recv_timeout(timeout).unwrap();
        let latest = worker.drain().unwrap();
        assert_eq!((latest.generation, latest.path), (last, PathBuf::from("last")));
        gate.wait();
        ready.recv_timeout(timeout).unwrap();
        assert_eq!(stale.strong_count(), 1);
        assert!(worker.drain().is_none());
        assert_eq!(stale.strong_count(), 0);
    }
}
