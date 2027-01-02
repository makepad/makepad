//! Clean-room Intel Command Streamer (`RCS0`/`BCS0`/`CCS0`), `CmdBuf` DWORD emitter,
//! Execlists ELSP/ELSQ ring submission, and GuC CTB H2G/G2H packet framing.
//!
//! Reference: `os/docs/hw/intel/command-stream-and-guc.md`.

use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, Mmio};

use crate::eng3d::emit_blit_copy;
use crate::forcewake::{ForcewakeDomain, ForcewakeGuard};
use crate::gtt::{Ggtt, PpgttSpace, PteFlags, PAGE_SIZE};
use crate::regs::{eng, guc};
use crate::{poll, wait_done, GpuAlloc, GpuBuf, IntelError};

/// Default ring buffer size in 32-bit DWORDs (4096 dwords = 16 KiB = 4 pages).
pub const DEFAULT_RING_DWORDS: usize = 4096;

/// Copy of `rows` rows of `row_bytes` bytes between two pitched linear surfaces in PPGTT.
/// Addresses, pitches and `row_bytes` are multiples of 4.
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
    /// The blit copies 32-bit pixels, so wider formats pass their full row in bytes.
    /// HARDWARE VERIFY: the usable range of the 16-bit pitch fields.
    fn validate(&self) -> Result<(), IntelError> {
        let max = u32::from(u16::MAX);
        if (self.dst_va | self.src_va) & 3 != 0
            || (self.dst_pitch | self.src_pitch | self.row_bytes) & 3 != 0
            || self.row_bytes == 0 || self.rows == 0 || self.rows > max
            || self.dst_pitch < self.row_bytes || self.src_pitch < self.row_bytes
            || self.dst_pitch > max || self.src_pitch > max
        {
            return Err(IntelError::InvalidArg("BCS 2D copy rectangle"));
        }
        Ok(())
    }
}

/// Intel hardware command streamer engine selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EngineId {
    /// Render Command Streamer (`0x02000`): 3D pipeline, compute, and sync.
    Rcs0,
    /// Blitter Command Streamer (`0x22000`): `XY_FAST_COLOR_BLT` / `XY_FAST_COPY_BLT`.
    Bcs0,
    /// Compute Command Streamer (`0x1A000`): Xe-HPG / Xe-LPG / Xe2 async `COMPUTE_WALKER`.
    Ccs0,
}

impl EngineId {
    /// Engine MMIO register base inside BAR0.
    #[inline]
    pub const fn mmio_base(self) -> u32 {
        match self {
            Self::Rcs0 => eng::RCS0_BASE,
            Self::Bcs0 => eng::BCS0_BASE,
            Self::Ccs0 => eng::CCS0_BASE,
        }
    }

    /// Forcewake power domain required to touch this engine's MMIO registers.
    #[inline]
    pub const fn forcewake_domain(self) -> ForcewakeDomain {
        match self {
            Self::Rcs0 => ForcewakeDomain::Render,
            Self::Bcs0 | Self::Ccs0 => ForcewakeDomain::Gt,
        }
    }

    /// Engine class + instance encoded in GuC/Execlist context descriptors.
    #[inline]
    pub const fn class_instance(self) -> (u8, u8) {
        match self {
            Self::Rcs0 => (0, 0), // RENDER_CLASS
            Self::Bcs0 => (1, 0), // COPY_ENGINE_CLASS
            Self::Ccs0 => (4, 0), // COMPUTE_CLASS
        }
    }

    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Rcs0 => "RCS0",
            Self::Bcs0 => "BCS0",
            Self::Ccs0 => "CCS0",
        }
    }
}

/// Active submission mechanism detected on the GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmissionMode {
    /// Direct Execlist submission (`RING_EXECLIST_SQ_CONTENTS` + `RING_EXECLIST_CONTROL` / `ELSP`).
    Execlists,
    /// GuC firmware CTB submission (H2G/G2H circular transport buffers + `GUC_SEND_INTERRUPT`).
    GucCtb,
}

/// Memory Interface (`MI_*`), Blitter (`XY_*`), and `PIPE_CONTROL` opcode headers.
pub mod op {
    pub const MI_NOOP: u32 = 0x0000_0000;
    pub const MI_BATCH_BUFFER_END: u32 = 0x0A00_0000;
    /// `MI_BATCH_BUFFER_START` (3 dwords, bit 8 = PPGTT address space).
    pub const MI_BATCH_BUFFER_START_PPGTT: u32 = (0x31 << 23) | (1 << 8) | 1;
    /// `MI_BATCH_BUFFER_START` (3 dwords, GGTT address space).
    pub const MI_BATCH_BUFFER_START_GGTT: u32 = (0x31 << 23) | 1;
    /// `MI_STORE_DATA_IMM` QWORD write (5 dwords: hdr, addr_lo, addr_hi, val_lo, val_hi).
    pub const MI_STORE_DATA_IMM_QWORD: u32 = (0x20 << 23) | (1 << 21) | 3;
    /// `MI_STORE_DATA_IMM` DWORD write (4 dwords: hdr, addr_lo, addr_hi, val).
    pub const MI_STORE_DATA_IMM_DWORD: u32 = (0x20 << 23) | 2;
    /// `MI_LOAD_REGISTER_IMM` (1 register pair = 3 dwords).
    pub const MI_LOAD_REGISTER_IMM_1: u32 = (0x22 << 23) | 1;
    /// `MI_FLUSH_DW` with QWORD post-sync immediate write (5 dwords, BCS0/CCS0 fence).
    pub const MI_FLUSH_DW_POST_SYNC_QWORD: u32 = (0x26 << 23) | (1 << 14) | 3;
    /// `PIPE_CONTROL` (6 dwords on Gen12+: client 3, subop 3, op 2, len 4).
    pub const PIPE_CONTROL_HDR: u32 = (3 << 29) | (3 << 27) | (2 << 24) | 4;

    /// `PIPE_CONTROL` DW1 control flags.
    pub const PC_DEPTH_CACHE_FLUSH: u32 = 1 << 0;
    pub const PC_DC_FLUSH_ENABLE: u32 = 1 << 5;
    pub const PC_VF_CACHE_INVALIDATE: u32 = 1 << 4;
    pub const PC_CONST_CACHE_INVALIDATE: u32 = 1 << 3;
    pub const PC_STATE_CACHE_INVALIDATE: u32 = 1 << 2;
    pub const PC_TEXTURE_CACHE_INVALIDATE: u32 = 1 << 10;
    pub const PC_INSTRUCTION_CACHE_INVALIDATE: u32 = 1 << 11;
    pub const PC_RENDER_TARGET_CACHE_FLUSH: u32 = 1 << 12;
    /// Post-Sync Operation = Write Immediate Data (64-bit QWORD, value `1 << 14`).
    pub const PC_POST_SYNC_WRITE_IMM: u32 = 1 << 14;
    pub const PC_CS_STALL: u32 = 1 << 20;
    pub const PC_COMMAND_CACHE_INVALIDATE: u32 = 1 << 29;
    pub const PC_HDC_PIPELINE_FLUSH: u32 = 1 << 9;

    /// Standard full-flush + CS stall + QWORD fence post-sync flags for `PIPE_CONTROL`.
    pub const PC_FULL_FLUSH_FENCE: u32 = PC_RENDER_TARGET_CACHE_FLUSH
        | PC_DC_FLUSH_ENABLE
        | PC_HDC_PIPELINE_FLUSH
        | PC_TEXTURE_CACHE_INVALIDATE
        | PC_INSTRUCTION_CACHE_INVALIDATE
        | PC_STATE_CACHE_INVALIDATE
        | PC_CS_STALL
        | PC_POST_SYNC_WRITE_IMM;

    /// Full cache invalidate + CS stall without post-sync write.
    pub const PC_FULL_CACHE_FLUSH: u32 = PC_RENDER_TARGET_CACHE_FLUSH
        | PC_DC_FLUSH_ENABLE
        | PC_HDC_PIPELINE_FLUSH
        | PC_TEXTURE_CACHE_INVALIDATE
        | PC_INSTRUCTION_CACHE_INVALIDATE
        | PC_STATE_CACHE_INVALIDATE
        | PC_CS_STALL;
}

/// Safe DWORD builder for Intel GPU ring and batch command buffers.
#[derive(Clone, Debug, Default)]
pub struct CmdBuf {
    words: Vec<u32>,
}

impl CmdBuf {
    pub fn new() -> Self {
        Self { words: Vec::new() }
    }

    pub fn with_capacity(dwords: usize) -> Self {
        Self { words: Vec::with_capacity(dwords) }
    }

    #[inline]
    pub fn push(&mut self, dw: u32) {
        self.words.push(dw);
    }

    #[inline]
    pub fn push_u64(&mut self, v: u64) {
        self.words.push(v as u32);
        self.words.push((v >> 32) as u32);
    }

    #[inline]
    pub fn extend(&mut self, slice: &[u32]) {
        self.words.extend_from_slice(slice);
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.words.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    #[inline]
    pub fn as_slice(&self) -> &[u32] {
        &self.words
    }

    pub(crate) fn clear(&mut self) {
        self.words.clear();
    }

    pub(crate) fn truncate(&mut self, words: usize) {
        self.words.truncate(words);
    }

    /// Pad with `MI_NOOP` to an even DWORD count (8-byte QWORD alignment required by `RING_TAIL`).
    pub fn align_qword(&mut self) {
        if (self.words.len() & 1) != 0 {
            self.mi_noop();
        }
    }

    pub fn mi_noop(&mut self) {
        self.push(op::MI_NOOP);
    }

    pub fn mi_batch_buffer_end(&mut self) {
        self.push(op::MI_BATCH_BUFFER_END);
    }

    /// Emit `MI_BATCH_BUFFER_START` jumping to 48-bit PPGTT or GGTT batch `addr`.
    pub fn mi_batch_buffer_start(&mut self, addr: u64, use_ppgtt: bool) {
        let hdr = if use_ppgtt {
            op::MI_BATCH_BUFFER_START_PPGTT
        } else {
            op::MI_BATCH_BUFFER_START_GGTT
        };
        self.push(hdr);
        self.push_u64(addr);
    }

    /// Emit `MI_STORE_DATA_IMM` writing 64-bit `val` to 8-byte-aligned `addr`.
    pub fn mi_store_data_imm_u64(&mut self, addr: u64, val: u64) {
        self.push(op::MI_STORE_DATA_IMM_QWORD);
        self.push_u64(addr & !7);
        self.push_u64(val);
    }

    /// Emit `MI_STORE_DATA_IMM` writing 32-bit `val` to 4-byte-aligned `addr`.
    pub fn mi_store_data_imm_u32(&mut self, addr: u64, val: u32) {
        self.push(op::MI_STORE_DATA_IMM_DWORD);
        self.push_u64(addr & !3);
        self.push(val);
    }

    /// Emit `MI_LOAD_REGISTER_IMM` setting MMIO register `reg_off = value`.
    pub fn mi_load_register_imm(&mut self, reg_off: u32, value: u32) {
        self.push(op::MI_LOAD_REGISTER_IMM_1);
        self.push(reg_off);
        self.push(value);
    }

    /// Emit `MI_FLUSH_DW` with 64-bit post-sync fence writeback (for `BCS0` / `CCS0`).
    pub fn mi_flush_dw_fence(&mut self, fence_va: u64, seq: u64) {
        self.push(op::MI_FLUSH_DW_POST_SYNC_QWORD);
        self.push_u64(fence_va & !7);
        self.push_u64(seq);
    }

    /// Emit `PIPE_CONTROL` full cache flush + CS stall (no post-sync write).
    pub fn pipe_control_flush(&mut self) {
        self.push(op::PIPE_CONTROL_HDR);
        self.push(op::PC_FULL_CACHE_FLUSH);
        self.push_u64(0);
        self.push_u64(0);
    }

    /// Emit `PIPE_CONTROL` full cache flush + CS stall + 64-bit fence writeback (for `RCS0`).
    pub fn pipe_control_fence(&mut self, fence_va: u64, seq: u64) {
        self.push(op::PIPE_CONTROL_HDR);
        self.push(op::PC_FULL_FLUSH_FENCE);
        self.push_u64(fence_va & !7);
        self.push_u64(seq);
    }
}

/// 64-bit Execlist Context Descriptor submitted to `RING_EXECLIST_SQ_CONTENTS` / `ELSP`.
#[inline]
pub const fn build_execlist_desc(lrca_ggtt: u32, context_id: u32) -> u64 {
    // bit 0 = Valid, bits [4:3] = 3 (64-bit / 48-bit 4-level PPGTT), bits [31:12] = LRCA GGTT,
    // bits [52:32] = SW Context ID.
    let lo = (lrca_ggtt & 0xFFFF_F000) | (3 << 3) | 1;
    let hi = context_id & 0x001F_FFFF;
    ((hi as u64) << 32) | (lo as u64)
}

/// Ring buffer, HW Status Page (`HWSP`), Logical Ring Context (`LRC`), and 64-bit fence
/// tracker for one Intel command streamer engine (`RCS0`, `BCS0`, or `CCS0`).
pub struct EngineRing {
    pub engine: EngineId,
    pub ring_buf: GpuBuf,
    pub ring_ggtt: u32,
    pub hwsp_buf: GpuBuf,
    pub hwsp_ggtt: u32,
    pub lrc_buf: GpuBuf,
    pub lrc_ggtt: u32,
    pub fence_buf: GpuBuf,
    pub fence_va: u64,
    pub context_id: u32,
    pub ring_dwords: usize,
    pub tail_bytes: u32,
    pub next_seq: u64,
    pub mode: SubmissionMode,
}

impl EngineRing {
    /// Allocate all command buffers before making any of them GPU-visible.
    pub(crate) fn prepare(
        engine: EngineId,
        alloc: &mut impl GpuAlloc,
        ring_dwords: usize,
        context_id: u32,
        mode: SubmissionMode,
    ) -> Result<Self, IntelError> {
        if !(1024..=512 * PAGE_SIZE / 4).contains(&ring_dwords) || !ring_dwords.is_power_of_two() {
            return Err(IntelError::InvalidArg("ring size must be a power of two in 1..=512 pages"));
        }
        let ring_bytes = ring_dwords * 4;
        let ring_buf = alloc.alloc_gpu(ring_bytes, PAGE_SIZE).ok_or(IntelError::OutOfMemory)?;
        let hwsp_buf = match alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE) {
            Some(b) => b,
            None => {
                alloc.free_gpu(ring_buf);
                return Err(IntelError::OutOfMemory);
            }
        };
        let lrc_buf = match alloc.alloc_gpu(PAGE_SIZE * 2, PAGE_SIZE) {
            Some(b) => b,
            None => {
                alloc.free_gpu(hwsp_buf);
                alloc.free_gpu(ring_buf);
                return Err(IntelError::OutOfMemory);
            }
        };
        let fence_buf = match alloc.alloc_gpu(PAGE_SIZE, PAGE_SIZE) {
            Some(b) => b,
            None => {
                alloc.free_gpu(lrc_buf);
                alloc.free_gpu(hwsp_buf);
                alloc.free_gpu(ring_buf);
                return Err(IntelError::OutOfMemory);
            }
        };

        Ok(Self {
            engine,
            ring_buf,
            ring_ggtt: 0,
            hwsp_buf,
            hwsp_ggtt: 0,
            lrc_buf,
            lrc_ggtt: 0,
            fence_buf,
            fence_va: fence_buf.pa,
            context_id,
            ring_dwords,
            tail_bytes: 0,
            next_seq: 1,
            mode,
        })
    }

    /// The device owns all mappings, including any prefix installed before an error.
    pub(crate) fn map(
        &mut self,
        ggtt_mmio: &impl Mmio,
        ggtt: &mut Ggtt,
        ppgtt: &mut PpgttSpace,
        alloc: &mut impl GpuAlloc,
    ) -> Result<(), IntelError> {
        self.ring_ggtt = ggtt.alloc_and_map_buf(ggtt_mmio, &self.ring_buf)?;
        self.hwsp_ggtt = ggtt.alloc_and_map_buf(ggtt_mmio, &self.hwsp_buf)?;
        self.lrc_ggtt = ggtt.alloc_and_map_buf(ggtt_mmio, &self.lrc_buf)?;
        ppgtt.map_buf_identity(alloc, &self.ring_buf, PteFlags::DMA_RO)?;
        ppgtt.map_buf_identity(alloc, &self.fence_buf, PteFlags::DMA_RW)?;

        let Self { ring_ggtt, lrc_buf, fence_buf, .. } = *self;
        let ring_bytes = self.ring_dwords * 4;
        // Populate minimal LRC header image (PML4 root + ring start/ctl) in page 1 of LRC.
        let pml4 = ppgtt.root_pa();
        alloc.write_u64(&lrc_buf, PAGE_SIZE, pml4);
        alloc.write_u32(&lrc_buf, PAGE_SIZE + 8, ring_ggtt);
        alloc.write_u32(
            &lrc_buf,
            PAGE_SIZE + 12,
            (((ring_bytes / PAGE_SIZE) as u32 - 1) << 12) | 1,
        );
        alloc.write_u64(&fence_buf, 0, 0);

        Ok(())
    }

    pub(crate) fn detach(&self, ggtt: &Ggtt, ggtt_mmio: &impl Mmio) -> bool {
        ggtt.detach(ggtt_mmio, self.ring_ggtt, &self.ring_buf)
            & ggtt.detach(ggtt_mmio, self.hwsp_ggtt, &self.hwsp_buf)
            & ggtt.detach(ggtt_mmio, self.lrc_ggtt, &self.lrc_buf)
    }

    /// The caller holds Render + GT Forcewake across all engine programming.
    pub(crate) fn enable(&self, mmio: &impl Mmio, pml4: u64) {
        let Self { engine, ring_ggtt, hwsp_ggtt, mode, .. } = *self;
        let ring_bytes = self.ring_dwords * 4;
        let base = engine.mmio_base();
        let pages = (ring_bytes / PAGE_SIZE) as u32;
        mmio.w32(base + eng::RING_CTL, 0);
        mmio.w32(base + eng::RING_HEAD, 0);
        mmio.w32(base + eng::RING_TAIL, 0);
        mmio.w32(base + eng::RING_START, ring_ggtt);
        mmio.w32(base + eng::RING_HWS_PGA, hwsp_ggtt);
        mmio.w32(base + eng::RING_PP_DIR_DCLV, 0xFFFF_FFFF);
        mmio.w32(base + eng::RING_PP_DIR_BASE, pml4 as u32);
        mmio.w32(base + eng::RING_PP_DIR_BASE_HI, (pml4 >> 32) as u32);
        mmio.w32(base + eng::RING_CTL, ((pages - 1) << 12) | 1);
        if mode == SubmissionMode::Execlists {
            // HARDWARE VERIFY: on Gen12+ with GuC disabled, enable Execlist run-list mode.
            mmio.w32(base + eng::RING_MODE_GEN7, eng::GFX_RUN_LIST_ENABLE_MASKED);
        }
    }

    /// Stop fetching and ask the engine to pause where a reset is safe. A hung one may not
    /// answer and is reset all the same.
    pub(crate) fn request_reset(&self, mmio: &impl Mmio, clock: &impl Clock) {
        let base = self.engine.mmio_base();
        mmio.w32(base + eng::RING_CTL, 0);
        mmio.w32(base + eng::RING_RESET_CTL, eng::RESET_REQUEST << 16 | eng::RESET_REQUEST);
        poll(clock, 700_000, 10_000, || mmio.r32(base + eng::RING_RESET_CTL) & eng::RESET_READY != 0);
    }

    /// Take the request back after the reset. `false` when the ring still fetches.
    pub(crate) fn finish_reset(&self, mmio: &impl Mmio) -> bool {
        let base = self.engine.mmio_base();
        mmio.w32(base + eng::RING_RESET_CTL, eng::RESET_REQUEST << 16);
        mmio.r32(base + eng::RING_CTL) & 1 == 0
    }

    /// Empty again on the primary PPGTT, for an engine that was reset: what it had not finished
    /// counts as retired.
    pub(crate) fn rewind(&mut self, alloc: &mut impl GpuAlloc, pml4: u64) {
        self.tail_bytes = 0;
        alloc.write_u64(&self.lrc_buf, PAGE_SIZE, pml4);
        alloc.write_u64(&self.fence_buf, 0, self.next_seq.wrapping_sub(1));
    }

    /// Confirm completion and remove both direct and saved PPGTT roots under Forcewake.
    pub(crate) fn disable(&self, mmio: &impl Mmio, alloc: &mut impl GpuAlloc) -> bool {
        let base = self.engine.mmio_base();
        let idle = self.is_idle(alloc) && self.head_bytes(mmio) == Some(self.tail_bytes);
        mmio.w32(base + eng::RING_CTL, 0);
        if mmio.r32(base + eng::RING_CTL) & 1 != 0 || !idle {
            return false;
        }
        mmio.w32(base + eng::RING_HWS_PGA, 0);
        mmio.w32(base + eng::RING_PP_DIR_DCLV, 0);
        mmio.w32(base + eng::RING_PP_DIR_BASE, 0);
        mmio.w32(base + eng::RING_PP_DIR_BASE_HI, 0);
        alloc.write_u64(&self.lrc_buf, PAGE_SIZE, 0);
        self.direct_root(mmio) == 0 && mmio.r32(base + eng::RING_HWS_PGA) == 0
    }

    fn direct_root(&self, mmio: &impl Mmio) -> u64 {
        let base = self.engine.mmio_base();
        u64::from(mmio.r32(base + eng::RING_PP_DIR_BASE))
            | (u64::from(mmio.r32(base + eng::RING_PP_DIR_BASE_HI)) << 32)
    }

    pub fn is_idle(&self, alloc: &impl GpuAlloc) -> bool {
        alloc.read_u64(&self.fence_buf, 0).wrapping_add(1).max(1) == self.next_seq
    }

    fn head_bytes(&self, mmio: &impl Mmio) -> Option<u32> {
        // Exclude the wrap counter above the ring's 21-bit byte offset.
        let head = mmio.r32(self.engine.mmio_base() + eng::RING_HEAD) & 0x001F_FFFF;
        (head & 3 == 0 && (head as usize) < self.ring_dwords * 4).then_some(head)
    }

    pub(crate) fn fits(&self, words: usize) -> bool {
        let fence = if self.engine == EngineId::Rcs0 { 6 } else { 5 };
        // Include QWORD alignment and the cache line reserved at the head.
        let aligned = words.saturating_add(fence).saturating_add(1) & !1;
        aligned < self.ring_dwords - 16
    }

    /// Update the engine's active PPGTT `PML4` root (e.g. switching to an isolated domain PPGTT).
    pub fn bind_ppgtt(
        &self,
        mmio: &impl Mmio,
        clock: &impl Clock,
        alloc: &mut impl GpuAlloc,
        pml4_pa: u64,
    ) -> Result<(), IntelError> {
        let _fw = ForcewakeGuard::acquire_one(mmio, clock, self.engine.forcewake_domain())?;
        self.set_root(mmio, alloc, pml4_pa)
    }

    /// Check both forms of the binding while Render and GT Forcewake are held.
    pub(crate) fn detach_root(
        &self,
        mmio: &impl Mmio,
        alloc: &mut impl GpuAlloc,
        retiring: u64,
        primary: u64,
    ) -> Result<(), IntelError> {
        let direct = self.direct_root(mmio);
        let saved = alloc.read_u64(&self.lrc_buf, PAGE_SIZE);
        if direct == u64::MAX || saved == u64::MAX {
            return Err(IntelError::Timeout("PPGTT root readback"));
        }
        if direct == retiring || saved == retiring {
            self.set_root(mmio, alloc, primary)?;
        }
        Ok(())
    }

    fn set_root(
        &self,
        mmio: &impl Mmio,
        alloc: &mut impl GpuAlloc,
        root: u64,
    ) -> Result<(), IntelError> {
        if !self.is_idle(alloc) || self.head_bytes(mmio) != Some(self.tail_bytes) {
            return Err(IntelError::RingFull(self.engine.name()));
        }
        let base = self.engine.mmio_base();
        mmio.w32(base + eng::RING_PP_DIR_BASE, root as u32);
        mmio.w32(base + eng::RING_PP_DIR_BASE_HI, (root >> 32) as u32);
        if self.direct_root(mmio) != root {
            return Err(IntelError::Timeout("PPGTT root readback"));
        }
        alloc.write_u64(&self.lrc_buf, PAGE_SIZE, root);
        Ok(())
    }

    /// Append command DWORDs plus a trailing fence packet (`PIPE_CONTROL` on `RCS0`, `MI_FLUSH_DW`
    /// on `BCS0`/`CCS0`), update `RING_TAIL`, and kick submission (Execlists ELSQ or GuC CTB).
    /// Returns the monotonically increasing 64-bit fence sequence number.
    pub fn submit(
        &mut self,
        mmio: &impl Mmio,
        clock: &impl Clock,
        alloc: &mut impl GpuAlloc,
        cmds: &[u32],
        guc_ctb: Option<&mut GucCtbChannel>,
    ) -> Result<u64, IntelError> {
        if !self.fits(cmds.len()) {
            return Err(IntelError::RingFull(self.engine.name()));
        }
        let seq = self.next_seq;
        let mut packet = CmdBuf::with_capacity(cmds.len() + 8);
        packet.extend(cmds);
        match self.engine {
            EngineId::Rcs0 => packet.pipe_control_fence(self.fence_va, seq),
            EngineId::Bcs0 | EngineId::Ccs0 => packet.mi_flush_dw_fence(self.fence_va, seq),
        }
        packet.align_qword();

        let words = packet.as_slice();
        let _fw = ForcewakeGuard::acquire_one(mmio, clock, self.engine.forcewake_domain())?;
        let ring_bytes = (self.ring_dwords * 4) as u32;
        let head = self.head_bytes(mmio).ok_or(IntelError::InvalidArg("invalid engine head"))?;
        let used = self.tail_bytes.wrapping_sub(head) & (ring_bytes - 1);
        if words.len() + (used / 4) as usize >= self.ring_dwords - 16 {
            return Err(IntelError::RingFull(self.engine.name()));
        }

        // Reserve both queues before publishing either tail. GuC can only
        // advance the consumer head while we own the producer.
        let schedule = [self.context_id, 0];
        let channel = if self.mode == SubmissionMode::GucCtb {
            let ctb = guc_ctb.ok_or(IntelError::InvalidArg("GuC channel unavailable"))?;
            ctb.reserve_h2g(alloc, schedule.len())?;
            Some(ctb)
        } else {
            None
        };
        let mut cursor = self.tail_bytes;
        for &dw in words {
            alloc.write_u32(&self.ring_buf, cursor as usize, dw);
            cursor = (cursor + 4) & (ring_bytes - 1);
        }
        self.tail_bytes = cursor;
        self.next_seq = seq.wrapping_add(1).max(1);

        let base = self.engine.mmio_base();
        mmio.w32(base + eng::RING_TAIL, self.tail_bytes);

        match channel {
            Some(ctb) => {
                ctb.publish_h2g(mmio, alloc, GucH2gAction::ScheduleContext, &schedule);
            }
            None => {
                let desc = build_execlist_desc(self.lrc_ggtt, self.context_id);
                mmio.w32(base + eng::RING_EXECLIST_SQ_CONTENTS_LO, desc as u32);
                mmio.w32(base + eng::RING_EXECLIST_SQ_CONTENTS_HI, (desc >> 32) as u32);
                mmio.w32(base + eng::RING_EXECLIST_CONTROL, eng::EL_CTRL_LOAD);
            }
        }
        Ok(seq)
    }

    /// Submit a `BCS0` `XY_FAST_COPY_BLT` without waiting and return its fence value. The
    /// ring's own `MI_FLUSH_DW` signals it; `timeline_va` (8-byte aligned), if given, receives
    /// the same value first, for a consumer that cannot see this ring's fence page.
    pub fn submit_copy_2d_async(
        &mut self,
        mmio: &impl Mmio,
        clock: &impl Clock,
        alloc: &mut impl GpuAlloc,
        copy: &Copy2d,
        timeline_va: Option<u64>,
        guc_ctb: Option<&mut GucCtbChannel>,
    ) -> Result<u64, IntelError> {
        if self.engine != EngineId::Bcs0 {
            return Err(IntelError::InvalidArg("2D copy needs BCS0"));
        }
        if timeline_va.is_some_and(|va| va & 7 != 0) {
            return Err(IntelError::InvalidArg("BCS timeline must be 8-byte aligned"));
        }
        copy.validate()?;
        let mut cb = CmdBuf::with_capacity(16);
        emit_blit_copy(
            &mut cb, copy.dst_va, copy.dst_pitch, copy.src_va, copy.src_pitch,
            copy.row_bytes / 4, copy.rows,
        );
        if let Some(va) = timeline_va {
            cb.mi_flush_dw_fence(va, self.next_seq);
        }
        self.submit(mmio, clock, alloc, cb.as_slice(), guc_ctb)
    }

    /// Poll the coherent 64-bit fence page until `observed >= seq` or timeout.
    pub fn wait_fence(
        &self,
        clock: &impl Clock,
        alloc: &impl GpuAlloc,
        seq: u64,
        timeout_ns: u64,
    ) -> Result<(), IntelError> {
        let ok = wait_done(clock, timeout_ns, || {
            alloc.read_u64(&self.fence_buf, 0).wrapping_sub(seq) < (1u64 << 63)
        });
        if !ok {
            return Err(IntelError::Timeout(self.engine.name()));
        }
        Ok(())
    }

    /// Submit a minimal `MI_NOOP` + fence writeback probe and wait for completion.
    pub fn probe_fence(
        &mut self,
        mmio: &impl Mmio,
        clock: &impl Clock,
        alloc: &mut impl GpuAlloc,
        guc_ctb: Option<&mut GucCtbChannel>,
    ) -> Result<u64, IntelError> {
        let mut cb = CmdBuf::with_capacity(4);
        cb.mi_noop();
        cb.mi_noop();
        let seq = self.submit(mmio, clock, alloc, cb.as_slice(), guc_ctb)?;
        self.wait_fence(clock, alloc, seq, 50_000_000)?;
        Ok(seq)
    }

    /// Free all GPU buffers belonging to this ring.
    pub(crate) fn free(&self, alloc: &mut impl GpuAlloc) {
        alloc.free_gpu(self.fence_buf);
        alloc.free_gpu(self.lrc_buf);
        alloc.free_gpu(self.hwsp_buf);
        alloc.free_gpu(self.ring_buf);
    }
}

// -------------------------------------------------------------------------------------------------
// GuC Command Transport Buffer (CTB) H2G / G2H packet framing
// -------------------------------------------------------------------------------------------------

/// Standard GuC Host-to-GuC (H2G) action opcodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum GucH2gAction {
    ScheduleContext = 0x1000,
    ScheduleContextModeSet = 0x1002,
    RegisterContext = 0x4502,
    DeregisterContext = 0x4503,
    TlbInvalidation = 0x7000,
}

/// 64-byte GuC CTB ring descriptor layout shared between Host and GuC firmware in GGTT.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GucCtbDesc {
    /// Consumer DWORD index updated by reader (`GuC` for H2G, `Host` for G2H).
    pub head: u32,
    /// Producer DWORD index updated by writer (`Host` for H2G, `GuC` for G2H).
    pub tail: u32,
    /// Error/status flags (`0` = OK).
    pub status: u32,
    /// Ring capacity in DWORDs (must be a power of two).
    pub size_dwords: u32,
}

impl GucCtbDesc {
    pub const BYTE_SIZE: usize = 64;

    pub fn write_to(&self, alloc: &mut impl GpuAlloc, buf: &GpuBuf, off: usize) {
        alloc.write_u32(buf, off, self.head);
        alloc.write_u32(buf, off + 4, self.tail);
        alloc.write_u32(buf, off + 8, self.status);
        alloc.write_u32(buf, off + 12, self.size_dwords);
    }

    pub fn read_from(alloc: &impl GpuAlloc, buf: &GpuBuf, off: usize) -> Self {
        Self {
            head: alloc.read_u32(buf, off),
            tail: alloc.read_u32(buf, off + 4),
            status: alloc.read_u32(buf, off + 8),
            size_dwords: alloc.read_u32(buf, off + 12),
        }
    }
}

/// Encode a GuC CTB transport header word + HXG request header word.
///
/// - `ctb_hdr`: `[31:16] = fence_id`, `[11:0] = payload_dwords` (including HXG header).
/// - `hxg_hdr`: `[31] = 1` (origin=host), `[30:28] = 0` (REQUEST), `[15:0] = action_code`.
#[inline]
pub const fn encode_guc_h2g_headers(
    fence_id: u16,
    action: GucH2gAction,
    extra_dwords: usize,
) -> [u32; 2] {
    let payload_dwords = (1 + extra_dwords) as u32;
    let ctb_hdr = ((fence_id as u32) << 16) | (payload_dwords & 0x0FFF);
    let hxg_hdr = (1u32 << 31) | ((action as u16) as u32);
    [ctb_hdr, hxg_hdr]
}

/// Bidirectional GuC CTB H2G/G2H channel mapped in GGTT.
pub struct GucCtbChannel {
    pub buf: GpuBuf,
    pub ggtt_base: u32,
    pub h2g_desc_off: usize,
    pub g2h_desc_off: usize,
    pub h2g_ring_off: usize,
    pub g2h_ring_off: usize,
    pub ring_dwords: u32,
    pub h2g_tail: u32,
    pub g2h_head: u32,
    pub next_fence: u16,
}

impl GucCtbChannel {
    /// Allocate one 8 KiB buffer holding both H2G/G2H descriptors and 256-DWORD rings,
    /// map it into GGTT, and initialize both descriptors.
    pub fn new(
        ggtt_mmio: &impl Mmio,
        ggtt: &mut Ggtt,
        alloc: &mut impl GpuAlloc,
    ) -> Result<Self, IntelError> {
        const RING_DWORDS: u32 = 256;
        let buf = alloc.alloc_gpu(PAGE_SIZE * 2, PAGE_SIZE).ok_or(IntelError::OutOfMemory)?;
        let ggtt_base = match ggtt.alloc_and_map_buf(ggtt_mmio, &buf) {
            Ok(v) => v,
            Err(e) => {
                alloc.free_gpu(buf);
                return Err(e);
            }
        };
        let h2g_desc_off = 0;
        let g2h_desc_off = GucCtbDesc::BYTE_SIZE;
        let h2g_ring_off = 1024;
        let g2h_ring_off = 4096;

        let init_desc = GucCtbDesc { head: 0, tail: 0, status: 0, size_dwords: RING_DWORDS };
        init_desc.write_to(alloc, &buf, h2g_desc_off);
        init_desc.write_to(alloc, &buf, g2h_desc_off);

        Ok(Self {
            buf,
            ggtt_base,
            h2g_desc_off,
            g2h_desc_off,
            h2g_ring_off,
            g2h_ring_off,
            ring_dwords: RING_DWORDS,
            h2g_tail: 0,
            g2h_head: 0,
            next_fence: 1,
        })
    }

    /// Check whether `GUC_STATUS` reports a live authenticated GuC uKernel.
    pub fn is_guc_ready(mmio: &impl Mmio) -> bool {
        let st = mmio.r32(guc::GUC_STATUS);
        st != u32::MAX && (st & guc::GUC_UKERNEL_READY_MASK) == guc::GUC_UKERNEL_READY_VAL
    }

    /// Push one framed H2G packet into the H2G ring, update `desc.tail`, and trigger `GUC_SEND_INTERRUPT`.
    pub fn send_h2g(
        &mut self,
        mmio: &impl Mmio,
        alloc: &mut impl GpuAlloc,
        action: GucH2gAction,
        payload: &[u32],
    ) -> Result<u16, IntelError> {
        self.reserve_h2g(alloc, payload.len())?;
        Ok(self.publish_h2g(mmio, alloc, action, payload))
    }

    fn reserve_h2g(&self, alloc: &impl GpuAlloc, payload_words: usize) -> Result<(), IntelError> {
        let desc = GucCtbDesc::read_from(alloc, &self.buf, self.h2g_desc_off);
        if desc.status != 0 || desc.size_dwords != self.ring_dwords
            || desc.head >= self.ring_dwords || desc.tail != self.h2g_tail
        {
            return Err(IntelError::InvalidArg("invalid GuC H2G descriptor"));
        }
        let used = self.h2g_tail.wrapping_sub(desc.head) & (self.ring_dwords - 1);
        if 2 + payload_words >= (self.ring_dwords - used) as usize {
            return Err(IntelError::RingFull("GuC H2G CTB"));
        }
        Ok(())
    }

    fn publish_h2g(
        &mut self,
        mmio: &impl Mmio,
        alloc: &mut impl GpuAlloc,
        action: GucH2gAction,
        payload: &[u32],
    ) -> u16 {
        let fence = self.next_fence;
        self.next_fence = fence.wrapping_add(1).max(1);
        let [ctb_hdr, hxg_hdr] = encode_guc_h2g_headers(fence, action, payload.len());

        let mask = self.ring_dwords - 1;
        let mut t = self.h2g_tail;
        let mut write_dw = |dw: u32| {
            alloc.write_u32(&self.buf, self.h2g_ring_off + (t as usize) * 4, dw);
            t = (t + 1) & mask;
        };
        write_dw(ctb_hdr);
        write_dw(hxg_hdr);
        for &w in payload {
            write_dw(w);
        }
        self.h2g_tail = t;
        alloc.write_u32(&self.buf, self.h2g_desc_off + 4, self.h2g_tail);
        mmio.w32(guc::GUC_SEND_INTERRUPT, guc::GUC_SEND_TRIGGER);
        fence
    }

    /// Enqueue a `ScheduleContext` H2G request for `context_id`.
    pub fn send_schedule_context(
        &mut self,
        mmio: &impl Mmio,
        alloc: &mut impl GpuAlloc,
        context_id: u32,
    ) -> Result<u16, IntelError> {
        self.send_h2g(mmio, alloc, GucH2gAction::ScheduleContext, &[context_id, 0])
    }

    pub(crate) fn is_idle(&self, alloc: &impl GpuAlloc) -> bool {
        let h2g = GucCtbDesc::read_from(alloc, &self.buf, self.h2g_desc_off);
        let g2h = GucCtbDesc::read_from(alloc, &self.buf, self.g2h_desc_off);
        h2g.head == self.h2g_tail && h2g.tail == self.h2g_tail && h2g.status == 0
            && g2h.head == self.g2h_head && g2h.tail == self.g2h_head && g2h.status == 0
            && h2g.size_dwords == self.ring_dwords && g2h.size_dwords == self.ring_dwords
    }

    /// Read one pending G2H response packet if `g2h_desc.tail != self.g2h_head`.
    pub fn poll_g2h(&mut self, alloc: &mut impl GpuAlloc) -> Option<(u16, Vec<u32>)> {
        let desc = GucCtbDesc::read_from(alloc, &self.buf, self.g2h_desc_off);
        if desc.status != 0 || desc.size_dwords != self.ring_dwords
            || desc.head != self.g2h_head || desc.tail >= self.ring_dwords || desc.tail == self.g2h_head
        {
            return None;
        }
        let mask = self.ring_dwords - 1;
        let hdr = alloc.read_u32(&self.buf, self.g2h_ring_off + (self.g2h_head as usize) * 4);
        let fence = (hdr >> 16) as u16;
        let len = (hdr & 0x0FFF) as usize;
        let available = desc.tail.wrapping_sub(self.g2h_head) & mask;
        if len == 0 || len >= available as usize {
            return None;
        }
        let mut h = (self.g2h_head + 1) & mask;
        let mut words = Vec::with_capacity(len);
        for _ in 0..len {
            words.push(alloc.read_u32(&self.buf, self.g2h_ring_off + (h as usize) * 4));
            h = (h + 1) & mask;
        }
        self.g2h_head = h;
        alloc.write_u32(&self.buf, self.g2h_desc_off, self.g2h_head);
        Some((fence, words))
    }

    pub(crate) fn free(&self, alloc: &mut impl GpuAlloc) {
        alloc.free_gpu(self.buf);
    }
}
