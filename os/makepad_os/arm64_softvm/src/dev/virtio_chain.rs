//! Moving bytes through descriptor chains, and the per-service accounting.
//!
//! [`ChainReader`] and [`ChainWriter`] see a chain's readable and writable
//! buffers as one byte stream each. [`ChainPoll`] bounds one service: it
//! admits a chain only while fewer than its chain allowance completed and at
//! least [`chain_cost`]`(0)` budget units are left, and charges each chain
//! (and each step of work done for a chain still in flight) at once, so a
//! budget below one chain's fixed cost pops, probes and charges nothing. A
//! device starts a chain only when the chain's whole cost (or the next step
//! and the completion it reserves) fits what is left, so a service never
//! spends more than its budget.
//!
//! `prepare_writes` and `Virtqueue::prepare_used_write` promote the guest
//! pages a reply will store to and queue the code invalidations of any page
//! the CPU executes from; `write_prepared` and `Virtqueue::push_used_prepared`
//! then store into those pages without allocating, so a reply that follows a
//! change of device state cannot fail to land.
use super::virtio_mmio::{chain_cost, DescChain, QueueError, Virtqueue};
use crate::GuestRam;

/// One buffer of a descriptor chain, already checked to lie inside RAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub gpa: u64,
    pub len: u32,
}

pub(super) fn segments_len(segments: &[Segment]) -> u64 {
    segments.iter().map(|s| u64::from(s.len)).fold(0u64, u64::saturating_add)
}

/// `[gpa, gpa + len)` as an offset into RAM, checked to lie inside it. Pages
/// and the offsets in them count from `ram.base()`, which need not be page
/// aligned (as `GuestRam`'s own stores do).
fn ram_offset(ram: &GuestRam, gpa: u64, len: usize) -> Result<u64, QueueError> {
    if !ram.contains_range(gpa, len) {
        return Err(QueueError::Mem);
    }
    Ok(gpa - ram.base())
}

/// Promotes every guest page of `[gpa, gpa + len)` for a device store.
pub(super) fn prepare_range(ram: &mut GuestRam, gpa: u64, len: u64) -> Result<(), QueueError> {
    let mut rel = ram_offset(ram, gpa, usize::try_from(len).map_err(|_| QueueError::Mem)?)?;
    let end = rel + len;
    while rel < end {
        let off = (rel & 4095) as usize;
        let n = (end - rel).min(4096 - off as u64);
        ram.try_write_page_range_mut((rel >> 12) as usize, off, n as usize)?;
        rel += n;
    }
    Ok(())
}

/// Stores `data` at `gpa` into pages [`prepare_range`] already promoted: no
/// page is allocated and no code invalidation queued (the preflight did both).
pub(super) fn store_prepared(ram: &mut GuestRam, gpa: u64, data: &[u8]) -> Result<(), QueueError> {
    let start = ram_offset(ram, gpa, data.len())?;
    let mut done = 0;
    while done < data.len() {
        let rel = start + done as u64;
        let off = (rel & 4095) as usize;
        let n = (data.len() - done).min(4096 - off);
        let page = ram.try_write_page_range_mut((rel >> 12) as usize, 0, 0)?;
        page[off..off + n].copy_from_slice(&data[done..done + n]);
        done += n;
    }
    Ok(())
}

/// Reads a chain's readable buffers as one byte stream.
pub struct ChainReader<'a> {
    segments: &'a [Segment],
    seg: usize,
    offset: u32,
    bytes_read: u64,
}

impl<'a> ChainReader<'a> {
    pub fn new(segments: &'a [Segment]) -> Self {
        Self { segments, seg: 0, offset: 0, bytes_read: 0 }
    }

    pub fn remaining(&self) -> u64 {
        segments_len(self.segments.get(self.seg..).unwrap_or(&[])).saturating_sub(u64::from(self.offset))
    }

    pub fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    /// Skips `n` bytes without reading them (not counted in `bytes_read`).
    pub fn advance(&mut self, mut n: u64) {
        while n > 0 {
            let Some(segment) = self.segments.get(self.seg) else { break };
            let take = u64::from(segment.len.saturating_sub(self.offset)).min(n);
            if take == 0 {
                (self.seg, self.offset) = (self.seg + 1, 0);
                continue;
            }
            self.offset += take as u32;
            n -= take;
        }
    }

    /// Fills `buf` from the chain; the bytes read (fewer only at the chain's end).
    pub fn read(&mut self, ram: &GuestRam, buf: &mut [u8]) -> Result<usize, QueueError> {
        let mut done = 0;
        while done < buf.len() {
            let Some(segment) = self.segments.get(self.seg) else { break };
            let left = segment.len.saturating_sub(self.offset) as usize;
            if left == 0 {
                (self.seg, self.offset) = (self.seg + 1, 0);
                continue;
            }
            let take = left.min(buf.len() - done);
            ram.read_bytes(segment.gpa + u64::from(self.offset), &mut buf[done..done + take])?;
            self.offset += take as u32;
            self.bytes_read += take as u64;
            done += take;
        }
        Ok(done)
    }
}

/// Writes a chain's writable buffers as one byte stream. `write` stores
/// through `GuestRam::write_bytes`, so DMA into code pages queues their
/// invalidation; `write_prepared` relies on `prepare_writes` having done so.
pub struct ChainWriter<'a> {
    segments: &'a [Segment],
    seg: usize,
    offset: u32,
    bytes_written: u64,
}

impl<'a> ChainWriter<'a> {
    pub fn new(segments: &'a [Segment]) -> Self {
        Self { segments, seg: 0, offset: 0, bytes_written: 0 }
    }

    pub fn remaining(&self) -> u64 {
        segments_len(self.segments.get(self.seg..).unwrap_or(&[])).saturating_sub(u64::from(self.offset))
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// What `push_used` reports as written.
    pub fn written(&self) -> u32 {
        u32::try_from(self.bytes_written).unwrap_or(u32::MAX)
    }

    /// Promotes the guest pages of the next `len` writable bytes (fewer when
    /// the chain ends first), so writing them allocates no page.
    pub fn prepare_writes(&self, ram: &mut GuestRam, len: u64) -> Result<(), QueueError> {
        let (mut left, mut seg, mut offset) = (len, self.seg, self.offset);
        while left > 0 {
            let Some(segment) = self.segments.get(seg) else { break };
            let n = u64::from(segment.len.saturating_sub(offset)).min(left);
            prepare_range(ram, segment.gpa + u64::from(offset), n)?;
            (left, seg, offset) = (left - n, seg + 1, 0);
        }
        Ok(())
    }

    /// Writes `data` into the chain; the bytes written (fewer only when the chain is full).
    pub fn write(&mut self, ram: &mut GuestRam, data: &[u8]) -> Result<usize, QueueError> {
        self.write_with(ram, data, false)
    }

    /// [`Self::write`] into bytes [`Self::prepare_writes`] covered: allocates nothing.
    pub fn write_prepared(&mut self, ram: &mut GuestRam, data: &[u8]) -> Result<usize, QueueError> {
        self.write_with(ram, data, true)
    }

    fn write_with(&mut self, ram: &mut GuestRam, data: &[u8], prepared: bool) -> Result<usize, QueueError> {
        let mut done = 0;
        while done < data.len() {
            let Some(segment) = self.segments.get(self.seg) else { break };
            let left = segment.len.saturating_sub(self.offset) as usize;
            if left == 0 {
                (self.seg, self.offset) = (self.seg + 1, 0);
                continue;
            }
            let take = left.min(data.len() - done);
            let (gpa, part) = (segment.gpa + u64::from(self.offset), &data[done..done + take]);
            if prepared {
                store_prepared(ram, gpa, part)?;
            } else {
                ram.write_bytes(gpa, part)?;
            }
            self.offset += take as u32;
            self.bytes_written += take as u64;
            done += take;
        }
        Ok(done)
    }
}

/// What one `VirtioDevice::process` did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessOutcome {
    /// A chain went back to the driver.
    pub used: bool,
    /// A returned chain's queue wants an interrupt (`VRING_AVAIL_F_NO_INTERRUPT` clear).
    pub raise_irq: bool,
    /// Budget units spent: `chain_cost(bytes)` per chain plus steps of work.
    pub cost: u64,
    /// The chain allowance or the budget stopped a queue that still had
    /// chains, or a request stays in flight for the next service.
    pub more_work: bool,
}

/// Counts chains across a device's queues for one service and charges them,
/// within the chains and budget the caller has left for the whole bus.
pub struct ChainPoll {
    pub out: ProcessOutcome,
    chains: usize,
    max_chains: usize,
    budget_left: u64,
}

impl ChainPoll {
    pub fn new(max_chains: usize, budget: u64) -> Self {
        Self { out: ProcessOutcome::default(), chains: 0, max_chains, budget_left: budget }
    }

    /// Chains completed so far.
    pub fn chains(&self) -> usize {
        self.chains
    }

    /// Budget units this service may still spend.
    pub fn budget_left(&self) -> u64 {
        self.budget_left
    }

    /// Another chain may start (or one in flight take its next step).
    pub fn has_room(&self) -> bool {
        self.chains < self.max_chains && self.budget_left >= chain_cost(0)
    }

    /// The next chain of `queue`, unless the chain allowance or the budget
    /// is spent; then `more_work` records that the queue still has chains
    /// (probed in RAM only while the budget covers that probe, else assumed
    /// from a ready queue).
    pub fn next(&mut self, queue: &mut Virtqueue, ram: &GuestRam) -> Result<Option<DescChain>, QueueError> {
        if !self.has_room() {
            if self.budget_left >= chain_cost(0) {
                self.out.more_work |= queue.has_available(ram)?;
            } else {
                self.out.more_work |= queue.ready;
            }
            return Ok(None);
        }
        queue.pop(ram)
    }

    /// Whether a chain that moves `bytes` in all can still complete in this service.
    pub fn affords(&self, bytes: u64) -> bool {
        chain_cost(bytes) <= self.budget_left
    }

    /// Charges `units` of work done for a chain still in flight. A device
    /// only charges what it checked fits (see the module docs).
    pub fn charge(&mut self, units: u64) {
        debug_assert!(units <= self.budget_left, "charge {units} past the budget left {}", self.budget_left);
        self.out.cost = self.out.cost.saturating_add(units);
        self.budget_left = self.budget_left.saturating_sub(units);
    }

    /// A chain stays in flight: the device wants another service.
    pub fn defer(&mut self) {
        self.out.more_work = true;
    }

    /// Returns a served chain to the driver and charges `chain_cost(bytes)`.
    pub fn complete(&mut self, queue: &mut Virtqueue, ram: &mut GuestRam, head: u16, written: u32, bytes: u64) -> Result<(), QueueError> {
        let irq = queue.push_used(ram, head, written)?;
        self.completed(irq, bytes);
        Ok(())
    }

    /// [`Self::complete`] after `Virtqueue::prepare_used_write`: allocates nothing.
    pub fn complete_prepared(&mut self, queue: &mut Virtqueue, ram: &mut GuestRam, head: u16, written: u32, bytes: u64) -> Result<(), QueueError> {
        let irq = queue.push_used_prepared(ram, head, written)?;
        self.completed(irq, bytes);
        Ok(())
    }

    fn completed(&mut self, irq: bool, bytes: u64) {
        self.chains += 1;
        self.out.used = true;
        self.out.raise_irq |= irq;
        self.charge(chain_cost(bytes));
    }
}
