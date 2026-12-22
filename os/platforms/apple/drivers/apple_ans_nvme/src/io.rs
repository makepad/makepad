//! Queued transfers: the DMA pages of every tag, and the block device that runs a transfer as a
//! row of tagged commands.
//!
//! [`Volume`] works over an [`IoPort`], one caller's way to the controller. The kernel's port
//! locks the controller only to submit and to take completions; the driver's own port
//! (`AnsNvme::volume`) is for a caller that has the controller to itself: the boot probe and the
//! fatal path. Neither allocates.
//!
//! A tag's pages belong to whoever claimed the tag. The controller writes them only while a
//! command of that tag is in flight, and a port claims the tag before it asks whether the
//! controller is online: a tag given up by a failed command is therefore never filled again
//! before the controller was reset and its DMA ended.

use alloc::sync::Arc;
use core::ops::Range;
use core::sync::atomic::{AtomicU32, Ordering};
use makepad_os_core::drv::{DmaAlloc, DmaMem};
use makepad_os_core::hal::HalError;
use makepad_os_core::nvme::{self, slots_of, Lanes, CQE_LEN, PAGE_SIZE, PRP_LIST_ENTRIES};
use makepad_os_core::store::{BlockDevice, STORE_BLOCK_SIZE};

use crate::apfs::{self, DataVolume};
use crate::regs::QUEUE_DEPTH;

/// I/O commands in flight at most, each with pages of its own. The hardware has 64 tags; the
/// pages behind them are what costs memory.
pub const SLOTS: usize = 24;
/// The pages of one tag: the largest transfer of one command.
pub const SLOT_BYTES: usize = 256 * 1024;
/// Tags one transfer holds at most, which leaves some for other callers.
pub const TRANSFER_SLOTS: usize = 16;
/// What a transfer moves before it gives its tags to callers that wait for one.
const ROUND_BYTES: usize = 4 * TRANSFER_SLOTS * SLOT_BYTES;
const _: () = assert!(SLOTS < QUEUE_DEPTH as usize && TRANSFER_SLOTS <= SLOTS);
const _: () = assert!(SLOT_BYTES / PAGE_SIZE <= PRP_LIST_ENTRIES);

/// A completion queue and the entry the driver takes next, which is all there is to know about
/// its progress: anyone may look whether something is there, one owner takes it.
pub(crate) struct Cq<B> {
    pub(crate) mem: B,
    /// Entry index above bit 0, the phase its completion will carry in bit 0.
    next: AtomicU32,
}

impl<B: DmaMem> Cq<B> {
    pub(crate) fn new(mem: B) -> Self {
        Self { mem, next: AtomicU32::new(1) }
    }

    pub(crate) fn next(&self) -> (usize, u16) {
        let next = self.next.load(Ordering::Acquire);
        ((next >> 1) as usize, (next & 1) as u16)
    }

    pub(crate) fn pending(&self) -> bool {
        let (entry, phase) = self.next();
        (self.mem.r32(entry * CQE_LEN + 12) >> 16) as u16 & 1 == phase
    }

    /// Returns the new head.
    pub(crate) fn advance(&self) -> u32 {
        let next = self.next.load(Ordering::Relaxed);
        let next = if next >> 1 == u32::from(QUEUE_DEPTH) - 1 { (next & 1) ^ 1 } else { next + 2 };
        self.next.store(next, Ordering::Release);
        next >> 1
    }

    /// Only while the controller is stopped.
    pub(crate) fn reset(&self) {
        for entry in 0..usize::from(QUEUE_DEPTH) {
            self.mem.write(entry * CQE_LEN, &[0; CQE_LEN]);
        }
        self.next.store(1, Ordering::Release);
    }
}

/// What callers use without the controller's lock.
pub struct Shared<B> {
    /// `SLOTS` runs of `SLOT_BYTES`.
    data: B,
    /// One PRP list page per tag, naming the second and later pages of its run. Written once.
    lists: B,
    pub(crate) cq: Arc<Cq<B>>,
}

impl<B: DmaMem> Shared<B> {
    pub(crate) fn alloc<A: DmaAlloc<Buf = B>>(dma: &mut A, cq: Arc<Cq<B>>) -> Result<Self, HalError> {
        let data = alloc_pages(dma, SLOTS * SLOT_BYTES)?;
        let lists = match alloc_pages(dma, SLOTS * PAGE_SIZE) {
            Ok(lists) => lists,
            Err(e) => {
                dma.free(data);
                return Err(e);
            }
        };
        for tag in 0..SLOTS {
            let mut list = [0; PAGE_SIZE];
            for (page, entry) in list.chunks_exact_mut(8).enumerate().take(SLOT_BYTES / PAGE_SIZE - 1) {
                entry.copy_from_slice(&(data.bus() + (tag * SLOT_BYTES + (page + 1) * PAGE_SIZE) as u64).to_le_bytes());
            }
            lists.write(tag * PAGE_SIZE, &list);
        }
        Ok(Self { data, lists, cq })
    }

    pub(crate) fn free<A: DmaAlloc<Buf = B>>(self, dma: &mut A) {
        dma.free(self.data);
        dma.free(self.lists);
    }

    /// PRP1 and PRP2 for the first `bytes` of a tag's pages.
    pub(crate) fn prps(&self, tag: usize, bytes: usize) -> (u64, u64) {
        let first = self.data.bus() + (tag * SLOT_BYTES) as u64;
        let second = match bytes.div_ceil(PAGE_SIZE) {
            0 | 1 => 0,
            2 => first + PAGE_SIZE as u64,
            _ => self.lists.bus() + (tag * PAGE_SIZE) as u64,
        };
        (first, second)
    }

    /// Only the owner of `tag` calls these, with no command of it in flight.
    fn fill(&self, tag: usize, src: &[u8]) {
        self.data.write(tag * SLOT_BYTES, src);
    }
    fn take(&self, tag: usize, dst: &mut [u8]) {
        self.data.read(tag * SLOT_BYTES, dst);
    }

    /// The controller posted an I/O completion nobody has taken. Only a hint: needs no lock.
    pub fn completion_pending(&self) -> bool {
        self.cq.pending()
    }
}

/// A buffer on a page boundary.
pub(crate) fn alloc_pages<A: DmaAlloc>(dma: &mut A, bytes: usize) -> Result<A::Buf, HalError> {
    let buf = dma.alloc(bytes, false)?;
    if buf.bus() % PAGE_SIZE as u64 != 0 {
        dma.free(buf);
        return Err(HalError::UnalignedAddress);
    }
    Ok(buf)
}

/// What a command may touch. Each partition is checked against its own window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Partition {
    /// The verified store partition; on a foreign disk the whole namespace, reads only.
    Store,
    Home,
    /// The dedicated installer's Data container, reads only.
    Installer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Read,
    Write,
    /// Of the partition's namespace. No blocks.
    Flush,
}

/// One command, or a whole transfer to be checked: `bytes` from 4 KiB block `block` of `part`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Io {
    pub part: Partition,
    pub op: Op,
    pub block: u64,
    pub bytes: usize,
}

/// One caller's way to the controller.
pub trait IoPort {
    type Buf: DmaMem;
    fn shared(&self) -> &Shared<Self::Buf>;
    /// Takes up to `want` free tags, one at least. The caller holds none.
    fn claim(&mut self, want: usize) -> u64;
    /// Gives tags back. None of them has a command in flight.
    fn release(&mut self, tags: u64);
    /// With the tags claimed: resets a controller that failed, checks the whole of `io` and
    /// returns the largest command.
    fn open(&mut self, io: Io) -> Result<usize, HalError>;
    /// Submits `io` under a claimed tag without one in flight. After an error it is not in flight.
    fn submit(&mut self, tag: usize, io: Io) -> Result<(), HalError>;
    /// Waits for the answer to the tag's command: whether it succeeded.
    fn wait(&mut self, tag: usize) -> bool;
}

enum Data<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

/// The caller's bytes `range` in commands of `step` bytes, `tags[lane]` carrying each.
struct Round<'a, 'b, P> {
    port: &'a mut P,
    io: Io,
    data: &'a mut Data<'b>,
    range: Range<usize>,
    step: usize,
    tags: [usize; TRANSFER_SLOTS],
}

impl<P> Round<'_, '_, P> {
    fn bytes(&self, index: usize) -> Range<usize> {
        let at = self.range.start + index * self.step;
        at..self.range.end.min(at + self.step)
    }
}

impl<P: IoPort> Lanes for Round<'_, '_, P> {
    fn send(&mut self, lane: usize, index: usize) -> Result<(), HalError> {
        let bytes = self.bytes(index);
        let io = Io { block: self.io.block + (bytes.start / STORE_BLOCK_SIZE) as u64, bytes: bytes.len(), ..self.io };
        if let Data::Write(src) = &*self.data {
            self.port.shared().fill(self.tags[lane], &src[bytes]);
        }
        self.port.submit(self.tags[lane], io)
    }

    fn finish(&mut self, lane: usize, index: usize, keep: bool) -> Result<(), HalError> {
        if !self.port.wait(self.tags[lane]) {
            return Err(HalError::Io);
        }
        let bytes = self.bytes(index);
        if let (true, Data::Read(dst)) = (keep, &mut *self.data) {
            self.port.shared().take(self.tags[lane], &mut dst[bytes]);
        }
        Ok(())
    }
}

/// One partition as a block device. A write that failed may have reached the disk in part, and
/// is never sent again.
pub struct Volume<P> {
    pub port: P,
    pub part: Partition,
    /// 4 KiB blocks of the partition.
    pub blocks: u64,
    pub writable: bool,
}

impl<P: IoPort> Volume<P> {
    /// Mounts the dedicated installer's Data volume for a boot-time read. It exposes no raw I/O
    /// and no writes.
    pub fn installer_data(mut self) -> Result<DataVolume<impl FnMut(u64, &mut [u8]) -> Result<(), HalError>>, apfs::Error> {
        if self.part != Partition::Installer || self.blocks == 0 {
            return Err(apfs::Error::NoStub);
        }
        DataVolume::mount(self.blocks, move |block, out: &mut [u8]| self.read_blocks(block, out))
    }

    fn transfer(&mut self, block: u64, mut data: Data<'_>) -> Result<(), HalError> {
        let (op, len) = match &data {
            Data::Read(dst) => (Op::Read, dst.len()),
            Data::Write(src) => (Op::Write, src.len()),
        };
        if len % STORE_BLOCK_SIZE != 0 {
            return Err(HalError::InvalidArg);
        }
        let io = Io { part: self.part, op, block, bytes: len };
        let mut at = 0;
        // Also once for an empty transfer, whose address is still checked.
        loop {
            let range = at..len.min(at + ROUND_BYTES);
            let claimed = self.port.claim(range.len().div_ceil(SLOT_BYTES).clamp(1, TRANSFER_SLOTS));
            let result = self.round(io, &mut data, range.clone(), claimed);
            self.port.release(claimed);
            result?;
            at = range.end;
            if at == len {
                return Ok(());
            }
        }
    }

    fn round(&mut self, io: Io, data: &mut Data<'_>, range: Range<usize>, claimed: u64) -> Result<(), HalError> {
        let step = self.port.open(io)?;
        let mut tags = [0; TRANSFER_SLOTS];
        let mut lanes = 0;
        for (lane, tag) in tags.iter_mut().zip(slots_of(claimed)) {
            *lane = tag;
            lanes += 1;
        }
        let commands = range.len().div_ceil(step);
        nvme::pipeline(&mut Round { port: &mut self.port, io, data, range, step, tags }, commands, lanes)
    }
}

impl<P: IoPort> BlockDevice for Volume<P> {
    fn block_count(&self) -> u64 {
        self.blocks
    }

    fn read_blocks(&mut self, start_block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        self.transfer(start_block, Data::Read(buf))
    }

    /// Inside the verified partition only; refused (`Unsupported`) on a disk that has none or
    /// under `WritePolicy::ReadOnly`.
    fn write_blocks(&mut self, start_block: u64, buf: &[u8]) -> Result<(), HalError> {
        if !self.writable {
            return Err(HalError::Unsupported);
        }
        self.transfer(start_block, Data::Write(buf))
    }

    /// Covers every write that was answered before the call.
    fn flush(&mut self) -> Result<(), HalError> {
        if !self.writable {
            return Ok(()); // nothing was ever written
        }
        let io = Io { part: self.part, op: Op::Flush, block: 0, bytes: 0 };
        let claimed = self.port.claim(1);
        let tag = claimed.trailing_zeros() as usize;
        let result = self.port.open(io).and_then(|_| self.port.submit(tag, io)).and_then(|()| {
            if self.port.wait(tag) { Ok(()) } else { Err(HalError::Io) }
        });
        self.port.release(claimed);
        result
    }
}
