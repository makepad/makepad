//! A VirtIO block device (device ID 2): the guest's read-only root file system (`vda`) and its
//! writable data disk (`vdb`), and a third one for swap where the host gives one.
//!
//! In MakepadOS a disk is a `/vm/<name>.img` extent of `makepad-store`
//! ([`StoreExtentBackend`] over the PAL's `store_read_ext` / `store_write_ext`); host tests use
//! [`VecBlockBackend`]. A read-only disk refuses every write with `VIRTIO_BLK_S_IOERR` and
//! never touches its backing store.
//!
//! [`AsyncBlkDevice`] hands bounded chunks to one disk worker in submission order, including
//! flushes. Only the device thread touches descriptors and guest RAM. [`VirtioBlkDevice`]
//! services the same requests inline for synchronous users and tests.

use crate::guest_mem::GuestMemory;
use crate::snapshot::{SaveState, SnapError, StateReader};
use crate::virtio_mmio::{config_bytes, ChainReader, ChainWriter, DescChain, QueueError, Segment, VirtioDevice, Virtqueue, QUEUE_MAX_SIZE, VIRTIO_ID_BLOCK};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

pub const VIRTIO_BLK_T_IN: u32 = 0;
pub const VIRTIO_BLK_T_OUT: u32 = 1;
pub const VIRTIO_BLK_T_FLUSH: u32 = 4;
pub const VIRTIO_BLK_T_GET_ID: u32 = 8;
pub const VIRTIO_BLK_S_OK: u8 = 0;
pub const VIRTIO_BLK_S_IOERR: u8 = 1;
pub const VIRTIO_BLK_S_UNSUPP: u8 = 2;
const BLK_F_RO: u64 = 1 << 5;
const BLK_F_FLUSH: u64 = 1 << 9;
pub const SECTOR: u64 = 512;
const CHUNK: usize = 64 * 1024;

/// What a block device stores its sectors in.
pub trait BlockBackend: Send {
    /// The size in bytes.
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Fills `buf` from `offset`; `false` on an I/O error or a range past the end.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool;
    /// Stores `data` at `offset`; `false` on an I/O error or a range past the end.
    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool;
    fn flush(&mut self) -> bool {
        true
    }
    /// Whether the last write failed because the store ran out of room.
    fn is_full(&self) -> bool {
        false
    }
    /// The guest no longer needs these bytes. A backend may read them back as they were or as
    /// zeros until the next write, never as anything older.
    fn discard(&mut self, _offset: u64, _len: u64) -> bool {
        true
    }
    fn write_zeroes(&mut self, offset: u64, len: u64) -> bool {
        let zeros = vec![0; len.min(CHUNK as u64) as usize];
        let mut done = 0;
        while done < len {
            let n = (len - done).min(CHUNK as u64);
            if !offset.checked_add(done).is_some_and(|at| self.write_at(at, &zeros[..n as usize])) {
                return false;
            }
            done += n;
        }
        true
    }
    /// What a snapshot must keep beside the stored bytes themselves. A plain store has nothing;
    /// it refuses the state of an overlay, whose blocks it cannot place.
    fn save_state(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        false.save(out)
    }
    fn load_state(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        if r.read::<bool>()? { Err(SnapError::Layout) } else { Ok(()) }
    }
}

impl BlockBackend for Box<dyn BlockBackend> {
    fn len(&self) -> u64 {
        (**self).len()
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        (**self).read_at(offset, buf)
    }
    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
        (**self).write_at(offset, data)
    }
    fn flush(&mut self) -> bool {
        (**self).flush()
    }
    fn is_full(&self) -> bool {
        (**self).is_full()
    }
    fn discard(&mut self, offset: u64, len: u64) -> bool {
        (**self).discard(offset, len)
    }
    fn write_zeroes(&mut self, offset: u64, len: u64) -> bool {
        (**self).write_zeroes(offset, len)
    }
    fn save_state(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        (**self).save_state(out)
    }
    fn load_state(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        (**self).load_state(r)
    }
}

fn lock<T>(store: &Mutex<T>) -> MutexGuard<'_, T> {
    store.lock().unwrap_or_else(|e| e.into_inner())
}

/// The host keeps the other handle, to clone or measure the store of a paused machine.
impl<T: BlockBackend> BlockBackend for Arc<Mutex<T>> {
    fn len(&self) -> u64 {
        lock(self).len()
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        lock(self).read_at(offset, buf)
    }
    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
        lock(self).write_at(offset, data)
    }
    fn flush(&mut self) -> bool {
        lock(self).flush()
    }
    fn is_full(&self) -> bool {
        lock(self).is_full()
    }
    fn discard(&mut self, offset: u64, len: u64) -> bool {
        lock(self).discard(offset, len)
    }
    fn write_zeroes(&mut self, offset: u64, len: u64) -> bool {
        lock(self).write_zeroes(offset, len)
    }
    fn save_state(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        lock(self).save_state(out)
    }
    fn load_state(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        lock(self).load_state(r)
    }
}

/// A disk held in memory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VecBlockBackend {
    pub bytes: Vec<u8>,
    pub flushes: u32,
}

impl VecBlockBackend {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self { bytes, flushes: 0 }
    }

    fn range(&self, offset: u64, len: usize) -> Option<std::ops::Range<usize>> {
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(len)?;
        (end <= self.bytes.len()).then_some(start..end)
    }
}

impl BlockBackend for VecBlockBackend {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        let Some(range) = self.range(offset, buf.len()) else { return false };
        buf.copy_from_slice(&self.bytes[range]);
        true
    }

    fn write_at(&mut self, offset: u64, data: &[u8]) -> bool {
        let Some(range) = self.range(offset, data.len()) else { return false };
        self.bytes[range].copy_from_slice(data);
        true
    }

    fn flush(&mut self) -> bool {
        self.flushes += 1;
        true
    }
}

/// The store's block size: extents are read and written in whole blocks.
pub const STORE_BLOCK: u64 = 4096;

/// Block I/O on the store, as the PAL offers it (`store_read_ext`, `store_write_ext`):
/// whole `STORE_BLOCK`s at an absolute store block address.
pub trait StoreExtentIo: Send {
    fn read_blocks(&mut self, lba: u64, dst: &mut [u8]) -> bool;
    fn write_blocks(&mut self, lba: u64, src: &[u8], flush: bool) -> bool;
}

/// A disk that is one store extent (found with `store_find_extent`): `blocks` blocks from
/// `start_lba`, of which the first `byte_len` bytes are the image. Byte ranges that do not
/// cover whole blocks are read, merged and written back.
#[derive(Clone)]
pub struct StoreExtentBackend<S: StoreExtentIo> {
    io: S,
    start_lba: u64,
    byte_len: u64,
    block: Vec<u8>,
}

impl<S: StoreExtentIo> StoreExtentBackend<S> {
    /// `None` when `byte_len` does not fit the extent's blocks.
    pub fn new(io: S, start_lba: u64, blocks: u64, byte_len: u64) -> Option<Self> {
        if blocks.checked_mul(STORE_BLOCK)? < byte_len || start_lba.checked_add(blocks).is_none() {
            return None;
        }
        Some(Self { io, start_lba, byte_len, block: vec![0; STORE_BLOCK as usize] })
    }

    pub fn io(&self) -> &S {
        &self.io
    }

    fn in_range(&self, offset: u64, len: usize) -> bool {
        offset.checked_add(len as u64).is_some_and(|end| end <= self.byte_len)
    }

    // Send consecutive whole blocks to the store together. Only the edges need staging.
    fn span(within: usize, left: usize) -> usize {
        let block = STORE_BLOCK as usize;
        if within == 0 && left >= block { left - left % block } else { (block - within).min(left) }
    }
}

impl<S: StoreExtentIo> BlockBackend for StoreExtentBackend<S> {
    fn len(&self) -> u64 {
        self.byte_len
    }

    fn read_at(&mut self, mut offset: u64, buf: &mut [u8]) -> bool {
        if !self.in_range(offset, buf.len()) {
            return false;
        }
        let mut done = 0;
        while done < buf.len() {
            let (lba, within) = (offset / STORE_BLOCK, (offset % STORE_BLOCK) as usize);
            let take = Self::span(within, buf.len() - done);
            let dst = &mut buf[done..done + take];
            if take >= STORE_BLOCK as usize {
                if !self.io.read_blocks(self.start_lba + lba, dst) {
                    return false;
                }
            } else {
                if !self.io.read_blocks(self.start_lba + lba, &mut self.block) {
                    return false;
                }
                dst.copy_from_slice(&self.block[within..within + take]);
            }
            done += take;
            offset += take as u64;
        }
        true
    }

    fn write_at(&mut self, mut offset: u64, data: &[u8]) -> bool {
        if !self.in_range(offset, data.len()) {
            return false;
        }
        let mut done = 0;
        while done < data.len() {
            let (lba, within) = (offset / STORE_BLOCK, (offset % STORE_BLOCK) as usize);
            let take = Self::span(within, data.len() - done);
            let src = &data[done..done + take];
            let blocks = if take >= STORE_BLOCK as usize {
                src
            } else {
                if !self.io.read_blocks(self.start_lba + lba, &mut self.block) {
                    return false;
                }
                self.block[within..within + take].copy_from_slice(src);
                &self.block
            };
            if !self.io.write_blocks(self.start_lba + lba, blocks, false) {
                return false;
            }
            done += take;
            offset += take as u64;
        }
        true
    }

    fn flush(&mut self) -> bool {
        // A zero-length write with `flush` set is the store's device flush.
        self.io.write_blocks(self.start_lba, &[], true)
    }
}

#[derive(Default, PartialEq, Eq)]
struct DiskConfig {
    len: u64,
    read_only: bool,
    id: [u8; 20],
}

crate::snapshot::state_fields!(DiskConfig { len, read_only, id });

impl DiskConfig {
    fn new(len: u64, read_only: bool, serial: &str) -> Self {
        let mut id = [0u8; 20];
        let n = serial.len().min(id.len());
        id[..n].copy_from_slice(&serial.as_bytes()[..n]);
        Self { len, read_only, id }
    }

    fn features(&self) -> u64 {
        BLK_F_FLUSH | if self.read_only { BLK_F_RO } else { 0 }
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // The capacity in 512-byte sectors.
        config_bytes(&(self.len / SECTOR).to_le_bytes(), offset, data);
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Read,
    Write,
    Flush,
    Reply(u8),
}

/// A chain and at most one chunk of its payload. The worker never borrows guest buffers.
struct Request {
    head: u16,
    status_at: Option<u64>,
    operation: Operation,
    offset: u64,
    remaining: u64,
    segments: std::vec::IntoIter<Segment>,
    data: Vec<u8>,
    written: u32,
}

impl Request {
    fn new(config: &DiskConfig, chain: DescChain, mem: &GuestMemory) -> Result<Self, QueueError> {
        for seg in chain.readable.iter().chain(&chain.writable) {
            if seg.len != 0 && !mem.contains(seg.gpa, u64::from(seg.len)) {
                return Err(QueueError::BadChain);
            }
        }
        let status_at = chain.writable.iter().rev().find(|s| s.len != 0).map(|s| s.gpa + u64::from(s.len - 1));
        let data_room = ChainWriter::new(&chain.writable).remaining().saturating_sub(1);
        let mut reader = ChainReader::new(&chain.readable);
        let mut header = [0u8; 16];
        let header_ok = reader.read(mem, &mut header)? == header.len();
        let kind = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let sector = u64::from_le_bytes([header[8], header[9], header[10], header[11], header[12], header[13], header[14], header[15]]);
        let offset = sector.checked_mul(SECTOR);
        let in_range = |len: u64| len.is_multiple_of(SECTOR) && offset.and_then(|start| start.checked_add(len)).is_some_and(|end| end <= config.len);
        let mut data = Vec::new();
        let (operation, remaining) = match kind {
            _ if !header_ok || status_at.is_none() => (Operation::Reply(VIRTIO_BLK_S_IOERR), 0),
            // The used ring reports the returned bytes, including status, in one u32.
            VIRTIO_BLK_T_IN if in_range(data_room) && data_room < u64::from(u32::MAX) => (Operation::Read, data_room),
            VIRTIO_BLK_T_OUT if !config.read_only && in_range(reader.remaining()) => (Operation::Write, reader.remaining()),
            VIRTIO_BLK_T_IN | VIRTIO_BLK_T_OUT => (Operation::Reply(VIRTIO_BLK_S_IOERR), 0),
            VIRTIO_BLK_T_FLUSH if config.read_only => (Operation::Reply(VIRTIO_BLK_S_OK), 0),
            VIRTIO_BLK_T_FLUSH => (Operation::Flush, 0),
            VIRTIO_BLK_T_GET_ID => {
                data.extend_from_slice(&config.id[..data_room.min(20) as usize]);
                (Operation::Reply(VIRTIO_BLK_S_OK), 0)
            }
            _ => (Operation::Reply(VIRTIO_BLK_S_UNSUPP), 0),
        };
        let write = matches!(operation, Operation::Write);
        let segments = if write { chain.readable } else { chain.writable };
        let mut request = Self {
            head: chain.head, status_at, operation, offset: offset.unwrap_or(0), remaining,
            segments: segments.into_iter(), data, written: 0,
        };
        if write {
            request.advance(header.len())?;
        }
        request.prepare(mem)?;
        Ok(request)
    }

    /// Keep a cursor across chunks without rescanning the prefix of a long chain.
    fn advance(&mut self, mut count: usize) -> Result<(), QueueError> {
        while count != 0 {
            let Some(first) = self.segments.as_mut_slice().first_mut() else { return Err(QueueError::BadChain) };
            if count < first.len as usize {
                first.gpa += count as u64;
                first.len -= count as u32;
                break;
            }
            count -= first.len as usize;
            let _ = self.segments.next();
        }
        Ok(())
    }

    fn prepare(&mut self, mem: &GuestMemory) -> Result<(), QueueError> {
        if self.remaining != 0 {
            let n = self.remaining.min(CHUNK as u64) as usize;
            self.data.resize(n, 0);
            if matches!(self.operation, Operation::Write) {
                ChainReader::new(self.segments.as_slice()).read(mem, &mut self.data)?;
                self.advance(n)?;
            }
            self.remaining -= n as u64;
        }
        Ok(())
    }

    fn execute(&mut self, backend: &mut dyn BlockBackend) {
        let ok = match self.operation {
            Operation::Read => self.data.is_empty() || backend.read_at(self.offset, &mut self.data),
            Operation::Write => self.data.is_empty() || backend.write_at(self.offset, &self.data),
            Operation::Flush => backend.flush(),
            Operation::Reply(_) => true,
        };
        if !ok {
            self.operation = Operation::Reply(VIRTIO_BLK_S_IOERR);
            self.data.clear();
        }
    }

    /// Publish the used entry only after the last chunk. Otherwise prepare the next one.
    fn complete(&mut self, queue: &mut Virtqueue, mem: &mut GuestMemory) -> Result<bool, QueueError> {
        if !matches!(self.operation, Operation::Write) && !self.data.is_empty() {
            let n = ChainWriter::new(self.segments.as_slice()).write(mem, &self.data)?;
            self.written += n as u32;
            self.advance(n)?;
        }
        let status = match self.operation {
            Operation::Reply(status) => status,
            _ if self.remaining != 0 => {
                self.offset += self.data.len() as u64;
                self.prepare(mem)?;
                return Ok(false);
            }
            _ => VIRTIO_BLK_S_OK,
        };
        if let Some(at) = self.status_at {
            mem.write_u8(at, status)?;
            self.written += 1;
        }
        queue.push_used(mem, self.head, self.written)?;
        Ok(true)
    }
}

/// A VirtIO block device over a [`BlockBackend`].
pub struct VirtioBlkDevice<B: BlockBackend> {
    backend: B,
    config: DiskConfig,
}

impl<B: BlockBackend> VirtioBlkDevice<B> {
    /// `serial` is the id the guest reads (`/sys/block/vdX/serial`), cut at 20 bytes.
    pub fn new(backend: B, read_only: bool, serial: &str) -> Self {
        Self { config: DiskConfig::new(backend.len(), read_only, serial), backend }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn read_only(&self) -> bool {
        self.config.read_only
    }
}

impl<B: BlockBackend> VirtioDevice for VirtioBlkDevice<B> {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_BLOCK
    }

    fn features(&self) -> u64 {
        self.config.features()
    }

    fn queue_count(&self) -> usize {
        1
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        self.config.read_config(offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut GuestMemory) -> Result<bool, QueueError> {
        let mut used = false;
        while let Some(chain) = queues[0].pop(mem)? {
            let mut request = Request::new(&self.config, chain, mem)?;
            loop {
                request.execute(&mut self.backend);
                if request.complete(&mut queues[0], mem)? {
                    break;
                }
            }
            used = true;
        }
        Ok(used)
    }

    fn reset(&mut self) {}
}

/// One producer and one consumer per bounded ring. Each submitted chunk reserves a slot in
/// both rings until its completion is consumed, so even teardown can drain the worker.
/// A multi-chunk transfer stays ahead of later writes and flushes.
pub struct AsyncBlkDevice {
    config: DiskConfig,
    requests: Option<SyncSender<Request>>,
    completions: Receiver<Request>,
    worker: Option<JoinHandle<()>>,
    depth: usize,
    in_flight: usize,
    stale: usize,
    next: Next,
}

enum Next {
    Chain,
    WaitingForChunk,
    Continue(Request),
}

impl AsyncBlkDevice {
    /// `wake` schedules a device poll after the worker publishes a completion.
    pub fn new(backend: impl BlockBackend + 'static, read_only: bool, serial: &str, wake: Arc<dyn Fn() + Send + Sync>) -> std::io::Result<Self> {
        Self::with_depth(backend, read_only, serial, wake, usize::from(QUEUE_MAX_SIZE))
    }

    fn with_depth(mut backend: impl BlockBackend + 'static, read_only: bool, serial: &str, wake: Arc<dyn Fn() + Send + Sync>, depth: usize) -> std::io::Result<Self> {
        let config = DiskConfig::new(backend.len(), read_only, serial);
        let (requests, jobs) = sync_channel::<Request>(depth);
        let (answers, completions) = sync_channel(depth);
        let worker = thread::Builder::new().name("virtio-blk".into()).spawn(move || {
            while let Ok(mut job) = jobs.recv() {
                job.execute(&mut backend);
                if answers.send(job).is_err() {
                    break;
                }
                wake();
            }
        })?;
        Ok(Self {
            config, requests: Some(requests), completions, worker: Some(worker),
            depth, in_flight: 0, stale: 0, next: Next::Chain,
        })
    }

    pub fn read_only(&self) -> bool {
        self.config.read_only
    }

    pub(crate) fn shutdown(&mut self) {
        // Closing the producer drains submitted writes in order.
        drop(self.requests.take());
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                eprintln!("virtio-blk worker panicked");
            }
        }
    }
}

impl Drop for AsyncBlkDevice {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl SaveState for AsyncBlkDevice {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        if self.in_flight != 0 || self.stale != 0 || !matches!(self.next, Next::Chain) {
            return Err(SnapError::Busy);
        }
        self.config.save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        // The worker already owns the clone's disk. Its identity must match what
        // the guest probed, including capacity and write protection.
        if r.read::<DiskConfig>()? != self.config {
            return Err(SnapError::Layout);
        }
        Ok(())
    }
}

impl VirtioDevice for AsyncBlkDevice {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_BLOCK
    }

    fn features(&self) -> u64 {
        self.config.features()
    }

    fn queue_count(&self) -> usize {
        1
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        self.config.read_config(offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut GuestMemory) -> Result<bool, QueueError> {
        let queue = &mut queues[0];
        let mut used = false;
        while self.in_flight != 0 {
            let mut request = match self.completions.try_recv() {
                Ok(request) => request,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err(QueueError::BadChain),
            };
            self.in_flight -= 1;
            if self.stale != 0 {
                self.stale -= 1;
                continue;
            }
            if !queue.ready {
                return Err(QueueError::BadChain);
            }
            if request.remaining != 0 {
                self.next = Next::Chain;
            }
            if request.complete(queue, mem)? {
                used = true;
            } else {
                self.next = Next::Continue(request);
            }
        }

        // Reserve before popping. Publish the new avail cursor only on a successful send.
        while self.in_flight < self.depth && !matches!(self.next, Next::WaitingForChunk) {
            let mut cursor = queue.clone();
            let continuation = matches!(self.next, Next::Continue(_));
            let request = match std::mem::replace(&mut self.next, Next::Chain) {
                Next::Continue(request) => request,
                Next::Chain => {
                    let Some(chain) = cursor.pop(mem)? else { break };
                    Request::new(&self.config, chain, mem)?
                }
                Next::WaitingForChunk => break,
            };
            let partial = request.remaining != 0;
            match self.requests.as_ref().ok_or(QueueError::BadChain)?.try_send(request) {
                Ok(()) => {
                    *queue = cursor;
                    self.in_flight += 1;
                    if partial {
                        self.next = Next::WaitingForChunk;
                    }
                }
                Err(TrySendError::Full(request)) => {
                    if continuation {
                        self.next = Next::Continue(request);
                    }
                    break;
                }
                Err(TrySendError::Disconnected(_)) => return Err(QueueError::BadChain),
            }
        }
        Ok(used)
    }

    fn reset(&mut self) {
        // Replies are FIFO. Old requests may finish, but never touch a new driver's rings.
        self.stale = self.in_flight;
        self.next = Next::Chain;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::test_driver::{bring_up, notify, TestQueue, QSIZE};
    use crate::virtio_mmio::{reg, MmioDevice, VirtioMmio};
    use std::time::Duration;

    const HDR: u64 = 0x40000;
    const DATA: u64 = 0x41000;
    const STATUS: u64 = 0x43000;
    const TIMEOUT: Duration = Duration::from_millis(500);

    fn async_disk(backend: impl BlockBackend + 'static, depth: usize) -> (AsyncBlkDevice, Receiver<()>) {
        let (woke, wakeups) = sync_channel(depth);
        let wake = Arc::new(move || { woke.try_send(()).unwrap(); });
        (AsyncBlkDevice::with_depth(backend, false, "data", wake, depth).unwrap(), wakeups)
    }

    #[test]
    fn snapshot_checks_disk_identity_and_requires_idle_worker() {
        let disk = |len, ro, id: &str| AsyncBlkDevice::new(VecBlockBackend::new(vec![0; len]), ro, id, Arc::new(|| {})).unwrap();
        let mut source = disk(1024, true, "root");
        crate::snapshot::round_trip(&source, &mut disk(1024, true, "root"));
        let mut bytes = Vec::new();
        source.save(&mut bytes).unwrap();
        for (len, ro, id) in [(512, true, "root"), (1024, false, "root"), (1024, true, "data")] {
            assert_eq!(disk(len, ro, id).load(&mut StateReader::new(&bytes)), Err(SnapError::Layout));
        }
        source.stale = 1;
        assert_eq!(source.save(&mut Vec::new()), Err(SnapError::Busy));
        source.stale = 0;
        source.next = Next::WaitingForChunk;
        assert_eq!(source.save(&mut Vec::new()), Err(SnapError::Busy));
    }

    struct PausedFlush {
        started: SyncSender<thread::ThreadId>,
        release: Receiver<()>,
    }

    impl BlockBackend for PausedFlush {
        fn len(&self) -> u64 { SECTOR }
        fn read_at(&mut self, _: u64, _: &mut [u8]) -> bool { false }
        fn write_at(&mut self, _: u64, _: &[u8]) -> bool { false }
        fn flush(&mut self) -> bool {
            self.started.try_send(thread::current().id()).unwrap();
            self.release.recv_timeout(TIMEOUT).is_ok()
        }
    }

    #[test]
    fn async_flush_returns_the_chain_only_after_the_worker_answers() {
        let mut mem = GuestMemory::new();
        mem.add_slot(0, Box::new(vec![0u8; 1 << 20])).unwrap();
        let (started, calls) = sync_channel(1);
        let (release, gate) = sync_channel(1);
        let (disk, wakeups) = async_disk(PausedFlush { started, release: gate }, 1);
        let mut dev = VirtioMmio::new(disk);
        let mut q = bring_up(&mut dev, &mut mem, 1, 0x10000).remove(0);
        mem.write_u32(HDR, VIRTIO_BLK_T_FLUSH).unwrap();
        mem.write_u8(STATUS, 0xEE).unwrap();
        let head = q.push(&mut mem, &[(HDR, 16, false), (STATUS, 1, true)]);
        assert!(!notify(&mut dev, &mut mem, 0));
        assert_ne!(calls.recv_timeout(TIMEOUT).unwrap(), thread::current().id());
        assert_eq!(dev.save(&mut Vec::new()), Err(SnapError::Busy));
        assert!(!dev.poll(&mut mem));
        assert_eq!(mem.read_u8(STATUS).unwrap(), 0xEE);
        assert_eq!(q.pop_used(&mem), None);
        release.try_send(()).unwrap();
        wakeups.recv_timeout(TIMEOUT).unwrap();
        assert!(dev.poll(&mut mem));
        assert_eq!(mem.read_u8(STATUS).unwrap(), VIRTIO_BLK_S_OK);
        assert_eq!(q.pop_used(&mem), Some((head, 1)));
        assert_eq!(q.pop_used(&mem), None);
    }

    #[test]
    fn full_ring_leaves_next_chain_available_and_retries_on_completion() {
        let mut mem = GuestMemory::new();
        mem.add_slot(0, Box::new(vec![0u8; 1 << 20])).unwrap();
        let (mut disk, wakeups) = async_disk(VecBlockBackend::default(), 1);
        let mut q = TestQueue::new(0x10000);
        let mut queue = Virtqueue::default();
        queue.size = QSIZE;
        queue.ready = true;
        queue.desc = q.desc;
        queue.avail = q.avail;
        queue.used = q.used;
        mem.write_u32(HDR, VIRTIO_BLK_T_FLUSH).unwrap();
        mem.fill(STATUS, 2, 0xEE).unwrap();
        let first = q.push(&mut mem, &[(HDR, 16, false), (STATUS, 1, true)]);
        let second = q.push(&mut mem, &[(HDR, 16, false), (STATUS + 1, 1, true)]);
        assert!(!disk.process(std::slice::from_mut(&mut queue), &mut mem).unwrap());
        assert!(queue.has_available(&mem).unwrap(), "second chain still on the virtqueue");
        wakeups.recv_timeout(TIMEOUT).unwrap();
        assert!(disk.process(std::slice::from_mut(&mut queue), &mut mem).unwrap());
        assert!(!queue.has_available(&mem).unwrap(), "second chain submitted without another guest kick");
        assert_eq!(q.pop_used(&mem), Some((first, 1)));
        assert_eq!(mem.read_u8(STATUS + 1).unwrap(), 0xEE);
        wakeups.recv_timeout(TIMEOUT).unwrap();
        assert!(disk.process(std::slice::from_mut(&mut queue), &mut mem).unwrap());
        assert_eq!(q.pop_used(&mem), Some((second, 1)));
        assert_eq!(q.pop_used(&mem), None);
        assert_eq!(mem.read_u16(STATUS).unwrap(), 0);
    }

    #[test]
    fn async_split_transfers_preserve_order_and_reset_discards_old_replies() {
        let mut mem = GuestMemory::new();
        mem.add_slot(0, Box::new(vec![0u8; 1 << 20])).unwrap();
        let len = CHUNK + SECTOR as usize;
        let (disk, wakeups) = async_disk(VecBlockBackend::new(vec![0u8; len]), 4);
        let mut dev = VirtioMmio::new(disk);
        let mut q = bring_up(&mut dev, &mut mem, 1, 0x10000).remove(0);
        mem.write_u32(HDR, VIRTIO_BLK_T_OUT).unwrap();
        mem.write_u32(HDR + 16, VIRTIO_BLK_T_FLUSH).unwrap();
        mem.write_u32(HDR + 32, VIRTIO_BLK_T_IN).unwrap();
        mem.fill(STATUS, 3, 0xEE).unwrap();
        let src = 0x50000;
        let dst = 0x70000;
        let pattern: Vec<_> = (0..len).map(|i| (i % 251) as u8).collect();
        mem.write_bytes(src, &pattern).unwrap();
        let out = q.push(&mut mem, &[(HDR, 7, false), (HDR + 7, 9, false), (src, len as u32, false), (STATUS, 1, true)]);
        let flush = q.push(&mut mem, &[(HDR + 16, 16, false), (STATUS + 1, 1, true)]);
        let read = q.push(&mut mem, &[(HDR + 32, 16, false), (dst, 127, true), (dst + 127, len as u32 - 127, true), (STATUS + 2, 1, true)]);
        assert!(!notify(&mut dev, &mut mem, 0));
        // Two chunks each way and a flush, with no second guest kick.
        for _ in 0..5 {
            wakeups.recv_timeout(TIMEOUT).unwrap();
            dev.poll(&mut mem);
        }
        assert_eq!(q.pop_used(&mem), Some((out, 1)));
        assert_eq!(q.pop_used(&mem), Some((flush, 1)));
        assert_eq!(q.pop_used(&mem), Some((read, len as u32 + 1)));
        assert_eq!(mem.slice(STATUS, 3).unwrap(), &[0; 3]);
        assert_eq!(mem.slice(dst, len as u64).unwrap(), pattern.as_slice());

        mem.write_u8(STATUS, 0xEE).unwrap();
        q.push(&mut mem, &[(HDR + 16, 16, false), (STATUS, 1, true)]);
        assert!(!notify(&mut dev, &mut mem, 0));
        dev.mmio_write(reg::STATUS, 4, 0, &mut mem);
        let mut fresh = bring_up(&mut dev, &mut mem, 1, 0x20000).remove(0);
        wakeups.recv_timeout(TIMEOUT).unwrap();
        assert!(!dev.poll(&mut mem));
        assert_eq!(fresh.pop_used(&mem), None);
        assert_eq!(q.pop_used(&mem), None);
        assert_eq!(mem.read_u8(STATUS).unwrap(), 0xEE);
    }

    /// Sends one request and returns its status byte.
    fn request(dev: &mut dyn MmioDevice, mem: &mut GuestMemory, q: &mut TestQueue, kind: u32, sector: u64, data_len: u32, data_writable: bool) -> u8 {
        let mut header = [0u8; 16];
        header[0..4].copy_from_slice(&kind.to_le_bytes());
        header[8..16].copy_from_slice(&sector.to_le_bytes());
        mem.write_bytes(HDR, &header).unwrap();
        mem.write_u8(STATUS, 0xEE).unwrap();
        let mut chain = vec![(HDR, 16, false)];
        if data_len > 0 {
            chain.push((DATA, data_len, data_writable));
        }
        chain.push((STATUS, 1, true));
        let head = q.push(mem, &chain);
        assert!(notify(dev, mem, 0), "used buffer raises the interrupt");
        assert_eq!(q.pop_used(mem).map(|(h, _)| h), Some(head));
        mem.read_u8(STATUS).unwrap()
    }

    struct VecStore {
        blocks: Vec<u8>,
        flushes: u32,
    }

    impl StoreExtentIo for VecStore {
        fn read_blocks(&mut self, lba: u64, dst: &mut [u8]) -> bool {
            let start = (lba * STORE_BLOCK) as usize;
            dst.copy_from_slice(&self.blocks[start..start + dst.len()]);
            true
        }
        fn write_blocks(&mut self, lba: u64, src: &[u8], flush: bool) -> bool {
            let start = (lba * STORE_BLOCK) as usize;
            self.blocks[start..start + src.len()].copy_from_slice(src);
            self.flushes += u32::from(flush);
            true
        }
    }

    #[test]
    fn extent_transfers_whole_blocks_between_partial_edges() {
        let store = VecStore { blocks: vec![0xAA; 6 * STORE_BLOCK as usize], flushes: 0 };
        let mut disk = StoreExtentBackend::new(store, 1, 4, 4 * STORE_BLOCK).unwrap();
        let pattern: Vec<_> = (0..3 * STORE_BLOCK).map(|i| (i % 251) as u8).collect();
        assert!(disk.write_at(SECTOR, &pattern));
        let mut back = vec![0; pattern.len()];
        assert!(disk.read_at(SECTOR, &mut back));
        assert_eq!(back, pattern);
        let start = (STORE_BLOCK + SECTOR) as usize;
        assert!(disk.io().blocks[..start].iter().all(|&b| b == 0xAA));
        assert!(disk.io().blocks[start + pattern.len()..].iter().all(|&b| b == 0xAA));
    }

    #[test]
    fn virtio_blk_read_write_flush_and_readonly_enforcement() {
        let mut mem = GuestMemory::new();
        mem.add_slot(0, Box::new(vec![0u8; 1 << 20])).unwrap();

        // A writable disk: write two sectors, read them back, flush.
        let mut rw = VirtioMmio::new(VirtioBlkDevice::new(VecBlockBackend::new(vec![0u8; 64 * 1024]), false, "data"));
        let mut q = bring_up(&mut rw, &mut mem, 1, 0x10000).remove(0);
        let pattern: Vec<u8> = (0..1024u32).map(|i| (i * 7 + 3) as u8).collect();
        mem.write_bytes(DATA, &pattern).unwrap();
        assert_eq!(request(&mut rw, &mut mem, &mut q, VIRTIO_BLK_T_OUT, 2, 1024, false), VIRTIO_BLK_S_OK, "OUT on rw disk");
        assert_eq!(&rw.device().backend().bytes[1024..2048], &pattern[..], "OUT reached the backing store");
        mem.fill(DATA, 1024, 0).unwrap();
        assert_eq!(request(&mut rw, &mut mem, &mut q, VIRTIO_BLK_T_IN, 2, 1024, true), VIRTIO_BLK_S_OK, "IN on rw disk");
        assert_eq!(mem.slice(DATA, 1024).unwrap(), &pattern[..], "IN returns what OUT wrote");
        assert_eq!(request(&mut rw, &mut mem, &mut q, VIRTIO_BLK_T_FLUSH, 0, 0, false), VIRTIO_BLK_S_OK, "FLUSH");
        assert_eq!(rw.device().backend().flushes, 1, "FLUSH reached the backend");
        assert_eq!(request(&mut rw, &mut mem, &mut q, VIRTIO_BLK_T_IN, 127, 1024, true), VIRTIO_BLK_S_IOERR, "IN past the end");
        assert_eq!(request(&mut rw, &mut mem, &mut q, 99, 0, 0, false), VIRTIO_BLK_S_UNSUPP, "unknown request type");
        assert_eq!(rw.mmio_read(0x100, 8), 128, "capacity in sectors");

        // A read-only root disk: OUT fails and leaves the store as it was.
        let image: Vec<u8> = (0..64 * 1024u32).map(|i| (i % 251) as u8).collect();
        let mut ro = VirtioMmio::new(VirtioBlkDevice::new(VecBlockBackend::new(image.clone()), true, "root"));
        let mut q = bring_up(&mut ro, &mut mem, 1, 0x20000).remove(0);
        assert_eq!(ro.mmio_read(0x10, 4) & BLK_F_RO, BLK_F_RO, "RO feature offered");
        mem.write_bytes(DATA, &pattern).unwrap();
        assert_eq!(request(&mut ro, &mut mem, &mut q, VIRTIO_BLK_T_OUT, 0, 1024, false), VIRTIO_BLK_S_IOERR, "OUT on ro disk");
        assert_eq!(ro.device().backend().bytes, image, "ro backing store untouched");
        assert_eq!(request(&mut ro, &mut mem, &mut q, VIRTIO_BLK_T_IN, 0, 1024, true), VIRTIO_BLK_S_OK, "IN on ro disk");
        assert_eq!(mem.slice(DATA, 1024).unwrap(), &image[..1024]);
        assert_eq!(ro.device().backend().flushes, 0, "FLUSH on ro disk does not write");

        // A store extent: unaligned writes merge into whole blocks; flush is a device flush.
        let store = VecStore { blocks: vec![0xAA; 4 * STORE_BLOCK as usize], flushes: 0 };
        let mut disk = StoreExtentBackend::new(store, 1, 2, 2 * STORE_BLOCK - 512).unwrap();
        assert!(disk.write_at(STORE_BLOCK - 512, &[1u8; 1024]), "write across a block boundary");
        let mut back = [0u8; 2048];
        assert!(disk.read_at(STORE_BLOCK - 1024, &mut back));
        assert_eq!(&back[..512], &[0xAA; 512][..], "bytes before the write kept");
        assert_eq!(&back[512..1536], &[1u8; 1024][..]);
        assert_eq!(&back[1536..], &[0xAA; 512][..], "bytes after the write kept");
        assert!(!disk.write_at(2 * STORE_BLOCK - 1024, &[0u8; 1024]), "write past the image refused");
        assert_eq!(&disk.io().blocks[..STORE_BLOCK as usize], &[0xAA; STORE_BLOCK as usize][..], "blocks before the extent untouched");
        assert!(disk.flush());
        assert_eq!(disk.io().flushes, 1);
    }
}
