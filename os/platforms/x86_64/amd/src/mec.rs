//! Async compute on the MEC: two hardware queues (HQDs) on MEC1 pipe 0, beside CP GFX RB0.
//!
//! The high queue carries latency-bound and interactive compute, the low queue background and
//! guest compute. While graphics or latency-bound compute is active, low-queue dispatches leave
//! about a quarter to a third of each shader array's CUs free.
//!
//! Every HQD register offset and field used here is unverified on live hardware (see
//! [`crate::regs::mec`]), so the queues come up on the first async submission, never at device
//! init. A failed bring-up leaves graphics untouched.

use makepad_os_core::drv::{Clock, Mmio};

use crate::discovery::GcInfo;
use crate::mmu::AmdVmSpace;
use crate::pci::AmdGpuFamily;
use crate::pm4::Pm4Buf;
use crate::regs::{cp, mec, RegBases};
use crate::{wait_done, AmdError, GpuAlloc, GpuBuf};

/// Ring size in dwords (16 KiB).
pub const MEC_RING_DWORDS: usize = 4096;
/// How long after graphics or latency-bound compute the low queue stays throttled.
pub const CU_RESERVE_HOLD_NS: u64 = 100_000_000;
/// Every CU of every shader array.
pub const FULL_CU_MASK: [u32; 4] = [u32::MAX; 4];

const RELEASE_MEM_DWORDS: usize = 8;
const FENCE_OFFSET: usize = 64;

/// The two async compute queues.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MecPriority {
    High,
    Low,
}

impl MecPriority {
    /// HQD index on MEC1 pipe 0.
    pub const fn queue(self) -> u8 {
        match self {
            Self::High => 0,
            Self::Low => 1,
        }
    }

    /// BAR2 doorbell DWORD offset. Each doorbell is 64 bits wide.
    pub const fn doorbell_dw(self, first_mec_doorbell_dw: u32) -> u32 {
        first_mec_doorbell_dw + self.queue() as u32 * 2
    }

    const fn queue_priority(self) -> u32 {
        match self {
            Self::High => 2,
            Self::Low => 0,
        }
    }
}

/// `COMPUTE_STATIC_THREAD_MGMT_SE0..3` with CUs reserved for graphics and latency-bound compute.
///
/// RDNA schedules CUs in pairs (WGPs), so it reserves whole pairs: at least a quarter of an
/// array, and no more than a third unless the pair granularity forces it. Without the discovery
/// topology, two CUs in every eight are reserved.
///
/// HARDWARE VERIFY: the SH0/SH1 halves of each register, and which bits map to harvested CUs.
pub fn reserved_cu_mask(gc: Option<&GcInfo>, family: AmdGpuFamily) -> [u32; 4] {
    let per_unit = if family.is_rdna() { 2 } else { 1 };
    let units = gc.map_or(0, |gc| gc.num_cu_per_sh.min(16) / per_unit);
    if units < 2 {
        return [0x3F3F_3F3F; 4];
    }
    let reserved = units.div_ceil(4).min(units - 1);
    let array = (1u32 << ((units - reserved) * per_unit)) - 1;
    [array | (array << 16); 4]
}

/// One MEC hardware queue: ring, write-back page, doorbell and fence timeline.
pub struct MecQueue {
    pub priority: MecPriority,
    pub ring: GpuBuf,
    /// Read pointer at `0`, 64-bit completion fence at `64`.
    pub wb: GpuBuf,
    pub ring_dwords: usize,
    /// Monotonic write pointer in dwords.
    pub wptr_dwords: u64,
    pub doorbell_dw: u32,
    pub next_fence: u64,
}

impl MecQueue {
    pub(crate) fn prepare(
        vm: &mut AmdVmSpace,
        alloc: &mut impl GpuAlloc,
        priority: MecPriority,
        first_mec_doorbell_dw: u32,
    ) -> Result<Self, AmdError> {
        let (ring, wb) = vm.alloc_ring_buffers(alloc, MEC_RING_DWORDS)?;
        Ok(Self {
            priority,
            ring,
            wb,
            ring_dwords: MEC_RING_DWORDS,
            wptr_dwords: 0,
            doorbell_dw: priority.doorbell_dw(first_mec_doorbell_dw),
            next_fence: 1,
        })
    }

    fn select(&self, mmio: &impl Mmio, bases: &RegBases) {
        mmio.w32(RegBases::reg(bases.gc_seg0, mec::GRBM_GFX_CNTL_DW), mec::select(1, 0, self.priority.queue()));
    }

    fn deselect(mmio: &impl Mmio, bases: &RegBases) {
        mmio.w32(RegBases::reg(bases.gc_seg0, mec::GRBM_GFX_CNTL_DW), 0);
    }

    /// Program and activate the HQD. `false` when the queue did not report active.
    pub(crate) fn enable(&self, mmio: &impl Mmio, bases: &RegBases, vmid: u8) -> bool {
        let reg = |dw| RegBases::reg(bases.gc_seg0, dw);
        self.select(mmio, bases);
        mmio.w32(reg(mec::CP_HQD_ACTIVE_DW), 0);
        mmio.w32(reg(mec::CP_HQD_VMID_DW), u32::from(vmid));
        mmio.w32(reg(mec::CP_HQD_PQ_BASE_DW), (self.ring.pa >> 8) as u32);
        mmio.w32(reg(mec::CP_HQD_PQ_BASE_HI_DW), (self.ring.pa >> 40) as u32);
        mmio.w32(reg(mec::CP_HQD_PQ_CONTROL_DW), self.ring_dwords.trailing_zeros() - 1);
        mmio.w32(reg(mec::CP_HQD_PQ_RPTR_DW), 0);
        mmio.w32(reg(mec::CP_HQD_PQ_RPTR_REPORT_ADDR_DW), self.wb.pa as u32);
        mmio.w32(reg(mec::CP_HQD_PQ_RPTR_REPORT_ADDR_HI_DW), (self.wb.pa >> 32) as u32);
        mmio.w32(reg(mec::CP_HQD_PQ_WPTR_LO_DW), 0);
        mmio.w32(reg(mec::CP_HQD_PQ_WPTR_HI_DW), 0);
        mmio.w32(
            reg(mec::CP_HQD_PQ_DOORBELL_CONTROL_DW),
            mec::DOORBELL_EN | (self.doorbell_dw << cp::DOORBELL_OFFSET_SHIFT),
        );
        mmio.w32(reg(mec::CP_HQD_PIPE_PRIORITY_DW), self.priority.queue_priority());
        mmio.w32(reg(mec::CP_HQD_QUEUE_PRIORITY_DW), self.priority.queue_priority());
        mmio.w32(reg(mec::CP_HQD_ACTIVE_DW), 1);
        let active = mmio.r32(reg(mec::CP_HQD_ACTIVE_DW)) == 1;
        Self::deselect(mmio, bases);
        active
    }

    /// `true` once the HQD reports inactive with its doorbell off.
    pub(crate) fn disable(&self, mmio: &impl Mmio, bases: &RegBases) -> bool {
        let reg = |dw| RegBases::reg(bases.gc_seg0, dw);
        self.select(mmio, bases);
        mmio.w32(reg(mec::CP_HQD_PQ_DOORBELL_CONTROL_DW), 0);
        mmio.w32(reg(mec::CP_HQD_ACTIVE_DW), 0);
        let off = mmio.r32(reg(mec::CP_HQD_ACTIVE_DW)) == 0
            && mmio.r32(reg(mec::CP_HQD_PQ_DOORBELL_CONTROL_DW)) == 0;
        Self::deselect(mmio, bases);
        off
    }

    /// Empty again, for a MEC that was reset: what it had not finished counts as retired.
    fn rewind(&mut self, alloc: &mut impl GpuAlloc) {
        self.wptr_dwords = 0;
        alloc.write_u64(&self.wb, 0, 0);
        alloc.write_u64(&self.wb, FENCE_OFFSET, self.next_fence.wrapping_sub(1));
    }

    pub fn completed_fence(&self, alloc: &impl GpuAlloc) -> u64 {
        alloc.read_u64(&self.wb, FENCE_OFFSET)
    }

    pub fn is_done(&self, alloc: &impl GpuAlloc, seq: u64) -> bool {
        self.completed_fence(alloc).wrapping_sub(seq) < (1u64 << 63)
    }

    /// Every submission retired and the engine finished fetching the ring.
    pub fn is_idle(&self, alloc: &impl GpuAlloc) -> bool {
        let mask = (self.ring_dwords - 1) as u32;
        self.completed_fence(alloc).wrapping_add(1).max(1) == self.next_fence
            && alloc.read_u32(&self.wb, 0) & mask == self.wptr_dwords as u32 & mask
    }

    /// Append `pkts` and a fence, then ring the doorbell. Never waits for earlier work:
    /// a full ring is [`AmdError::RingFull`] and the caller keeps its packets.
    pub(crate) fn submit(
        &mut self,
        doorbell: &impl Mmio,
        alloc: &mut impl GpuAlloc,
        pkts: &[u32],
    ) -> Result<u64, AmdError> {
        let mask = (self.ring_dwords - 1) as u32;
        let used = (self.wptr_dwords as u32).wrapping_sub(alloc.read_u32(&self.wb, 0)) & mask;
        if pkts.len() + RELEASE_MEM_DWORDS > (mask - used) as usize {
            return Err(AmdError::RingFull("MEC ring is full"));
        }
        let seq = self.next_fence;
        self.next_fence = self.next_fence.wrapping_add(1).max(1);
        let mut tail = Pm4Buf::with_capacity(RELEASE_MEM_DWORDS);
        tail.release_mem_fence(self.wb.pa + FENCE_OFFSET as u64, seq, true);
        for &word in pkts.iter().chain(tail.as_slice()) {
            let slot = self.wptr_dwords as usize & (self.ring_dwords - 1);
            alloc.write_u32(&self.ring, slot * 4, word);
            self.wptr_dwords = self.wptr_dwords.wrapping_add(1);
        }
        doorbell.w64(self.doorbell_dw * 4, self.wptr_dwords);
        Ok(seq)
    }

    pub(crate) fn wait_fence(
        &self,
        clock: &impl Clock,
        alloc: &impl GpuAlloc,
        seq: u64,
        timeout_ns: u64,
    ) -> Result<(), AmdError> {
        if !wait_done(clock, timeout_ns, || self.is_done(alloc, seq)) {
            return Err(AmdError::Timeout("MEC fence"));
        }
        Ok(())
    }
}

/// Both queues and the newest latency-bound submission.
pub struct MecEngine {
    pub high: MecQueue,
    pub low: MecQueue,
    pub(crate) realtime_seq: u64,
}

impl MecEngine {
    pub fn queue(&self, priority: MecPriority) -> &MecQueue {
        match priority {
            MecPriority::High => &self.high,
            MecPriority::Low => &self.low,
        }
    }

    pub(crate) fn queue_mut(&mut self, priority: MecPriority) -> &mut MecQueue {
        match priority {
            MecPriority::High => &mut self.high,
            MecPriority::Low => &mut self.low,
        }
    }

    pub fn is_idle(&self, alloc: &impl GpuAlloc) -> bool {
        self.high.is_idle(alloc) && self.low.is_idle(alloc)
    }

    pub(crate) fn rewind(&mut self, alloc: &mut impl GpuAlloc) {
        self.high.rewind(alloc);
        self.low.rewind(alloc);
        self.realtime_seq = 0;
    }

    pub(crate) fn realtime_pending(&self, alloc: &impl GpuAlloc) -> bool {
        self.realtime_seq != 0 && !self.high.is_done(alloc, self.realtime_seq)
    }
}

/// Bring-up state of the MEC queues.
pub(crate) enum MecState {
    Off,
    Ready(MecEngine),
    /// Bring-up failed and the hardware released its buffers.
    Failed,
    /// An HQD would not stop: its DMA stays pinned.
    Wedged,
}
