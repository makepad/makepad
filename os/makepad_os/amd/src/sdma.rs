//! Clean-room AMD SDMA v4/v5/v6/v7 ring buffer manager and packet encoder.
//!
//! Reference: `os/makepad_os/docs/hw/amd/sdma-and-cp-pm4.md` (`amd.sdma-and-cp-pm4 r1`).

use makepad_os_core::drv::{Clock, Mmio};

use crate::mmu::{AmdVmSpace, VmFlags, PAGE_SIZE};
use crate::regs::{sdma0, RegBases};
use crate::{poll, AmdError, GpuAlloc, GpuBuf};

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
    /// 32-bit element fill size flag for `SDMA_OP_CONST_FILL` (bits `[31:30] = 2`).
    pub const CONST_FILL_SIZE_32: u32 = 2 << 30;
}

/// Default SDMA ring size in 32-bit dwords (`1024` dwords = 4 KiB).
pub const DEFAULT_SDMA_RING_DWORDS: usize = 1024;

/// Managed SDMA0 hardware ring buffer with write-back RPTR, fence page, and BAR2 doorbell.
pub struct SdmaRing {
    pub ring: GpuBuf,
    pub wb: GpuBuf,
    pub ring_dwords: usize,
    /// Monotonic write pointer in **bytes** (matches SDMA v4/v5/v6 byte-addressed WPTR).
    pub wptr_bytes: u64,
    pub doorbell_dw: u32,
    pub next_fence: u32,
}

impl SdmaRing {
    /// Allocate and initialize the SDMA0 ring, map its DMA pages into `vm`, and program `SDMA0_GFX_RB_*`.
    pub fn init(
        mmio: &impl Mmio,
        bases: &RegBases,
        vm: &mut AmdVmSpace,
        alloc: &mut impl GpuAlloc,
        doorbell_dw: u32,
        ring_dwords: usize,
    ) -> Result<Self, AmdError> {
        if !ring_dwords.is_power_of_two() || ring_dwords < 64 {
            return Err(AmdError::InvalidArg("SDMA ring_dwords must be power-of-two >= 64"));
        }
        let ring_bytes = (ring_dwords * 4).max(PAGE_SIZE);
        let ring = alloc.alloc_gpu(ring_bytes, PAGE_SIZE).ok_or(AmdError::OutOfMemory)?;
        let wb = match alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE) {
            Some(b) => b,
            None => {
                alloc.free_gpu(ring);
                return Err(AmdError::OutOfMemory);
            }
        };

        vm.map_buf_identity(alloc, &ring, VmFlags::DMA_RO)?;
        vm.map_buf_identity(alloc, &wb, VmFlags::DMA_RW)?;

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

        Ok(Self {
            ring,
            wb,
            ring_dwords,
            wptr_bytes: 0,
            doorbell_dw,
            next_fence: 1,
        })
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

    fn emit_dword(&mut self, alloc: &mut impl GpuAlloc, word: u32) {
        let mask_bytes = (self.ring_dwords * 4) as u64 - 1;
        let off = (self.wptr_bytes & mask_bytes) as usize;
        alloc.write_u32(&self.ring, off, word);
        self.wptr_bytes = self.wptr_bytes.wrapping_add(4);
    }

    /// Push `SDMA_OP_NOP` (`1 + extra_dwords` dwords).
    pub fn push_nop(&mut self, alloc: &mut impl GpuAlloc, extra_dwords: u16) {
        let hdr = op::NOP | (u32::from(extra_dwords & 0x3FFF) << 16);
        self.emit_dword(alloc, hdr);
        for _ in 0..extra_dwords {
            self.emit_dword(alloc, 0);
        }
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
        self.emit_dword(alloc, op::COPY | (op::COPY_SUBOP_LINEAR << 8));
        self.emit_dword(alloc, byte_count - 1);
        self.emit_dword(alloc, 0);
        self.emit_dword(alloc, src_va as u32);
        self.emit_dword(alloc, (src_va >> 32) as u32);
        self.emit_dword(alloc, dst_va as u32);
        self.emit_dword(alloc, (dst_va >> 32) as u32);
        Ok(())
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
        self.emit_dword(alloc, op::CONST_FILL | op::CONST_FILL_SIZE_32);
        self.emit_dword(alloc, dst_va as u32);
        self.emit_dword(alloc, (dst_va >> 32) as u32);
        self.emit_dword(alloc, value);
        self.emit_dword(alloc, byte_count - 1);
        Ok(())
    }

    /// Push `SDMA_OP_FENCE` writing `seq` to `fence_va` (4 dwords).
    pub fn push_fence(&mut self, alloc: &mut impl GpuAlloc, fence_va: u64, seq: u32) {
        self.emit_dword(alloc, op::FENCE);
        self.emit_dword(alloc, fence_va as u32);
        self.emit_dword(alloc, (fence_va >> 32) as u32);
        self.emit_dword(alloc, seq);
    }

    /// Push `SDMA_OP_TRAP` raising an interrupt handler event (2 dwords).
    pub fn push_trap(&mut self, alloc: &mut impl GpuAlloc, ctx_id: u32) {
        self.emit_dword(alloc, op::TRAP);
        self.emit_dword(alloc, ctx_id);
    }

    /// Publish `wptr_bytes` to `SDMA0_GFX_RB_WPTR{_HI}` and ring the 64-bit BAR2 doorbell.
    pub fn commit_and_ring(&self, mmio: &impl Mmio, doorbell: &impl Mmio, bases: &RegBases) {
        let base = bases.sdma0_seg0;
        mmio.w32(RegBases::reg(base, sdma0::GFX_RB_WPTR_DW), self.wptr_bytes as u32);
        mmio.w32(RegBases::reg(base, sdma0::GFX_RB_WPTR_HI_DW), (self.wptr_bytes >> 32) as u32);
        // 64-bit doorbell store on BAR2 notifies SDMA immediately.
        doorbell.w64(self.doorbell_dw * 4, self.wptr_bytes);
    }

    /// Poll until the SDMA completion fence reaches `seq` or `timeout_ns` expires.
    pub fn wait_fence(
        &self,
        clock: &impl Clock,
        alloc: &impl GpuAlloc,
        seq: u32,
        timeout_ns: u64,
    ) -> Result<(), AmdError> {
        let ok = poll(clock, timeout_ns, 1_000, || {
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
        let seq = self.next_fence;
        self.next_fence = self.next_fence.wrapping_add(1).max(1);
        self.push_nop(alloc, 0);
        self.push_fence(alloc, self.fence_va(), seq);
        self.commit_and_ring(mmio, doorbell, bases);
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
        let seq = self.next_fence;
        self.next_fence = self.next_fence.wrapping_add(1).max(1);
        self.push_copy_linear(alloc, dst_va, src_va, byte_count)?;
        self.push_fence(alloc, self.fence_va(), seq);
        self.commit_and_ring(mmio, doorbell, bases);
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
        let seq = self.next_fence;
        self.next_fence = self.next_fence.wrapping_add(1).max(1);
        self.push_const_fill(alloc, dst_va, value, byte_count)?;
        self.push_fence(alloc, self.fence_va(), seq);
        self.commit_and_ring(mmio, doorbell, bases);
        self.wait_fence(clock, alloc, seq, 100_000_000)
    }

    /// Free DMA ring and writeback buffers.
    pub fn free(&mut self, alloc: &mut impl GpuAlloc) {
        alloc.free_gpu(self.ring);
        alloc.free_gpu(self.wb);
    }
}
