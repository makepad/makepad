//! Clean-room AMD SDMA v4/v5/v6/v7 ring buffer manager and packet encoder.
//!
//! Reference: `os/docs/hw/amd/sdma-and-cp-pm4.md` (`amd.sdma-and-cp-pm4 r1`).

use makepad_os_core::drv::{Clock, Mmio};

use crate::mmu::AmdVmSpace;
use crate::pci::AmdGpuFamily;
use crate::regs::{sdma0, RegBases};
use crate::{wait_done, AmdError, GpuAlloc, GpuBuf};

/// SDMA packet opcodes (low byte of header dword).
pub mod op {
    pub const NOP: u32 = 0x00;
    pub const COPY: u32 = 0x01;
    pub const WRITE: u32 = 0x02;
    pub const FENCE: u32 = 0x05;
    pub const TRAP: u32 = 0x06;
    pub const POLL_REGMEM: u32 = 0x08;
    pub const CONST_FILL: u32 = 0x0B;

    /// Linear sub-opcode for `SDMA_OP_COPY` (bits `[15:8]`).
    pub const COPY_SUBOP_LINEAR: u32 = 0x00;
    /// Pitched linear rectangle sub-opcode for `SDMA_OP_COPY`.
    pub const COPY_SUBOP_LINEAR_SUB_WINDOW: u32 = 0x04;
    /// `log2(bytes per element)` in sub-window header bits `[31:29]`; copies use 4-byte elements.
    pub const COPY_ELEMENT_32: u32 = 2 << 29;
    /// 32-bit element fill size flag for `SDMA_OP_CONST_FILL` (bits `[31:30] = 2`).
    pub const CONST_FILL_SIZE_32: u32 = 2 << 30;
}

/// Default SDMA ring size in 32-bit dwords (`1024` dwords = 4 KiB).
pub const DEFAULT_SDMA_RING_DWORDS: usize = 1024;

/// Dwords in a linear sub-window copy packet.
const SUB_WINDOW_DWORDS: usize = 13;
/// Bytes per packet when a tightly packed rectangle is copied linearly. This stays within the
/// narrowest (22-bit) linear count field.
const LINEAR_CHUNK_BYTES: u64 = 2 << 20;

/// Copy of `rows` rows of `row_bytes` bytes between two pitched linear surfaces. Addresses,
/// pitches and `row_bytes` are multiples of 4.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Copy2d {
    pub dst_va: u64,
    pub src_va: u64,
    pub dst_pitch: u32,
    pub src_pitch: u32,
    pub row_bytes: u32,
    pub rows: u32,
}

impl Copy2d {
    /// Both surfaces are tightly packed, so one linear run touches exactly the rectangle.
    const fn is_linear(&self) -> bool {
        self.src_pitch == self.row_bytes && self.dst_pitch == self.row_bytes
    }

    /// Pitch field position differs between SDMA 4 and later engines.
    /// HARDWARE VERIFY: sub-window field widths on each SDMA IP version.
    const fn pitch_field(family: AmdGpuFamily) -> (u32, u32) {
        match family {
            AmdGpuFamily::Gfx9Vega => (13, 1 << 19),
            _ => (16, 1 << 16),
        }
    }

    /// Validate the rectangle and return the ring dwords its packets need.
    fn ring_words(&self, family: AmdGpuFamily) -> Result<usize, AmdError> {
        let unaligned = (self.dst_va | self.src_va) & 3 != 0
            || (self.dst_pitch | self.src_pitch | self.row_bytes) & 3 != 0;
        if unaligned || self.row_bytes == 0 || self.rows == 0
            || self.dst_pitch < self.row_bytes || self.src_pitch < self.row_bytes
        {
            return Err(AmdError::InvalidArg("SDMA 2D copy rectangle"));
        }
        if self.is_linear() {
            let bytes = u64::from(self.row_bytes) * u64::from(self.rows);
            return usize::try_from(bytes.div_ceil(LINEAR_CHUNK_BYTES) * 7)
                .map_err(|_| AmdError::InvalidArg("SDMA 2D copy size"));
        }
        let max_pitch = Self::pitch_field(family).1;
        if self.row_bytes / 4 > 1 << 14 || self.rows > 1 << 14
            || self.dst_pitch / 4 > max_pitch || self.src_pitch / 4 > max_pitch
        {
            return Err(AmdError::InvalidArg("SDMA sub-window field overflow"));
        }
        Ok(SUB_WINDOW_DWORDS)
    }
}

/// Managed SDMA0 hardware ring buffer with write-back RPTR, fence page, and BAR2 doorbell.
pub struct SdmaRing {
    pub ring: GpuBuf,
    pub wb: GpuBuf,
    pub ring_dwords: usize,
    /// Monotonic write pointer in **bytes** (matches SDMA v4/v5/v6 byte-addressed WPTR).
    pub wptr_bytes: u64,
    submitted_bytes: u64,
    pub doorbell_dw: u32,
    pub next_fence: u32,
    /// Next value [`Self::submit_copy_2d_async`] signals.
    next_timeline: u64,
}

impl SdmaRing {
    /// Stage DMA before publishing the context or enabling either ring.
    pub(crate) fn prepare(
        vm: &mut AmdVmSpace,
        alloc: &mut impl GpuAlloc,
        doorbell_dw: u32,
        ring_dwords: usize,
    ) -> Result<Self, AmdError> {
        if !ring_dwords.is_power_of_two() || ring_dwords < 64 {
            return Err(AmdError::InvalidArg("SDMA ring_dwords must be power-of-two >= 64"));
        }
        let (ring, wb) = vm.alloc_ring_buffers(alloc, ring_dwords)?;
        Ok(Self {
            ring,
            wb,
            ring_dwords,
            wptr_bytes: 0,
            submitted_bytes: 0,
            doorbell_dw,
            next_fence: 1,
            next_timeline: 1,
        })
    }

    pub(crate) fn enable(&self, mmio: &impl Mmio, bases: &RegBases) {
        let Self { ring, wb, doorbell_dw, ring_dwords, .. } = *self;
        // Program SDMA0 ring registers (halt ring -> configure -> enable).
        let base = bases.sdma0_seg0;
        let rb_size_log2 = ring_dwords.trailing_zeros();
        mmio.w32(RegBases::reg(base, sdma0::GFX_RB_CNTL_DW), 0);
        mmio.w32(RegBases::reg(base, sdma0::GFX_RB_RPTR_DW), 0);
        mmio.w32(RegBases::reg(base, sdma0::GFX_RB_RPTR_HI_DW), 0);
        mmio.w32(RegBases::reg(base, sdma0::GFX_RB_WPTR_DW), 0);
        mmio.w32(RegBases::reg(base, sdma0::GFX_RB_WPTR_HI_DW), 0);
        // Ring base is programmed shifted right by 8 bits (256-byte aligned).
        mmio.w32(RegBases::reg(base, sdma0::GFX_RB_BASE_DW), (ring.pa >> 8) as u32);
        mmio.w32(RegBases::reg(base, sdma0::GFX_RB_BASE_HI_DW), (ring.pa >> 40) as u32);
        // RPTR writeback at `wb.pa + 0`, fence word at `wb.pa + 64`.
        mmio.w32(RegBases::reg(base, sdma0::GFX_RB_RPTR_ADDR_LO_DW), wb.pa as u32);
        mmio.w32(RegBases::reg(base, sdma0::GFX_RB_RPTR_ADDR_HI_DW), (wb.pa >> 32) as u32);
        // Enable BAR2 doorbell routing.
        mmio.w32(
            RegBases::reg(base, sdma0::GFX_DOORBELL_OFFSET_DW),
            doorbell_dw << 2,
        );
        mmio.w32(
            RegBases::reg(base, sdma0::GFX_DOORBELL_DW),
            sdma0::DOORBELL_ENABLE | (doorbell_dw & 0x0FFF_FFFF),
        );
        // Enable ring with RPTR writeback.
        let cntl = sdma0::RB_ENABLE
            | ((rb_size_log2 & 0x3F) << sdma0::RB_SIZE_SHIFT)
            | sdma0::RPTR_WRITEBACK_ENABLE;
        mmio.w32(RegBases::reg(base, sdma0::GFX_RB_CNTL_DW), cntl);
    }

    /// Empty again, for an engine that was reset: what it had not finished counts as retired,
    /// without its timeline value.
    pub(crate) fn rewind(&mut self, alloc: &mut impl GpuAlloc) {
        (self.wptr_bytes, self.submitted_bytes) = (0, 0);
        alloc.write_u64(&self.wb, 0, 0);
        alloc.write_u32(&self.wb, 64, self.next_fence.wrapping_sub(1));
    }

    /// GPU VA of the 32-bit SDMA completion fence slot inside `wb`.
    #[inline]
    pub const fn fence_va(&self) -> u64 {
        self.wb.pa + 64
    }

    /// Current observed SDMA completion fence value.
    #[inline]
    pub fn completed_fence(&self, alloc: &impl GpuAlloc) -> u32 {
        alloc.read_u32(&self.wb, 64)
    }

    fn fence_retired(&self, alloc: &impl GpuAlloc) -> bool {
        self.completed_fence(alloc).wrapping_add(1).max(1) == self.next_fence
    }

    /// Staged packets also retain their DMA until submitted and fenced.
    pub fn is_idle(&self, alloc: &impl GpuAlloc) -> bool {
        self.submitted_bytes == self.wptr_bytes && self.fence_retired(alloc)
    }

    pub(crate) fn drained(&self, alloc: &impl GpuAlloc) -> bool {
        let mask = (self.ring_dwords * 4) as u64 - 1;
        self.fence_retired(alloc) && (alloc.read_u64(&self.wb, 0) & mask) == (self.submitted_bytes & mask)
    }

    /// Keep a dword free and reserve the completion fence before writing any packet.
    fn reserve(&self, alloc: &impl GpuAlloc, words: usize) -> Result<(), AmdError> {
        let rptr = alloc.read_u64(&self.wb, 0);
        let bytes = (self.ring_dwords * 4) as u64;
        let occupied = self.wptr_bytes.wrapping_sub(rptr) & (bytes - 1);
        let staged = self.wptr_bytes.wrapping_sub(self.submitted_bytes);
        if !self.fence_retired(alloc) || rptr & 3 != 0 || occupied < staged
            || occupied.saturating_add(((words + 4) * 4) as u64) >= bytes
        {
            return Err(AmdError::RingFull("SDMA ring busy"));
        }
        Ok(())
    }

    pub(crate) fn disable(&self, mmio: &impl Mmio, bases: &RegBases) -> bool {
        let db = RegBases::reg(bases.sdma0_seg0, sdma0::GFX_DOORBELL_DW);
        let ctl = RegBases::reg(bases.sdma0_seg0, sdma0::GFX_RB_CNTL_DW);
        mmio.w32(db, 0);
        mmio.w32(ctl, 0);
        mmio.r32(db) & sdma0::DOORBELL_ENABLE == 0
            && mmio.r32(ctl) & (sdma0::RB_ENABLE | sdma0::RPTR_WRITEBACK_ENABLE) == 0
    }

    fn emit_dword(&mut self, alloc: &mut impl GpuAlloc, word: u32) {
        let mask_bytes = (self.ring_dwords * 4) as u64 - 1;
        let off = (self.wptr_bytes & mask_bytes) as usize;
        alloc.write_u32(&self.ring, off, word);
        self.wptr_bytes = self.wptr_bytes.wrapping_add(4);
    }

    /// Push `SDMA_OP_NOP` (`1 + extra_dwords` dwords).
    pub fn push_nop(&mut self, alloc: &mut impl GpuAlloc, extra_dwords: u16) -> Result<(), AmdError> {
        if extra_dwords > 0x3FFF {
            return Err(AmdError::InvalidArg("SDMA NOP length"));
        }
        self.reserve(alloc, usize::from(extra_dwords) + 1)?;
        let hdr = op::NOP | (u32::from(extra_dwords & 0x3FFF) << 16);
        self.emit_dword(alloc, hdr);
        for _ in 0..extra_dwords {
            self.emit_dword(alloc, 0);
        }
        Ok(())
    }

    /// Push linear `SDMA_OP_COPY` (`dst_va <- src_va`, `byte_count` bytes, 7 dwords).
    pub fn push_copy_linear(
        &mut self,
        alloc: &mut impl GpuAlloc,
        dst_va: u64,
        src_va: u64,
        byte_count: u32,
    ) -> Result<(), AmdError> {
        if byte_count == 0 {
            return Err(AmdError::InvalidArg("SDMA copy byte_count must be > 0"));
        }
        self.reserve(alloc, 7)?;
        self.emit_dword(alloc, op::COPY | (op::COPY_SUBOP_LINEAR << 8));
        self.emit_dword(alloc, byte_count - 1);
        self.emit_dword(alloc, 0);
        self.emit_dword(alloc, src_va as u32);
        self.emit_dword(alloc, (src_va >> 32) as u32);
        self.emit_dword(alloc, dst_va as u32);
        self.emit_dword(alloc, (dst_va >> 32) as u32);
        Ok(())
    }

    /// Push a pitched 2D copy: a linear sub-window packet, or plain linear packets when both
    /// surfaces are tightly packed. Nothing is staged unless the whole copy fits.
    pub fn push_copy_linear_subwindow(
        &mut self,
        alloc: &mut impl GpuAlloc,
        family: AmdGpuFamily,
        copy: &Copy2d,
    ) -> Result<(), AmdError> {
        let words = copy.ring_words(family)?;
        self.reserve(alloc, words)?;
        if copy.is_linear() {
            let total = u64::from(copy.row_bytes) * u64::from(copy.rows);
            let mut done = 0;
            while done < total {
                let len = (total - done).min(LINEAR_CHUNK_BYTES);
                self.push_copy_linear(alloc, copy.dst_va + done, copy.src_va + done, len as u32)?;
                done += len;
            }
            return Ok(());
        }
        let shift = Copy2d::pitch_field(family).0;
        self.emit_dword(
            alloc,
            op::COPY | (op::COPY_SUBOP_LINEAR_SUB_WINDOW << 8) | op::COPY_ELEMENT_32,
        );
        for (va, pitch) in [(copy.src_va, copy.src_pitch / 4), (copy.dst_va, copy.dst_pitch / 4)] {
            let slice = (u64::from(pitch) * u64::from(copy.rows)).min(1 << 28);
            self.emit_dword(alloc, va as u32);
            self.emit_dword(alloc, (va >> 32) as u32);
            self.emit_dword(alloc, 0); // x, y
            self.emit_dword(alloc, (pitch - 1) << shift); // z = 0
            self.emit_dword(alloc, slice as u32 - 1);
        }
        self.emit_dword(alloc, (copy.row_bytes / 4 - 1) | ((copy.rows - 1) << 16));
        self.emit_dword(alloc, 0); // depth 1, linear
        Ok(())
    }

    /// Submit a 2D copy without waiting and return its timeline value. After the copy the
    /// engine writes that 64-bit value to `timeline_va` (8-byte aligned), if given, and raises
    /// a trap. The value is written low half first, so a reader never sees it early; test it
    /// with `>=`. Returns `RingFull` while the previous submission is still in flight.
    pub fn submit_copy_2d_async(
        &mut self,
        mmio: &impl Mmio,
        doorbell: &impl Mmio,
        bases: &RegBases,
        alloc: &mut impl GpuAlloc,
        family: AmdGpuFamily,
        copy: &Copy2d,
        timeline_va: Option<u64>,
    ) -> Result<u64, AmdError> {
        if timeline_va.is_some_and(|va| va & 7 != 0) {
            return Err(AmdError::InvalidArg("SDMA timeline must be 8-byte aligned"));
        }
        let words = copy.ring_words(family)? + if timeline_va.is_some() { 8 } else { 0 } + 2;
        self.reserve(alloc, words)?;
        let value = self.next_timeline;
        self.push_copy_linear_subwindow(alloc, family, copy)?;
        if let Some(va) = timeline_va {
            for (va, half) in [(va, value as u32), (va + 4, (value >> 32) as u32)] {
                self.emit_dword(alloc, op::FENCE);
                self.emit_dword(alloc, va as u32);
                self.emit_dword(alloc, (va >> 32) as u32);
                self.emit_dword(alloc, half);
            }
        }
        self.push_trap(alloc, value as u32)?;
        self.submit(mmio, doorbell, bases, alloc)?;
        self.next_timeline = value + 1;
        Ok(value)
    }

    /// Push 32-bit `SDMA_OP_CONST_FILL` filling `dst_va` for `byte_count` bytes (multiple of 4) with `value`.
    pub fn push_const_fill(
        &mut self,
        alloc: &mut impl GpuAlloc,
        dst_va: u64,
        value: u32,
        byte_count: u32,
    ) -> Result<(), AmdError> {
        if byte_count == 0 || (byte_count & 3) != 0 {
            return Err(AmdError::InvalidArg("SDMA const_fill byte_count must be non-zero multiple of 4"));
        }
        self.reserve(alloc, 5)?;
        self.emit_dword(alloc, op::CONST_FILL | op::CONST_FILL_SIZE_32);
        self.emit_dword(alloc, dst_va as u32);
        self.emit_dword(alloc, (dst_va >> 32) as u32);
        self.emit_dword(alloc, value);
        self.emit_dword(alloc, byte_count - 1);
        Ok(())
    }

    /// Push `SDMA_OP_TRAP` raising an interrupt handler event (2 dwords).
    pub fn push_trap(&mut self, alloc: &mut impl GpuAlloc, ctx_id: u32) -> Result<(), AmdError> {
        self.reserve(alloc, 2)?;
        self.emit_dword(alloc, op::TRAP);
        self.emit_dword(alloc, ctx_id);
        Ok(())
    }

    /// Commit staged packets with their reserved fence. Every doorbell has a tracked completion.
    pub fn submit(
        &mut self,
        mmio: &impl Mmio,
        doorbell: &impl Mmio,
        bases: &RegBases,
        alloc: &mut impl GpuAlloc,
    ) -> Result<u32, AmdError> {
        self.reserve(alloc, 0)?;
        let seq = self.next_fence;
        let fence_va = self.fence_va();
        self.emit_dword(alloc, op::FENCE);
        self.emit_dword(alloc, fence_va as u32);
        self.emit_dword(alloc, (fence_va >> 32) as u32);
        self.emit_dword(alloc, seq);
        self.next_fence = seq.wrapping_add(1).max(1);
        self.submitted_bytes = self.wptr_bytes;
        let base = bases.sdma0_seg0;
        mmio.w32(RegBases::reg(base, sdma0::GFX_RB_WPTR_DW), self.wptr_bytes as u32);
        mmio.w32(RegBases::reg(base, sdma0::GFX_RB_WPTR_HI_DW), (self.wptr_bytes >> 32) as u32);
        // 64-bit doorbell store on BAR2 notifies SDMA immediately.
        doorbell.w64(self.doorbell_dw * 4, self.wptr_bytes);
        Ok(seq)
    }

    /// Poll until the SDMA completion fence reaches `seq` or `timeout_ns` expires.
    pub fn wait_fence(
        &self,
        clock: &impl Clock,
        alloc: &impl GpuAlloc,
        seq: u32,
        timeout_ns: u64,
    ) -> Result<(), AmdError> {
        let ok = wait_done(clock, timeout_ns, || {
            self.completed_fence(alloc).wrapping_sub(seq) < 0x8000_0000
        });
        if !ok {
            return Err(AmdError::Timeout("SDMA fence"));
        }
        Ok(())
    }

    /// Submit a `NOP + FENCE` probe and verify SDMA writes the expected sequence number.
    pub fn probe_fence(
        &mut self,
        mmio: &impl Mmio,
        doorbell: &impl Mmio,
        clock: &impl Clock,
        bases: &RegBases,
        alloc: &mut impl GpuAlloc,
    ) -> Result<u32, AmdError> {
        self.push_nop(alloc, 0)?;
        let seq = self.submit(mmio, doorbell, bases, alloc)?;
        self.wait_fence(clock, alloc, seq, 50_000_000)?;
        let obs = self.completed_fence(alloc);
        if obs != seq {
            return Err(AmdError::FenceMismatch {
                expected: u64::from(seq),
                observed: u64::from(obs),
            });
        }
        Ok(seq)
    }

    /// Copy `byte_count` bytes from `src_va` to `dst_va` on SDMA0 and wait for fence completion.
    pub fn copy_linear(
        &mut self,
        mmio: &impl Mmio,
        doorbell: &impl Mmio,
        clock: &impl Clock,
        bases: &RegBases,
        alloc: &mut impl GpuAlloc,
        dst_va: u64,
        src_va: u64,
        byte_count: u32,
    ) -> Result<(), AmdError> {
        self.push_copy_linear(alloc, dst_va, src_va, byte_count)?;
        let seq = self.submit(mmio, doorbell, bases, alloc)?;
        self.wait_fence(clock, alloc, seq, 100_000_000)
    }

    /// Fill `byte_count` bytes at `dst_va` with 32-bit `value` on SDMA0 and wait for completion.
    pub fn const_fill(
        &mut self,
        mmio: &impl Mmio,
        doorbell: &impl Mmio,
        clock: &impl Clock,
        bases: &RegBases,
        alloc: &mut impl GpuAlloc,
        dst_va: u64,
        value: u32,
        byte_count: u32,
    ) -> Result<(), AmdError> {
        self.push_const_fill(alloc, dst_va, value, byte_count)?;
        let seq = self.submit(mmio, doorbell, bases, alloc)?;
        self.wait_fence(clock, alloc, seq, 100_000_000)
    }

    /// Free DMA ring and writeback buffers.
    pub(crate) fn free(&mut self, alloc: &mut impl GpuAlloc) {
        alloc.free_gpu(self.ring);
        alloc.free_gpu(self.wb);
    }
}
