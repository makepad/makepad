//! Sharing the one transport between the PTYs, the proxied connections and
//! the surfaces.

use makepad_agent_vm_proto::{encode_frame, Message, MAX_DATA_CHUNK};
use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};

/// A lock that outlives a panic of another holder: the tables here hold plain
/// data that stays consistent between statements.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The write half of the transport, shared by every thread that sends frames.
/// One frame is written whole under the lock, so frames never interleave.
#[derive(Clone)]
pub struct FrameSink {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl FrameSink {
    pub fn new(writer: Box<dyn Write + Send>) -> Self {
        Self { writer: Arc::new(Mutex::new(writer)) }
    }

    /// Writes one frame.
    pub fn send(&self, stream_id: u32, message: &Message) -> io::Result<()> {
        let bytes = encode_frame(stream_id, message)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        let mut writer = lock(&self.writer);
        writer.write_all(&bytes)?;
        writer.flush()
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

/// The proxied streams that are open, by stream id.
#[derive(Clone, Default)]
pub struct StreamTable {
    inner: Arc<Mutex<StreamTableInner>>,
}

#[derive(Default)]
struct StreamTableInner {
    next_id: u32,
    streams: HashMap<u32, SyncSender<ProxyEvent>>,
    closed: bool,
}

impl StreamTable {
    /// A new stream: its id, and where the host's events for it arrive.
    /// `None` once the transport is gone.
    pub fn open(&self) -> Option<(u32, Receiver<ProxyEvent>)> {
        use makepad_agent_vm_proto::STREAM_PROXY_BASE;
        let mut inner = lock(&self.inner);
        if inner.closed {
            return None;
        }
        loop {
            let id = inner.next_id.max(STREAM_PROXY_BASE);
            inner.next_id = id.checked_add(1).unwrap_or(STREAM_PROXY_BASE);
            if !inner.streams.contains_key(&id) {
                let (tx, rx) = sync_channel(STREAM_QUEUE);
                inner.streams.insert(id, tx);
                return Some((id, rx));
            }
        }
    }

    pub fn remove(&self, id: u32) {
        lock(&self.inner).streams.remove(&id);
    }

    /// Hands a host event to its stream; an event for a stream that is gone
    /// is dropped. Waits while the stream's queue is full.
    pub fn deliver(&self, id: u32, event: ProxyEvent) {
        let sender = lock(&self.inner).streams.get(&id).cloned();
        if let Some(sender) = sender {
            if sender.send(event).is_err() {
                self.remove(id);
            }
        }
    }

    /// The transport is gone: every stream sees its channel close.
    pub fn close_all(&self) {
        let mut inner = lock(&self.inner);
        inner.closed = true;
        inner.streams.clear();
    }

    pub fn len(&self) -> usize {
        lock(&self.inner).streams.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
