//! Clean-room Intel Command Streamer (`RCS0`/`BCS0`/`CCS0`), `CmdBuf` DWORD emitter,
//! Execlists ELSP/ELSQ ring submission, and GuC CTB H2G/G2H packet framing.
//!
//! Reference: `os/makepad_os/docs/hw/intel/command-stream-and-guc.md`.

use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, Mmio};

use crate::forcewake::{ForcewakeDomain, ForcewakeGuard};
use crate::gtt::{Ggtt, PpgttSpace, PteFlags, PAGE_SIZE};
use crate::regs::{eng, guc};
use crate::{poll, GpuAlloc, GpuBuf, IntelError};

/// Default ring buffer size in 32-bit DWORDs (4096 dwords = 16 KiB = 4 pages).
pub const DEFAULT_RING_DWORDS: usize = 4096;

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
    /// Allocate and initialize ring, HWSP, LRC, and fence buffers in GGTT + PPGTT, then
    /// program `RING_START`, `RING_CTL`, `RING_HWS_PGA`, `RING_PP_DIR_BASE`, and `RING_MODE_GEN7`.
    pub fn init(
        engine: EngineId,
        mmio: &impl Mmio,
        ggtt_mmio: &impl Mmio,
        clock: &impl Clock,
        ggtt: &mut Ggtt,
        ppgtt: &mut PpgttSpace,
        alloc: &mut impl GpuAlloc,
        ring_dwords: usize,
        context_id: u32,
        mode: SubmissionMode,
    ) -> Result<Self, IntelError> {
        if ring_dwords < 1024 || !ring_dwords.is_power_of_two() {
            return Err(IntelError::InvalidArg("ring_dwords must be power-of-two >= 1024"));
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

        let cleanup = |a: &mut dyn GpuAlloc| {
            a.free_gpu(fence_buf);
            a.free_gpu(lrc_buf);
            a.free_gpu(hwsp_buf);
            a.free_gpu(ring_buf);
        };

        let ring_ggtt = match ggtt.alloc_and_map_buf(ggtt_mmio, &ring_buf) {
            Ok(v) => v,
            Err(e) => {
                cleanup(alloc);
                return Err(e);
            }
        };
        let hwsp_ggtt = match ggtt.alloc_and_map_buf(ggtt_mmio, &hwsp_buf) {
            Ok(v) => v,
            Err(e) => {
                cleanup(alloc);
                return Err(e);
            }
        };
        let lrc_ggtt = match ggtt.alloc_and_map_buf(ggtt_mmio, &lrc_buf) {
            Ok(v) => v,
            Err(e) => {
                cleanup(alloc);
                return Err(e);
            }
        };
        // Identity-map fence page (RW) and ring buffer (RO) in PPGTT so `PIPE_CONTROL` /
        // `MI_FLUSH_DW` post-sync fence writes and PPGTT batch buffers translate cleanly.
        if let Err(e) = ppgtt
            .map_buf_identity(alloc, &ring_buf, PteFlags::DMA_RO)
            .and_then(|_| ppgtt.map_buf_identity(alloc, &fence_buf, PteFlags::DMA_RW))
        {
            cleanup(alloc);
            return Err(e);
        }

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

        // Program engine registers under Forcewake.
        let _fw = ForcewakeGuard::acquire_one(mmio, clock, engine.forcewake_domain())?;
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

        Ok(Self {
            engine,
            ring_buf,
            ring_ggtt,
            hwsp_buf,
            hwsp_ggtt,
            lrc_buf,
            lrc_ggtt,
            fence_buf,
            fence_va: fence_buf.pa,
            context_id,
            ring_dwords,
            tail_bytes: 0,
            next_seq: 1,
            mode,
        })
    }

    /// Update the engine's active PPGTT `PML4` root (e.g. switching to an isolated domain PPGTT).
    pub fn bind_ppgtt(
        &self,
        mmio: &impl Mmio,
        clock: &impl Clock,
        alloc: &mut impl GpuAlloc,
        pml4_pa: u64,
    ) -> Result<(), IntelError> {
        alloc.write_u64(&self.lrc_buf, PAGE_SIZE, pml4_pa);
        let _fw = ForcewakeGuard::acquire_one(mmio, clock, self.engine.forcewake_domain())?;
        let base = self.engine.mmio_base();
        mmio.w32(base + eng::RING_PP_DIR_BASE, pml4_pa as u32);
        mmio.w32(base + eng::RING_PP_DIR_BASE_HI, (pml4_pa >> 32) as u32);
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
        let seq = self.next_seq;
        let mut packet = CmdBuf::with_capacity(cmds.len() + 8);
        packet.extend(cmds);
        match self.engine {
            EngineId::Rcs0 => packet.pipe_control_fence(self.fence_va, seq),
            EngineId::Bcs0 | EngineId::Ccs0 => packet.mi_flush_dw_fence(self.fence_va, seq),
        }
        packet.align_qword();

        let words = packet.as_slice();
        if words.len() >= self.ring_dwords - 16 {
            return Err(IntelError::RingFull(self.engine.name()));
        }

        let ring_bytes = (self.ring_dwords * 4) as u32;
        let mut cursor = self.tail_bytes;
        for &dw in words {
            alloc.write_u32(&self.ring_buf, cursor as usize, dw);
            cursor = (cursor + 4) & (ring_bytes - 1);
        }
        self.tail_bytes = cursor;
        self.next_seq = seq.wrapping_add(1).max(1);

        let _fw = ForcewakeGuard::acquire_one(mmio, clock, self.engine.forcewake_domain())?;
        let base = self.engine.mmio_base();
        mmio.w32(base + eng::RING_TAIL, self.tail_bytes);

        match (self.mode, guc_ctb) {
            (SubmissionMode::GucCtb, Some(ctb)) => {
                ctb.send_schedule_context(mmio, alloc, self.context_id)?;
            }
            _ => {
                let desc = build_execlist_desc(self.lrc_ggtt, self.context_id);
                mmio.w32(base + eng::RING_EXECLIST_SQ_CONTENTS_LO, desc as u32);
                mmio.w32(base + eng::RING_EXECLIST_SQ_CONTENTS_HI, (desc >> 32) as u32);
                mmio.w32(base + eng::RING_EXECLIST_CONTROL, eng::EL_CTRL_LOAD);
            }
        }
        Ok(seq)
    }

    /// Poll the coherent 64-bit fence page until `observed >= seq` or timeout.
    pub fn wait_fence(
        &self,
        clock: &impl Clock,
        alloc: &impl GpuAlloc,
        seq: u64,
        timeout_ns: u64,
    ) -> Result<(), IntelError> {
        let ok = poll(clock, timeout_ns, 1_000, || alloc.read_u64(&self.fence_buf, 0) >= seq);
        if !ok {
            let observed = alloc.read_u64(&self.fence_buf, 0);
            return Err(IntelError::FenceMismatch { expected: seq, observed });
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
    pub fn free(&self, alloc: &mut impl GpuAlloc) {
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
        let total = 2 + payload.len();
        if total >= self.ring_dwords as usize {
            return Err(IntelError::RingFull("GuC H2G CTB"));
        }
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
        Ok(fence)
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

    /// Read one pending G2H response packet if `g2h_desc.tail != self.g2h_head`.
    pub fn poll_g2h(&mut self, alloc: &mut impl GpuAlloc) -> Option<(u16, Vec<u32>)> {
        let desc = GucCtbDesc::read_from(alloc, &self.buf, self.g2h_desc_off);
        if desc.tail == self.g2h_head {
            return None;
        }
        let mask = self.ring_dwords - 1;
        let hdr = alloc.read_u32(&self.buf, self.g2h_ring_off + (self.g2h_head as usize) * 4);
        let fence = (hdr >> 16) as u16;
        let len = (hdr & 0x0FFF) as usize;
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

    pub fn free(&self, alloc: &mut impl GpuAlloc) {
        alloc.free_gpu(self.buf);
    }
}
