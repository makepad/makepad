//! Sharing the one transport between the PTYs, the proxied connections, the
//! accelerated tool runs and the surfaces.

use makepad_agent_vm_proto::{
    encode_frame, AccelEventKind, Message, MAX_DATA_CHUNK, STREAM_ACCEL_BASE, STREAM_EXEC_BASE,
    STREAM_PROXY_BASE,
};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use crate::transport::Closer;

/// A lock that outlives a panic of another holder: the tables here hold plain
/// data that stays consistent between statements.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Frames queued for the writer before [`FrameSink::send`] waits: the
/// backpressure on PTY output, proxied data and surfaces.
pub const SINK_BULK_FRAMES: usize = 256;
/// Frames queued at most. [`FrameSink::send_urgent`] never waits; past this
/// the host has not read for thousands of frames, and the sink shuts down.
pub const SINK_MAX_FRAMES: usize = 4096;

struct SinkQueue {
    frames: VecDeque<Vec<u8>>,
    closed: bool,
}

struct SinkShared {
    queue: Mutex<SinkQueue>,
    /// Frames to write, room to queue, or the close.
    changed: Condvar,
    /// Shuts the transport down when it cannot take the frames any more.
    closer: Closer,
}

impl SinkShared {
    /// No more frames go in; with `drop_queued`, none still queued goes out.
    fn close(&self, drop_queued: bool) {
        let mut queue = lock(&self.queue);
        queue.closed = true;
        if drop_queued {
            queue.frames.clear();
        }
        drop(queue);
        self.changed.notify_all();
    }

    /// The transport cannot take the frames: none goes out any more, and
    /// the transport shuts down, so its reader (`run_guest`) ends too.
    fn fail(&self) {
        self.close(true);
        (self.closer)();
    }
}

/// Closes the queue when the last [`FrameSink`] goes, so the writer thread
/// writes what is left and ends.
struct SinkOwner(Arc<SinkShared>);

impl Drop for SinkOwner {
    fn drop(&mut self) {
        self.0.close(false);
    }
}

/// The write half of the transport, shared by every thread that sends
/// frames: one FIFO of whole frames (so frames never interleave and keep
/// their order) that one writer thread drains. No sender ever writes to the
/// transport itself.
#[derive(Clone)]
pub struct FrameSink {
    owner: Arc<SinkOwner>,
}

impl FrameSink {
    /// A sink writing to `writer`; `closer` shuts its transport down when
    /// the host stops reading ([`SINK_MAX_FRAMES`]) or a write fails.
    pub fn new(writer: Box<dyn Write + Send>, closer: Closer) -> Self {
        let shared = Arc::new(SinkShared {
            queue: Mutex::new(SinkQueue { frames: VecDeque::new(), closed: false }),
            changed: Condvar::new(),
            closer,
        });
        let writing = shared.clone();
        std::thread::spawn(move || write_frames(&writing, writer));
        Self { owner: Arc::new(SinkOwner(shared)) }
    }

    /// Queues one frame, waiting while [`SINK_BULK_FRAMES`] are queued.
    pub fn send(&self, stream_id: u32, message: &Message) -> io::Result<()> {
        self.push(stream_id, message, false)
    }

    /// Queues one frame without ever waiting: for the transport's reader,
    /// which must keep reading whatever the host does. Past
    /// [`SINK_MAX_FRAMES`] queued, the sink and its transport shut down and
    /// this fails.
    pub fn send_urgent(&self, stream_id: u32, message: &Message) -> io::Result<()> {
        self.push(stream_id, message, true)
    }

    /// No more frames go out; whoever waits to send is told so.
    pub fn close(&self) {
        self.owner.0.close(true);
    }

    fn push(&self, stream_id: u32, message: &Message, urgent: bool) -> io::Result<()> {
        let bytes = encode_frame(stream_id, message)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        let shared = &self.owner.0;
        let mut queue = lock(&shared.queue);
        while !queue.closed && !urgent && queue.frames.len() >= SINK_BULK_FRAMES {
            queue = shared.changed.wait(queue).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if queue.closed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the transport is closed"));
        }
        if queue.frames.len() >= SINK_MAX_FRAMES {
            drop(queue);
            shared.fail();
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "the host stopped reading: the transport shuts down"));
        }
        queue.frames.push_back(bytes);
        drop(queue);
        shared.changed.notify_all();
        Ok(())
    }

    /// Sends `data` as frames of at most `MAX_DATA_CHUNK` bytes each, built
    /// by `wrap` (`PtyOut` or `ProxyData`).
    pub fn send_data(
        &self,
        stream_id: u32,
        data: &[u8],
        wrap: fn(Vec<u8>) -> Message,
    ) -> io::Result<()> {
        for chunk in data.chunks(MAX_DATA_CHUNK) {
            self.send(stream_id, &wrap(chunk.to_vec()))?;
        }
        Ok(())
    }
}

/// The writer thread: writes every queued frame in order, flushing after
/// each batch, until the sink closes and is drained or a write fails.
fn write_frames(shared: &SinkShared, mut writer: Box<dyn Write + Send>) {
    loop {
        let batch: Vec<Vec<u8>> = {
            let mut queue = lock(&shared.queue);
            while queue.frames.is_empty() && !queue.closed {
                queue = shared.changed.wait(queue).unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            if queue.frames.is_empty() {
                return;
            }
            queue.frames.drain(..).collect()
        };
        shared.changed.notify_all();
        let written = batch.iter().try_for_each(|frame| writer.write_all(frame)).and_then(|()| writer.flush());
        if written.is_err() {
            shared.fail();
            return;
        }
    }
}

/// What the host says on a proxied stream.
#[derive(Debug)]
pub enum ProxyEvent {
    Ack { ok: bool, reason: String },
    Data(Vec<u8>),
    Close,
}

/// Chunks a proxied stream may hold for a slow local client before the
/// reader of the transport waits for it (backpressure, nothing is dropped).
const STREAM_QUEUE: usize = 64;

/// Bytes of host events an accel run may hold for a slow shim. Stdout is
/// credit-gated (64 KiB outstanding at most) and stderr is small, so a run
/// that reaches this has a shim that stopped reading: it is cut off rather
/// than ever stall the transport's one reader.
pub const ACCEL_QUEUE_BYTES: usize = 8 << 20;
/// What one queued accel event costs beyond its bytes, so a flood of tiny
/// events is bounded too.
const ACCEL_EVENT_OVERHEAD: usize = 64;

fn accel_cost(kind: &AccelEventKind) -> usize {
    ACCEL_EVENT_OVERHEAD
        + match kind {
            AccelEventKind::Stdout(data) | AccelEventKind::Stderr(data) => data.len(),
            AccelEventKind::Done(_) | AccelEventKind::Fallback => 0,
        }
}

/// Where an accel run's `AccelEvent`s arrive, in order; the iteration ends
/// when the run is removed, cut off or the transport closes.
pub struct AccelEvents {
    rx: Receiver<AccelEventKind>,
    queued: Arc<AtomicUsize>,
}

impl Iterator for AccelEvents {
    type Item = AccelEventKind;
    fn next(&mut self) -> Option<AccelEventKind> {
        let kind = self.rx.recv().ok()?;
        self.queued.fetch_sub(accel_cost(&kind), Ordering::Relaxed);
        Some(kind)
    }
}

/// An accel run's end of the table: `tx` is `None` once the run was cut off.
struct AccelRoute {
    tx: Option<Sender<AccelEventKind>>,
    queued: Arc<AtomicUsize>,
}

/// The proxied streams and accel runs that are open, by stream id.
#[derive(Clone, Default)]
pub struct StreamTable {
    inner: Arc<Mutex<StreamTableInner>>,
}

#[derive(Default)]
struct StreamTableInner {
    next_id: u32,
    next_accel_id: u32,
    streams: HashMap<u32, SyncSender<ProxyEvent>>,
    accel: HashMap<u32, AccelRoute>,
    closed: bool,
}

impl StreamTableInner {
    /// The next free id of `[base, end)` after `*next`, wrapping inside it.
    fn allocate(&mut self, accel: bool) -> Option<u32> {
        if self.closed {
            return None;
        }
        let (base, end) = if accel { (STREAM_ACCEL_BASE, STREAM_EXEC_BASE) } else { (STREAM_PROXY_BASE, STREAM_ACCEL_BASE) };
        loop {
            let next = if accel { &mut self.next_accel_id } else { &mut self.next_id };
            let id = (*next).clamp(base, end - 1);
            *next = if id + 1 >= end { base } else { id + 1 };
            if !self.streams.contains_key(&id) && !self.accel.contains_key(&id) {
                return Some(id);
            }
        }
    }
}

impl StreamTable {
    /// A new proxied stream: its id (in `STREAM_PROXY_BASE..STREAM_ACCEL_BASE`),
    /// and where the host's events for it arrive. `None` once the transport
    /// is gone.
    pub fn open(&self) -> Option<(u32, Receiver<ProxyEvent>)> {
        let mut inner = lock(&self.inner);
        let id = inner.allocate(false)?;
        let (tx, rx) = sync_channel(STREAM_QUEUE);
        inner.streams.insert(id, tx);
        Some((id, rx))
    }

    /// A new accelerated tool run's stream: an id from `STREAM_ACCEL_BASE`
    /// up, and where its `AccelEvent`s arrive. `None` once the transport is
    /// gone. The id stays taken until [`StreamTable::remove`], so whatever
    /// the run's owner still sends on it reaches this run.
    pub fn open_accel(&self) -> Option<(u32, AccelEvents)> {
        let mut inner = lock(&self.inner);
        let id = inner.allocate(true)?;
        let (tx, rx) = channel();
        let queued = Arc::new(AtomicUsize::new(0));
        inner.accel.insert(id, AccelRoute { tx: Some(tx), queued: queued.clone() });
        Some((id, AccelEvents { rx, queued }))
    }

    /// Frees `id`.
    pub fn remove(&self, id: u32) {
        let mut inner = lock(&self.inner);
        inner.streams.remove(&id);
        inner.accel.remove(&id);
    }

    /// Ends the accel run `id`'s events (its shim sees them stop) and keeps
    /// its id taken. `true` when it was still live: the caller then owns its
    /// `AccelCancel` to the host; each run is cut off once.
    pub fn cut_off(&self, id: u32) -> bool {
        lock(&self.inner).accel.get_mut(&id).is_some_and(|route| route.tx.take().is_some())
    }

    /// Hands a host event to its proxied stream; an event for a stream that
    /// is gone is dropped. Waits while the stream's queue is full.
    pub fn deliver(&self, id: u32, event: ProxyEvent) {
        let sender = lock(&self.inner).streams.get(&id).cloned();
        if let Some(sender) = sender {
            if sender.send(event).is_err() {
                self.remove(id);
            }
        }
    }

    /// Hands an `AccelEvent` to its run, never waiting: the transport's one
    /// reader must not stall behind a shim. `false` when the run's queue
    /// passed [`ACCEL_QUEUE_BYTES`]: the run was cut off, and the caller
    /// sends the host its `AccelCancel` (the id stays taken until the run's
    /// owner removes it, so the cancel cannot reach a later run).
    pub fn deliver_accel(&self, id: u32, kind: AccelEventKind) -> bool {
        let mut inner = lock(&self.inner);
        let Some(route) = inner.accel.get_mut(&id) else { return true };
        let Some(tx) = &route.tx else { return true };
        let cost = accel_cost(&kind);
        if route.queued.load(Ordering::Relaxed) + cost > ACCEL_QUEUE_BYTES {
            route.tx = None;
            return false;
        }
        route.queued.fetch_add(cost, Ordering::Relaxed);
        if tx.send(kind).is_err() {
            // The shim side already ended; its owner still cancels the run
            // on the host (the cut-off stays its to claim) and frees the id.
            route.queued.fetch_sub(cost, Ordering::Relaxed);
        }
        true
    }

    /// The transport is gone: every stream sees its channel close.
    pub fn close_all(&self) {
        let mut inner = lock(&self.inner);
        inner.closed = true;
        inner.streams.clear();
        inner.accel.clear();
    }

    pub fn len(&self) -> usize {
        let inner = lock(&self.inner);
        inner.streams.len() + inner.accel.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
