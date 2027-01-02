// SPDX-License-Identifier: MIT OR Apache-2.0
//! Persistent bare-metal GB202 (Blackwell, GSP 570.144.00) device runtime.
//!
//! Wires the silicon-verified M1–M4B-1 bring-up contracts into `NvDevice`:
//! - FSP COT v2 + R570.144 GSP (`boot_r570_persistent`, cooperative `UNLOADING_GUEST_DRIVER`),
//! - 6-level `NV_MMU_VER3` `SparsePageTables` with a linear heap, large block-linear extents and
//!   dynamic 512 MiB pinned SYSMEM VA allocator (`< 0xf000_0000`),
//! - `COPY4` (`0xcab5`) DMA engine, `GR0` (`0xcec0` SM120 compute + `0xce97` Blackwell 3D
//!   with golden + user multi-buffer `PROMOTE_CTX`),
//! - NvDisplay 5.0 (`0x0073` + `0xca70` + `0xca7d` Core + `0xca7e` Window) seamless scanout
//!   with two-slot hardware retirement (`wn`/`sem`) and UEFI GOP restore,
//! - `NVENC0` (`0xcfb7`) zero-copy VRAM BGRA -> SM120 `bgra_to_nv12` -> `0xcab5` `BL_8`/`BL_16`
//!   -> Level 5.2 H.264 Annex-B hardware streaming.
#![forbid(unsafe_code)]

use crate::ce::{
    self, BlockLinearCopy, CAB5_BLOCK_2GOBS_BL8,
};
use crate::disp::{FirmwareMode, ScanoutState};
use crate::disp_gb202::{
    self, nvca7d, nvca7e, AddrSpace, AddressTarget, ChannelPbSize, CpuCacheAttr, DispAddress,
    DispChannel, DispChannelPushbuffer, DispInstMemParams, DispNotifier, DispPushBuf, DispQuery,
    DispReply, DispStaticInfo, HeadMirrorSnapshot, NotifierStatus, PBTargetAperture, WindowFlip,
};
use crate::eng3d::{Push3d, NVCE97_FLUSH_PENDING_WRITES, NVCA6F_WFI};
use crate::gb202_copy::VA_BASE;
use crate::gsp_boot::gb202::boot::log_gfw_boot_progress;
use crate::gsp_boot::gb202::boot::resources::is_pri_invalid;
use crate::gsp_boot::m1d::{flush_tlb, method_buffer_capacity};
use crate::gsp_boot::nvenc_trial::resolve_nvenc_falcon;
use crate::gsp_boot::{boot_r570_persistent, GspFirmwareBundle, R570GspGuard};
use crate::gsp_rpc::GspRpcChannel;
use crate::gsp_rpc::gb202::mmu_v3::{Aperture, SparsePageTables, LARGE_VA_BASE, SPARSE_VA_LIMIT};
use crate::gsp_rpc::gb202::rm::{
    work_submit_token, Allocation, ChannelMemory, ChannelParent, MemoryList, Objects, OwnedRm,
    FIRST_HW_CHID,
};
use crate::gsp_rpc::gb202::wire::{
    self, GrCtxBufSpec, PromoteCtxEntry, PROMOTE_CTX_PHYS_ATTR_CONTIG_VRAM,
};
use crate::launch::{self, nv12, NvKernel};
use crate::mmu::{GmmuAperture, GpuPageSize, VirtualVram, VirtualVramAlloc, VramAllocator, VramFrames, VramPagePool, FRAME_BYTES};
use crate::nvenc_gb202::{
    self, FrameKind, Gb202NvencMemoryPlan, Gb202NvencSession, Mapping, NvencBuffers, RC_BYTES,
    SETUP_BYTES, STATUS_BYTES, STATUS_RECORD_BYTES,
};
use crate::pushbuf::{
    self, gpfifo_entry, PushBuf, FENCE_TAIL_WORDS, SUBCH_3D, SUBCH_COMPUTE, SUBCH_COPY,
    USERD_GP_PUT,
};
use crate::qmd_gb202::{
    self, ChannelInit, Gb202QmdV5, PcasAction, PcasSignal, INVALIDATE_SKED_CACHES,
};
use crate::regs::{
    BLACKWELL_B, BLACKWELL_CHANNEL_GPFIFO_B, BLACKWELL_COMPUTE_B,
    BLACKWELL_DMA_COPY_B, BLACKWELL_USERMODE_A, NV2080_ENGINE_TYPE_GR0, NVCA70_DISPLAY,
    NVCA73_DISP_CAPABILITIES, NVCA7D_CORE_CHANNEL_DMA, NVCA7E_WINDOW_CHANNEL_DMA,
    NV_CFB7_VIDEO_ENCODER, NV_PMC_BOOT_0, NV_PMC_BOOT_42, NV_USERMODE_NOTIFY_CHANNEL_PENDING,
};
use crate::surface::{Surface3d, SurfaceFormat};
use crate::transport::{DmaBuf, NvTransport, MAX_CONTIGUOUS_DMA_BYTES};
use crate::{
    DomainChannelId, LocalLayout, LocalStore, GpuArch, GpuBuf, GpuInfo, GpuPtr, NvConfig, NvError, PinnedId, PinnedInfo,
    PipelineEntry, PipelineId, R570StaticInfo,
};
use makepad_os_nv_sass::QmdKernelDesc;
use makepad_shader::shader_ir_compute::ComputeLayout;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{fence, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

pub(crate) mod guest;
mod hdmi;
mod heads;
mod irq;
pub(crate) mod cursor;

const PAGE: usize = 4096;
const VA_SIZE: u64 = 1 << 40;
const GOP_END: u64 = 0x0168_0000;
const INST_MEM_BYTES: u64 = 0x1_0000;
pub(crate) const GPFIFO_ENTRIES: u32 = 128;
const USERMODE_BASE: u32 = 0x00bb_0000;
const MAX_FALCON_CTX_BYTES: u32 = 0x10_0000;
pub(super) const SHADER_SHARED_WINDOW: u64 = 0x0000_0001_0000_0000;
pub(super) const SHADER_LOCAL_WINDOW: u64 = 0x0000_0000_ff00_0000;

// RM handles (disjoint, fixed across runtime lifetime)
const CLIENT: u32 = 0xc1d0_0001;
const DEVICE: u32 = 1;
const SUBDEVICE: u32 = 2;
const VASPACE: u32 = 3;
const USERMODE: u32 = 4;
const MEM_CE_RING: u32 = 5;
const MEM_CE_PUSH: u32 = 6;
const MEM_CE_USERD: u32 = 7;
const MEM_GR_RING: u32 = 8;
const MEM_GR_PUSH: u32 = 9;
const MEM_GR_USERD: u32 = 10;
const MEM_NV_RING: u32 = 11;
const MEM_NV_PUSH: u32 = 12;
const MEM_NV_USERD: u32 = 13;
const CE_CHANNEL: u32 = 14;
const CE_OBJ: u32 = 15;
const GOLDEN_VASPACE: u32 = 16;
const GOLDEN_CHANNEL: u32 = 17;
const GOLDEN_3D: u32 = 18;
const GR_CHANNEL: u32 = 19;
const GR_COMPUTE: u32 = 20;
const GR_3D: u32 = 21;
const NV_CHANNEL: u32 = 22;
const NV_OBJ: u32 = 23;
const DISP_COMMON: u32 = 30;
const DISP_ROOT: u32 = 31;
const DISP_CORE: u32 = 32;
const DISP_WINDOW_BASE: u32 = 40; // + physical window 0..7

// Static coherent DMA VA map below VA_FIXED_VRAM_START.
const NVENC_ZERO_BYTES: usize = 512 * 1024;
const CE_PUSH_BYTES: usize = 64 * 1024;
// One extra page for a domain switch, CE acquire and cache publication.
const GR_METHOD_BYTES: usize = 512 * 1024;
const GR_PUSH_BYTES: usize = GR_METHOD_BYTES + PAGE;
const GR_QMD_BYTES: usize = 16 * 1024;
const GR_CBUF0_BYTES: usize = 16 * 1024;
// Keep the eager launch and NV12 slots disjoint from the shared batch rings.
const BATCH_QMD: usize = GR_CBUF0_BYTES + NVENC_SLOTS * PAGE;
const BATCH_CBUF: usize = BATCH_QMD + crate::DOMAIN_QMD_RING_BYTES;
const LAUNCH_SLOTS: usize = 16;
const LAUNCH_CBUF: usize = BATCH_CBUF + crate::DOMAIN_CBUF0_RING_BYTES;
const CBUF_DMA_BYTES: usize = LAUNCH_CBUF + LAUNCH_SLOTS * GR_CBUF0_BYTES;
use qmd_gb202::QMD_STRIDE;
const BS_CHUNK_BYTES: usize = 2 * 1024 * 1024;
const BS_CHUNKS: usize = 8;
const NVENC_SLOTS: usize = 2;
const NVENC_BOOT_FPS: u32 = 120;
const NV_PUSH_STRIDE: usize = PAGE / NVENC_SLOTS;
const NV_SEM_STRIDE: usize = 64;
const NV_BS_STRIDE: usize = BS_CHUNK_BYTES * BS_CHUNKS;

const VA_CE_SEM: u64 = 0x28_0000;
const VA_CE_RING: u64 = 0x28_1000;
const VA_CE_USERD: u64 = 0x28_2000;
const VA_CE_PUSH: u64 = 0x29_0000; // 64 KiB
const VA_GR_RING: u64 = 0x2a_0000;
const VA_GR_USERD: u64 = 0x2a_1000;
const VA_GR_SEM: u64 = 0x2a_2000;
const VA_GR_QMD: u64 = 0x2a_4000; // 16 KiB
const VA_GR_CBUF0: u64 = 0x2a_8000; // kernel bank followed by two NV12 banks
const VA_GR_PUSH: u64 = 0x38_0000 - GR_PUSH_BYTES as u64;
const VA_NV_RING: u64 = 0x38_0000;
const VA_NV_PUSH: u64 = 0x38_1000;
const VA_NV_USERD: u64 = 0x38_2000;
const VA_NV_SEM: u64 = 0x38_3000;
const VA_NV_SETUP: u64 = 0x38_4000; // 2 x 0x9000
const VA_NV_STATUS: u64 = 0x3a_0000; // 2 x 0x1000
const VA_NV_RC: u64 = 0x3b_0000; // 0x3000
const VA_NV_ZERO_AUX: u64 = 0x3c_0000; // 0x11000
const VA_NV_BITSTREAM: u64 = 0x40_0000; // 2 x 16 MiB

// Fixed VRAM structures VA window: 0x0400_0000..0x3800_0000
const VA_FIXED_VRAM_START: u64 = 0x0400_0000;
const VA_FIXED_VRAM_LIMIT: u64 = 0x3800_0000;

// Pre-mapped user VramHeap (2 GiB contiguous, top 64 KiB kept mapped as SM120 I-cache guard): 0x4000_0000..0xc000_0000
const HEAP_VA_BASE: u64 = 0x4000_0000;
const HEAP_BYTES: u64 = 2048 << 20;
const ICACHE_GUARD_BYTES: u64 = 64 * 1024;
// The gap between fixed VRAM structures and the user heap fits two 64 MiB DMA slots.
const VA_CE_STAGING: u64 = VA_FIXED_VRAM_LIMIT;
const CE_STAGING_WINDOW: usize = (HEAP_VA_BASE - VA_CE_STAGING) as usize;

// Dynamic pinned SYSMEM VA window (512 MiB): 0xc000_0000..0xe000_0000
const PINNED_VA_BASE: u64 = 0xc000_0000;
const PINNED_VA_BYTES: u64 = 512 << 20;

// Display pushbuffer & two-slot sync page layout
const DISP_PB_SIZE: ChannelPbSize = ChannelPbSize::KiB16;
const DISP_PB_BYTES: usize = DISP_PB_SIZE.bytes() as usize;
const WIN_NOTIF_OFF: [usize; 2] = [0x00, 0x40];
const WIN_SEM_OFF: [usize; 2] = [0x100, 0x140];
const FLIP_RELEASE_TIMEOUT_NS: u64 = 600_000_000;
const SPECIFIC_OR_GET_INFO: u32 = 0x0073_028b;
const IDLE_CHANNEL: u32 = 0xc370_0101;
const DISP_CAPS_SYS_CAP: u32 = 0x0064_0000;

const NVCA6F_MEM_OP_A: u32 = 0x0028;
const MEM_OP_SYS_MEMBAR: u32 = 5 << 27;
const MEM_OP_L2_FLUSH_DIRTY: u32 = 0x10 << 27;
const SEM_ACQUIRE_SWITCH_TSG: u32 = 1 << 12;

fn push_membar(pb: &mut PushBuf, subch: u32, flush_dirty: bool) {
    pb.inc(subch, NVCA6F_WFI, &[0]);
    pb.inc(subch, NVCA6F_MEM_OP_A, &[0, 0, 0, MEM_OP_SYS_MEMBAR]);
    if flush_dirty {
        pb.inc(subch, NVCA6F_MEM_OP_A, &[0, 0, 0, MEM_OP_L2_FLUSH_DIRTY]);
    }
}

fn push_sem_wait_64(pb: &mut PushBuf, subch: u32, va: u64, value: u64) {
    if value != 0 {
        let op = pushbuf::SEM_EXECUTE_OPERATION_ACQ_STRICT_GEQ | SEM_ACQUIRE_SWITCH_TSG | pushbuf::SEM_EXECUTE_PAYLOAD_SIZE_64BIT;
        pb.inc(subch, pushbuf::NVC96F_SEM_ADDR_LO, &[va as u32, (va >> 32) as u32, value as u32, (value >> 32) as u32, op]);
    }
}

fn push_sem_wait_32(pb: &mut PushBuf, subch: u32, va: u64, value: u32) {
    if value != 0 {
        let op = pushbuf::SEM_EXECUTE_OPERATION_ACQUIRE | SEM_ACQUIRE_SWITCH_TSG;
        pb.inc(subch, pushbuf::NVC96F_SEM_ADDR_LO, &[va as u32, (va >> 32) as u32, value, 0, op]);
    }
}

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

pub(crate) fn encode_graph_dispatch(
    pb: &mut PushBuf, qmd_va: GpuPtr, program: GpuPtr, desc: &QmdKernelDesc,
    grid: [u32; 3], bank: GpuPtr, inline: Option<(GpuPtr, u64)>,
) -> Result<[u8; qmd_gb202::QMD_BYTES], NvError> {
    let qmd = Gb202QmdV5::from_desc_sm120(program, desc, grid, bank, desc.cbuf0_size, inline)?;
    encode_graph_qmd(pb, qmd_va, qmd)
}

pub(crate) fn encode_graph_qmd(
    pb: &mut PushBuf, qmd_va: GpuPtr, qmd: Gb202QmdV5,
) -> Result<[u8; qmd_gb202::QMD_BYTES], NvError> {
    pb.inc(SUBCH_COMPUTE, INVALIDATE_SKED_CACHES, &[0]);
    qmd_gb202::push_send_pcas(pb, qmd_va, PcasSignal::Pcas2 {
        action: PcasAction::InvalidateCopySchedule, select: 0, offset_minus_one: 0,
    })?;
    Ok(qmd.to_bytes())
}

// Only host methods and launches go to GR0. COPY4 receives the CE ranges.
// A single increasing handoff word orders every change of engine. Both queues
// acquire the previous batch's opposite tail before touching this batch.
struct ComputeQueues {
    gr: PushBuf,
    ce: PushBuf,
    handoff: u64,
}

impl ComputeQueues {
    fn split(pb: &PushBuf, copies: &[std::ops::Range<usize>], prefix: PushBuf,
        gr_seq: u64, ce_seq: u64, mut handoff: u64) -> Result<Self, NvError> {
        let mut gr = PushBuf::new();
        let mut ce = PushBuf::new();
        push_sem_wait_64(&mut gr, SUBCH_COMPUTE, VA_CE_SEM, ce_seq);
        gr.words.extend(prefix.words);
        let mut at = 0;
        let mut on_copy = false;
        let mut transfer = |from: &mut PushBuf, to: &mut PushBuf, subch| -> Result<(), NvError> {
            handoff = handoff.checked_add(1).ok_or(NvError::InvalidArg("GB202 handoff overflow"))?;
            let va = VA_GR_SEM + 0x40;
            from.sem_release(va, handoff, true);
            push_sem_wait_64(to, subch, va, handoff);
            Ok(())
        };
        for range in copies {
            if at < range.start {
                if on_copy { transfer(&mut ce, &mut gr, SUBCH_COMPUTE)?; }
                gr.words.extend_from_slice(&pb.words[at..range.start]);
                on_copy = false;
            }
            if !on_copy {
                if at == 0 { push_sem_wait_64(&mut ce, SUBCH_COPY, VA_GR_SEM, gr_seq); }
                if range.start != 0 { transfer(&mut gr, &mut ce, SUBCH_COPY)?; }
            }
            ce.words.extend_from_slice(&pb.words[range.clone()]);
            at = range.end;
            on_copy = true;
        }
        // The GR tail is the owner of the descriptors and the completion fence.
        if on_copy { transfer(&mut ce, &mut gr, SUBCH_COMPUTE)?; }
        gr.words.extend_from_slice(&pb.words[at..]);
        Ok(Self { gr, ce, handoff })
    }
}

struct Bump {
    cursor: u64,
    limit: u64,
}

impl Bump {
    fn alloc(&mut self, bytes: u64, align: u64) -> Result<u64, NvError> {
        let align = align.max(PAGE as u64);
        let start = self.cursor.checked_next_multiple_of(align).ok_or(NvError::VramOutOfMemory)?;
        let end = start.checked_add(bytes).ok_or(NvError::VramOutOfMemory)?;
        if end > self.limit {
            return Err(NvError::VramOutOfMemory);
        }
        self.cursor = end;
        Ok(start)
    }
}

#[derive(Clone, Copy)]
struct CtxSlice {
    spec: GrCtxBufSpec,
    phys: u64,
    va: u64,
}

fn user_entries(slices: &[CtxSlice]) -> Vec<PromoteCtxEntry> {
    slices.iter().map(|s| {
        let init = !s.spec.global;
        PromoteCtxEntry {
            gpu_virt_addr: s.va,
            gpu_phys_addr: if init { s.phys } else { 0 },
            size: if init { s.spec.alloc_size } else { 0 },
            phys_attr: if init { PROMOTE_CTX_PHYS_ATTR_CONTIG_VRAM } else { 0 },
            buffer_id: s.spec.buffer_id,
            initialize: init,
            nonmapped: false,
        }
    }).collect()
}

fn init_gr(zero: GpuPtr) -> Result<PushBuf, NvError> {
    let mut pb = PushBuf::new();
    qmd_gb202::push_channel_init(&mut pb, ChannelInit {
        qmd_version: None,
        spa_version: None,
        shared_window: Some(GpuPtr(SHADER_SHARED_WINDOW)),
        local_window: Some(GpuPtr(SHADER_LOCAL_WINDOW)),
        local_memory: None,
    })?;
    pb.inc(SUBCH_COMPUTE, INVALIDATE_SKED_CACHES, &[0]);
    let mut p3 = Push3d::new(&mut pb);
    p3.init_state_gb202(zero);
    Ok(pb)
}

#[derive(Clone, Copy)]
struct FenceEntry {
    fence: u64,
    ce: u64,
    gr: u64,
}

struct PrivateMapping<'a, T: NvTransport> {
    owner: DomainChannelId,
    pages: Arc<crate::gpu_exec::DomainPages<'a, T>>,
    writable: bool,
    mapped_chunks: usize,
}

#[derive(Default)]
struct DomainSlot {
    pending: VecDeque<FenceEntry>,
    graphs: usize,
    completed: u64,
    last_fence: u64,
    has_3d: bool,
    vram_maps: BTreeMap<u64, (u64, bool)>,
    local: Option<LocalStore>,
    pinned_maps: BTreeMap<u32, (u64, u64)>,
}

impl DomainSlot {
    fn scanout_gr_seq(&self, fence: u64) -> Option<u64> {
        if fence <= self.completed { return Some(0) }
        self.pending.iter().rev().find(|e| e.fence == fence && e.gr != 0).map(|e| e.gr)
    }

    // Domain fences and hardware copy sequences are separate counters.
    fn scanout_ce_seq(&self, fence: u64) -> Option<u64> {
        if fence <= self.completed { return Some(0) }
        self.pending.iter().rev().find(|e| e.fence == fence).map(|e| e.ce)
    }
}

struct RingSubmission {
    seq: u64,
    start: usize,
    end: usize,
    gp_start: u32,
}

struct RingChannel<'a, T: NvTransport> {
    ring: DmaBuf<'a, T>,
    push: DmaBuf<'a, T>,
    userd: DmaBuf<'a, T>,
    sem: Arc<DmaBuf<'a, T>>,
    inst: DmaBuf<'a, T>,
    _mthd: DmaBuf<'a, T>,
    va_push: u64,
    va_sem: u64,
    notify_irq: bool,
    token: u32,
    gp_put: u32,
    pb_put: usize,
    seq: u64,
    in_flight: VecDeque<RingSubmission>,
}

impl<'a, T: NvTransport> RingChannel<'a, T> {
    fn completed_hw(&self) -> u64 {
        let _ = self.sem.sync_range(0, 8);
        self.sem.read_u64(0).unwrap_or(0)
    }

    fn reclaim_finished(&mut self) -> u64 {
        let done = self.completed_hw();
        while self.in_flight.front().is_some_and(|s| s.seq <= done) {
            self.in_flight.pop_front();
        }
        if self.in_flight.is_empty() {
            self.pb_put = 0;
        }
        done
    }

    /// Reserve `bytes` (256-byte aligned) in the pushbuffer ring without overwriting
    /// any in-flight range, plus all GPFIFO slots for the submission.
    ///
    /// On GB202 direct SYSMEM USERD channels, `USERD +0x88` (`GP_GET`) does not track
    /// PBDMA progress; `self.in_flight` tracks every submitted GPFIFO entry until its
    /// WFI semaphore completes, which strictly upper-bounds hardware GPFIFO occupancy.
    fn try_reserve(&mut self, bytes: usize, entries: usize) -> Result<Option<usize>, NvError> {
        let cap = self.push.len();
        let aligned = bytes.next_multiple_of(256);
        if aligned > cap {
            return Err(NvError::InvalidArg("GB202 pushbuffer submission exceeds ring capacity"));
        }
        if entries >= GPFIFO_ENTRIES as usize {
            return Err(NvError::InvalidArg("GB202 submission exceeds GPFIFO capacity"));
        }
        self.reclaim_finished();
        let occupied = self.in_flight.front().map_or(0, |s| (self.gp_put + GPFIFO_ENTRIES - s.gp_start) % GPFIFO_ENTRIES);
        if occupied as usize + entries >= GPFIFO_ENTRIES as usize {
            return Ok(None);
        }
        let overlaps = |lo: usize, hi: usize| {
            self.in_flight.iter().any(|s| lo < s.end && s.start < hi)
        };
        let at = if self.pb_put + aligned <= cap && !overlaps(self.pb_put, self.pb_put + aligned) {
            self.pb_put
        } else if !overlaps(0, aligned) {
            0
        } else {
            return Ok(None);
        };
        Ok(Some(at))
    }

    /// Submit `pb` (appending host WFI semaphore release of `self.seq + 1`),
    /// returning `Ok(Some(new_hw_seq))` or `Ok(None)` if ring/GPFIFO is full.
    fn try_submit(&mut self, tx: &T, pb: PushBuf) -> Result<Option<u64>, NvError> {
        self.try_submit_entries(tx, &[], &pb.bytes())
    }

    fn tail_words(&self) -> usize {
        if self.notify_irq { FENCE_TAIL_WORDS } else { pushbuf::RELEASE_WORDS }
    }

    // A latched source may signal once and then remain pending forever.
    // Repeat a successful probe with only a fresh WFI and non-stall method.
    fn initialize(&mut self, tx: &T, pb: PushBuf, cfg: &NvConfig, candidate: Option<u32>,
        (engine, vector): (&'static str, Option<u32>), events: &mut dyn FnMut() -> Result<(), NvError>,
    ) -> Result<Option<u32>, NvError> {
        let log = cfg.log_sink;
        irq::sample_channel(tx, &self.inst, vector, engine, "before", log);
        for (phase, methods) in [("after", pb), ("repeat", PushBuf::new())] {
            let before = tx.fence_snapshot(candidate).unwrap_or_else(|err| {
                if let Some(log) = log { log(&format!("[nv-rt] cannot read MSI-X entry 1 count ({err}), using semaphore completion")); }
                None
            });
            self.notify_irq = before.is_some();
            let f = self.try_submit(tx, methods)?.ok_or(NvError::InvalidArg("GB202 initialization ring unexpectedly full"))?;
            // Leave all other setup work quiet during the isolated probes.
            self.notify_irq = false;
            self.wait_hw(tx, None, events, f, cfg.rpc_timeout_ms, engine)?;
            let delivered = verified_irq(tx, before, engine, log);
            irq::sample_channel(tx, &self.inst, vector, engine, phase, log);
            if delivered.is_none() { return Ok(None) }
        }
        Ok(candidate)
    }

    // The resident entries and the transient WFI tail become visible under one GP_PUT.
    fn try_submit_entries(&mut self, tx: &T, resident: &[u64], methods: &[u8]) -> Result<Option<u64>, NvError> {
        let next_seq = self.seq + 1;
        let tail = pushbuf::fence_tail(self.va_sem, next_seq);
        let release = &tail[..self.tail_words()];
        let bytes = methods.len() + release.len() * 4;
        let aligned = bytes.next_multiple_of(256);
        let entries = resident.len() + 1;
        let Some(at) = self.try_reserve(aligned, entries)? else {
            return Ok(None);
        };
        self.push.write(at, methods)?;
        for (i, &word) in release.iter().enumerate() {
            self.push.write_u32(at + methods.len() + i * 4, word)?;
        }
        self.push.sync_range(at, bytes)?;

        let tail = gpfifo_entry(self.va_push + at as u64, (bytes / 4) as u32)?;
        let gp_start = self.gp_put;
        let mut put = gp_start;
        for entry in resident.iter().copied().chain(core::iter::once(tail)) {
            let offset = put as usize * 8;
            self.ring.write_u64(offset, entry)?;
            self.ring.sync_range(offset, 8)?;
            put = (put + 1) % GPFIFO_ENTRIES;
        }

        fence(Ordering::Release);
        self.userd.write_u32(USERD_GP_PUT, put)?;
        self.userd.sync_range(USERD_GP_PUT, 4)?;
        fence(Ordering::SeqCst);
        let _ = self.userd.read_u32(0)?;
        tx.bar0_write32(USERMODE_BASE + NV_USERMODE_NOTIFY_CHANNEL_PENDING, self.token);

        self.gp_put = put;
        self.pb_put = at + aligned;
        self.seq = next_seq;
        self.in_flight.push_back(RingSubmission { seq: next_seq, start: at, end: self.pb_put, gp_start });
        Ok(Some(next_seq))
    }

    fn wait_hw(
        &mut self,
        tx: &T,
        irq: Option<u32>,
        events: &mut dyn FnMut() -> Result<(), NvError>,
        target: u64,
        timeout_ms: u32,
        label: &'static str,
    ) -> Result<(), NvError> {
        if self.reclaim_finished() >= target { return Ok(()) }
        let deadline = tx.monotonic_ns().saturating_add(u64::from(timeout_ms) * 1_000_000);
        loop {
            let snapshot = tx.fence_snapshot(irq)?;
            if self.reclaim_finished() >= target {
                return Ok(());
            }
            events()?;
            let left = deadline.saturating_sub(tx.monotonic_ns());
            if left == 0 {
                return Err(NvError::GspTimeout(label));
            }
            tx.wait_fence_event(snapshot, left.div_ceil(1_000_000) as u32)?;
        }
    }
}

/// A boost lasts 300 s at GSP-RM. Work that keeps coming renews it well before then.
const BOOST_RENEW_NS: u64 = 60_000_000_000;
/// How long the GPU keeps its boosted clocks once no work of any kind goes out.
const IDLE_DROP_NS: u64 = 20_000_000_000;

/// The GPU's performance lease, as the submitting side keeps it. 3D, compute and video work all
/// hold it: the clocks drop back to idle only once none of them has gone out for `IDLE_DROP_NS`.
#[derive(Default)]
struct PerfLease {
    /// The last work that went out, while the lease is held.
    last_active: Option<u64>,
    last_boost: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoBoost {
    Start,
    Renew,
    Stop,
}

impl VideoBoost {
    /// What is left to ask for where `next` came before `self` had gone out. The video events that
    /// GSP-RM sees stay in pairs.
    fn then(self, next: Self) -> Option<Self> {
        match (self, next) {
            (Self::Start, Self::Stop) => None,
            (Self::Start, _) => Some(Self::Start),
            (Self::Stop, Self::Start) => Some(Self::Renew),
            _ => Some(next),
        }
    }
}

impl PerfLease {
    /// Work goes to the GPU at `now`: what the lease needs, if anything.
    fn submitted(&mut self, now: u64) -> Option<VideoBoost> {
        let start = self.last_active.replace(now).is_none();
        if !start && now.saturating_sub(self.last_boost) < BOOST_RENEW_NS { return None; }
        self.last_boost = now;
        Some(if start { VideoBoost::Start } else { VideoBoost::Renew })
    }

    /// Held, with no work gone out for `IDLE_DROP_NS` by `now`.
    fn idle(&self, now: u64) -> bool {
        self.last_active.is_some_and(|last| now.saturating_sub(last) >= IDLE_DROP_NS)
    }

    fn stopped(&mut self) -> Option<VideoBoost> {
        self.last_active.take().map(|_| VideoBoost::Stop)
    }
}

// Use the existing RPC 76 exchange so RC/NOCAT events interleaved with
// replies are drained. A rejected hint is optional, a channel fault is not.
struct PerfControls<F> {
    control: F,
    log: Option<fn(&str)>,
}

impl<F: FnMut(u32, &[u8]) -> Result<Vec<u8>, NvError>> PerfControls<F> {
    fn send(&mut self, cmd: u32, params: &[u8]) -> Result<Option<Vec<u8>>, NvError> {
        match (self.control)(cmd, params) {
            Ok(reply) => Ok(Some(reply)),
            Err(err @ NvError::GspRpc { .. }) => {
                if let Some(log) = self.log {
                    log(&format!("[nv-rt] optional perf control {cmd:#x} rejected: {err}"));
                }
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    fn query(&mut self, cmd: u32) -> Result<Option<u32>, NvError> {
        let Some(reply) = self.send(cmd, &[0; 4])? else { return Ok(None) };
        let Ok(bytes) = reply.try_into() else {
            if let Some(log) = self.log { log(&format!("[nv-rt] invalid perf reply for {cmd:#x}")); }
            return Ok(None);
        };
        Ok(Some(u32::from_le_bytes(bytes)))
    }

    fn query_current_pstate(&mut self) -> Result<u32, NvError> {
        Ok(self.query(wire::PERF_GET_CURRENT_PSTATE)?.unwrap_or(0))
    }

    fn query_power_state(&mut self) -> Result<Option<u32>, NvError> {
        self.query(wire::PERF_GET_POWERSTATE)
    }

    fn request_perf_boost(&mut self, duration_secs: u32) -> Result<(), NvError> {
        self.send(wire::PERF_BOOST, &wire::perf_boost(duration_secs))?;
        Ok(())
    }

    fn notify_video_event(&mut self, event: u32) -> Result<(), NvError> {
        self.send(wire::PERF_NOTIFY_VIDEOEVENT, &event.to_le_bytes())?;
        Ok(())
    }

    /// The performance state after it, where it changes that.
    fn run(&mut self, boost: VideoBoost, settle: impl FnOnce()) -> Result<Option<u32>, NvError> {
        if boost == VideoBoost::Stop {
            let stop = self.notify_video_event(wire::STREAM_4K_STOP);
            return stop.and(self.request_perf_boost(0)).map(|()| None);
        }
        if boost == VideoBoost::Start {
            let before = self.query_current_pstate()?;
            let power = self.query_power_state()?;
            if let Some(log) = self.log {
                let pwr = power.map_or_else(|| "unknown".to_owned(), |p| p.to_string());
                log(&format!("[nv-rt] pstate before boost: 0x{before:x} power={pwr}"));
            }
            if power == Some(1) { self.send(wire::PERF_SET_POWERSTATE, &[0; 4])?; }
        }
        self.request_perf_boost(300)?;
        if boost == VideoBoost::Start {
            self.notify_video_event(wire::STREAM_4K_START)?;
            settle();
        }
        Ok(Some(self.query_current_pstate()?))
    }
}

fn log_link_status(tx: &impl NvTransport, log: Option<fn(&str)>) {
    let Some(log) = log else { return };
    let Ok(Some(cap)) = crate::gsp_boot::gb202::boot::find_pci_capability(
        |off| tx.pci_cfg_read32(off), makepad_os_core::pci::PCI_CAP_ID_EXP,
    ) else { return };
    if let Ok(word) = tx.pci_cfg_read32(cap + 0x10) {
        if word != u32::MAX {
            let status = word >> 16;
            log(&format!("[nv-rt] PCIe Link Status: Gen{} x{}", status & 15, (status >> 4) & 63));
        }
    }
}

struct NvencOutput<'a, T: NvTransport> {
    gr_sem: Arc<DmaBuf<'a, T>>,
    ce_sem: Arc<DmaBuf<'a, T>>,
    sem: DmaBuf<'a, T>,
    status: DmaBuf<'a, T>,
    bitstream: Vec<DmaBuf<'a, T>>,
}

impl<T: NvTransport> NvencOutput<'_, T> {
    fn released(&self, slot: usize, payload: u32) -> Result<bool, NvError> {
        let off = slot * NV_SEM_STRIDE;
        self.sem.sync_range(off, 4)?;
        Ok(self.sem.read_u32(off)? == payload)
    }
}

/// Keeps coherent output pinned while the encoder worker waits without holding
/// the device lock. Only retiring a validated picture releases its input slot.
pub struct NvencTicket<'a, T: NvTransport> {
    tx: &'a T,
    output: Arc<NvencOutput<'a, T>>,
    headers: Arc<nvenc_gb202::H264Headers>,
    slot: usize,
    expect_sem: u32,
    gr_seq: u64,
    ce_seq: u64,
    submit_ns: u64,
    nv12_done_ns: Option<u64>,
    tile_done_ns: Option<u64>,
    enc_done_ns: Option<u64>,
    deadline_ns: u64,
    bitstream_cap: usize,
    status: Option<nvenc_gb202::CompletionStatus>,
    boost: Option<VideoBoostJob<'a, T>>,
}

impl<'a, T: NvTransport> NvencTicket<'a, T> {
    /// The boost that is due with this picture, to `run` on a thread that may wait for GSP-RM: the
    /// picture does not.
    pub fn take_boost(&mut self) -> Option<VideoBoostJob<'a, T>> {
        self.boost.take()
    }

    /// Poll the slot's own release word. A later frame may already have completed.
    pub fn poll_bitstream(&mut self, out: &mut Vec<u8>) -> Result<bool, NvError> {
        self.status = None;
        // These are host observations. If several releases have already passed,
        // their timestamps coincide. Never stall the pipeline to time a stage.
        let reached = |sem: &DmaBuf<'_, T>, seq| -> Result<bool, NvError> {
            sem.sync_range(0, 8)?;
            Ok(sem.read_u64(0)? >= seq)
        };
        let converted = self.nv12_done_ns.is_some() || reached(&self.output.gr_sem, self.gr_seq)?;
        let tiled = self.tile_done_ns.is_some() || reached(&self.output.ce_sem, self.ce_seq)?;
        let encoded = self.output.released(self.slot, self.expect_sem)?;
        let now = self.tx.monotonic_ns();
        let elapsed = now.saturating_sub(self.submit_ns);
        if converted || tiled || encoded { self.nv12_done_ns.get_or_insert(elapsed); }
        if tiled || encoded { self.tile_done_ns.get_or_insert(elapsed); }
        if !encoded {
            if now >= self.deadline_ns {
                return Err(NvError::GspTimeout("GB202 NVENC frame completion"));
            }
            return Ok(false);
        }
        self.enc_done_ns.get_or_insert(elapsed);
        let off = self.slot * STATUS_BYTES;
        self.output.status.sync_range(off, STATUS_RECORD_BYTES)?;
        let mut raw = [0; STATUS_RECORD_BYTES];
        self.output.status.read(off, &mut raw)?;
        let status = nvenc_gb202::CompletionStatus::parse(&raw, self.bitstream_cap)?;
        let idr = status.kind == FrameKind::Idr;
        out.clear();
        if idr {
            out.extend_from_slice(&self.headers.sps);
            out.extend_from_slice(&self.headers.pps);
        }
        let prefix = out.len();
        out.resize(prefix + status.bytes, 0);
        let start = self.slot * BS_CHUNKS;
        let buffers = &self.output.bitstream[start..start + BS_CHUNKS];
        for (dst, buf) in out[prefix..].chunks_mut(BS_CHUNK_BYTES).zip(buffers) {
            buf.sync_range(0, dst.len())?;
            buf.read(0, dst)?;
        }
        nvenc_gb202::validate_slice(idr, &out[prefix..])?;
        self.status = Some(status);
        Ok(true)
    }

    pub fn wait_bitstream(&mut self, out: &mut Vec<u8>) -> Result<(), NvError> {
        while !self.poll_bitstream(out)? {
            self.tx.delay_us(100);
        }
        Ok(())
    }
}

struct NvencInputs {
    va_pitch_nv12: [u64; NVENC_SLOTS],
    ce_tile_seq: [u64; NVENC_SLOTS],
}

impl NvencInputs {
    /// From one slot's picture to the next: both start on a MiB.
    fn stride(bytes: usize) -> usize {
        bytes.next_multiple_of(0x10_0000)
    }

    fn new(base: u64, stride: usize) -> Self {
        Self {
            va_pitch_nv12: std::array::from_fn(|i| base + (i * stride) as u64),
            ce_tile_seq: [0; NVENC_SLOTS],
        }
    }

    // GR orders the render pass. Acquire its detile and this slot's last
    // pitch read without serializing conversion behind the other slot.
    fn acquire(&self, pb: &mut PushBuf, slot: usize, wait_ce_seq: u64, releases: &[u32; NVENC_SLOTS]) -> u64 {
        push_sem_wait_64(pb, SUBCH_COMPUTE, VA_CE_SEM, self.ce_tile_seq[slot].max(wait_ce_seq));
        push_sem_wait_32(pb, SUBCH_COMPUTE, VA_NV_SEM + (slot * NV_SEM_STRIDE) as u64, releases[slot]);
        self.va_pitch_nv12[slot]
    }
}

struct NvencRuntime<'a, T: NvTransport> {
    inputs: NvencInputs,
    va_nv12_code: u64,
    nv12_desc: QmdKernelDesc,
    nv12_layout: ComputeLayout,
    ring: DmaBuf<'a, T>,
    push: DmaBuf<'a, T>,
    userd: DmaBuf<'a, T>,
    setup: DmaBuf<'a, T>,
    setup_scratch: Vec<u8>,
    output: Arc<NvencOutput<'a, T>>,
    rc: DmaBuf<'a, T>,
    _zero_aux: DmaBuf<'a, T>,
    releases: [u32; NVENC_SLOTS],
    _inst: DmaBuf<'a, T>,
    _mthd: DmaBuf<'a, T>,
    token: u32,
    gp_put: u32,
    session: Gb202NvencSession,
    recover_after: Option<(u64, u64)>,
}

impl<'a, T: NvTransport> NvencRuntime<'a, T> {
    /// Starts a fresh IDR sequence of `format`, once all readers and hardware writes have
    /// retired: after an invalid reference, which also invalidates its successors, or at
    /// another picture size or rate. False while one of them is still at work.
    fn restart(&mut self, format: [u32; 3]) -> Result<bool, NvError> {
        if Arc::strong_count(&self.output) != 1 { return Ok(false) }
        for (slot, &value) in self.releases.iter().enumerate() {
            if !self.output.released(slot, value)? { return Ok(false) }
        }
        self.session.restart(format)?;
        nvenc_gb202::initialize_rc(&mut self.setup_scratch[..RC_BYTES])?;
        self.rc.write(0, &self.setup_scratch[..RC_BYTES])?;
        self.rc.sync_range(0, RC_BYTES)?;
        for (slot, value) in self.releases.iter_mut().enumerate() {
            self.output.sem.write_u32(slot * NV_SEM_STRIDE, 0)?;
            *value = 0;
        }
        self.output.sem.sync_range(0, NVENC_SLOTS * NV_SEM_STRIDE)?;
        self.recover_after = None;
        Ok(true)
    }

    fn kick(&mut self, tx: &T, slot: usize, words: &[u32], release: u32) -> Result<(), NvError> {
        let off = slot * NV_PUSH_STRIDE;
        let raw: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        if raw.len() > NV_PUSH_STRIDE {
            return Err(NvError::InvalidArg("GB202 NVENC pushbuffer overflow"));
        }
        self.push.write(off, &raw)?;
        self.push.sync_range(off, raw.len())?;
        let entry = nvenc_gb202::channel_segment(GpuPtr(VA_NV_PUSH + off as u64), words.len() as u32)?;
        let ring_off = (self.gp_put % GPFIFO_ENTRIES) as usize * 8;
        self.ring.write_u64(ring_off, entry)?;
        self.ring.sync_range(ring_off, 8)?;
        // Only a published entry can signal a new release.
        self.releases[slot] = release;
        self.gp_put = (self.gp_put + 1) % GPFIFO_ENTRIES;

        fence(Ordering::Release);
        self.userd.write_u32(USERD_GP_PUT, self.gp_put)?;
        self.userd.sync_range(USERD_GP_PUT, 4)?;
        fence(Ordering::SeqCst);
        let _ = self.userd.read_u32(0)?;
        tx.bar0_write32(USERMODE_BASE + NV_USERMODE_NOTIFY_CHANNEL_PENDING, self.token);

        Ok(())
    }

    fn wait_idle(&self, tx: &T, events: &mut dyn FnMut() -> Result<(), NvError>, timeout_ms: u32) -> Result<(), NvError> {
        let deadline = tx.monotonic_ns().saturating_add(u64::from(timeout_ms) * 1_000_000);
        for (slot, &value) in self.releases.iter().enumerate() {
            while !self.output.released(slot, value)? {
                events()?;
                if tx.monotonic_ns() >= deadline {
                    return Err(NvError::GspTimeout("GB202 NVENC idle"));
                }
                tx.delay_us(100);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct PreCoreWindow {
    window: u32,
    fmt_bounds: u32,
    use_bounds: u32,
    phys_mask: u32,
    iso_hi: u32,
    iso_lo: u32,
    planar0: u32,
}

impl PreCoreWindow {
    fn restore_target(self, fallback_pitch: u32) -> (u64, u32) {
        let addr = ((u64::from(self.iso_hi & 0x1ff) << 32) | u64::from(self.iso_lo & !0xffu32)) << 8;
        let blocks = self.planar0 & 0x3fff;
        let pitch = if blocks != 0 { blocks * 64 } else { fallback_pitch };
        (addr, pitch)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowRestore {
    Surface,
    Unbound,
    Unowned,
}

struct PendingFlip {
    seq: u64,
    slot: usize,
    /// The first flip on fresh channels: no flip before it has a release to wait for.
    first: bool,
    want_iso: (u32, u32),
    surface: hdmi::ScanSurface,
    phase_b: bool,
}

struct DisplayCore<'a, T: NvTransport> {
    pb: DmaBuf<'a, T>,
    put_reg: u32,
    put: u32,
}

struct ActiveDispChannels<'a, T: NvTransport> {
    cursor: Option<cursor::CursorPlane<'a, T>>,
    win_pb: DmaBuf<'a, T>,
    core_notif: DmaBuf<'a, T>,
    win_sync: DmaBuf<'a, T>,
    win_put_reg: u32,
    win_put: u32,
    submitted: u64,
    in_flight: Option<PendingFlip>,
    /// The caller's picture on the window: `None` while it is the firmware's.
    shown: Option<hdmi::ScanSurface>,
    /// No flip of the caller's was released on these channels since they opened or since a
    /// modeset: the next one latches by its notifier, not by its predecessor's release.
    fresh: bool,
}

struct DispRuntime<'a, T: NvTransport> {
    head: u32,
    display_id: u32,
    sor: u32,
    window: u32,
    /// The size of the mode on the screen.
    vp_w: u32,
    vp_h: u32,
    restore: WindowRestore,
    /// Valid only for a window with a firmware surface.
    gop_addr: u64,
    gop_pitch: u32,
    gop_w: u32,
    gop_h: u32,
    /// The format of the pictures the caller flips, from `ensure_scanout`.
    scan_format: SurfaceFormat,
    snapshot: HeadMirrorSnapshot,
    pre_core_fmt: u32,
    pre_core_use: u32,
    pre_core_phys: u32,
    state: ScanoutState,
    completed: u64,
    channels: Option<ActiveDispChannels<'a, T>>,
    /// The monitor and its modes, from the first `ensure_scanout` on.
    inventory: Option<hdmi::DispInventory>,
    policy: disp_gb202::DisplayPolicy,
}

struct BootHolder<'a, T: NvTransport> {
    guest: Option<guest::Setup>,
    guard: Option<R570GspGuard<'a, T>>,
    irq_fence: Option<u32>,
    display_probe: irq::DisplayProbe,
    rm: OwnedRm,
    log: Option<fn(&str)>,
    user_pt: Option<SparsePageTables<'a, T>>,
    ce: Option<RingChannel<'a, T>>,
    ce_staging: Option<ce::Staging<'a, T>>,
    gr: Option<RingChannel<'a, T>>,
    gr_qmd: Option<DmaBuf<'a, T>>,
    gr_cbuf0: Option<DmaBuf<'a, T>>,
    nvenc: Option<NvencRuntime<'a, T>>,
}

impl<T: NvTransport> Drop for BootHolder<'_, T> {
    fn drop(&mut self) {
        if let Some(mut guard) = self.guard.take() {
            if let Some(log) = self.log {
                log("[nv-rt] GB202 runtime boot aborted, running cooperative unload before freeing DMA");
            }
            let _ = self.rm.release(guard.rpc_mut());
            let _ = guard.cooperative_shutdown(true);
        }
    }
}

struct NvencInitParams {
    format: [u32; 3],
    nv_eng: crate::nvenc_gb202::NvencEngine,
    nv_rl: u32,
    nv_ctx_bytes: u32,
    method_bytes: u32,
    method_cap: usize,
    va_nv12_code: u64,
    nv12_desc: QmdKernelDesc,
    nv12_layout: ComputeLayout,
    timeout_ms: u32,
}

struct GspLink<'a, T: NvTransport> {
    /// `None` once GSP-RM is unloaded.
    guard: Option<R570GspGuard<'a, T>>,
    /// The channel fault that a boost's exchange took in, for the next look at the events to report.
    fault: Option<NvError>,
}

struct GspShared<'a, T: NvTransport> {
    link: Mutex<GspLink<'a, T>>,
    /// Held while a boost goes out, for milliseconds: one at a time.
    boosting: Mutex<()>,
    /// What the boosts asked for since the last one went out add up to.
    due: Mutex<Option<VideoBoost>>,
    /// The GPU's performance state after the last boost, `0` once the lease is released.
    pstate: AtomicU32,
}

/// GSP-RM and the queue it is spoken to through. It has a lock of its own, apart from the device's:
/// another thread renews the performance lease through it, which takes milliseconds, while frames
/// go on being submitted. Locks are taken in the order device, `boosting`, then `due` or `link`.
struct Gsp<'a, T: NvTransport>(Arc<GspShared<'a, T>>);

impl<'a, T: NvTransport> Gsp<'a, T> {
    fn new(guard: Option<R570GspGuard<'a, T>>) -> Self {
        Self(Arc::new(GspShared {
            link: Mutex::new(GspLink { guard, fault: None }), boosting: Mutex::new(()), due: Mutex::new(None),
            pstate: AtomicU32::new(0),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, GspLink<'a, T>> {
        self.0.link.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn boosting(&self) -> MutexGuard<'_, ()> {
        self.0.boosting.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn due(&self) -> MutexGuard<'_, Option<VideoBoost>> {
        self.0.due.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn ask(&self, boost: VideoBoost) {
        let mut due = self.due();
        *due = due.map_or(Some(boost), |before| before.then(boost));
    }

    /// Takes GSP-RM out for its unloading, once a boost that is going out is through. The jobs
    /// still to come find nothing to do.
    fn close(&self) -> Option<R570GspGuard<'a, T>> {
        let _turn = self.boosting();
        *self.due() = None;
        self.lock().guard.take()
    }

    /// The queue to the runtime's GSP-RM, which is up for as long as the runtime is.
    fn rpc_mut(&self) -> GspQueue<'_, 'a, T> { GspQueue(self.lock()) }
}

struct GspQueue<'l, 'a, T: NvTransport>(MutexGuard<'l, GspLink<'a, T>>);

impl<'a, T: NvTransport> std::ops::Deref for GspQueue<'_, 'a, T> {
    type Target = GspRpcChannel<'a, T>;
    fn deref(&self) -> &Self::Target { self.0.guard.as_ref().expect("GSP-RM outlives the runtime").rpc() }
}

impl<T: NvTransport> std::ops::DerefMut for GspQueue<'_, '_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target { self.0.guard.as_mut().expect("GSP-RM outlives the runtime").rpc_mut() }
}

/// The runtime's RM objects, reached through the queue it shares.
struct SharedRm(OwnedRm);

impl SharedRm {
    fn with_rpc<'a, T: NvTransport, R>(
        &mut self, mut queue: GspQueue<'_, 'a, T>, run: impl for<'r> FnOnce(&mut Objects<'r, 'a, T>) -> Result<R, NvError>,
    ) -> Result<R, NvError> {
        self.0.with_rpc(&mut *queue, run)
    }
}

/// Takes in what GSP-RM has posted, a channel's fault among it. While another thread is in an
/// exchange there is nothing to do: that takes the events in too.
fn channel_events<T: NvTransport>(gsp: &Gsp<'_, T>, rm: &mut SharedRm) -> Result<(), NvError> {
    let mut link = match gsp.0.link.try_lock() {
        Ok(link) => link,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(TryLockError::WouldBlock) => return Ok(()),
    };
    if let Some(err) = link.fault.take() { return Err(err); }
    // A reply, boost or guest worker may have consumed the original
    // error. The receiver latches only faults without a verified owner.
    if link.guard.as_ref().is_some_and(|guard| guard.rpc().rc_faulted) {
        return Err(NvError::Mmu("unclassified GB202 channel fault"));
    }
    rm.with_rpc(GspQueue(link), |objs| objs.check_channel_events())
}

/// The same while the runtime boots and nobody shares the link yet.
fn boot_events<T: NvTransport>(rm: &mut OwnedRm, guard: &mut R570GspGuard<'_, T>) -> Result<(), NvError> {
    rm.with_rpc(guard.rpc_mut(), |objs| objs.check_channel_events())
}

/// Something is due to the GPU's performance lease: `run` asks GSP-RM for it, without the device
/// lock and on a thread that may wait. It asks for all that is due by then, so boosts go out in the
/// order they came up in, whichever thread runs which job, and a later job may find nothing.
pub struct VideoBoostJob<'a, T: NvTransport> {
    gsp: Gsp<'a, T>,
    log: Option<fn(&str)>,
}

impl<T: NvTransport> VideoBoostJob<'_, T> {
    pub fn run(&self) -> Result<(), NvError> {
        self.run_then(|| {})
    }

    fn run_then(&self, settle: impl FnOnce()) -> Result<(), NvError> {
        let _turn = self.gsp.boosting();
        let Some(boost) = self.gsp.due().take() else { return Ok(()) };
        // Each control takes the queue for itself, so others get in between.
        let result = PerfControls {
            control: |cmd, params: &[u8]| {
                let mut link = self.gsp.lock();
                link.guard.as_mut().ok_or(NvError::NoDevice)?.rpc_mut().rm_control(CLIENT, SUBDEVICE, cmd, params)
            },
            log: self.log,
        }.run(boost, settle);
        match result {
            Ok(after) => {
                // Once per change: a renewal that keeps the clocks where they are says nothing.
                let before = self.gsp.0.pstate.swap(after.unwrap_or(0), Ordering::Relaxed);
                if let (Some(log), true) = (self.log, before != after.unwrap_or(0)) {
                    match after {
                        None => log(&format!("[nv-rt] pstate 0x{before:x} -> idle clocks: the performance lease is released")),
                        Some(after) => log(&format!("[nv-rt] pstate 0x{before:x} -> 0x{after:x} ({boost:?})")),
                    }
                }
            }
            Err(err) => {
                if let Some(log) = self.log { log(&format!("[nv-rt] perf boost {boost:?} failed: {err}")); }
                // A channel's fault is the device's. The boost itself is a hint it can do without.
                let mut link = self.gsp.lock();
                if link.guard.as_ref().is_some_and(|guard| guard.rpc().rc_faulted) { link.fault.get_or_insert_with(|| err.clone()); }
                return Err(err);
            }
        }
        Ok(())
    }
}

impl<'a, T: NvTransport> crate::NvDevice<'a, T> {
    /// The video stream is over: what is left to tell GSP-RM, if nothing else holds the GPU's
    /// performance lease either. Otherwise `poll_events` releases it once all work is idle.
    pub fn nvenc_stop(&mut self) -> Option<VideoBoostJob<'a, T>> {
        match &mut self.backend {
            crate::DeviceBackend::Gb202(rt) => rt.nvenc_stop(),
            crate::DeviceBackend::Mock(_) => None,
        }
    }

    /// The boost that 3D or compute work made due to the GPU's performance lease since the last
    /// call: `run` it on a thread that may wait for GSP-RM, never under the device lock. A
    /// submission never waits for it. `None` while nothing is due.
    pub fn take_perf_boost_job(&mut self) -> Option<VideoBoostJob<'a, T>> {
        match &mut self.backend {
            crate::DeviceBackend::Gb202(rt) => rt.take_perf_boost_job(),
            crate::DeviceBackend::Mock(_) => None,
        }
    }

    /// Logical domains issue ordered draws into the same physical GR FIFO.
    pub fn shared_graphics_queue(&self) -> bool {
        matches!(self.backend, crate::DeviceBackend::Gb202(_))
    }

    /// Release a retired allocation while retaining reusable image translations.
    pub fn recycle_vram(&mut self, ptr: GpuPtr) -> Result<(), NvError> {
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.release_extent(ptr, true)
        }
        self.free_vram(ptr)
    }

    /// A naturally tiled image, charged in whole pages and freed by `free_vram`.
    pub fn alloc_surface_vram(&mut self, bytes: u64, align: u64) -> Result<GpuPtr, NvError> {
        if bytes == 0 || !align.is_power_of_two() {
            return Err(NvError::InvalidArg("invalid image allocation"));
        }
        match &mut self.backend {
            crate::DeviceBackend::Gb202(rt) => rt.alloc_surface_vram(bytes, align),
            crate::DeviceBackend::Mock(m) => {
                let off = m.heap.regions.iter_mut().find_map(|(base, heap)| {
                    heap.alloc_extent(bytes, align).map(|offset| *base + offset)
                }).ok_or(NvError::VramOutOfMemory)?;
                Ok(GpuPtr(m.heap.va + off))
            }
        }
    }

    /// One packed band of a texture update. The original image base and block
    /// height are invariant across partial rows, staging bands and retries.
    pub fn try_upload_image_on(
        &mut self, id: DomainChannelId, staging: PinnedId, offset: u64,
        image: &Surface3d, [x, y, row_bytes, rows]: [u32; 4],
    ) -> Result<Option<u64>, NvError> {
        let (base, size) = self.domain_pinned_range(id, staging)?;
        let bpp = image.format.bytes_per_texel();
        let x = x.checked_mul(bpp).ok_or(NvError::InvalidArg("image origin overflow"))?;
        if row_bytes == 0 || rows == 0 || row_bytes % bpp != 0
            || x.checked_add(row_bytes).is_none_or(|end| end > image.w * bpp)
            || y.checked_add(rows).is_none_or(|end| end > image.h)
            || offset.checked_add(u64::from(row_bytes) * u64::from(rows)).is_none_or(|end| end > size) {
            return Err(NvError::InvalidArg("upload outside image or staging"));
        }
        let mut pb = PushBuf::new();
        if let crate::DeviceBackend::Gb202(rt) = &self.backend {
            if rt.faulted.is_some() { return Err(NvError::Mmu("GB202 channel faulted")) }
            if !rt.domains[&id.0].vram_maps.get(&image.ptr.0).is_some_and(|&(len, rw)| rw && image.byte_len() <= len) {
                return Err(NvError::InvalidArg("image outside writable domain memory"));
            }
            push_sem_wait_64(&mut pb, SUBCH_COPY, VA_GR_SEM, rt.gr.seq);
        }
        let mut copy = BlockLinearCopy::image(image, base + offset, row_bytes)?;
        copy.width_bytes = row_bytes;
        copy.height_lines = rows;
        copy.origin_y = y;
        ce::ce_copy_pitch_to_bl_at(&mut pb, copy, x);
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend {
            push_membar(&mut pb, SUBCH_COPY, false);
            let Some(seq) = rt.ce.try_submit(rt.tx, pb)? else { return Ok(None) };
            return rt.record_domain_ce(id, seq).map(Some);
        }
        self.try_submit_runs(id, crate::Ring::Push, &[&pb.words])
    }

    /// `upload_on` for several `(offset, dst, len)` copies out of one staging buffer, behind one
    /// doorbell. With `wait_gr` they wait for the 3D and compute work submitted so far, as
    /// `upload_on`'s do. Without it they may overlap that work: only for destinations none of it
    /// reads or writes, such as a ring slot whose last reader has retired. `Ok(None)` is busy.
    pub fn try_upload_batch_on(
        &mut self, id: DomainChannelId, staging: PinnedId, copies: &[(u64, GpuPtr, u64)], wait_gr: bool,
    ) -> Result<Option<u64>, NvError> {
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.try_upload_batch_on(id, staging, copies, wait_gr);
        }
        let (base, size) = self.domain_pinned_range(id, staging)?;
        let mut pb = PushBuf::new();
        encode_uploads(&mut pb, base, size, copies)?;
        self.try_submit_runs(id, crate::Ring::Push, &[&pb.words])
    }
}

fn encode_uploads(pb: &mut PushBuf, base: u64, size: u64, copies: &[(u64, GpuPtr, u64)]) -> Result<(), NvError> {
    if copies.is_empty() { return Err(NvError::InvalidArg("an empty upload batch")) }
    for &(offset, dst, len) in copies {
        if len == 0 || offset.checked_add(len).is_none_or(|end| end > size)
            || dst.0.checked_add(len).is_none_or(|end| end >> 49 != 0) {
            return Err(NvError::InvalidArg("upload outside staging or GPU address space"));
        }
        ce::ce_copy(pb, base + offset, dst.0, len);
    }
    Ok(())
}

/// Persistent bare-metal GB202 runtime owned by `NvDevice`.
///
/// `guard` stops PCI BusMaster when it goes, which must be before any DMA buffer or
/// `SparsePageTables` below it is returned to the OS. A boost job may still share it, so `shutdown`
/// and `drop` take it out of the link first.
pub(crate) struct Gb202Runtime<'a, T: NvTransport> {
    pub(crate) guests: Option<Arc<guest::Device<'a, T>>>,
    guard: Gsp<'a, T>,
    pub(crate) irq_fence: Option<u32>,
    display_probe: irq::DisplayProbe,
    rm: SharedRm,
    user_pt: SparsePageTables<'a, T>,
    tx: &'a T,
    log: Option<fn(&str)>,
    rpc_timeout_ms: u32,
    ce: RingChannel<'a, T>,
    pub(super) ce_staging: ce::Staging<'a, T>,
    gr: RingChannel<'a, T>,
    gr_qmd: DmaBuf<'a, T>,
    gr_cbuf0: DmaBuf<'a, T>,
    nvenc: Option<NvencRuntime<'a, T>>,
    perf: PerfLease,
    /// 3D or compute work made a boost due, for `take_perf_boost_job` to hand out.
    boost_due: bool,
    disp: Box<DispRuntime<'a, T>>,
    other_heads: Vec<Box<DispRuntime<'a, T>>>,
    layout: makepad_os_core::display_layout::DisplayLayout,
    disp_core: Option<DisplayCore<'a, T>>,
    heap_phys: u64,
    vram_heap: VramAllocator,
    frame_pool: VramPagePool,
    virtual_vram: VirtualVram,
    // Preserve ownership if a mapping failed and its TLB invalidation needs a retry.
    pending_unmap: Option<VirtualVramAlloc>,
    vram_allocs: BTreeMap<u64, u64>, // va -> len
    pinned_va_heap: VramAllocator,
    pinned: BTreeMap<u32, Arc<GpuBuf<'a, T>>>,
    next_pinned: u32,
    domains: BTreeMap<u32, DomainSlot>,
    private: BTreeMap<u64, PrivateMapping<'a, T>>,
    sm_count: u32,
    qmd_put: usize,
    cbuf_put: usize,
    batch_gr: u64,
    launch_put: usize,
    launch_gr: [u64; LAUNCH_SLOTS],
    retired_local: VecDeque<(u64, GpuPtr)>,
    #[cfg(test)]
    drains: u64,
    #[cfg(test)]
    pinned_allocations: u64,
    handoff: u64,
    next_domain: u32,
    next_fence: u64,
    ch0_pending: VecDeque<FenceEntry>,
    ch0_completed: u64,
    ch0_last: u64,
    faulted: Option<u64>,
    pipelines: BTreeMap<u32, PipelineEntry>,
    next_pipeline: u32,
    local_mem: Option<LocalStore>,
    // GR0 is shared by logical domains. Switch state only on a successful submit.
    active_3d: Option<DomainChannelId>,
    init_3d: PushBuf,
    setup_3d: PushBuf,
    frame_3d: Vec<u8>,
    last_gr_ce_wait: u64,
}

// A programmed PCI table does not guarantee delivery through the GPU
// interrupt tree. Test each engine after its first WFI semaphore is visible.
fn verified_irq<T: NvTransport>(tx: &T, before: Option<(u32, u32)>, engine: &str, log: Option<fn(&str)>) -> Option<u32> {
    let (irq, seq) = before?;
    // Let an MSI already in transit reach the host after the DMA write.
    match tx.wait_irq(irq, seq, 1) {
        Ok(next) if next != seq => {
            if let Some(log) = log { log(&format!("[nv-rt] {engine} MSI-X entry 1 count {seq} -> {next}")); }
            Some(irq)
        }
        _ => {
            if let Some(log) = log { log(&format!("[nv-rt] {engine} MSI-X entry 1 silent, using semaphore completion")); }
            None
        }
    }
}

fn bar0_checked<T: NvTransport>(tx: &T, off: u32) -> Result<u32, NvError> {
    let v = tx.bar0_read32(off);
    if is_pri_invalid(v) {
        return Err(NvError::InvalidArg("GB202 inaccessible BAR0 register"));
    }
    Ok(v)
}

fn query_disp_common<T: NvTransport>(rm: &mut Objects<'_, '_, T>, q: DispQuery) -> Result<DispReply, NvError> {
    let (cmd, req) = q.request(0)?;
    let reply = rm.control(DISP_COMMON, cmd, &req)?;
    q.parse_reply(0, &reply)
}

fn query_or_info<T: NvTransport>(rm: &mut Objects<'_, '_, T>, display_id: u32) -> Result<(u32, u32), NvError> {
    let mut req = [0u8; 56];
    req[4..8].copy_from_slice(&display_id.to_le_bytes());
    let p = rm.control(DISP_COMMON, SPECIFIC_OR_GET_INFO, &req)?;
    if p.len() != 56 || le32(&p, 0) != 0 || le32(&p, 4) != display_id {
        return Err(NvError::FirmwareBad("invalid SPECIFIC_OR_GET_INFO reply"));
    }
    Ok((le32(&p, 0x08), le32(&p, 0x0c))) // (sor_index, or_type)
}

fn idle_channel_req(channel: DispChannel, timeout_ms: u32) -> [u8; 28] {
    let inst = match channel {
        DispChannel::Core => 0,
        DispChannel::Window(w) | DispChannel::WindowImmediate(w) => w,
        DispChannel::CursorImmediate(h) => h,
    };
    let mut req = [0u8; 28];
    req[4..8].copy_from_slice(&channel.class().to_le_bytes());
    req[8..12].copy_from_slice(&inst.to_le_bytes());
    req[12..16].copy_from_slice(&1u32.to_le_bytes());
    req[20..24].copy_from_slice(&timeout_ms.to_le_bytes());
    req
}

fn viewport_from_mirror(snapshot: &HeadMirrorSnapshot) -> Result<(u32, u32, u32), NvError> {
    let vp_in = snapshot.words[6];
    let mut w = vp_in & 0x7fff;
    let mut h = (vp_in >> 16) & 0x7fff;
    if w == 0 || h == 0 {
        let t = snapshot.timing();
        w = t.blank_start[0].saturating_sub(t.blank_end[0]);
        h = t.blank_start[1].saturating_sub(t.blank_end[1]);
    }
    if !(1..=8192).contains(&w) || !(1..=8192).contains(&h) {
        return Err(NvError::FirmwareBad("GB202 armed head mirror reports invalid viewport dimensions"));
    }
    let pitch = (w * 4).next_multiple_of(64);
    Ok((w, h, pitch))
}

fn armed_window_iso<T: NvTransport>(tx: &T, window: u32) -> Result<(u32, u32), NvError> {
    let armed = DispChannel::Window(window).userd_base()? + 0x800;
    Ok((
        bar0_checked(tx, armed + nvca7e::SET_SURFACE_ADDRESS_HI_ISO_0)?,
        bar0_checked(tx, armed + nvca7e::SET_SURFACE_ADDRESS_LO_ISO_0)?,
    ))
}

fn read_notifier_at<T: NvTransport>(buf: &DmaBuf<'_, T>, off: usize) -> Result<DispNotifier, NvError> {
    buf.sync_range(off, 16)?;
    let mut raw = [0u8; 16];
    buf.read(off, &mut raw)?;
    DispNotifier::parse(&raw)
}

fn read_semaphore_at<T: NvTransport>(buf: &DmaBuf<'_, T>, off: usize) -> Result<u64, NvError> {
    buf.sync_range(off, 8)?;
    buf.read_u64(off)
}

fn write_disp_words_ring<T: NvTransport>(
    buf: &DmaBuf<'_, T>, cur_put: u32, words: &[u32],
) -> Result<u32, NvError> {
    let raw: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    if raw.len() + 4 >= DISP_PB_BYTES {
        return Err(NvError::InvalidArg("display flip pushbuffer exceeds 16 KiB ring"));
    }
    let cur = cur_put as usize;
    let start = if cur + raw.len() + 4 <= DISP_PB_BYTES {
        cur
    } else {
        // Emit DMA_JUMP(0) at `cur_put` and write new packet at offset 0.
        let mut jmp = DispPushBuf::new();
        jmp.jump(0)?;
        buf.write(cur, &jmp.words[0].to_le_bytes())?;
        buf.sync_range(cur, 4)?;
        0
    };
    buf.write(start, &raw)?;
    buf.sync_range(start, raw.len())?;
    let next = (start + raw.len()) as u32;
    DISP_PB_SIZE.dword_index(next)?;
    Ok(next)
}

fn vram_fb1_window(info: &R570StaticInfo, budget: u64) -> Result<u64, NvError> {
    let free = info.fb_regions.get(1).ok_or(NvError::FirmwareBad("missing GB202 FB[1]"))?;
    let lo = free.base.max(GOP_END);
    let hi = free.limit;
    if free.b_protected || free.reserved != 0 || hi >= info.fb_length
        || info.fb_regions.iter().enumerate().any(|(i, r)| i != 1 && r.base <= hi && lo <= r.limit)
        || [info.bar1_pde_base, info.bar2_pde_base, info.non_wpr_heap_offset, info.frts_offset]
            .into_iter().any(|off| (lo..=hi).contains(&off))
    {
        return Err(NvError::FirmwareBad("GB202 FB[1] unavailable or overlaps reserved memory"));
    }
    let base = lo.checked_add(0x0200_0000)
        .and_then(|v| v.checked_next_multiple_of(0x0400_0000))
        .ok_or(NvError::FirmwareBad("GB202 VRAM base wraps"))?;
    let end = base.checked_add(budget - 1).ok_or(NvError::FirmwareBad("GB202 VRAM budget wraps"))?;
    if end > hi {
        return Err(NvError::VramOutOfMemory);
    }
    Ok(base)
}

impl<'a, T: NvTransport> Gb202Runtime<'a, T> {
    /// Boot GSP 570.144, bring up `COPY4` + `GR0` (`0xcec0`/`0xce97`) + `NVENC0` (`0xcfb7`)
    /// + NvDisplay 5.0 discovery, and return `(Gb202Runtime, GpuInfo)`.
    pub(crate) fn boot(
        tx: &'a T, bundle: GspFirmwareBundle<'_>, cfg: &NvConfig,
    ) -> Result<(Self, GpuInfo), NvError> {
        let log = cfg.log_sink;
        let pci = tx.pci_desc();
        log_gfw_boot_progress("pre-cot", tx, log);
        let (guard, static_info) = boot_r570_persistent(tx, bundle, cfg)?;
        log_gfw_boot_progress("post-gsp-init", tx, log);
        let boot0 = tx.bar0_read32(NV_PMC_BOOT_0);
        let boot42 = tx.bar0_read32(NV_PMC_BOOT_42);
        let arch = GpuArch::from_boot42(boot42)?;
        let boot_mode = arch.boot_mode();

        let mut holder = BootHolder {
            guest: None,
            guard: Some(guard),
            irq_fence: None,
            display_probe: irq::DisplayProbe { host: crate::route_irq(tx, &pci, crate::regs::IRQ_ENTRY_FENCE, log), vectors: None },
            rm: OwnedRm::new(CLIENT),
            log,
            user_pt: None,
            ce: None,
            ce_staging: None,
            gr: None,
            gr_qmd: None,
            gr_cbuf0: None,
            nvenc: None,
        };
        let (disp, heap_phys, sm_count, ce_token) = Self::boot_inner(tx, &mut holder, &static_info, cfg)?;
        // FB[1] was checked for reserved overlaps by vram_fb1_window. The
        // dynamic pool starts beyond every fixed context, scanout and I-cache guard.
        let frame_base = heap_phys + HEAP_BYTES;
        let fb_end = static_info.fb_regions[1].limit + 1;
        let usable_end = NvConfig::usable_framebuffer(static_info.fb_length);
        let bytes = fb_end.min(usable_end).saturating_sub(frame_base).min(cfg.vram_heap_bytes);
        let frame_pool = VramPagePool::new(frame_base, bytes);
        let mut rt = Self::from_channels(tx, holder, cfg, disp, heap_phys, sm_count, frame_pool);
        if rt.nvenc.is_some() {
            log_link_status(tx, log);
            if let Err(err) = rt.boost_at_boot() {
                let _ = rt.shutdown();
                return Err(err);
            }
            log_link_status(tx, log);
        }
        let nvenc_class = rt.nvenc.as_ref().map(|_| NV_CFB7_VIDEO_ENCODER);
        let disp_set = Ok(crate::disp::DispClassSet {
            root: NVCA70_DISPLAY,
            caps: NVCA73_DISP_CAPABILITIES,
            core: NVCA7D_CORE_CHANNEL_DMA,
            window: NVCA7E_WINDOW_CHANNEL_DMA,
            put_ptr_bits: 14,
        });
        let info = GpuInfo {
            pci,
            boot0,
            boot42,
            arch,
            boot_mode,
            vram_bytes: static_info.fb_length,
            sm_count,
            cc_major: 12,
            cc_minor: 0,
            compute_class: BLACKWELL_COMPUTE_B,
            copy_class: BLACKWELL_DMA_COPY_B,
            gpfifo_class: BLACKWELL_CHANNEL_GPFIFO_B,
            usermode_class: BLACKWELL_USERMODE_A,
            threed_class: Some(BLACKWELL_B),
            nvenc_class,
            disp: disp_set,
            usermode_offset: USERMODE_BASE,
            chid: FIRST_HW_CHID,
            work_submit_token: ce_token,
        };
        if let Some(log) = log {
            log(&format!(
                "[nv-rt] GB202 runtime LIVE: {}x{} (win={} head={} sor={}) sms={sm_count} heap={}MiB nvenc={} interval_ns={:?}",
                rt.disp.vp_w, rt.disp.vp_h, rt.disp.window, rt.disp.head, rt.disp.sor,
                rt.free_vram_bytes() >> 20, rt.nvenc.is_some(), rt.scanout_interval_ns()
            ));
        }
        Ok((rt, info))
    }

    fn from_channels(tx: &'a T, mut holder: BootHolder<'a, T>, cfg: &NvConfig,
        heads: heads::Heads<'a, T>, heap_phys: u64, sm_count: u32,
        frame_pool: VramPagePool) -> Self {
        let mut init_3d = PushBuf::new();
        Push3d::new(&mut init_3d).init_state();
        // Take guard last (all checks passed): BootHolder::drop becomes a no-op.
        let guard = holder.guard.take();
        let rm = core::mem::replace(&mut holder.rm, OwnedRm::new(CLIENT));
        let guard = Gsp::new(guard);
        let guests = holder.guest.take().map(|setup| guest::Device::new(tx, &guard, setup, cfg));
        Self {
            guests,
            guard,
            irq_fence: holder.irq_fence,
            display_probe: holder.display_probe,
            rm: SharedRm(rm),
            user_pt: holder.user_pt.take().expect("user_pt present"),
            tx,
            log: cfg.log_sink,
            rpc_timeout_ms: cfg.rpc_timeout_ms,
            ce: holder.ce.take().expect("ce present"),
            ce_staging: holder.ce_staging.take().expect("ce_staging present"),
            gr: holder.gr.take().expect("gr present"),
            gr_qmd: holder.gr_qmd.take().expect("gr_qmd present"),
            gr_cbuf0: holder.gr_cbuf0.take().expect("gr_cbuf0 present"),
            nvenc: holder.nvenc.take(),
            perf: PerfLease::default(),
            boost_due: false,
            disp: heads.primary,
            other_heads: heads.others,
            layout: heads.layout,
            disp_core: None,
            heap_phys,
            vram_heap: VramAllocator::new(HEAP_BYTES - ICACHE_GUARD_BYTES),
            virtual_vram: VirtualVram::new(LARGE_VA_BASE + frame_pool.extents.size(), SPARSE_VA_LIMIT),
            frame_pool,
            pending_unmap: None,
            vram_allocs: BTreeMap::new(),
            pinned_va_heap: VramAllocator::new(PINNED_VA_BYTES),
            pinned: BTreeMap::new(),
            next_pinned: 1,
            domains: BTreeMap::new(),
            private: BTreeMap::new(),
            sm_count,
            qmd_put: 0, cbuf_put: 0, batch_gr: 0, handoff: 0,
            launch_put: 0, launch_gr: [0; LAUNCH_SLOTS], retired_local: VecDeque::new(),
            #[cfg(test)]
            drains: 0,
            #[cfg(test)]
            pinned_allocations: 0,
            next_domain: 1,
            next_fence: 1,
            ch0_pending: VecDeque::new(),
            ch0_completed: 0,
            ch0_last: 0,
            faulted: None,
            pipelines: BTreeMap::new(),
            next_pipeline: 1,
            local_mem: None,
            active_3d: None,
            init_3d,
            setup_3d: PushBuf::new(),
            frame_3d: Vec::new(),
            last_gr_ce_wait: 0,
        }
    }

    fn boot_inner(
        tx: &'a T,
        holder: &mut BootHolder<'a, T>,
        static_info: &R570StaticInfo,
        cfg: &NvConfig,
    ) -> Result<(heads::Heads<'a, T>, u64, u32, u32), NvError> {
        let log = cfg.log_sink;
        let timeout_ms = cfg.rpc_timeout_ms;
        let guard = holder.guard.as_mut().expect("boot guard present");
        let rm = &mut holder.rm;

        // 1. Root, Device, Subdevice + GR0/CE/NVENC/Display discovery.
        let candidate = holder.display_probe.host;
        let mut sources = irq::Sources::default();
        let (sms, gr_runlist_id, ctx_specs, ce_engine, ce_runlist_id, method_bytes, nvenc_info) =
            rm.with_rpc(guard.rpc_mut(), |objs| {
                objs.alloc_root()?;
                objs.alloc(CLIENT, DEVICE, Allocation::Device {
                    id: 0, client_share: 0, target_client: 0, target_device: 0, flags: 0,
                    va_size: 0, va_start_internal: 0, va_limit_internal: 0, va_mode: 0,
                })?;
                objs.alloc(DEVICE, SUBDEVICE, Allocation::Subdevice)?;
                let (_gpcs, _tpcs, sms) = objs.gr_topology(SUBDEVICE)?;
                let gr_rl = objs.gr_runlist_id(SUBDEVICE)?;
                let ctx_specs = objs.gr_ctxbuf_info(SUBDEVICE)?;
                let ce_engine = objs.copy_engine(SUBDEVICE)?;
                let ce_rl = objs.runlist_id(SUBDEVICE, ce_engine)?;
                if let Some(log) = log.filter(|_| candidate.is_some()) {
                    sources = irq::discover(objs, ce_engine, log).unwrap_or_else(|err| {
                        log(&format!("[nv-rt] no interrupt table ({err})"));
                        irq::Sources::default()
                    });
                    holder.display_probe.vectors = sources.display;
                }
                let method_bytes = objs.fault_method_buffer_size(SUBDEVICE)?;
                let nvenc_info = match objs.nvenc_engines(SUBDEVICE) {
                    Ok(nvencs) => {
                        let falcons = objs.constructed_falcons(SUBDEVICE)?;
                        let (falcon, _) = resolve_nvenc_falcon(&nvencs, &falcons)?;
                        if falcon.ctx_buffer_size > 0 && falcon.ctx_buffer_size <= MAX_FALCON_CTX_BYTES {
                            Some((nvencs[0].0, nvencs[0].1, falcon.ctx_buffer_size))
                        } else {
                            None
                        }
                    }
                    Err(_) => None,
                };
                Ok((sms, gr_rl, ctx_specs, ce_engine, ce_rl, method_bytes, nvenc_info))
            })?;
        let method_cap = method_buffer_capacity(method_bytes)?;

        // Compile SM120 BGRA->NV12 compute kernel on CPU.
        let (nv12_sass, nv12_layout) = nv12::bgra_blocklinear_to_nv12_sass()?;
        let nv12_desc = nv12_sass.to_qmd_desc().map_err(NvError::SassCompile)?;
        let nv12_code = nv12_sass.code_bytes();

        // 2. Reserve FB[1] VRAM: 384 MiB fixed structures (incl. 64 MiB KIND=0x6 BL CT scratch)
        // + the first 256 MiB of the KIND=0x6 depth pool + 2048 MiB pre-mapped VramHeap.
        const FIXED_VRAM_BUDGET: u64 = 384 << 20;
        let vram_base = vram_fb1_window(static_info, FIXED_VRAM_BUDGET + HEAP_BYTES)?;
        let mut vram = Bump { cursor: vram_base, limit: vram_base + FIXED_VRAM_BUDGET };
        let heap_phys = vram_base + FIXED_VRAM_BUDGET;
        let mut uva = Bump { cursor: VA_FIXED_VRAM_START, limit: VA_FIXED_VRAM_LIMIT };
        let mut gva = Bump { cursor: VA_FIXED_VRAM_START, limit: VA_FIXED_VRAM_LIMIT };

        let inst_vram = vram.alloc(INST_MEM_BYTES, INST_MEM_BYTES)?;
        let va_inst_vram = uva.alloc(INST_MEM_BYTES, INST_MEM_BYTES)?;
        // GR0 context buffers (golden + user).
        let mut golden_slices: Vec<CtxSlice> = Vec::new();
        let mut user_slices: Vec<CtxSlice> = Vec::new();
        let mut golden_only_temp: Vec<(u64, u64, usize)> = Vec::new();
        for &spec in &ctx_specs {
            if spec.global {
                let phys = vram.alloc(spec.alloc_size, spec.va_align.min(2 << 20))?;
                if spec.golden_only {
                    let va_g = gva.alloc(spec.alloc_size, spec.va_align)?;
                    let va_tmp = uva.alloc(spec.alloc_size, PAGE as u64)?;
                    golden_slices.push(CtxSlice { spec, phys, va: va_g });
                    golden_only_temp.push((va_tmp, phys, spec.alloc_size as usize));
                } else {
                    let va_u = uva.alloc(spec.alloc_size, spec.va_align)?;
                    let va_g = if spec.buffer_id == 10 { 0 } else { gva.alloc(spec.alloc_size, spec.va_align)? };
                    golden_slices.push(CtxSlice { spec, phys, va: va_g });
                    user_slices.push(CtxSlice { spec, phys, va: va_u });
                }
            } else {
                let phys_g = vram.alloc(spec.alloc_size, PAGE as u64)?;
                let va_g = gva.alloc(spec.alloc_size, spec.va_align)?;
                let va_tmp = uva.alloc(spec.alloc_size, PAGE as u64)?;
                golden_slices.push(CtxSlice { spec, phys: phys_g, va: va_g });
                golden_only_temp.push((va_tmp, phys_g, spec.alloc_size as usize));

                let phys_u = vram.alloc(spec.alloc_size, PAGE as u64)?;
                let va_u = uva.alloc(spec.alloc_size, spec.va_align)?;
                user_slices.push(CtxSlice { spec, phys: phys_u, va: va_u });
            }
        }

        // Map 64 KiB zero substitute region + SM120 nv12_code with 64 KiB mapped trailing I-cache guard.
        let zero_page_len = ICACHE_GUARD_BYTES as usize;
        let va_zero_page = uva.alloc(zero_page_len as u64, ICACHE_GUARD_BYTES)?;
        let pa_zero_page = vram.alloc(zero_page_len as u64, ICACHE_GUARD_BYTES)?;
        let nv12_code_len = (nv12_code.len() + ICACHE_GUARD_BYTES as usize).next_multiple_of(PAGE);
        let va_nv12_code = uva.alloc(nv12_code_len as u64, ICACHE_GUARD_BYTES)?;
        let pa_nv12_code = vram.alloc(nv12_code_len as u64, ICACHE_GUARD_BYTES)?;

        // 3. Allocate CE + GR0 host DMA buffers and build user SparsePageTables.
        let mut user_pt = SparsePageTables::new(tx)?;
        let staging_bytes = cfg.staging_bytes.clamp(NVENC_ZERO_BYTES, CE_STAGING_WINDOW).next_multiple_of(PAGE);
        let ce_staging = ce::Staging::new(tx, VA_CE_STAGING, staging_bytes, |va, pa, len| {
            user_pt.map(va, pa, len, Aperture::Coherent)
        })?;
        let ce_sem = DmaBuf::new(tx, PAGE, 0)?;
        let ce_ring = DmaBuf::new(tx, PAGE, 0)?;
        let ce_push = DmaBuf::new(tx, CE_PUSH_BYTES, 0)?;
        let ce_userd = DmaBuf::new(tx, PAGE, 0)?;
        let ce_inst = DmaBuf::new(tx, PAGE, 0)?;
        let ce_mthd = DmaBuf::new(tx, method_cap, 0)?;

        let gr_ring = DmaBuf::new(tx, PAGE, 0)?;
        let gr_push = DmaBuf::new(tx, GR_PUSH_BYTES, 0)?;
        let gr_userd = DmaBuf::new(tx, PAGE, 0)?;
        let gr_inst = DmaBuf::new(tx, PAGE, 0)?;
        let gr_mthd = DmaBuf::new(tx, method_cap, 0)?;
        let gr_sem = DmaBuf::new(tx, PAGE, 0)?;
        let gr_qmd = DmaBuf::new(tx, GR_QMD_BYTES, 0)?;
        let gr_cbuf0 = DmaBuf::new(tx, CBUF_DMA_BYTES, 0)?;

        for b in [
            &ce_sem, &ce_ring, &ce_push, &ce_userd, &ce_inst, &ce_mthd,
            &gr_ring, &gr_push, &gr_userd, &gr_inst, &gr_mthd, &gr_sem, &gr_qmd, &gr_cbuf0,
        ] {
            b.fill(0, b.len(), 0)?;
            b.sync()?;
        }

        for (va, pa, len) in [
            (VA_CE_SEM, ce_sem.dma(), PAGE),
            (VA_CE_RING, ce_ring.dma(), PAGE),
            (VA_CE_USERD, ce_userd.dma(), PAGE),
            (VA_CE_PUSH, ce_push.dma(), CE_PUSH_BYTES),
            (VA_GR_RING, gr_ring.dma(), PAGE),
            (VA_GR_USERD, gr_userd.dma(), PAGE),
            (VA_GR_SEM, gr_sem.dma(), PAGE),
            (VA_GR_QMD, gr_qmd.dma(), GR_QMD_BYTES),
            (VA_GR_CBUF0, gr_cbuf0.dma(), CBUF_DMA_BYTES),
            (VA_GR_PUSH, gr_push.dma(), GR_PUSH_BYTES),
        ] {
            user_pt.map(va, pa, len, Aperture::Coherent)?;
        }

        // Map inst_vram, GR0 ctxbufs (temporarily RW VRAM for CE zeroing), zero page, nv12 code, and 2 GiB VramHeap.
        user_pt.map(va_inst_vram, inst_vram, INST_MEM_BYTES as usize, Aperture::Vram)?;
        for &(va_tmp, phys, bytes) in &golden_only_temp {
            user_pt.map(va_tmp, phys, bytes, Aperture::Vram)?;
        }
        for s in &user_slices {
            user_pt.map(s.va, s.phys, s.spec.alloc_size as usize, Aperture::Vram)?;
        }
        user_pt.map(va_zero_page, pa_zero_page, zero_page_len, Aperture::Vram)?;
        user_pt.map(va_nv12_code, pa_nv12_code, nv12_code_len, Aperture::Vram)?;
        user_pt.map(HEAP_VA_BASE, heap_phys, HEAP_BYTES as usize, Aperture::Vram)?;
        user_pt.sync()?;
        let user_pgd = user_pt.root_dma();

        // Store user_pt, staging, qmd, cbuf0, ce, gr into `holder` BEFORE binding
        // them to GSP-RM so BootHolder::drop keeps them alive through unload on any error.
        let ce_ring_dma = ce_ring.dma();
        let ce_push_dma = ce_push.dma();
        let ce_userd_dma = ce_userd.dma();
        let gr_ring_dma = gr_ring.dma();
        let gr_push_dma = gr_push.dma();
        let gr_userd_dma = gr_userd.dma();
        let ce_backing = ChannelMemory { instance: ce_inst.dma(), userd: ce_userd_dma, methods: ce_mthd.dma(), method_bytes };
        let gr_backing = ChannelMemory { instance: gr_inst.dma(), userd: gr_userd_dma, methods: gr_mthd.dma(), method_bytes };
        let ce_token = work_submit_token(ce_runlist_id, FIRST_HW_CHID);
        let gr_token = work_submit_token(gr_runlist_id, FIRST_HW_CHID);

        holder.user_pt = Some(user_pt);
        holder.ce_staging = Some(ce_staging);
        holder.gr_qmd = Some(gr_qmd);
        holder.gr_cbuf0 = Some(gr_cbuf0);
        holder.ce = Some(RingChannel {
            ring: ce_ring, push: ce_push, userd: ce_userd, sem: Arc::new(ce_sem),
            inst: ce_inst, _mthd: ce_mthd, notify_irq: false,
            va_push: VA_CE_PUSH, va_sem: VA_CE_SEM, token: ce_token,
            gp_put: 0, pb_put: 0, seq: 0, in_flight: VecDeque::new(),
        });
        holder.gr = Some(RingChannel {
            ring: gr_ring, push: gr_push, userd: gr_userd, sem: Arc::new(gr_sem),
            inst: gr_inst, _mthd: gr_mthd, notify_irq: false,
            va_push: VA_GR_PUSH, va_sem: VA_GR_SEM, token: gr_token,
            gp_put: 0, pb_put: 0, seq: 0, in_flight: VecDeque::new(),
        });

        // 4. Bind user VASpace, register memory, and bring up COPY4.
        let guard = holder.guard.as_mut().expect("boot guard present");
        let rm = &mut holder.rm;
        rm.with_rpc(guard.rpc_mut(), |objs| {
            objs.bind_vaspace(DEVICE, VASPACE, user_pgd, (VA_BASE, VA_SIZE))?;
            flush_tlb(tx, user_pgd, log)?;
            for (h, pa, len) in [
                (MEM_CE_RING, ce_ring_dma, PAGE),
                (MEM_CE_PUSH, ce_push_dma, CE_PUSH_BYTES),
                (MEM_CE_USERD, ce_userd_dma, PAGE),
                (MEM_GR_RING, gr_ring_dma, PAGE),
                (MEM_GR_PUSH, gr_push_dma, GR_PUSH_BYTES),
                (MEM_GR_USERD, gr_userd_dma, PAGE),
            ] {
                objs.register_memory(DEVICE, h, MemoryList::System, pa, len)?;
            }
            objs.alloc(SUBDEVICE, USERMODE, Allocation::Usermode)?;
            let direct = ChannelParent::Device { device: DEVICE, vaspace: VASPACE };
            let ch = objs.alloc(DEVICE, CE_CHANNEL, Allocation::Channel {
                memory: ce_backing, ring_va: VA_CE_RING, parent: direct, engine_type: ce_engine, admin: false,
            })?;
            if ch.len() != 368 {
                return Err(NvError::FirmwareBad("GB202 invalid COPY channel reply"));
            }
            objs.bind_channel(CE_CHANNEL, ce_engine)?;
            objs.schedule(CE_CHANNEL)?;
            objs.alloc(CE_CHANNEL, CE_OBJ, Allocation::CopyEngine { engine_type: ce_engine })?;
            Ok(())
        })?;

        let ce = holder.ce.as_mut().expect("ce present");
        let ce_staging = holder.ce_staging.as_ref().expect("ce_staging present");

        // Bind COPY4 subchannel once, then CE-zero inst_vram, GR0 ctxbufs, zero page, and upload nv12_code.
        {
            let mut pb = PushBuf::new();
            pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
            holder.irq_fence = ce.initialize(tx, pb, cfg, candidate, ("GB202 CE init", sources.copy), &mut || boot_events(rm, guard))?;
        }
        Self::ce_zero_sync(tx, rm, guard, ce, va_inst_vram, INST_MEM_BYTES as usize, timeout_ms)?;
        Self::ce_zero_sync(tx, rm, guard, ce, va_zero_page, zero_page_len, timeout_ms)?;
        for &(va_tmp, _, bytes) in &golden_only_temp {
            Self::ce_zero_sync(tx, rm, guard, ce, va_tmp, bytes, timeout_ms)?;
        }
        for s in &user_slices {
            Self::ce_zero_sync(tx, rm, guard, ce, s.va, s.spec.alloc_size as usize, timeout_ms)?;
        }
        Self::ce_zero_sync(tx, rm, guard, ce, va_nv12_code, nv12_code_len, timeout_ms)?;
        Self::ce_upload_sync(tx, rm, guard, ce, ce_staging, va_nv12_code, &nv12_code, timeout_ms)?;

        // Upgrade GR0 ctxbufs in user VASpace to privileged PCF and unmap golden-only temps.
        let user_pt = holder.user_pt.as_mut().expect("user_pt present");
        for &(va_tmp, _, bytes) in &golden_only_temp {
            user_pt.unmap(va_tmp, bytes)?;
        }
        for s in &user_slices {
            let ap = if s.spec.ro { Aperture::VramPrivRo } else { Aperture::VramPrivRw };
            user_pt.remap_aperture(s.va, s.spec.alloc_size as usize, ap)?;
        }
        user_pt.sync()?;
        flush_tlb(tx, user_pgd, log)?;

        // 5. One-time GR0 golden context capture on a temporary admin channel, then free golden VASpace.
        {
            let g_inst = DmaBuf::new(tx, PAGE, 0)?;
            let g_userd = DmaBuf::new(tx, PAGE, 0)?;
            let g_mthd = DmaBuf::new(tx, method_cap, 0)?;
            for b in [&g_inst, &g_userd, &g_mthd] {
                b.fill(0, b.len(), 0)?;
                b.sync()?;
            }
            let g_backing = ChannelMemory { instance: g_inst.dma(), userd: g_userd.dma(), methods: g_mthd.dma(), method_bytes };
            let mut golden_pt = SparsePageTables::new(tx)?;
            for s in &golden_slices {
                if s.va != 0 {
                    let ap = if s.spec.ro { Aperture::VramPrivRo } else { Aperture::VramPrivRw };
                    golden_pt.map(s.va, s.phys, s.spec.alloc_size as usize, ap)?;
                }
            }
            golden_pt.sync()?;
            let golden_pgd = golden_pt.root_dma();
            let golden_entries: Vec<PromoteCtxEntry> = golden_slices.iter().map(|s| {
                let init = s.spec.init;
                let nonmapped = s.spec.buffer_id == 10;
                PromoteCtxEntry {
                    gpu_virt_addr: if nonmapped { 0 } else { s.va },
                    gpu_phys_addr: if init { s.phys } else { 0 },
                    size: if init { s.spec.alloc_size } else { 0 },
                    phys_attr: if init { PROMOTE_CTX_PHYS_ATTR_CONTIG_VRAM } else { 0 },
                    buffer_id: s.spec.buffer_id,
                    initialize: init,
                    nonmapped,
                }
            }).collect();

            rm.with_rpc(guard.rpc_mut(), |objs| {
                objs.bind_vaspace(DEVICE, GOLDEN_VASPACE, golden_pgd, (VA_BASE, VA_SIZE))?;
                flush_tlb(tx, golden_pgd, log)?;
                let g_parent = ChannelParent::Device { device: DEVICE, vaspace: GOLDEN_VASPACE };
                let ch = objs.alloc(DEVICE, GOLDEN_CHANNEL, Allocation::ChannelPinned {
                    memory: g_backing, ring_va: 0, parent: g_parent,
                    engine_type: NV2080_ENGINE_TYPE_GR0, hw_chid: FIRST_HW_CHID, admin: true,
                })?;
                if ch.len() != 368 {
                    return Err(NvError::FirmwareBad("GB202 invalid golden GR0 channel reply"));
                }
                objs.promote_ctx_multi(SUBDEVICE, NV2080_ENGINE_TYPE_GR0, FIRST_HW_CHID, GOLDEN_CHANNEL, &golden_entries)?;
                objs.alloc(GOLDEN_CHANNEL, GOLDEN_3D, Allocation::ThreeD)?;
                objs.free_last(GOLDEN_CHANNEL, GOLDEN_3D)?;
                objs.free_last(DEVICE, GOLDEN_CHANNEL)?;
                objs.unset_pdb_last(DEVICE, GOLDEN_VASPACE)?;
                objs.free_last(DEVICE, GOLDEN_VASPACE)?;
                Ok(())
            })?;
        }

        // 6. User GR0 channel (0xca6f -> 8-entry PROMOTE_CTX -> bind/schedule -> 0xcec0 + 0xce97).
        let user_entries = user_entries(&user_slices);
        rm.with_rpc(guard.rpc_mut(), |objs| {
            let direct = ChannelParent::Device { device: DEVICE, vaspace: VASPACE };
            let ch = objs.alloc(DEVICE, GR_CHANNEL, Allocation::ChannelPinned {
                memory: gr_backing, ring_va: VA_GR_RING, parent: direct,
                engine_type: NV2080_ENGINE_TYPE_GR0, hw_chid: FIRST_HW_CHID, admin: false,
            })?;
            if ch.len() != 368 {
                return Err(NvError::FirmwareBad("GB202 invalid user GR0 channel reply"));
            }
            objs.promote_ctx_multi(SUBDEVICE, NV2080_ENGINE_TYPE_GR0, FIRST_HW_CHID, GR_CHANNEL, &user_entries)?;
            objs.bind_channel(GR_CHANNEL, NV2080_ENGINE_TYPE_GR0)?;
            objs.schedule(GR_CHANNEL)?;
            objs.alloc(GR_CHANNEL, GR_COMPUTE, Allocation::Compute)?;
            objs.alloc(GR_CHANNEL, GR_3D, Allocation::ThreeD)?;
            Ok(())
        })?;

        let gr = holder.gr.as_mut().expect("gr present");

        // Initialize 0xcec0 compute windows + 0xce97 Blackwell 3D state.
        {
            let pb = init_gr(GpuPtr(va_zero_page))?;
            let gr_irq = gr.initialize(tx, pb, cfg, candidate, ("GB202 GR0 init", sources.gr), &mut || boot_events(rm, guard))?;
            holder.irq_fence = gr_irq.and(holder.irq_fence);
            gr.notify_irq = holder.irq_fence.is_some();
            ce.notify_irq = holder.irq_fence.is_some();
        }

        // 7. Register display instance memory (0x20800a49), allocate 0x0073 DisplayCommon,
        //    and snapshot active UEFI GOP head/SOR/window BEFORE allocating Core.
        let disp = rm.with_rpc(guard.rpc_mut(), |objs| {
            let inst_params = DispInstMemParams {
                phys_addr: inst_vram,
                size: INST_MEM_BYTES,
                addr_space: AddrSpace::Fbmem,
                cpu_cache_attr: CpuCacheAttr::WriteCombined,
            }.encode()?;
            objs.control(SUBDEVICE, disp_gb202::WRITE_INST_MEM, &inst_params)?;
            objs.alloc(DEVICE, DISP_COMMON, Allocation::DisplayCommon)?;
            let static_reply = objs.control(SUBDEVICE, disp_gb202::GET_STATIC_INFO, &[0u8; 36])?;
            let dinfo = DispStaticInfo::parse(&static_reply)?;
            if dinfo.window_present_mask == 0 {
                return Err(NvError::FirmwareBad("GB202 reports zero present display windows"));
            }
            let DispReply::NumHeads(num_heads) = query_disp_common(objs, DispQuery::NumHeads { flags: 0 })? else {
                return Err(NvError::FirmwareBad("unexpected GET_NUM_HEADS reply"));
            };
            bar0_checked(tx, DISP_CAPS_SYS_CAP)?;
            heads::Heads::discover(num_heads, dinfo.window_present_mask, |head| {
                let DispReply::Active { display_id } = query_disp_common(objs, DispQuery::Active { head, flags: 0 })? else {
                    return Err(NvError::FirmwareBad("unexpected GET_ACTIVE reply"));
                };
                if display_id == 0 { return Ok(None); }
                let (sor, or_type) = query_or_info(objs, display_id)?;
                if or_type != 2 || sor >= 8 {
                    return Err(NvError::FirmwareBad("GB202 active display OR is not a valid SOR"));
                }
                Ok(Some((display_id, sor)))
            }, |reg| bar0_checked(tx, reg))
        })?;
        log_gfw_boot_progress("post-disp-alloc", tx, log);

        // 8. Bring up NVENC0 (0xcfb7). It follows the size and rate of what it is given.
        if let Some((nv_eng, nv_rl, nv_ctx_bytes)) = nvenc_info {
            let disp = &disp.primary;
            let (w, h) = Gb202NvencMemoryPlan::new(disp.vp_w, disp.vp_h).map_or((1920, 1080), |_| (disp.vp_w, disp.vp_h));
            let nv_params = NvencInitParams {
                format: [w, h, NVENC_BOOT_FPS], nv_eng, nv_rl, nv_ctx_bytes,
                method_bytes, method_cap, va_nv12_code, nv12_desc, nv12_layout, timeout_ms,
            };
            Self::init_nvenc(tx, holder, &mut vram, &mut uva, nv_params, log)?;
        }

        // The unallocated end of FB[1]'s static reservation has no host
        // PTEs. Guest MAIN, PATCH and read-only programs use this tail.
        holder.guest = guest::Setup::from_boot(vram, user_slices, ce_engine, ce_runlist_id, gr_runlist_id, method_bytes);
        Ok((disp, heap_phys, sms, ce_token))
    }

    fn init_nvenc(
        tx: &'a T,
        holder: &mut BootHolder<'a, T>,
        vram: &mut Bump,
        uva: &mut Bump,
        p: NvencInitParams,
        log: Option<fn(&str)>,
    ) -> Result<(), NvError> {
        let NvencInitParams {
            format, nv_eng, nv_rl, nv_ctx_bytes, method_bytes, method_cap,
            va_nv12_code, nv12_desc, nv12_layout, timeout_ms,
        } = p;
        // Every buffer holds the largest picture, so a session changes size without a mapping
        // of its own: no page the encoder has seen changes its kind.
        let b = Gb202NvencMemoryPlan::largest();
        let input_stride = NvencInputs::stride(b.input.bytes);
        let inputs_bytes = input_stride * NVENC_SLOTS;
        debug_assert!(b.bitstream.bytes <= NV_BS_STRIDE && VA_NV_ZERO_AUX + b.zero_aux.bytes as u64 <= VA_NV_BITSTREAM);
        let nv_ctx_mapped = (nv_ctx_bytes as usize).next_multiple_of(PAGE);

        let mut alloc_v = |bytes: usize, align: u64| -> Result<(u64, u64), NvError> {
            let p = vram.alloc(bytes as u64, align)?;
            let v = uva.alloc(bytes as u64, align)?;
            Ok((v, p))
        };
        let (va_pitch_nv12, pa_pitch_nv12) = alloc_v(inputs_bytes, 0x10_0000)?;
        let (va_nv_input, pa_nv_input) = alloc_v(inputs_bytes, 0x10_0000)?;
        let (va_nv_dpb0, pa_nv_dpb0) = alloc_v(input_stride, 0x10_0000)?;
        let (va_nv_dpb1, pa_nv_dpb1) = alloc_v(input_stride, 0x10_0000)?;
        let (va_nv_scratch, pa_nv_scratch) = alloc_v(b.scratch.bytes, 0x10_0000)?;
        let (va_nv_coloc, pa_nv_coloc) = alloc_v(b.coloc.bytes, 0x10_0000)?;
        let (va_nv_me0, pa_nv_me0) = alloc_v(b.me_aux[0].bytes, 0x10_0000)?;
        let (va_nv_me1, pa_nv_me1) = alloc_v(b.me_aux[1].bytes, 0x10_0000)?;
        let (va_nv_ctx, pa_nv_ctx) = alloc_v(nv_ctx_mapped, PAGE as u64)?;

        let nv_ring = DmaBuf::new(tx, PAGE, 0)?;
        let nv_push = DmaBuf::new(tx, PAGE, 0)?;
        let nv_userd = DmaBuf::new(tx, PAGE, 0)?;
        let nv_inst = DmaBuf::new(tx, PAGE, 0)?;
        let nv_mthd = DmaBuf::new(tx, method_cap, 0)?;
        let nv_sem = DmaBuf::new(tx, PAGE, 0)?;
        let nv_setup = DmaBuf::new(tx, NVENC_SLOTS * SETUP_BYTES, 0)?;
        let nv_status = DmaBuf::new(tx, NVENC_SLOTS * STATUS_BYTES, 0)?;
        let nv_rc = DmaBuf::new(tx, RC_BYTES, 0)?;
        let nv_zero_aux = DmaBuf::new(tx, b.zero_aux.bytes, 0)?;
        let mut bitstream = Vec::with_capacity(NVENC_SLOTS * BS_CHUNKS);
        for _ in 0..NVENC_SLOTS * BS_CHUNKS {
            let b = DmaBuf::new(tx, BS_CHUNK_BYTES, 0)?;
            b.fill(0, b.len(), 0)?;
            b.sync()?;
            bitstream.push(b);
        }
        for b in [&nv_ring, &nv_push, &nv_userd, &nv_inst, &nv_mthd, &nv_sem, &nv_setup, &nv_status, &nv_rc, &nv_zero_aux] {
            b.fill(0, b.len(), 0)?;
            b.sync()?;
        }

        let nv_ring_dma = nv_ring.dma();
        let nv_push_dma = nv_push.dma();
        let nv_userd_dma = nv_userd.dma();
        let nv_backing = ChannelMemory { instance: nv_inst.dma(), userd: nv_userd_dma, methods: nv_mthd.dma(), method_bytes };

        let mut rc_init = vec![0u8; RC_BYTES];
        nvenc_gb202::initialize_rc(&mut rc_init)?;
        nv_rc.write(0, &rc_init)?;
        nv_rc.sync()?;

        let user_pt = holder.user_pt.as_mut().expect("user_pt present");
        for (va, pa, len) in [
            (VA_NV_RING, nv_ring_dma, PAGE),
            (VA_NV_PUSH, nv_push_dma, PAGE),
            (VA_NV_USERD, nv_userd_dma, PAGE),
            (VA_NV_SEM, nv_sem.dma(), PAGE),
            (VA_NV_SETUP, nv_setup.dma(), NVENC_SLOTS * SETUP_BYTES),
            (VA_NV_STATUS, nv_status.dma(), NVENC_SLOTS * STATUS_BYTES),
            (VA_NV_RC, nv_rc.dma(), RC_BYTES),
            (VA_NV_ZERO_AUX, nv_zero_aux.dma(), b.zero_aux.bytes),
        ] {
            user_pt.map(va, pa, len, Aperture::Coherent)?;
        }
        for (i, b) in bitstream.iter().enumerate() {
            user_pt.map(VA_NV_BITSTREAM + (i * BS_CHUNK_BYTES) as u64, b.dma(), BS_CHUNK_BYTES, Aperture::Coherent)?;
        }
        for (va, pa, len, ap) in [
            (va_pitch_nv12, pa_pitch_nv12, inputs_bytes, Aperture::Vram),
            (va_nv_input, pa_nv_input, inputs_bytes, Aperture::VramBlockLinear),
            (va_nv_dpb0, pa_nv_dpb0, input_stride, Aperture::VramBlockLinear),
            (va_nv_dpb1, pa_nv_dpb1, input_stride, Aperture::VramBlockLinear),
            (va_nv_scratch, pa_nv_scratch, b.scratch.bytes, Aperture::Vram),
            (va_nv_coloc, pa_nv_coloc, b.coloc.bytes, Aperture::Vram),
            (va_nv_me0, pa_nv_me0, b.me_aux[0].bytes, Aperture::Vram),
            (va_nv_me1, pa_nv_me1, b.me_aux[1].bytes, Aperture::Vram),
            (va_nv_ctx, pa_nv_ctx, nv_ctx_mapped, Aperture::Vram),
        ] {
            user_pt.map(va, pa, len, ap)?;
        }
        user_pt.sync()?;
        if let Some(log) = log {
            log(&format!(
                "[nv-rt] NVENC maps pitch={va_pitch_nv12:#x}({inputs_bytes:#x}) in={va_nv_input:#x} dpb0={va_nv_dpb0:#x} ctx={va_nv_ctx:#x} pgd={:#x}",
                user_pt.root_dma()
            ));
        }
        flush_tlb(tx, user_pt.root_dma(), log)?;

        let maps = NvencBuffers {
            input: Mapping { va: GpuPtr(va_nv_input), bytes: b.input.bytes },
            dpb: [
                Mapping { va: GpuPtr(va_nv_dpb0), bytes: b.dpb[0].bytes },
                Mapping { va: GpuPtr(va_nv_dpb1), bytes: b.dpb[1].bytes },
            ],
            scratch: Mapping { va: GpuPtr(va_nv_scratch), bytes: b.scratch.bytes },
            coloc: Mapping { va: GpuPtr(va_nv_coloc), bytes: b.coloc.bytes },
            me_aux: [
                Mapping { va: GpuPtr(va_nv_me0), bytes: b.me_aux[0].bytes },
                Mapping { va: GpuPtr(va_nv_me1), bytes: b.me_aux[1].bytes },
            ],
            setup: Mapping { va: GpuPtr(VA_NV_SETUP), bytes: b.setup.bytes },
            status: Mapping { va: GpuPtr(VA_NV_STATUS), bytes: b.status.bytes },
            rc: Mapping { va: GpuPtr(VA_NV_RC), bytes: b.rc.bytes },
            zero_aux: Mapping { va: GpuPtr(VA_NV_ZERO_AUX), bytes: b.zero_aux.bytes },
            bitstream: Mapping { va: GpuPtr(VA_NV_BITSTREAM), bytes: b.bitstream.bytes },
            semaphore: Mapping { va: GpuPtr(VA_NV_SEM), bytes: b.semaphore.bytes },
        };
        let second = NvencBuffers {
            input: Mapping { va: GpuPtr(va_nv_input + input_stride as u64), ..maps.input },
            setup: Mapping { va: GpuPtr(VA_NV_SETUP + SETUP_BYTES as u64), ..maps.setup },
            status: Mapping { va: GpuPtr(VA_NV_STATUS + STATUS_BYTES as u64), ..maps.status },
            bitstream: Mapping { va: GpuPtr(VA_NV_BITSTREAM + NV_BS_STRIDE as u64), ..maps.bitstream },
            semaphore: Mapping { va: GpuPtr(VA_NV_SEM + NV_SEM_STRIDE as u64), ..maps.semaphore },
            ..maps
        };
        let [width, height, fps] = format;
        let session = Gb202NvencSession::new(width, height, fps, maps)?.with_second_slot(second)?;
        // Store NVENC DMA buffers into `holder` BEFORE allocating the RM channel
        // so BootHolder::drop keeps them pinned through cooperative unload on any error.
        holder.nvenc = Some(NvencRuntime {
            va_nv12_code,
            inputs: NvencInputs::new(va_pitch_nv12, input_stride),
            nv12_desc, nv12_layout,
            ring: nv_ring, push: nv_push, userd: nv_userd,
            setup: nv_setup, setup_scratch: vec![0; SETUP_BYTES], rc: nv_rc, _zero_aux: nv_zero_aux,
            output: Arc::new(NvencOutput {
                gr_sem: holder.gr.as_ref().expect("gr present").sem.clone(),
                ce_sem: holder.ce.as_ref().expect("ce present").sem.clone(),
                sem: nv_sem, status: nv_status, bitstream,
            }),
            releases: [0; NVENC_SLOTS],
            _inst: nv_inst, _mthd: nv_mthd,
            token: work_submit_token(nv_rl, FIRST_HW_CHID), gp_put: 0,
            session, recover_after: None,
        });

        let guard = holder.guard.as_mut().expect("boot guard present");
        let rm = &mut holder.rm;
        let ce = holder.ce.as_mut().expect("ce present");
        let ce_staging = holder.ce_staging.as_ref().expect("ce_staging present");

        // CE-zero linear NVENC VRAM working set, and zero KIND=0x6 DPB0/DPB1 via pitch-to-BL bands.
        for (va, len) in [
            (va_pitch_nv12, inputs_bytes),
            (va_nv_scratch, b.scratch.bytes),
            (va_nv_coloc, b.coloc.bytes),
            (va_nv_me0, b.me_aux[0].bytes),
            (va_nv_me1, b.me_aux[1].bytes),
            (va_nv_ctx, nv_ctx_mapped),
        ] {
            Self::ce_zero_sync(tx, rm, guard, ce, va, len, timeout_ms)?;
        }
        ce_staging.buf.zero(NVENC_ZERO_BYTES)?;
        const ZERO_PITCH: u32 = 4096;
        const ZERO_ROWS: u32 = NVENC_ZERO_BYTES as u32 / ZERO_PITCH;
        let rows = input_stride as u32 / ZERO_PITCH;
        for bl_va in [va_nv_dpb0, va_nv_dpb1] {
            let mut pb = PushBuf::new();
            for origin_y in (0..rows).step_by(ZERO_ROWS as usize) {
                ce::ce_copy_pitch_to_bl(&mut pb, BlockLinearCopy {
                    pitch_va: ce_staging.va, pitch_stride: ZERO_PITCH, bl_va,
                    bl_pitch: ZERO_PITCH, bl_height_aligned: rows,
                    bl_block_size: CAB5_BLOCK_2GOBS_BL8, width_bytes: ZERO_PITCH,
                    height_lines: ZERO_ROWS.min(rows - origin_y), origin_y,
                });
            }
            let f = ce.try_submit(tx, pb)?.ok_or(NvError::InvalidArg("CE ring full during DPB zero"))?;
            ce.wait_hw(tx, None, &mut || boot_events(rm, guard), f, timeout_ms, "GB202 NVENC DPB zero")?;
        }

        // Allocate NVENC0 channel, bind, schedule, promote Falcon ctx, allocate 0xcfb7.
        rm.with_rpc(guard.rpc_mut(), |objs| {
            for (h, pa, len) in [
                (MEM_NV_RING, nv_ring_dma, PAGE),
                (MEM_NV_PUSH, nv_push_dma, PAGE),
                (MEM_NV_USERD, nv_userd_dma, PAGE),
            ] {
                objs.register_memory(DEVICE, h, MemoryList::System, pa, len)?;
            }
            let direct = ChannelParent::Device { device: DEVICE, vaspace: VASPACE };
            let ch = objs.alloc(DEVICE, NV_CHANNEL, Allocation::ChannelPinned {
                memory: nv_backing, ring_va: VA_NV_RING, parent: direct,
                engine_type: nv_eng.engine_type(), hw_chid: FIRST_HW_CHID, admin: false,
            })?;
            if ch.len() != 368 {
                return Err(NvError::FirmwareBad("GB202 invalid NVENC channel reply"));
            }
            objs.bind_channel(NV_CHANNEL, nv_eng.engine_type())?;
            objs.schedule(NV_CHANNEL)?;
            objs.promote_ctx(SUBDEVICE, nv_eng.engine_type(), FIRST_HW_CHID, NV_CHANNEL, va_nv_ctx, u64::from(nv_ctx_bytes))?;
            objs.alloc(NV_CHANNEL, NV_OBJ, Allocation::Nvenc { instance: nv_eng.instance(), send_params: true })?;
            Ok(())
        })?;

        // Submit one-time 0xcfb7 SET_OBJECT + method 0x204 init.
        let nv = holder.nvenc.as_mut().expect("nvenc present");
        let mut init_pb = nvenc_gb202::channel_init();
        init_pb.sem_release(VA_NV_SEM, 0xcafe_0001, true);
        nv.kick(tx, 0, &init_pb.words, 0xcafe_0001)?;
        nv.wait_idle(tx, &mut || boot_events(rm, guard), timeout_ms)?;
        nv.output.sem.write_u32(0, 0)?;
        nv.output.sem.sync_range(0, 4)?;
        nv.releases[0] = 0;
        if let Some(log) = log {
            log(&format!("[nv-rt] NVENC0 0xcfb7 ready ({width}x{height}@{fps} rl={nv_rl:#06x} token={:#010x})", nv.token));
        }
        Ok(())
    }

    fn ce_zero_sync(
        tx: &T, rm: &mut OwnedRm, guard: &mut R570GspGuard<'a, T>,
        ce: &mut RingChannel<'a, T>, va: u64, bytes: usize, timeout_ms: u32,
    ) -> Result<(), NvError> {
        let mut off = 0usize;
        while off < bytes {
            let chunk = (bytes - off).min(16 * 1024 * 1024);
            let mut pb = PushBuf::new();
            ce::ce_memset32(&mut pb, va + off as u64, 0, (chunk / 4) as u32);
            let f = ce.try_submit(tx, pb)?.ok_or(NvError::InvalidArg("CE ring full during init zero"))?;
            ce.wait_hw(tx, None, &mut || boot_events(rm, guard), f, timeout_ms, "GB202 CE zero")?;
            off += chunk;
        }
        Ok(())
    }

    fn ce_upload_sync(
        tx: &T, rm: &mut OwnedRm, guard: &mut R570GspGuard<'a, T>,
        ce: &mut RingChannel<'a, T>, staging: &ce::Staging<'a, T>, va_dst: u64, data: &[u8], timeout_ms: u32,
    ) -> Result<(), NvError> {
        let cap = staging.buf.len;
        for (i, chunk) in data.chunks(cap).enumerate() {
            staging.buf.write(0, chunk)?;
            let mut pb = PushBuf::new();
            ce::ce_copy(&mut pb, staging.va, va_dst + (i * cap) as u64, chunk.len() as u64);
            let f = ce.try_submit(tx, pb)?.ok_or(NvError::InvalidArg("CE ring full during upload"))?;
            ce.wait_hw(tx, None, &mut || boot_events(rm, guard), f, timeout_ms, "GB202 CE upload")?;
        }
        Ok(())
    }

    // --- Fence & event tracking ---

    fn alloc_fence(&mut self) -> u64 {
        let f = self.next_fence;
        self.next_fence += 1;
        f
    }

    fn advance_fences(&mut self) {
        let ce_done = self.ce.reclaim_finished();
        let gr_done = self.gr.reclaim_finished();
        while let Some(&(seq, ptr)) = self.retired_local.front() {
            if seq > gr_done || self.free_vram(ptr).is_err() { break }
            self.retired_local.pop_front();
        }
        while let Some(&e) = self.ch0_pending.front() {
            if e.ce <= ce_done && e.gr <= gr_done {
                self.ch0_completed = e.fence;
                self.ch0_pending.pop_front();
            } else {
                break;
            }
        }
        for dom in self.domains.values_mut() {
            while let Some(&e) = dom.pending.front() {
                if e.ce <= ce_done && e.gr <= gr_done {
                    dom.completed = e.fence;
                    dom.pending.pop_front();
                } else {
                    break;
                }
            }
        }
    }

    pub(crate) fn poll_events(&mut self) -> Result<(), NvError> {
        self.advance_fences();
        self.poll_perf_lease();
        if let Err(err) = channel_events(&self.guard, &mut self.rm) {
            if let Some(log) = self.log.filter(|_| self.faulted.is_none()) {
                let p_status = self.tx.bar0_read32(0x0040_0700);
                let p_trap_addr = self.tx.bar0_read32(0x0040_0704);
                let p_trap_lo = self.tx.bar0_read32(0x0040_0708);
                let p_trap_hi = self.tx.bar0_read32(0x0040_070c);
                let p_exc = self.tx.bar0_read32(0x0040_0108);
                let p_cls = self.tx.bar0_read32(0x0040_0110);
                let seq = self.gr.seq;
                log(&format!(
                    "[nv-rt] GR0 FAULT ({err}): GR0 seq={seq} pgraph=(st={p_status:#010x} exc={p_exc:#010x} cls={p_cls:#010x} trap_addr={p_trap_addr:#010x} trap_lo={p_trap_lo:#010x} trap_hi={p_trap_hi:#010x})"
                ));
            }
            if matches!(err, NvError::Mmu(_)) {
                self.faulted = Some(1);
                if let Some(guests) = &self.guests { guests.fail(); }
            }
            return Err(err);
        }
        if self.disp.channels.as_ref().is_some_and(|ch| ch.in_flight.is_some()) {
            let _ = self.poll_scanout(None);
        }
        for index in 0..self.other_heads.len() {
            if self.other_heads[index].channels.as_ref().is_some_and(|ch| ch.in_flight.is_some()) {
                let _ = self.with_head(index as u8 + 1, |rt| rt.poll_scanout(None));
            }
        }
        Ok(())
    }

    pub(crate) fn debug_state(&self) -> String {
        format!(
            "ce=({}/{}/{} gp={}) gr=({}/{}/{} gp={}) fault={:?}",
            self.ce.seq, self.ce.completed_hw(), self.ce.in_flight.len(), self.ce.gp_put,
            self.gr.seq, self.gr.completed_hw(), self.gr.in_flight.len(), self.gr.gp_put,
            self.faulted,
        )
    }

    pub(crate) fn last_fence(&self) -> u64 { self.ch0_last }

    pub(crate) fn completed_fence(&self) -> u64 {
        let ce_done = self.ce.completed_hw();
        let gr_done = self.gr.completed_hw();
        let mut done = self.ch0_completed;
        for &e in &self.ch0_pending {
            if e.ce <= ce_done && e.gr <= gr_done {
                done = e.fence;
            } else {
                break;
            }
        }
        done
    }

    pub(crate) fn wait_fence(&mut self, fence_value: u64, timeout_ms: u32) -> Result<(), NvError> {
        self.wait_channel_fence(None, fence_value, timeout_ms)
    }

    fn wait_channel_fence(&mut self, domain: Option<DomainChannelId>, fence_value: u64, timeout_ms: u32) -> Result<(), NvError> {
        let deadline = self.tx.monotonic_ns().saturating_add(u64::from(timeout_ms) * 1_000_000);
        loop {
            let snapshot = self.tx.fence_snapshot(self.irq_fence)?;
            self.advance_fences();
            let completed = match domain {
                Some(id) => self.domain_completed_fence(id)?,
                None => self.ch0_completed,
            };
            if completed >= fence_value {
                return Ok(());
            }
            self.poll_events()?;
            if self.faulted.is_some() {
                return Err(NvError::Mmu("GB202 channel faulted"));
            }
            let left = deadline.saturating_sub(self.tx.monotonic_ns());
            if left == 0 {
                return Err(NvError::GspTimeout(if domain.is_some() { "GB202 domain fence" } else { "GB202 fence" }));
            }
            self.tx.wait_fence_event(snapshot, left.div_ceil(1_000_000) as u32)?;
        }
    }

    pub(crate) fn drain(&mut self) -> Result<(), NvError> {
        #[cfg(test)]
        { self.drains += 1; }
        if self.faulted.is_some() {
            return Err(NvError::Mmu("GB202 channel faulted"));
        }
        let ce_t = self.ce.seq;
        if ce_t > 0 {
            self.ce.wait_hw(self.tx, self.irq_fence, &mut || channel_events(&self.guard, &mut self.rm), ce_t, self.rpc_timeout_ms, "GB202 CE drain")?;
        }
        let gr_t = self.gr.seq;
        if gr_t > 0 {
            self.gr.wait_hw(self.tx, self.irq_fence, &mut || channel_events(&self.guard, &mut self.rm), gr_t, self.rpc_timeout_ms, "GB202 GR0 drain")?;
        }
        if let Some(nv) = &self.nvenc {
            nv.wait_idle(self.tx, &mut || channel_events(&self.guard, &mut self.rm), self.rpc_timeout_ms)?;
        }
        self.advance_fences();
        Ok(())
    }

    // Every VAS uses the same three BAR0 invalidate registers.
    fn flush_user(&self) -> Result<(), NvError> {
        match &self.guests {
            Some(guests) => guests.flush(self.user_pt.root_dma()),
            None => flush_tlb(self.tx, self.user_pt.root_dma(), None),
        }
    }

    // --- VRAM & Pinned host memory ---

    pub(crate) fn alloc_vram_virtual(&mut self, bytes: u64) -> Result<VirtualVramAlloc, NvError> {
        self.retry_unmap()?;
        let alloc = self.virtual_vram.reserve(bytes, &mut self.frame_pool)?;
        let va = alloc.gpu_ptr().0;
        if let Err(e) = self.user_pt.prepare_large(va, &alloc.frames) {
            self.virtual_vram.release(alloc, &mut self.frame_pool);
            return Err(e);
        }
        // Whole frames can migrate from the image pool to linear storage.
        // Remove any cached KIND 6 alias before publishing the new mapping.
        let result = alloc.frames.iter().try_for_each(|&phys| {
            let image = LARGE_VA_BASE + (phys - self.frame_pool.base);
            if self.user_pt.large_physical(image).is_some() {
                self.user_pt.write_large(image, &[phys], Aperture::VramBlockLinear, false)?;
            }
            Ok(())
        }).and_then(|()| self.user_pt.write_large(va, &alloc.frames, Aperture::Vram, true))
            .and_then(|()| self.flush_user());
        if let Err(e) = result {
            if self.unmap_frames(alloc.clone()).is_err() { self.pending_unmap = Some(alloc); }
            return Err(e);
        }
        Ok(alloc)
    }

    fn retry_unmap(&mut self) -> Result<(), NvError> {
        if let Some(pending) = self.pending_unmap.clone() {
            self.unmap_frames(pending)?;
            self.pending_unmap = None;
        }
        Ok(())
    }

    fn unmap_frames(&mut self, alloc: VirtualVramAlloc) -> Result<(), NvError> {
        self.user_pt.write_large(alloc.gpu_ptr().0, &alloc.frames, Aperture::Vram, false)?;
        self.flush_user()?;
        self.user_pt.reclaim_large();
        self.virtual_vram.release(alloc, &mut self.frame_pool);
        Ok(())
    }

    pub(crate) fn free_vram_virtual(&mut self, alloc: VirtualVramAlloc) -> Result<(), NvError> {
        let retry = self.pending_unmap.as_ref().is_some_and(|p| Arc::ptr_eq(&p.frames, &alloc.frames));
        self.retry_unmap()?;
        if retry { return Ok(()); }
        self.virtual_vram.validate(&alloc)?;
        let va = alloc.gpu_ptr().0;
        if self.domains.values().any(|d| d.vram_maps.range(va..va + alloc.mapped_bytes()).next().is_some()) {
            return Err(NvError::InvalidArg("a domain still maps this virtual VRAM allocation"));
        }
        self.drain()?;
        if let Err(e) = self.unmap_frames(alloc.clone()) {
            self.pending_unmap = Some(alloc);
            return Err(e);
        }
        Ok(())
    }

    pub(crate) fn alloc_vram(&mut self, bytes: u64, align: u64) -> Result<GpuPtr, NvError> {
        if bytes == 0 || !align.is_power_of_two() {
            return Err(NvError::InvalidArg("a VRAM allocation of 0 bytes or non-power-of-two align"));
        }
        let size = bytes.max(PAGE as u64).next_multiple_of(PAGE as u64);
        let align = align.max(PAGE as u64);
        let off = self.vram_heap.alloc(size, align).ok_or(NvError::VramOutOfMemory)?;
        let va = HEAP_VA_BASE + off;
        self.vram_allocs.insert(va, size);
        Ok(GpuPtr(va))
    }

    // A BL VA is a fixed offset from its physical address, so adjacent
    // suballocations can share the boundary PTEs and scan out directly.
    // Only install or retire frames that no neighbouring surface occupies.
    fn surface_frames(&self, va: u64, len: u64) -> (u64, Vec<u64>) {
        let mut first = va / FRAME_BYTES * FRAME_BYTES;
        let mut end = (va + len).next_multiple_of(FRAME_BYTES);
        if self.vram_allocs.range(..va).next_back().is_some_and(|(&base, &n)| base + n > first) {
            first += FRAME_BYTES;
        }
        if self.vram_allocs.range(va + len..end).next().is_some() {
            end -= FRAME_BYTES;
        }
        let frames = (first..end).step_by(FRAME_BYTES as usize)
            .map(|v| self.frame_pool.base + (v - LARGE_VA_BASE)).collect();
        (first, frames)
    }

    fn set_surface_frames(&mut self, va: u64, frames: &[u64], valid: bool) -> Result<(), NvError> {
        self.user_pt.write_large(va, frames, Aperture::VramBlockLinear, valid)?;
        self.flush_user()?;
        if !valid { self.user_pt.reclaim_large(); }
        Ok(())
    }

    fn alloc_surface_vram(&mut self, bytes: u64, align: u64) -> Result<GpuPtr, NvError> {
        let len = bytes.checked_next_multiple_of(PAGE as u64).ok_or(NvError::VramOutOfMemory)?;
        let off = self.frame_pool.extents.alloc_extent(len, align).ok_or(NvError::VramOutOfMemory)?;
        let va = LARGE_VA_BASE + off;
        let (first, frames) = self.surface_frames(va, len);
        if frames.iter().enumerate().any(|(i, &phys)| self.user_pt.large_physical(first + i as u64 * FRAME_BYTES) != Some(phys)) {
            if let Err(e) = self.user_pt.prepare_large(first, &frames) {
                self.frame_pool.extents.free(off);
                return Err(e);
            }
            if let Err(e) = self.set_surface_frames(first, &frames, true) {
                // Never recycle a range while stale translations can reach it.
                if self.set_surface_frames(first, &frames, false).is_ok() { self.frame_pool.extents.free(off); }
                return Err(e);
            }
        }
        self.vram_allocs.insert(va, len);
        Ok(GpuPtr(va))
    }

    pub(crate) fn free_vram(&mut self, ptr: GpuPtr) -> Result<(), NvError> {
        self.release_extent(ptr, false)
    }

    fn release_extent(&mut self, ptr: GpuPtr, recycle: bool) -> Result<(), NvError> {
        let len = *self.vram_allocs.get(&ptr.0).ok_or(NvError::InvalidArg("not a live GB202 VRAM allocation"))?;
        if self.domains.values().any(|d| d.vram_maps.range(..ptr.0 + len).next_back()
            .is_some_and(|(&base, &(size, _))| base + size > ptr.0)) {
            return Err(NvError::InvalidArg("a domain still maps this VRAM allocation"));
        }
        let freed = if ptr.0 >= LARGE_VA_BASE {
            if !recycle {
                let (first, frames) = self.surface_frames(ptr.0, len);
                if !frames.is_empty() { self.set_surface_frames(first, &frames, false)?; }
            }
            self.frame_pool.extents.free(ptr.0 - LARGE_VA_BASE)
        } else {
            self.vram_heap.free(ptr.0 - HEAP_VA_BASE)
        };
        if !freed { return Err(NvError::InvalidArg("freeing unallocated GB202 VRAM")) }
        self.vram_allocs.remove(&ptr.0);
        Ok(())
    }

    pub(crate) fn free_vram_bytes(&self) -> u64 { self.vram_heap.free_bytes() + self.frame_pool.available_bytes() }
    pub(crate) fn vram_live_allocs(&self) -> usize { self.vram_allocs.len() + self.virtual_vram.live_count() }

    fn va_to_vram_phys(&self, image: &Surface3d) -> Result<u64, NvError> {
        self.user_pt.large_physical(image.ptr.0).filter(|_| self.vram_allocs.get(&image.ptr.0).is_some_and(|&len| image.byte_len() <= len))
            .ok_or(NvError::InvalidArg("GB202 scanout outside the image pool"))
    }

    pub(crate) fn alloc_pinned(&mut self, bytes: usize, dma_flags: u32) -> Result<PinnedInfo, NvError> {
        #[cfg(test)]
        { self.pinned_allocations += 1; }
        if bytes == 0 {
            return Err(NvError::InvalidArg("a pinned buffer of 0 bytes"));
        }
        // Pinned buffers expose one CPU span to the host.
        if bytes > MAX_CONTIGUOUS_DMA_BYTES { return Err(NvError::DmaOutOfMemory); }
        let buf = DmaBuf::new(self.tx, bytes, dma_flags)?;
        buf.fill(0, buf.len(), 0)?;
        buf.sync()?;
        let mapped = buf.len() as u64;
        let off = self.pinned_va_heap.alloc(mapped, PAGE as u64).ok_or(NvError::DmaOutOfMemory)?;
        let va = PINNED_VA_BASE + off;
        if let Err(e) = self.user_pt.map(va, buf.dma(), buf.len(), Aperture::Coherent)
            .and_then(|()| self.user_pt.sync())
        {
            let _ = self.pinned_va_heap.free(off);
            return Err(e);
        }
        self.flush_user()?;
        let mut key = self.next_pinned;
        while key == u32::MAX || self.pinned.contains_key(&key) {
            key = key.wrapping_add(1);
        }
        self.next_pinned = key.wrapping_add(1);
        self.pinned.insert(key, Arc::new(GpuBuf { buf, va }));
        Ok(PinnedInfo { id: PinnedId(key), gpu_va: GpuPtr(va), len: bytes })
    }

    pub(crate) fn pinned_write(&self, id: PinnedId, offset: usize, src: &[u8]) -> Result<(), NvError> {
        let b = self.pinned.get(&id.0).ok_or(NvError::InvalidArg("not a live pinned buffer"))?;
        b.buf.write(offset, src)?;
        b.buf.sync_range(offset, src.len())
    }

    pub(crate) fn pinned_read(&self, id: PinnedId, offset: usize, dst: &mut [u8]) -> Result<(), NvError> {
        let b = self.pinned.get(&id.0).ok_or(NvError::InvalidArg("not a live pinned buffer"))?;
        b.buf.sync_range(offset, dst.len())?;
        b.buf.read(offset, dst)
    }

    pub(crate) fn screen_readback(&self, id: PinnedId) -> Result<Arc<GpuBuf<'a, T>>, NvError> {
        let b = self.pinned.get(&id.0).ok_or(NvError::InvalidArg("not a live screen staging buffer"))?;
        let _ = b.buf.sync();
        Ok(b.clone())
    }

    pub(crate) fn pinned_gpu_va(&self, id: PinnedId) -> Option<GpuPtr> {
        self.pinned.get(&id.0).map(|b| GpuPtr(b.va))
    }

    pub(crate) fn pinned_live_count(&self) -> usize { self.pinned.len() + self.private.len() }

    pub(crate) fn free_pinned(&mut self, id: PinnedId) -> Result<(), NvError> {
        if !self.pinned.contains_key(&id.0) {
            return Err(NvError::InvalidArg("not a live pinned buffer"));
        }
        if self.domains.values().any(|d| d.pinned_maps.contains_key(&id.0)) {
            return Err(NvError::InvalidArg("a pinned buffer a domain still maps"));
        }
        self.drain()?;
        self.release_pinned(id)
    }

    pub(crate) fn release_pinned(&mut self, id: PinnedId) -> Result<(), NvError> {
        if self.domains.values().any(|d| d.pinned_maps.contains_key(&id.0)) {
            return Err(NvError::InvalidArg("a pinned buffer a domain still maps"));
        }
        let gbuf = self.pinned.remove(&id.0).ok_or(NvError::InvalidArg("not a live pinned buffer"))?;
        let len = gbuf.buf.len();
        let va = gbuf.va;
        self.user_pt.unmap(va, len)?;
        self.user_pt.sync()?;
        self.flush_user()?;
        let off = va - PINNED_VA_BASE;
        let _ = self.pinned_va_heap.free(off);
        drop(gbuf);
        Ok(())
    }

    // --- Copy Engine operations ---

    pub(crate) fn submit_ce_ch0(&mut self, pb: PushBuf) -> Result<u64, NvError> {
        loop {
            if let Some(f) = self.try_kernel_copy(pb.clone())? {
                return Ok(f);
            }
            let target = self.ce.seq;
            self.ce.wait_hw(self.tx, self.irq_fence, &mut || channel_events(&self.guard, &mut self.rm), target, self.rpc_timeout_ms, "GB202 CE space")?;
        }
    }

    pub(crate) fn try_kernel_copy(&mut self, pb: PushBuf) -> Result<Option<u64>, NvError> {
        if self.faulted.is_some() {
            return Err(NvError::Mmu("GB202 channel faulted"));
        }
        self.advance_fences();
        let Some(ce_seq) = self.ce.try_submit(self.tx, pb)? else {
            return Ok(None);
        };
        let f = self.alloc_fence();
        self.ch0_pending.push_back(FenceEntry { fence: f, ce: ce_seq, gr: 0 });
        self.ch0_last = f;
        Ok(Some(f))
    }

    // --- Logical domain channels multiplexed onto live GR0 + COPY4 ---

    pub(crate) fn issue_domain_channel(&mut self) -> Result<(DomainChannelId, u64), NvError> {
        let mut key = self.next_domain;
        while key == 0 || key == u32::MAX || self.domains.contains_key(&key) {
            key = key.wrapping_add(1);
        }
        self.next_domain = key.wrapping_add(1);
        self.domains.insert(key, DomainSlot { has_3d: true, ..DomainSlot::default() });
        Ok((DomainChannelId(key), 0))
    }

    pub(crate) fn destroy_domain_channel(&mut self, id: DomainChannelId) -> Result<(), NvError> {
        self.drain_domain_channel(id)?;
        self.release_domain_channel(id)
    }

    pub(crate) fn release_domain_channel(&mut self, id: DomainChannelId) -> Result<(), NvError> {
        let dom = self.domains.get(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))?;
        if dom.graphs != 0 {
            return Err(NvError::InvalidArg("domain still referenced by a live NvGraph"));
        }
        // A logical domain cannot stop GR0 or COPY4. Never recycle pages while
        // either engine might still be reading them, including on a fault.
        if self.faulted.is_some() || self.domain_completed_fence(id)? < dom.last_fence {
            return Err(NvError::Mmu("GB202 domain has not retired"));
        }
        let local = dom.local;
        while let Some((&va, &(len, _))) = self.domains[&id.0].vram_maps.first_key_value() {
            self.unmap_domain_vram(id, GpuPtr(va), len)?;
        }
        let private: Vec<_> = self.private.iter().filter_map(|(&va, p)| (p.owner == id).then_some(va)).collect();
        for va in private { self.release_private(va)?; }
        self.domains.remove(&id.0);
        if let Some(store) = local { self.free_vram(store.ptr)?; }
        Ok(())
    }

    pub(super) fn pin_private(&mut self, id: DomainChannelId, pages: Arc<crate::gpu_exec::DomainPages<'a, T>>,
        writable: bool) -> Result<GpuPtr, NvError> {
        self.graph_barrier_va(id)?;
        let off = self.pinned_va_heap.alloc(pages.buf.len as u64, pages.align).ok_or(NvError::DmaOutOfMemory)?;
        let va = PINNED_VA_BASE + off;
        let mut mapped_chunks = 0;
        let result = pages.buf.segments().try_for_each(|(at, buf)| {
            self.user_pt.map(va + at, buf.dma(), buf.len(), Aperture::Coherent)?;
            mapped_chunks += 1;
            Ok(())
        });
        // Keep ownership even when visibility or a subsequent invalidation fails.
        self.private.insert(va, PrivateMapping { owner: id, pages, writable, mapped_chunks });
        if let Err(e) = result {
            self.release_private(va)?;
            return Err(e);
        }
        self.sync_mappings()?;
        Ok(GpuPtr(va))
    }

    fn release_private(&mut self, va: u64) -> Result<(), NvError> {
        let p = self.private.get_mut(&va).ok_or(NvError::InvalidArg("unknown private mapping"))?;
        for (off, buf) in p.pages.buf.segments().take(p.mapped_chunks).rev() {
            self.user_pt.unmap(va + off, buf.len())?;
            p.mapped_chunks -= 1;
        }
        self.sync_mappings()?;
        self.pinned_va_heap.free(va - PINNED_VA_BASE);
        self.private.remove(&va);
        Ok(())
    }

    fn sync_mappings(&mut self) -> Result<(), NvError> {
        self.user_pt.sync()?;
        self.flush_user()
    }

    pub(crate) fn map_domain_vram(&mut self, id: DomainChannelId, ptr: GpuPtr, len: u64, writable: bool) -> Result<(), NvError> {
        self.retry_unmap()?;
        self.graph_barrier_va(id)?;
        let end = ptr.0.checked_add(len).filter(|_| len != 0 && (ptr.0 | len) % PAGE as u64 == 0)
            .ok_or(NvError::InvalidArg("invalid domain VRAM range"))?;
        if self.virtual_vram.containing(ptr.0, len).is_some() {
            if ptr.0 % FRAME_BYTES != 0 || len % FRAME_BYTES != 0 || !writable {
                return Err(NvError::InvalidArg("GB202 large mappings require whole writable frames"));
            }
        } else if !self.vram_allocs.range(..=ptr.0).next_back().is_some_and(|(&base, &bytes)| end <= base + bytes) {
            return Err(NvError::InvalidArg("domain mapping outside a live VRAM allocation"));
        }
        // A texture owner can lend its exact range to readers. They share
        // the writer's PTE until it leaves. Never reopen a sealed program.
        let mut shared = false;
        for (&key, dom) in &self.domains {
            if let Some((&base, &(bytes, rw))) = dom.vram_maps.range(..end).next_back() {
                if base + bytes <= ptr.0 { continue }
                if key == id.0 || (base, bytes) != (ptr.0, len) || (writable && !rw) {
                    return Err(NvError::InvalidArg("conflicting GB202 domain mapping"));
                }
                shared = true;
            }
        }
        if !writable && !shared && ptr.0 >= LARGE_VA_BASE {
            return Err(NvError::InvalidArg("a read-only image requires a live owner"));
        }
        self.domains.get_mut(&id.0).unwrap().vram_maps.insert(ptr.0, (len, writable));
        // Only linear program pages can be sealed. Image readers share the
        // physical channel's large KIND=6 PTE for the lifetime of the image.
        if !writable && !shared {
            let seal = self.user_pt.remap_aperture(ptr.0, len as usize, Aperture::VramRo)
                .and_then(|_| self.sync_mappings());
            if let Err(e) = seal {
                // Leave the range reserved if restoring its PTE also fails.
                let _ = self.unmap_domain_vram(id, ptr, len);
                return Err(e)
            }
        }
        Ok(())
    }

    pub(crate) fn unmap_domain_vram(&mut self, id: DomainChannelId, ptr: GpuPtr, len: u64) -> Result<(), NvError> {
        let dom = self.domains.get(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))?;
        let &(_, writable) = dom.vram_maps.get(&ptr.0).filter(|(bytes, _)| *bytes == len)
            .ok_or(NvError::InvalidArg("not a VRAM range mapped in this domain"))?;
        let mut others = self.domains.iter().filter(|&(&key, _)| key != id.0)
            .filter_map(|(_, d)| d.vram_maps.get(&ptr.0));
        let change = match others.next() {
            None if !writable => Some(Aperture::Vram),
            Some(&(_, false)) if writable && !others.any(|&(_, rw)| rw) => Some(Aperture::VramRo),
            _ => None,
        };
        if let Some(aperture) = change.filter(|_| ptr.0 < LARGE_VA_BASE) {
            self.user_pt.remap_aperture(ptr.0, len as usize, aperture)?;
            self.sync_mappings()?;
        }
        self.domains.get_mut(&id.0).unwrap().vram_maps.remove(&ptr.0);
        Ok(())
    }

    pub(super) fn domain_va_walk(&self, id: DomainChannelId, va: u64) -> Option<(GmmuAperture, u64, GpuPageSize, bool)> {
        let dom = self.domains.get(&id.0)?;
        if let Some((&base, p)) = self.private.range(..=va).next_back() {
            if p.owner == id && p.mapped_chunks == p.pages.buf.segments().len() {
                if let Some(bus) = p.pages.buf.dma_at((va - base) as usize) {
                    return Some((GmmuAperture::SysMemCoherent, bus, GpuPageSize::Page4K, p.writable));
                }
            }
        }
        let (&base, &(len, writable)) = dom.vram_maps.range(..=va).next_back()?;
        if va - base >= len { return None }
        let (ap, pa, size, _) = self.gpu_va_walk(va)?;
        Some((ap, pa, size, writable))
    }

    pub(super) fn check_domain_program(&self, id: DomainChannelId, k: &NvKernel) -> Result<(), NvError> {
        let base = k.program_va.0;
        let mapped = self.domains.get(&id.0).and_then(|dom| dom.vram_maps.get(&base));
        if base >= LARGE_VA_BASE || k.code_len == 0 || k.code_len % 16 != 0 || k.code_len != k.desc.code_bytes_len as usize
            || !matches!(mapped, Some(&(bytes, false)) if bytes >= k.code_len as u64)
            || self.domains.values().any(|d| d.vram_maps.get(&base).is_some_and(|&(_, rw)| rw)) {
            return Err(NvError::InvalidArg("GB202 program needs a sealed domain VRAM mapping"));
        }
        Ok(())
    }

    pub(super) fn domain_local(&self, id: DomainChannelId) -> Result<Option<LocalStore>, NvError> {
        self.domains.get(&id.0).map(|d| d.local).ok_or(NvError::InvalidArg("not a live domain channel"))
    }

    pub(super) fn set_domain_local(&mut self, id: DomainChannelId, store: LocalStore) -> Result<(), NvError> {
        self.domains.get_mut(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))?.local = Some(store);
        Ok(())
    }

    pub(crate) fn map_domain_pinned(&mut self, id: DomainChannelId, pinned: PinnedId) -> Result<GpuPtr, NvError> {
        let (va, len) = {
            let b = self.pinned.get(&pinned.0).ok_or(NvError::InvalidArg("not a live pinned buffer"))?;
            (b.va, b.buf.len() as u64)
        };
        let dom = self.domains.get_mut(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))?;
        if dom.pinned_maps.contains_key(&pinned.0) {
            return Err(NvError::InvalidArg("pinned buffer already mapped in domain"));
        }
        dom.pinned_maps.insert(pinned.0, (va, len));
        Ok(GpuPtr(va))
    }

    pub(crate) fn unmap_domain_pinned(&mut self, id: DomainChannelId, pinned: PinnedId) -> Result<(), NvError> {
        let dom = self.domains.get_mut(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))?;
        dom.pinned_maps.remove(&pinned.0).ok_or(NvError::InvalidArg("pinned buffer not mapped in domain"))?;
        Ok(())
    }

    pub(crate) fn domain_pinned_range(&self, id: DomainChannelId, pinned: PinnedId) -> Result<(u64, u64), NvError> {
        self.domains.get(&id.0)
            .ok_or(NvError::InvalidArg("not a live domain channel"))?
            .pinned_maps.get(&pinned.0).copied()
            .ok_or(NvError::InvalidArg("a staging buffer the domain does not map"))
    }

    fn record_domain_ce(&mut self, id: DomainChannelId, ce_seq: u64) -> Result<u64, NvError> {
        self.advance_fences();
        let f = self.alloc_fence();
        let dom = self.domains.get_mut(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))?;
        dom.pending.push_back(FenceEntry { fence: f, ce: ce_seq, gr: 0 });
        dom.last_fence = f;
        Ok(f)
    }

    fn record_domain_gr(&mut self, id: DomainChannelId, gr_seq: u64) -> Result<u64, NvError> {
        self.advance_fences();
        let f = self.alloc_fence();
        let ce_dep = self.ce.seq;
        let dom = self.domains.get_mut(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))?;
        dom.pending.push_back(FenceEntry { fence: f, ce: ce_dep, gr: gr_seq });
        dom.last_fence = f;
        Ok(f)
    }

    pub(super) fn batch_rings(&self) -> (u64, u64, usize, usize) {
        (VA_GR_CBUF0 + BATCH_QMD as u64, VA_GR_CBUF0 + BATCH_CBUF as u64, self.qmd_put, self.cbuf_put)
    }

    pub(super) fn batch_barrier_va(&self) -> u64 { self.gr.va_sem + crate::cmd::SEM_OFF_GRAPH_BARRIER }

    pub(super) fn submit_compute(&mut self, pb: &PushBuf, copies: &[std::ops::Range<usize>],
        qmds: &[u8], banks: &[u8], local: u32) -> Result<u64, NvError> {
        let mut prefix = PushBuf::new();
        if local != 0 {
            self.ensure_local_mem(local)?;
            self.local_mem.unwrap().bind(&mut prefix);
        }
        loop {
            if let Some(f) = self.try_compute_batch(None, pb, copies, prefix.clone(), 0, qmds, 0, banks, || Ok(()))? {
                return Ok(f)
            }
            self.drain()?;
        }
    }

    pub(super) fn try_compute_batch(&mut self, id: Option<DomainChannelId>, pb: &PushBuf,
        copies: &[std::ops::Range<usize>], prefix: PushBuf, qat: usize, qmds: &[u8],
        cat: usize, banks: &[u8], stage: impl FnOnce() -> Result<(), NvError>) -> Result<Option<u64>, NvError> {
        if self.faulted.is_some() { return Err(NvError::Mmu("GB202 channel faulted")) }
        if let Some(id) = id { self.graph_barrier_va(id)?; }
        let wraps = (!qmds.is_empty() && qat < self.qmd_put) || (!banks.is_empty() && cat < self.cbuf_put);
        if wraps && self.gr.completed_hw() < self.batch_gr { return Ok(None) }
        let queues = ComputeQueues::split(pb, copies, prefix, self.gr.seq, self.ce.seq, self.handoff)?;
        let copy = !queues.ce.words.is_empty();
        if self.gr.try_reserve(4 * (queues.gr.words.len() + self.gr.tail_words()), 1)?.is_none()
            || (copy && self.ce.try_reserve(4 * (queues.ce.words.len() + self.ce.tail_words()), 1)?.is_none()) {
            return Ok(None);
        }
        for (off, bytes) in [(BATCH_QMD + qat, qmds), (BATCH_CBUF + cat, banks)] {
            if !bytes.is_empty() {
                self.gr_cbuf0.write(off, bytes)?;
                self.gr_cbuf0.sync_range(off, bytes.len())?;
            }
        }
        stage()?;
        // Exclusive access spans both reservations and publication. A transport
        // failure after either GP_PUT is ambiguous, so quarantine both queues.
        let publish = (|| {
            if copy {
                self.ce.try_submit(self.tx, queues.ce)?.ok_or(NvError::Mmu("lost COPY4 reservation"))?;
            }
            self.gr.try_submit(self.tx, queues.gr)?.ok_or(NvError::Mmu("lost GR0 reservation"))
        })();
        let gr = publish.inspect_err(|_| self.faulted = Some(1))?;
        self.renew_perf_lease();
        self.handoff = queues.handoff;
        if !qmds.is_empty() {
            self.qmd_put = qat + qmds.len();
            self.cbuf_put = cat + banks.len();
            self.batch_gr = gr;
        }
        let f = match id {
            Some(id) => self.record_domain_gr(id, gr)?,
            None => {
                self.advance_fences();
                let f = self.alloc_fence();
                self.ch0_pending.push_back(FenceEntry { fence: f, ce: self.ce.seq, gr });
                self.ch0_last = f;
                f
            }
        };
        Ok(Some(f))
    }

    pub(crate) fn graph_barrier_va(&self, id: DomainChannelId) -> Result<u64, NvError> {
        self.domains.get(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))?;
        // All logical domains submit in order to this physical GR channel.
        Ok(self.batch_barrier_va())
    }

    pub(crate) fn retain_domain_graph(&mut self, id: DomainChannelId, retain: bool) -> Result<(), NvError> {
        let dom = self.domains.get_mut(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))?;
        dom.graphs = if retain { dom.graphs.checked_add(1) } else { dom.graphs.checked_sub(1) }
            .ok_or(NvError::InvalidArg("invalid domain graph count"))?;
        Ok(())
    }

    pub(crate) fn launch_domain_graph(&mut self, id: DomainChannelId, entries: &[u64]) -> Result<u64, NvError> {
        self.graph_barrier_va(id)?;
        if self.faulted.is_some() {
            return Err(NvError::Mmu("GB202 channel faulted"));
        }
        let ce = self.ce.seq;
        if self.ce.reclaim_finished() < ce {
            self.ce.wait_hw(self.tx, self.irq_fence, &mut || channel_events(&self.guard, &mut self.rm), ce, self.rpc_timeout_ms, "GB202 graph reads after CE writes")?;
        }
        loop {
            if let Some(seq) = self.gr.try_submit_entries(self.tx, entries, &[])? {
                self.renew_perf_lease();
                return self.record_domain_gr(id, seq);
            }
            let oldest = self.gr.in_flight.front().ok_or(NvError::InvalidArg("GB202 graph exceeds empty ring"))?.seq;
            self.gr.wait_hw(self.tx, self.irq_fence, &mut || channel_events(&self.guard, &mut self.rm), oldest, self.rpc_timeout_ms, "GB202 graph GPFIFO space")?;
        }
    }

    pub(crate) fn upload_on(
        &mut self, id: DomainChannelId, staging: PinnedId, offset: u64, dst: GpuPtr, len: u64,
    ) -> Result<Option<u64>, NvError> {
        self.try_upload_batch_on(id, staging, &[(offset, dst, len)], true)
    }

    /// `(offset, dst, len)` copies out of `staging` on COPY4 behind one doorbell. With `wait_gr`
    /// they follow all GR0 work submitted so far. Without it they overlap that work, which then
    /// must neither read nor write their destinations: a ring slot whose reader has retired.
    pub(crate) fn try_upload_batch_on(
        &mut self, id: DomainChannelId, staging: PinnedId, copies: &[(u64, GpuPtr, u64)], wait_gr: bool,
    ) -> Result<Option<u64>, NvError> {
        if self.faulted.is_some() {
            return Err(NvError::Mmu("GB202 channel faulted"));
        }
        let (va, mapped) = self.domain_pinned_range(id, staging)?;
        let mut pb = PushBuf::new();
        if wait_gr {
            push_sem_wait_64(&mut pb, SUBCH_COPY, VA_GR_SEM, self.gr.seq);
        }
        encode_uploads(&mut pb, va, mapped, copies)?;
        let Some(ce_seq) = self.ce.try_submit(self.tx, pb)? else {
            return Ok(None);
        };
        Ok(Some(self.record_domain_ce(id, ce_seq)?))
    }

    pub(crate) fn upload_rect_on(
        &mut self, id: DomainChannelId, src: u64, src_pitch: u32, dst: u64, dst_pitch: u32, row_bytes: u32, rows: u32,
    ) -> Result<Option<u64>, NvError> {
        if self.faulted.is_some() {
            return Err(NvError::Mmu("GB202 channel faulted"));
        }
        if !self.domains.contains_key(&id.0) {
            return Err(NvError::InvalidArg("not a live domain channel"));
        }
        let mut pb = PushBuf::new();
        push_sem_wait_64(&mut pb, SUBCH_COPY, VA_GR_SEM, self.gr.seq);
        ce::ce_copy_2d(&mut pb, src, src_pitch, dst, dst_pitch, row_bytes, rows)?;
        push_membar(&mut pb, SUBCH_COPY, false);
        let Some(ce_seq) = self.ce.try_submit(self.tx, pb)? else {
            return Ok(None);
        };
        Ok(Some(self.record_domain_ce(id, ce_seq)?))
    }

    pub(crate) fn try_copy_scanout_on(
        &mut self, id: DomainChannelId, src: &Surface3d, destinations: &[Surface3d],
    ) -> Result<Option<u64>, NvError> {
        if self.faulted.is_some() {
            return Err(NvError::Mmu("GB202 channel faulted"));
        }
        if !self.domains.contains_key(&id.0) {
            return Err(NvError::InvalidArg("not a live domain channel"));
        }
        let mut pb = PushBuf::new();
        push_sem_wait_64(&mut pb, SUBCH_COPY, VA_GR_SEM, self.gr.seq);
        for dst in destinations.iter().filter(|d| d.ptr != src.ptr) {
            src.copy_to(&mut pb, dst)?;
        }
        push_membar(&mut pb, SUBCH_COPY, true);
        let Some(ce_seq) = self.ce.try_submit(self.tx, pb)? else {
            return Ok(None);
        };
        Ok(Some(self.record_domain_ce(id, ce_seq)?))
    }

    pub(crate) fn domain_completed_fence(&self, id: DomainChannelId) -> Result<u64, NvError> {
        let dom = self.domains.get(&id.0).ok_or(NvError::InvalidArg("not a live domain channel"))?;
        let ce_done = self.ce.completed_hw();
        let gr_done = self.gr.completed_hw();
        let mut done = dom.completed;
        for &e in &dom.pending {
            if e.ce <= ce_done && e.gr <= gr_done {
                done = e.fence;
            } else {
                break;
            }
        }
        Ok(done)
    }

    pub(crate) fn domain_last_fence(&self, id: DomainChannelId) -> Option<u64> {
        self.domains.get(&id.0).map(|d| d.last_fence)
    }

    pub(crate) fn domain_has_3d(&self, id: DomainChannelId) -> bool {
        self.domains.get(&id.0).is_some_and(|d| d.has_3d)
    }

    pub(crate) fn domain_channel_count(&self) -> usize { self.domains.len() }

    pub(crate) fn domain_3d_submit_words(&self, id: DomainChannelId) -> Result<usize, NvError> {
        if !self.domains.contains_key(&id.0) {
            return Err(NvError::InvalidArg("not a live domain channel"));
        }
        Ok(GR_METHOD_BYTES / 4 - FENCE_TAIL_WORDS)
    }

    pub(crate) fn wait_domain_fence(&mut self, id: DomainChannelId, fence_value: u64, timeout_ms: u32) -> Result<(), NvError> {
        self.wait_channel_fence(Some(id), fence_value, timeout_ms)
    }

    pub(crate) fn drain_domain_channel(&mut self, id: DomainChannelId) -> Result<(), NvError> {
        if self.faulted.is_some() { return Err(NvError::Mmu("GB202 channel faulted")) }
        let last = self.domain_last_fence(id).ok_or(NvError::InvalidArg("not a live domain channel"))?;
        self.wait_domain_fence(id, last, self.rpc_timeout_ms)
    }

    // --- 3D and SM120 compute submission on GR0 ---

    /// One reservation publishes the entire native stream or leaves it retryable.
    fn run_3d(&mut self, domain: Option<DomainChannelId>, methods: &PushBuf) -> Result<Option<u64>, NvError> {
        let pb = &mut self.setup_3d;
        pb.words.clear();
        let ce_seq = self.ce.seq;
        if ce_seq > self.last_gr_ce_wait {
            push_sem_wait_64(pb, SUBCH_3D, VA_CE_SEM, ce_seq);
        }
        if domain != self.active_3d {
            pb.words.extend_from_slice(&self.init_3d.words);
        }
        if ce_seq > self.last_gr_ce_wait {
            Push3d::new(pb).invalidate_shader_caches();
        }
        let prefix = pb.words.len();
        pb.inc(SUBCH_3D, NVCE97_FLUSH_PENDING_WRITES, &[0]);
        push_membar(pb, SUBCH_3D, true);
        let (before, after) = pb.words.split_at(prefix);
        let bytes = &mut self.frame_3d;
        bytes.clear();
        bytes.reserve((pb.words.len() + methods.words.len()) * 4);
        for words in [before, &methods.words, after] {
            bytes.extend(words.iter().flat_map(|w| w.to_le_bytes()));
        }
        let Some(seq) = self.gr.try_submit_entries(self.tx, &[], bytes)? else { return Ok(None) };
        self.active_3d = domain;
        self.last_gr_ce_wait = ce_seq;
        self.renew_perf_lease();
        Ok(Some(seq))
    }

    pub(crate) fn submit_3d(&mut self, methods: &PushBuf) -> Result<u64, NvError> {
        if self.faulted.is_some() {
            return Err(NvError::Mmu("GB202 channel faulted"));
        }
        let gr_seq = loop {
            if let Some(seq) = self.run_3d(None, methods)? { break seq }
            let oldest = self.gr.in_flight.front().ok_or(NvError::InvalidArg("GB202 frame exceeds empty ring"))?.seq;
            self.gr.wait_hw(self.tx, self.irq_fence, &mut || channel_events(&self.guard, &mut self.rm), oldest, self.rpc_timeout_ms, "GB202 GR0 space")?;
        };
        let f = self.alloc_fence();
        self.ch0_pending.push_back(FenceEntry { fence: f, ce: self.ce.seq, gr: gr_seq });
        self.ch0_last = f;
        Ok(f)
    }

    pub(crate) fn try_submit_3d_on(&mut self, id: DomainChannelId, methods: &PushBuf) -> Result<Option<u64>, NvError> {
        if self.faulted.is_some() {
            return Err(NvError::Mmu("GB202 channel faulted"));
        }
        if !self.domains.contains_key(&id.0) {
            return Err(NvError::InvalidArg("not a live domain channel"));
        }
        let Some(gr_seq) = self.run_3d(Some(id), methods)? else {
            return Ok(None);
        };
        Ok(Some(self.record_domain_gr(id, gr_seq)?))
    }

    pub(crate) fn submit_3d_on(&mut self, id: DomainChannelId, methods: &PushBuf) -> Result<u64, NvError> {
        loop {
            if let Some(f) = self.try_submit_3d_on(id, methods)? {
                return Ok(f);
            }
            let ce_t = self.ce.seq;
            if ce_t > self.ce.completed_hw() {
                self.ce.wait_hw(self.tx, self.irq_fence, &mut || channel_events(&self.guard, &mut self.rm), ce_t, self.rpc_timeout_ms, "GB202 CE before 3D")?;
            } else {
                let gr_t = self.gr.seq;
                self.gr.wait_hw(self.tx, self.irq_fence, &mut || channel_events(&self.guard, &mut self.rm), gr_t, self.rpc_timeout_ms, "GB202 GR0 space")?;
            }
        }
    }

    pub(crate) fn launch_kernel(
        &mut self, id: Option<DomainChannelId>, kernel: &NvKernel, grid: [u32; 3], packed_params: &[u8],
    ) -> Result<u64, NvError> {
        if self.faulted.is_some() {
            return Err(NvError::Mmu("GB202 channel faulted"));
        }
        if let Some(id) = id { self.graph_barrier_va(id)?; }
        self.advance_fences();
        let cbuf = launch::build_cbuf0(&kernel.desc, grid, packed_params)?;
        if cbuf.len() > GR_CBUF0_BYTES {
            return Err(NvError::InvalidArg("GB202 compute cbuf0 too large"));
        }
        let slot = self.launch_put;
        let q = (NVENC_SLOTS + 1 + slot) * QMD_STRIDE;
        let c = LAUNCH_CBUF + slot * GR_CBUF0_BYTES;
        let mut pb = PushBuf::new();
        push_sem_wait_64(&mut pb, SUBCH_COMPUTE, VA_CE_SEM, self.ce.seq);
        if kernel.desc.local_mem_bytes != 0 {
            self.ensure_local_mem(kernel.desc.local_mem_bytes)?;
            self.local_mem.unwrap().bind(&mut pb);
        }
        let qmd_bytes = encode_graph_dispatch(
            &mut pb, GpuPtr(VA_GR_QMD + q as u64), kernel.program_va, &kernel.desc, grid,
            GpuPtr(VA_GR_CBUF0 + c as u64), None,
        )?;
        let mut events = || channel_events(&self.guard, &mut self.rm);
        self.gr.wait_hw(self.tx, self.irq_fence, &mut events, self.launch_gr[slot], self.rpc_timeout_ms, "GB202 launch slot")?;
        self.gr_cbuf0.write(c, &cbuf)?;
        self.gr_cbuf0.sync_range(c, cbuf.len())?;
        self.gr_qmd.write(q, &qmd_bytes)?;
        self.gr_qmd.sync_range(q, qmd_bytes.len())?;
        let methods = pb.bytes();
        let gr_seq = loop {
            if let Some(seq) = self.gr.try_submit_entries(self.tx, &[], &methods)? { break seq }
            let oldest = self.gr.in_flight.front().ok_or(NvError::Mmu("missing GR0 submission"))?.seq;
            self.gr.wait_hw(self.tx, self.irq_fence, &mut events, oldest, self.rpc_timeout_ms, "GB202 GR0 space")?;
        };
        self.launch_gr[slot] = gr_seq;
        self.launch_put = (slot + 1) % LAUNCH_SLOTS;
        self.renew_perf_lease();
        match id {
            Some(dom) => self.record_domain_gr(dom, gr_seq),
            None => {
                let f = self.alloc_fence();
                self.ch0_pending.push_back(FenceEntry { fence: f, ce: self.ce.seq, gr: gr_seq });
                self.ch0_last = f;
                Ok(f)
            }
        }
    }

    // --- NvDisplay 5.0 scanout (0xca70 + 0xca7d Core + 0xca7e Window) ---

    pub(crate) fn ensure_scanout(&mut self, mode: FirmwareMode) -> Result<(), NvError> {
        if (mode.w, mode.h) != (self.disp.vp_w, self.disp.vp_h) {
            return Err(NvError::InvalidArg("GB202 scanout mode does not match active UEFI GOP viewport"));
        }
        if self.disp.channels.is_some() {
            return Ok(());
        }
        let zeroed = |len| {
            let b = DmaBuf::new(self.tx, len, 0)?;
            b.fill(0, b.len(), 0)?;
            b.sync()?;
            Ok::<_, NvError>(b)
        };
        let win_pb = zeroed(DISP_PB_BYTES)?;
        let core_notif = zeroed(PAGE)?;
        let win_sync = zeroed(PAGE)?;
        let win_chan = DispChannel::Window(self.disp.window);
        let win_handle = DISP_WINDOW_BASE + self.disp.window;
        let (win_put_reg, _) = win_chan.dma_registers()?;
        let win_binding = DispChannelPushbuffer {
            channel: win_chan,
            address_space: AddrSpace::Sysmem,
            physical_addr: win_pb.dma(),
            limit: u64::from(DISP_PB_SIZE.bytes() - 1),
            cache_snoop: true,
            target: PBTargetAperture::PhysPciCoherent,
            pb_size: DISP_PB_SIZE,
        };
        let first = self.disp_core.is_none();
        if first {
            let pb = zeroed(DISP_PB_BYTES)?;
            let (put_reg, _) = DispChannel::Core.dma_registers()?;
            let binding = DispChannelPushbuffer { channel: DispChannel::Core, physical_addr: pb.dma(), ..win_binding };
            self.rm.with_rpc(self.guard.rpc_mut(), |objs| {
                objs.alloc(DEVICE, DISP_ROOT, Allocation::DisplayRoot)?;
                if let Err(err) = objs.alloc_display_channel(SUBDEVICE, DISP_ROOT, DISP_CORE, binding) {
                    objs.free_handle(DISP_ROOT)?;
                    return Err(err);
                }
                Ok(())
            })?;
            self.disp_core = Some(DisplayCore { pb, put_reg, put: 0 });
        }
        let window = self.rm.with_rpc(self.guard.rpc_mut(), |objs| {
            objs.alloc_display_channel(SUBDEVICE, DISP_ROOT, win_handle, win_binding)
        });
        if let Err(err) = window {
            if first {
                self.close_core()?;
            }
            return Err(err);
        }
        let cursor = self.open_cursor().inspect_err(|err| {
            if let Some(log) = self.log { log(&format!("[nv-rt] hardware cursor unavailable: {err}")); }
        }).ok();
        self.disp.channels = Some(ActiveDispChannels {
            cursor, win_pb, core_notif, win_sync, win_put_reg, win_put: 0,
            submitted: self.disp.completed,
            in_flight: None, shown: None, fresh: true,
        });
        self.disp.scan_format = mode.format;
        if let Some(log) = self.log {
            log(&format!(
                "[nv-rt] scanout channels ready ({}x{} head={} sor={} win={})",
                self.disp.vp_w, self.disp.vp_h, self.disp.head, self.disp.sor, self.disp.window
            ));
        }
        // Mode policy applies to the primary output. The other windows
        // take over their own firmware raster without retraining its link.
        if self.layout.head(0).is_some_and(|primary| primary.display_id != self.disp.display_id) {
            return Ok(());
        }
        let policy = self.disp.policy;
        self.probe_display_inventory().and_then(|()| self.light_at_setup(policy)).inspect_err(|err| {
            if let Some(log) = self.log {
                log(&format!("[nv-rt] modeset failed: {err}"));
            }
        }).or_else(|err| self.release_scanout().and(Err(err)))
    }

    pub(crate) fn scanout_interval_ns(&self) -> Option<u64> { self.disp.snapshot.timing().frame_interval_ns() }
    pub(crate) fn scanout_state(&self) -> ScanoutState { self.disp.state }
    pub(crate) fn flip_completed(&self) -> u64 { self.disp.completed }

    fn submit_phase_b_core_and_window(&mut self, surface: hdmi::ScanSurface, seq: u64, slot: usize, acquire: Option<(DispAddress, u64)>) -> Result<(), NvError> {
        let Some(ch) = self.disp.channels.as_mut() else {
            return Err(NvError::InvalidArg("GB202 scanout channels not open"));
        };
        let core_notif_addr = DispAddress { address: ch.core_notif.dma(), target: AddressTarget::PhysicalPciCoherent };
        let mut core_stream = DispPushBuf::new();
        core_stream.method(nvca7d::SET_SURFACE_ADDRESS_HI_NOTIFIER, &core_notif_addr.words()?)?;
        core_stream.method(nvca7d::SET_NOTIFIER_CONTROL, &[nvca7d::NOTIFY_ENABLE])?;
        self.disp.snapshot.arm(&mut core_stream)?;
        let wstride = self.disp.window * nvca7d::WINDOW_STRIDE;
        core_stream.window_owner(self.disp.window, Some(self.disp.head))?;
        core_stream.method(nvca7d::WINDOW_SET_WINDOW_FORMAT_USAGE_BOUNDS + wstride, &[self.disp.pre_core_fmt])?;
        let fetch = disp_gb202::window_fetch_bound(self.disp.pre_core_use, self.disp.vp_w);
        core_stream.method(nvca7d::WINDOW_SET_WINDOW_USAGE_BOUNDS + wstride, &[fetch])?;
        if self.disp.pre_core_phys != 0 {
            core_stream.window_physical(self.disp.window, self.disp.pre_core_phys)?;
        }
        let win_interlock = 1u32 << self.disp.window;
        core_stream.method(nvca7d::SET_INTERLOCK_FLAGS, &[0, win_interlock])?;
        core_stream.method(nvca7d::UPDATE, &[0])?;

        let shared = self.disp_core.as_mut().ok_or(NvError::InvalidArg("GB202 display core not open"))?;
        shared.put = write_disp_words_ring(&shared.pb, shared.put, &core_stream.words)?;
        let mut zero_notif = [0u8; 16];
        DispNotifier::arm_not_begun(&mut zero_notif);
        ch.core_notif.write(0, &zero_notif)?;
        ch.core_notif.sync_range(0, 16)?;

        {
            let wn_addr = DispAddress { address: ch.win_sync.dma() + WIN_NOTIF_OFF[slot] as u64, target: AddressTarget::PhysicalPciCoherent };
            let sem_addr = DispAddress { address: ch.win_sync.dma() + WIN_SEM_OFF[slot] as u64, target: AddressTarget::PhysicalPciCoherent };
            let flip = WindowFlip { release: Some((sem_addr, seq)), ..surface.flip(Some(wn_addr), true) };
            let stream = flip.pushbuf_after(acquire)?;
            ch.win_put = write_disp_words_ring(&ch.win_pb, ch.win_put, &stream.words)?;
            ch.win_sync.write(WIN_NOTIF_OFF[slot], &zero_notif)?;
            ch.win_sync.sync_range(WIN_NOTIF_OFF[slot], 16)?;
            ch.win_sync.write_u64(WIN_SEM_OFF[slot], 0)?;
            ch.win_sync.sync_range(WIN_SEM_OFF[slot], 8)?;
        }
        fence(Ordering::SeqCst);
        self.tx.bar0_write32(ch.win_put_reg, ch.win_put);
        self.tx.bar0_write32(shared.put_reg, shared.put);
        Ok(())
    }

    pub(crate) fn poll_scanout(&mut self, front: Option<&Surface3d>) -> Result<(ScanoutState, u64, Option<u64>), NvError> {
        self.poll_scanout_after(front, None)
    }

    pub(crate) fn poll_scanout_after(&mut self, front: Option<&Surface3d>, render: Option<(DomainChannelId, u64)>)
        -> Result<(ScanoutState, u64, Option<u64>), NvError> {
        let Some(_) = self.disp.channels.as_ref() else {
            return Ok((self.disp.state, self.disp.completed, None));
        };

        // Step 1: Check in-flight flip latch / retirement.
        if let Some(ch) = self.disp.channels.as_mut() {
            if let Some(pf) = ch.in_flight.as_ref() {
                let latched = if pf.first {
                    let iso = armed_window_iso(self.tx, self.disp.window).unwrap_or((u32::MAX, u32::MAX));
                    if !pf.phase_b {
                        let wn = read_notifier_at(&ch.win_sync, WIN_NOTIF_OFF[pf.slot])?;
                        wn.status != NotifierStatus::NotBegun && iso == pf.want_iso
                    } else {
                        let cn = read_notifier_at(&ch.core_notif, 0)?;
                        cn.status == NotifierStatus::Finished && iso == pf.want_iso
                    }
                } else {
                    let prev_slot = ((pf.seq - 1) & 1) as usize;
                    let sem_prev = read_semaphore_at(&ch.win_sync, WIN_SEM_OFF[prev_slot])?;
                    let wn_cur = read_notifier_at(&ch.win_sync, WIN_NOTIF_OFF[pf.slot])?;
                    let iso = armed_window_iso(self.tx, self.disp.window).unwrap_or((u32::MAX, u32::MAX));
                    sem_prev == pf.seq - 1 && wn_cur.status != NotifierStatus::NotBegun && iso == pf.want_iso
                };
                if latched {
                    let done_seq = pf.seq;
                    self.display_probe.sample(self.tx, self.disp.head, self.disp.window, done_seq, "latched", self.log);
                    ch.shown = Some(pf.surface);
                    ch.in_flight = None;
                    self.disp.completed = done_seq;
                    self.disp.state = ScanoutState::Live;
                }
            }
        }

        // Step 2: Submit next flip if requested and no flip is currently in flight.
        let mut issued = None;
        if let Some(surf) = front {
            let idle = self.disp.channels.as_ref().is_some_and(|ch| ch.in_flight.is_none());
            if idle {
                if surf.w != self.disp.vp_w || surf.h != self.disp.vp_h {
                    return Err(NvError::InvalidArg("GB202 flip surface dimensions or layout mismatch"));
                }
                let surface = self.scan_surface(surf)?;
                let want = surface.flip(None, false).iso_words()?;
                let ch = self.disp.channels.as_ref().unwrap();
                let (seq, first) = (ch.submitted + 1, ch.fresh);
                let slot = (seq & 1) as usize;

                let need_phase_b = if first {
                    let wctl = self.tx.bar0_read32(
                        nvca7d::ARMED_BASE + nvca7d::WINDOW_SET_CONTROL + self.disp.window * nvca7d::WINDOW_STRIDE,
                    );
                    let (_, iso_lo) = armed_window_iso(self.tx, self.disp.window).unwrap_or((0, 0));
                    is_pri_invalid(wctl) || (wctl & 0xf) != self.disp.head || (iso_lo & 1 == 0)
                        || disp_gb202::window_fetch_bound(self.disp.pre_core_use, self.disp.vp_w) != self.disp.pre_core_use
                } else {
                    false
                };

                let acquire = if let Some((id, fence)) = render {
                    self.advance_fences();
                    let dom = self.domains.get(&id.0).ok_or(NvError::InvalidArg("invalid scanout domain"))?;
                    let gr = dom.scanout_gr_seq(fence).ok_or(NvError::InvalidArg("invalid scanout render fence"))?;
                    Some((DispAddress { address: self.gr.sem.dma(), target: AddressTarget::PhysicalPciCoherent }, gr))
                } else { None };
                self.display_probe.sample(self.tx, self.disp.head, self.disp.window, seq, "before", self.log);
                if need_phase_b {
                    self.submit_phase_b_core_and_window(surface, seq, slot, acquire)?;
                } else {
                    let ch = self.disp.channels.as_mut().unwrap();
                    let wn_addr = DispAddress { address: ch.win_sync.dma() + WIN_NOTIF_OFF[slot] as u64, target: AddressTarget::PhysicalPciCoherent };
                    let sem_addr = DispAddress { address: ch.win_sync.dma() + WIN_SEM_OFF[slot] as u64, target: AddressTarget::PhysicalPciCoherent };
                    let flip = WindowFlip { release: Some((sem_addr, seq)), ..surface.flip(Some(wn_addr), false) };
                    let stream = flip.pushbuf_after(acquire)?;
                    ch.win_put = write_disp_words_ring(&ch.win_pb, ch.win_put, &stream.words)?;
                    let mut zero_notif = [0u8; 16];
                    DispNotifier::arm_not_begun(&mut zero_notif);
                    ch.win_sync.write(WIN_NOTIF_OFF[slot], &zero_notif)?;
                    ch.win_sync.sync_range(WIN_NOTIF_OFF[slot], 16)?;
                    ch.win_sync.write_u64(WIN_SEM_OFF[slot], 0)?;
                    ch.win_sync.sync_range(WIN_SEM_OFF[slot], 8)?;
                    fence(Ordering::SeqCst);
                    self.tx.bar0_write32(ch.win_put_reg, ch.win_put);
                }

                let ch = self.disp.channels.as_mut().unwrap();
                ch.submitted = seq;
                ch.fresh = false;
                ch.in_flight = Some(PendingFlip {
                    seq, slot, first, want_iso: (want[0], want[1]), surface,
                    phase_b: need_phase_b,
                });
                issued = Some(seq);
            }
        }

        Ok((self.disp.state, self.disp.completed, issued))
    }

    pub(crate) fn release_scanout(&mut self) -> Result<bool, NvError> {
        self.close_cursor()?;
        // The firmware's surface is of the firmware's mode.
        let firmware_mode = self.disp.channels.is_some().then(|| self.restore_firmware_mode()).transpose();
        if let Err(err) = &firmware_mode {
            if let Some(log) = self.log {
                log(&format!("[nv-rt] the firmware's mode did not come back: {err}"));
            }
        }
        let live = self.disp.state == ScanoutState::Live;
        if live && self.disp.restore != WindowRestore::Surface {
            self.restore_unbound_window()?;
        }
        let Some(mut ch) = self.disp.channels.take() else {
            return Ok(true);
        };
        let mut restored = true;
        if live && self.disp.restore == WindowRestore::Surface {
            // Submit a standalone Window flip back to the saved UEFI GOP surface.
            let seq = ch.submitted + 1;
            let slot = (seq & 1) as usize;
            let wn_addr = DispAddress { address: ch.win_sync.dma() + WIN_NOTIF_OFF[slot] as u64, target: AddressTarget::PhysicalPciCoherent };
            let sem_addr = DispAddress { address: ch.win_sync.dma() + WIN_SEM_OFF[slot] as u64, target: AddressTarget::PhysicalPciCoherent };
            let gop_want = DispAddress { address: self.disp.gop_addr, target: AddressTarget::PhysicalNvm }.words()?;
            let flip = WindowFlip { release: Some((sem_addr, seq)), ..self.gop_surface().flip(Some(wn_addr), false) };
            let stream = flip.pushbuf()?;
            ch.win_put = write_disp_words_ring(&ch.win_pb, ch.win_put, &stream.words)?;
            let mut zero_notif = [0u8; 16];
            DispNotifier::arm_not_begun(&mut zero_notif);
            ch.win_sync.write(WIN_NOTIF_OFF[slot], &zero_notif)?;
            ch.win_sync.sync_range(WIN_NOTIF_OFF[slot], 16)?;
            fence(Ordering::SeqCst);
            self.tx.bar0_write32(ch.win_put_reg, ch.win_put);

            let deadline = self.tx.monotonic_ns().saturating_add(FLIP_RELEASE_TIMEOUT_NS);
            restored = false;
            while self.tx.monotonic_ns() < deadline {
                let iso = armed_window_iso(self.tx, self.disp.window).unwrap_or((u32::MAX, u32::MAX));
                if iso == (gop_want[0], gop_want[1]) {
                    restored = true;
                    break;
                }
                self.tx.delay_us(500);
            }
        }
        let win_chan = DispChannel::Window(self.disp.window);
        let win_handle = DISP_WINDOW_BASE + self.disp.window;
        self.rm.with_rpc(self.guard.rpc_mut(), |objs| {
            let _ = objs.control(DISP_ROOT, IDLE_CHANNEL, &idle_channel_req(win_chan, 500));
            objs.free_handle(win_handle)
        })?;
        drop(ch);
        self.disp.state = ScanoutState::Firmware;
        if self.other_heads.iter().all(|head| head.channels.is_none()) {
            self.close_core()?;
        }
        Ok(restored && firmware_mode.is_ok())
    }

    fn close_core(&mut self) -> Result<(), NvError> {
        self.rm.with_rpc(self.guard.rpc_mut(), |objs| {
            let _ = objs.control(DISP_ROOT, IDLE_CHANNEL, &idle_channel_req(DispChannel::Core, 500));
            objs.free_handle(DISP_CORE)?;
            objs.free_handle(DISP_ROOT)
        })?;
        self.disp_core = None;
        Ok(())
    }

    // --- Hardware NVENC0: zero-copy BGRA VRAM -> SM120 NV12 -> CE BL_8/BL_16 -> 0xcfb7 H.264 ---

    fn boost_job(&self, boost: VideoBoost) -> VideoBoostJob<'a, T> {
        self.guard.ask(boost);
        self.due_boost_job()
    }

    /// A job for whatever is due by the time it runs.
    fn due_boost_job(&self) -> VideoBoostJob<'a, T> {
        VideoBoostJob { gsp: Gsp(self.guard.0.clone()), log: self.log }
    }

    fn boost_at_boot(&mut self) -> Result<(), NvError> {
        let tx = self.tx;
        let Some(boost) = self.perf.submitted(tx.monotonic_ns()) else { return Ok(()) };
        // Only here is there the time to let the governor settle.
        self.boost_job(boost).run_then(|| tx.delay_us(50_000))
    }

    /// 3D or compute work went out: it holds the lease, and a boost it makes due waits for
    /// `take_perf_boost_job`, so no submission waits for GSP-RM.
    fn renew_perf_lease(&mut self) {
        if let Some(boost) = self.perf.submitted(self.tx.monotonic_ns()) {
            self.guard.ask(boost);
            self.boost_due = true;
        }
    }

    pub(crate) fn take_perf_boost_job(&mut self) -> Option<VideoBoostJob<'a, T>> {
        std::mem::take(&mut self.boost_due).then(|| self.due_boost_job())
    }

    /// Releases the lease once all GPU work (3D, compute and video) has been idle for
    /// `IDLE_DROP_NS`. The exchange holds up the next submission: nothing may be running that it
    /// follows, so it happens only with every channel drained.
    fn poll_perf_lease(&mut self) {
        if self.perf.idle(self.tx.monotonic_ns())
            && self.nvenc.as_ref().is_none_or(|nv| Arc::strong_count(&nv.output) == 1)
            && self.ch0_pending.is_empty() && self.domains.values().all(|d| d.pending.is_empty())
        {
            self.end_perf_lease();
        }
    }

    /// The video stream is over. The lease is the whole GPU's: it ends here only if no other
    /// work has held it for `IDLE_DROP_NS` either, else in `poll_events` once none has.
    pub(crate) fn nvenc_stop(&mut self) -> Option<VideoBoostJob<'a, T>> {
        if !self.perf.idle(self.tx.monotonic_ns()) { return None }
        self.perf.stopped().map(|boost| self.boost_job(boost))
    }

    /// `nvenc_stop`, with its release sent at once.
    pub(crate) fn nvenc_idle(&mut self) {
        if let Some(stop) = self.nvenc_stop() { let _ = stop.run(); }
    }

    fn end_perf_lease(&mut self) {
        if let Some(stop) = self.perf.stopped().map(|boost| self.boost_job(boost)) { let _ = stop.run(); }
    }

    pub(crate) fn nvenc_wait_ce_seq(&self, id: DomainChannelId, fence: u64) -> Option<u64> {
        self.domains.get(&id.0)?.scanout_ce_seq(fence)
    }

    pub(crate) fn can_submit_nvenc(&self) -> bool {
        self.nvenc.is_some() && self.faulted.is_none()
    }

    /// The conversion reads its source until the picture is encoded. An aborted one's
    /// work is done once the channels have passed it.
    pub(crate) fn nvenc_reading(&self) -> bool {
        self.nvenc.as_ref().is_some_and(|nv| match nv.recover_after {
            Some((gr, ce)) => self.gr.completed_hw() < gr || self.ce.completed_hw() < ce,
            None => Arc::strong_count(&nv.output) != 1,
        })
    }

    /// A picture of another size or rate than the last one's starts a stream of its own, with
    /// an IDR, as soon as the pictures before it are read back. `Ok(None)` until then.
    pub(crate) fn nvenc_submit_bgra_vram(
        &mut self,
        bgra_va: GpuPtr,
        bgra_pitch: u32,
        [width, height, fps]: [u32; 3],
        force_idr: bool,
        bitrate_kbps: u32,
        wait_ce_seq: u64,
    ) -> Result<Option<NvencTicket<'a, T>>, NvError> {
        if self.faulted.is_some() {
            return Err(NvError::Mmu("GB202 channel faulted"));
        }
        let Some(nv) = self.nvenc.as_mut() else {
            return Err(NvError::InvalidArg("GB202 NVENC0 not initialized"));
        };
        Gb202NvencMemoryPlan::new(width, height)?;
        let image = Surface3d::color_blocklinear(bgra_va, width, height, SurfaceFormat::Bgra8)?;
        if bgra_pitch != image.pitch || bgra_va.0 < LARGE_VA_BASE
            || self.vram_allocs.get(&bgra_va.0).is_none_or(|&len| image.byte_len() > len) {
            return Err(NvError::InvalidArg("GB202 NVENC requires a native BGRA image"));
        }

        if wait_ce_seq > self.ce.seq {
            return Err(NvError::InvalidArg("GB202 scanout copy not submitted"));
        }
        let format = [width, height, fps];
        let restart = match nv.recover_after {
            // Later desktop renders must never postpone recovery.
            Some((gr, ce)) if self.gr.completed_hw() < gr || self.ce.completed_hw() < ce => return Ok(None),
            Some(_) => true,
            None => nv.session.format() != format,
        };
        if restart {
            if !nv.restart(format)? { return Ok(None) }
            if let Some(log) = self.log {
                log(&format!("[nv-rt] NVENC stream {width}x{height}@{fps} starts"));
            }
        }
        let Some(slot) = nv.session.next_slot() else { return Ok(None) };
        let qmd_off = (slot + 1) * QMD_STRIDE;
        let cbuf_off = GR_CBUF0_BYTES + slot * PAGE;
        let pitch = nv.session.plan().surface.pitch();
        let mut convert = PushBuf::new();
        let luma = nv.inputs.acquire(&mut convert, slot, wait_ce_seq, &nv.releases);
        let uv = luma + u64::from(pitch) * u64::from(height);
        let (grid, cbuf) = nv12::prepare_conversion(
            &mut convert, VA_GR_CBUF0 + cbuf_off as u64, &nv.nv12_desc, &nv.nv12_layout,
            &image, nv.session.plan().surface, [luma, uv],
        )?;
        if cbuf.len() > PAGE {
            return Err(NvError::InvalidArg("GB202 NV12 constant bank exceeds slot"));
        }

        let qmd = nv12::encode_conversion_dispatch(
            &mut convert, GpuPtr(VA_GR_QMD + qmd_off as u64), GpuPtr(nv.va_nv12_code),
            &nv.nv12_desc, grid, GpuPtr(VA_GR_CBUF0 + cbuf_off as u64),
        )?;
        push_membar(&mut convert, SUBCH_COMPUTE, false);

        let input = nv.session.input(slot).0;
        let mut tile = PushBuf::new();
        push_sem_wait_64(&mut tile, SUBCH_COPY, VA_GR_SEM, self.gr.seq + 1);
        nv12::tile_planes(&mut tile, nv.session.plan().surface, [luma, uv], input);
        push_membar(&mut tile, SUBCH_COPY, false);

        // Reserve both channels before changing session state or ringing either
        // doorbell. The device is exclusively borrowed through all three kicks.
        if self.gr.try_reserve((convert.words.len() + FENCE_TAIL_WORDS) * 4, 1)?.is_none()
            || self.ce.try_reserve((tile.words.len() + FENCE_TAIL_WORDS) * 4, 1)?.is_none()
        {
            return Ok(None);
        }
        self.gr_cbuf0.write(cbuf_off, &cbuf)?;
        self.gr_cbuf0.sync_range(cbuf_off, cbuf.len())?;
        self.gr_qmd.write(qmd_off, &qmd)?;
        self.gr_qmd.sync_range(qmd_off, qmd.len())?;

        let nv = self.nvenc.as_mut().ok_or(NvError::NoDevice)?;
        let kind = if force_idr || nv.session.last_picture().is_none() { FrameKind::Idr } else { FrameKind::P };
        let prepared = nv.session.prepare_at_rate(kind, bitrate_kbps, &mut nv.setup_scratch)?;
        // From here on a submission error leaves a prepared picture without
        // a ticket. Quarantine its buffers until the channels have drained.
        nv.recover_after = Some((0, 0));
        nv.setup.write(slot * SETUP_BYTES, &nv.setup_scratch)?;
        nv.setup.sync_range(slot * SETUP_BYTES, SETUP_BYTES)?;
        nv.output.status.fill(slot * STATUS_BYTES, STATUS_RECORD_BYTES, 0)?;
        nv.output.status.sync_range(slot * STATUS_BYTES, STATUS_RECORD_BYTES)?;

        let submit_ns = self.tx.monotonic_ns();
        let gr_seq = self.gr.try_submit(self.tx, convert)?.ok_or(NvError::InvalidArg("lost GB202 NV12 reservation"))?;
        nv.recover_after = Some((gr_seq, 0));
        let ce_seq = self.ce.try_submit(self.tx, tile)?.ok_or(NvError::InvalidArg("lost GB202 tile reservation"))?;
        nv.recover_after = Some((gr_seq, ce_seq));
        nv.inputs.ce_tile_seq[slot] = ce_seq;
        let mut encode = PushBuf::new();
        push_sem_wait_64(&mut encode, nvenc_gb202::SUBCHANNEL, VA_CE_SEM, ce_seq);
        encode.words.extend(prepared.pushbuffer.words);
        nv.kick(self.tx, slot, &encode.words, prepared.release_payload)?;
        nv.recover_after = None;
        let (output, headers) = (nv.output.clone(), nv.session.headers.clone());
        let bitstream_cap = nv.session.plan().buffers.bitstream.bytes;
        let boost = self.perf.submitted(submit_ns).map(|boost| self.boost_job(boost));
        Ok(Some(NvencTicket {
            tx: self.tx, output, headers, slot, expect_sem: prepared.release_payload,
            gr_seq, ce_seq, submit_ns, nv12_done_ns: None, tile_done_ns: None, enc_done_ns: None,
            deadline_ns: submit_ns.saturating_add(u64::from(self.rpc_timeout_ms) * 1_000_000),
            bitstream_cap, status: None, boost,
        }))
    }

    pub(crate) fn nvenc_abort(&mut self, ticket: NvencTicket<'a, T>) {
        if let Some(nv) = self.nvenc.as_mut() {
            if Arc::ptr_eq(&ticket.output, &nv.output) && nv.releases[ticket.slot] == ticket.expect_sem {
                nv.recover_after.get_or_insert((ticket.gr_seq, ticket.ce_seq));
            }
        }
    }

    pub(crate) fn nvenc_finish(&mut self, ticket: NvencTicket<'a, T>) -> Result<bool, NvError> {
        let nv = self.nvenc.as_mut().ok_or(NvError::NoDevice)?;
        if nv.recover_after.is_some() || !Arc::ptr_eq(&ticket.output, &nv.output) || nv.releases[ticket.slot] != ticket.expect_sem {
            return Err(NvError::InvalidArg("stale or aborted GB202 NVENC ticket"));
        }
        nv.recover_after = Some((ticket.gr_seq, ticket.ce_seq));
        let status = ticket.status.ok_or(NvError::InvalidArg("GB202 NVENC ticket not complete"))?;
        if !nv.session.observe_release(ticket.expect_sem)? {
            return Err(NvError::InvalidArg("stale or out of order GB202 NVENC ticket"));
        }
        let key = nv.session.retire_frame(status)?;
        nv.recover_after = None;
        let frame = ticket.expect_sem;
        if frame <= 5 || frame % 60 == 0 {
            if let (Some(log), Some(convert), Some(tile), Some(total)) =
                (self.log, ticket.nv12_done_ns, ticket.tile_done_ns, ticket.enc_done_ns)
            {
                let ms = |ns: u64| ns as f64 / 1_000_000.0;
                log(&format!("[nv-rt] nvenc_stages: nv12={:.1}ms tile={:.1}ms enc={:.1}ms total={:.1}ms (pstate=0x{:x})",
                    ms(convert), ms(tile - convert), ms(total - tile), ms(total), self.guard.0.pstate.load(Ordering::Relaxed)));
            }
        }
        Ok(key)
    }

    // --- Kernel registry & info ---

    pub(crate) fn register_kernel(&mut self, kernel: NvKernel) -> PipelineId {
        let mut key = self.next_pipeline;
        while key == u32::MAX || self.pipelines.contains_key(&key) {
            key = key.wrapping_add(1);
        }
        self.next_pipeline = key.wrapping_add(1);
        self.pipelines.insert(key, PipelineEntry { kernel, graph_refs: 0 });
        PipelineId(key)
    }

    pub(crate) fn unregister_kernel(&mut self, id: PipelineId) -> Result<(), NvError> {
        if self.pipeline_graph_refs(id).is_some_and(|n| n != 0) {
            return Err(NvError::InvalidArg("pipeline still referenced by a live NvGraph"));
        }
        self.drain()?;
        let ptr = self.get_kernel(id).ok_or(NvError::InvalidArg("not a registered pipeline"))?.program_va;
        self.free_vram(ptr)?;
        self.pipelines.remove(&id.0);
        Ok(())
    }

    pub(crate) fn retain_graph_pipeline(&mut self, id: PipelineId) {
        self.pipelines.get_mut(&id.0).expect("registered graph pipeline").graph_refs += 1;
    }

    pub(crate) fn release_graph_pipeline(&mut self, id: PipelineId) {
        self.pipelines.get_mut(&id.0).expect("retained graph pipeline").graph_refs -= 1;
    }

    pub(crate) fn pipeline_graph_refs(&self, id: PipelineId) -> Option<u32> {
        self.pipelines.get(&id.0).map(|p| p.graph_refs)
    }

    pub(crate) fn get_kernel(&self, id: PipelineId) -> Option<&NvKernel> {
        self.pipelines.get(&id.0).map(|e| &e.kernel)
    }

    pub(crate) fn pipeline_count(&self) -> usize { self.pipelines.len() }
    pub(crate) fn pdb_dma(&self) -> u64 { self.user_pt.root_dma() }
    pub(crate) fn gmmu_table_pages(&self) -> usize { self.user_pt.buffers().len() }
    pub(crate) fn gsp_logs(&self) -> String {
        self.guard.lock().guard.as_ref().map(|guard| guard.dump_logs_string()).unwrap_or_default()
    }
    pub(crate) fn rpc_stats(&self) -> crate::gsp_rpc::RpcStats {
        self.guard.lock().guard.as_ref().map(|guard| guard.rpc().stats).unwrap_or_default()
    }
    pub(crate) fn fault_va(&self) -> Option<u64> { self.faulted }

    pub(crate) fn gpu_va_walk(&self, va: u64) -> Option<(GmmuAperture, u64, GpuPageSize, bool)> {
        if (HEAP_VA_BASE..HEAP_VA_BASE + HEAP_BYTES).contains(&va) {
            return Some((GmmuAperture::VidMem, self.heap_phys + (va - HEAP_VA_BASE), GpuPageSize::Page4K, true));
        }
        self.user_pt.large_physical(va).map(|p| (GmmuAperture::VidMem, p, GpuPageSize::Page2M, true))
    }

    pub(super) fn ensure_local_mem(&mut self, thread: u32) -> Result<(), NvError> {
        let layout = LocalLayout::new(thread, self.sm_count, true)?;
        if self.local_mem.is_some_and(|s| s.layout.stride >= layout.stride) { return Ok(()) }
        self.release_local_mem()?;
        let ptr = self.alloc_vram(layout.bytes, PAGE as u64)?;
        self.local_mem = Some(LocalStore { ptr, layout });
        Ok(())
    }

    pub(super) fn local_mem(&self) -> Option<(GpuPtr, u64)> {
        self.local_mem.map(|store| (store.ptr, store.layout.stride / 2))
    }

    pub(crate) fn release_local_mem(&mut self) -> Result<(), NvError> {
        if let Some(store) = self.local_mem {
            if self.faulted.is_some() { return Err(NvError::Mmu("GB202 channel faulted")) }
            self.retired_local.push_back((self.gr.seq, store.ptr));
            self.local_mem = None;
            self.advance_fences();
        }
        Ok(())
    }

    /// Clean cooperative shutdown: restore UEFI GOP, drain channels, release all RM objects
    /// bottom-up, send `UNLOADING_GUEST_DRIVER`, verify WPR2 HI == 0 and PCI Command restore,
    /// and then release all DMA buffers (`0 live DMA pages`).
    pub(crate) fn shutdown(mut self) -> Result<(), NvError> {
        let mut first: Option<NvError> = None;
        if let Some(guests) = &self.guests { first = guests.stop().err(); }
        if let Err(e) = self.release_all_scanouts() { first.get_or_insert(e); }
        if let Err(e) = self.drain() { first.get_or_insert(e); }
        self.end_perf_lease();
        if let Some(mut guard) = self.guard.close() {
            if let Err(e) = self.rm.0.release(guard.rpc_mut()) { first.get_or_insert(e); }
            let recover = first.is_some() || self.faulted.is_some();
            if let Err(e) = guard.cooperative_shutdown(recover) { first.get_or_insert(e); }
        }
        if let Some(log) = self.log {
            log(&format!("[nv-rt] GB202 runtime shutdown complete (err={:?})", first));
        }
        drop(self);
        match first {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

impl<T: NvTransport> Drop for Gb202Runtime<'_, T> {
    fn drop(&mut self) {
        self.end_perf_lease();
        if let Some(guests) = &self.guests { let _ = guests.stop(); }
        // Bus mastering stops here, before the fields' DMA buffers go.
        drop(self.guard.close());
    }
}

// --- The monitor's modes, for the layer above ---

impl<T: NvTransport> crate::NvDevice<'_, T> {
    /// What `ensure_scanout` does on a GB202 beyond keeping the firmware's mode. Set before it.
    pub fn set_display_policy(&mut self, policy: disp_gb202::DisplayPolicy) {
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend {
            rt.disp.policy = policy;
        }
    }

    /// The monitor on a GB202's output and the modes it can be switched to, once
    /// `ensure_scanout` has read them.
    pub fn display_inventory(&self) -> Option<disp_gb202::DisplayInventory> {
        match &self.backend {
            crate::DeviceBackend::Gb202(rt) => rt.display_inventory(),
            crate::DeviceBackend::Mock(_) => None,
        }
    }

    /// Switches the monitor to its listed mode of that size nearest to `refresh_mhz`, while it is
    /// the output and the caller's last flip has latched. `first`: the cleared picture a mode of
    /// another size starts with (as `poll_scanout` takes one); a mode of the size on the screen
    /// keeps the picture it shows. On a change of size `output_size` follows, and the next
    /// picture is of that size.
    ///
    /// Not a frame path: it waits for the monitor, a fraction of a second where it follows and
    /// seconds where a link does not train. A monitor that does not follow gets the mode before
    /// back with its picture, else the firmware's; only one that takes neither is an error.
    pub fn set_display_mode(
        &mut self, width: u32, height: u32, refresh_mhz: u32, first: Option<&Surface3d>,
    ) -> Result<disp_gb202::ModesetOutcome, NvError> {
        use disp_gb202::ModesetOutcome;
        if self.output() != crate::OutputMode::Physical || !self.output_settled() {
            return Ok(ModesetOutcome::Refused("the monitor is not the output".into()));
        }
        let crate::DeviceBackend::Gb202(rt) = &mut self.backend else {
            return Ok(ModesetOutcome::Refused("this display has the firmware's mode alone".into()));
        };
        let outcome = rt.set_display_mode(width, height, refresh_mhz, first)?;
        if let ModesetOutcome::Applied(mode) | ModesetOutcome::RolledBack(mode, _) = &outcome {
            let format = rt.disp.scan_format;
            self.output_monitor(FirmwareMode { w: mode.width, h: mode.height, format });
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fence_irq_needs_a_host_vector_and_observed_delivery() {
        use crate::transport::tap::{TapEvent, TapTransport};
        let sim = crate::SimNvTransport::default();
        let tx = TapTransport::new(&sim, false);
        let pci = tx.pci_desc();
        let mut one = pci;
        one.msix_table_size = 1;
        assert_eq!(crate::route_irq(&tx, &one, crate::regs::IRQ_ENTRY_FENCE, None), None);
        assert!(tx.take_events().is_empty());
        assert_eq!(verified_irq(&tx, None, "COPY4", None), None);
        let irq = crate::route_irq(&tx, &pci, crate::regs::IRQ_ENTRY_FENCE, None);
        assert_eq!(tx.take_events(), [TapEvent::EnableIrq(1)]);
        let handle = irq.unwrap();
        sim.set_irq_seq(handle, u32::MAX);
        let before = tx.fence_snapshot(irq).unwrap();
        assert_eq!(verified_irq(&tx, before, "COPY4", None), None, "a stale count is not delivery");
        sim.set_irq_seq(handle, 0);
        assert_eq!(verified_irq(&tx, before, "COPY4", None), irq, "the host counter can wrap");
        let before = tx.fence_snapshot(irq).unwrap();
        assert_eq!(verified_irq(&tx, before, "GR0", None), None, "both engines must signal");
        sim.set_irq_seq(handle, 1);
        let now = tx.monotonic_ns();
        tx.wait_fence_event(before, 2000).unwrap();
        assert_eq!(tx.monotonic_ns(), now, "an interrupt before sleeping cannot be lost");
    }

    #[test]
    fn irq_probe_rejects_a_source_that_only_signals_once() {
        let tx = crate::SimNvTransport::default();
        let handle = tx.enable_irq(crate::regs::IRQ_ENTRY_FENCE).unwrap();
        let mut rt = bare_runtime(&tx, SparsePageTables::new(&tx).unwrap(), 0, 1);
        for (ring, repeat) in [(&mut rt.ce, false), (&mut rt.gr, true)] {
            let sem = ring.sem.clone();
            let mut releases = 0u64;
            let irq = ring.initialize(&tx, PushBuf::new(), &NvConfig::mock(), Some(handle), ("test", None), &mut || {
                releases += 1;
                sem.write_u64(0, releases)?;
                if releases == 1 || repeat {
                    tx.set_irq_seq(handle, tx.irq_seq(handle)?.wrapping_add(1));
                }
                Ok(())
            }).unwrap();
            assert_eq!(releases, 2);
            assert_eq!(irq, repeat.then_some(handle));
            assert!(!ring.notify_irq, "the next engine must be probed in isolation");
        }
    }

    #[test]
    fn perf_lease_is_bounded_renews_on_activity_and_stops_once() {
        let mut calls = Vec::new();
        let mut perf = PerfLease::default();
        assert_eq!(perf.stopped(), None, "nothing to stop before the first picture");
        let mut controls = PerfControls {
            log: None,
            control: |cmd, params: &[u8]| {
                calls.push((cmd, params.to_vec()));
                match cmd {
                    0x2080_205a => Ok(1u32.to_le_bytes().to_vec()),
                    0x2080_2068 => Ok(4u32.to_le_bytes().to_vec()),
                    _ => Ok(Vec::new()),
                }
            },
        };
        let due = [0, 1, 59_999_999_999, 60_000_000_000, 60_000_000_001].map(|now| perf.submitted(now));
        assert_eq!(due, [Some(VideoBoost::Start), None, None, Some(VideoBoost::Renew), None]);
        assert_eq!(controls.run(VideoBoost::Start, || {}), Ok(Some(4)));
        assert_eq!(controls.run(VideoBoost::Renew, || panic!("duplicate video start")), Ok(Some(4)));
        assert_eq!((perf.stopped(), perf.stopped()), (Some(VideoBoost::Stop), None));
        assert_eq!(controls.run(VideoBoost::Stop, || panic!("a stop has nothing to settle")), Ok(None));
        assert_eq!(perf.submitted(60_000_000_002), Some(VideoBoost::Start), "the next stream starts anew");
        assert_eq!(calls, [
            (0x2080_2068, vec![0; 4]), (0x2080_205a, vec![0; 4]), (0x2080_205b, vec![0; 4]),
            (0x2080_200a, vec![2, 0, 0, 0, 44, 1, 0, 0]), (0x2080_205d, vec![5, 0, 0, 0]),
            (0x2080_2068, vec![0; 4]),
            (0x2080_200a, vec![2, 0, 0, 0, 44, 1, 0, 0]), (0x2080_2068, vec![0; 4]),
            (0x2080_205d, vec![6, 0, 0, 0]), (0x2080_200a, vec![0; 8]),
        ]);
        assert_eq!(wire::perf_boost(u32::MAX), wire::perf_boost(300));
    }

    #[test]
    fn unsupported_boost_does_not_block_video_or_spam_retries() {
        let mut calls = Vec::new();
        let mut controls = PerfControls {
            log: None,
            control: |cmd, _: &[u8]| {
                calls.push(cmd);
                if cmd == wire::PERF_BOOST { return Err(NvError::GspRpc { function: 76, status: 0x40 }) }
                Ok(vec![0; 4])
            },
        };
        controls.run(VideoBoost::Start, || {}).unwrap();
        controls.run(VideoBoost::Stop, || {}).unwrap();
        assert_eq!(calls, [0x2080_2068, 0x2080_205a, 0x2080_200a, 0x2080_205d, 0x2080_2068, 0x2080_205d, 0x2080_200a]);
    }

    #[test]
    fn boosts_that_wait_add_up_and_none_goes_out_after_the_device() {
        use VideoBoost::{Renew, Start, Stop};
        // Without GSP-RM behind it a job says so, where something is due.
        let gsp = Gsp::<crate::SimNvTransport>::new(None);
        let job = || VideoBoostJob { gsp: Gsp(gsp.0.clone()), log: None };
        for (asked, left) in [
            (&[Start, Renew][..], Some(Start)), (&[Renew, Renew], Some(Renew)), (&[Renew, Stop], Some(Stop)),
            (&[Start, Stop], None), (&[Stop, Start], Some(Renew)), (&[Stop, Start, Stop], Some(Stop)),
            (&[Start, Stop, Start], Some(Start)),
        ] {
            asked.iter().for_each(|boost| gsp.ask(*boost));
            assert_eq!(*gsp.due(), left, "{asked:?}");
            assert_eq!(job().run(), if left.is_some() { Err(NvError::NoDevice) } else { Ok(()) });
            assert_eq!(job().run(), Ok(()), "the first job asked for all of it");
        }
        assert!(gsp.lock().fault.is_none(), "a hint that fails is no fault of the device");
        gsp.ask(Renew);
        let late = job();
        assert!(gsp.close().is_none());
        assert_eq!(late.run(), Ok(()), "nothing goes out once the device is down");
    }

    #[test]
    fn scanout_wait_uses_the_physical_copy_sequence() {
        let mut domain = DomainSlot { completed: 51, ..DomainSlot::default() };
        domain.pending.push_back(FenceEntry { fence: 53, ce: 8, gr: 0 });
        domain.pending.push_back(FenceEntry { fence: 54, ce: 9, gr: 4 });
        assert_eq!(domain.scanout_ce_seq(51), Some(0));
        assert_eq!(domain.scanout_ce_seq(52), None);
        assert_eq!(domain.scanout_ce_seq(53), Some(8));
        assert_eq!(domain.scanout_ce_seq(54), Some(9));
        assert_eq!(domain.scanout_gr_seq(51), Some(0));
        assert_eq!(domain.scanout_gr_seq(53), None);
        assert_eq!(domain.scanout_gr_seq(54), Some(4));
    }

    #[test]
    fn conversion_waits_only_for_its_slot_and_scanout() {
        let mut inputs = NvencInputs::new(VA_FIXED_VRAM_START, NvencInputs::stride(Gb202NvencMemoryPlan::largest().input.bytes));
        inputs.ce_tile_seq = [100, 8];
        let mut pb = PushBuf::new();
        let first = inputs.acquire(&mut pb, 0, 0, &[9, 6]);
        let bytes = 3456 * 1440 * 3 / 2;
        for (scanout, expected) in [(0, 8), (9, 9)] {
            let mut pb = PushBuf::new();
            let second = inputs.acquire(&mut pb, 1, scanout, &[9, 6]);
            assert!(second >= first + bytes);
            assert_eq!((first | second) & 0xf_ffff, 0);
            assert_eq!(&pb.words[1..6], &[VA_CE_SEM as u32, 0, expected, 0, 0x0100_1002]);
            assert_eq!(&pb.words[7..], &[VA_NV_SEM as u32 + NV_SEM_STRIDE as u32, 0, 6, 0, 0x1000]);
        }
    }

    #[test]
    fn host_wait_packets_keep_both_halves_and_skip_zero() {
        let mut pb = PushBuf::new();
        let sem = 0x7f_1234_5678;
        push_sem_wait_64(&mut pb, SUBCH_COPY, sem, 0);
        push_sem_wait_32(&mut pb, SUBCH_COMPUTE, sem, 0);
        assert!(pb.words.is_empty());
        push_sem_wait_64(&mut pb, SUBCH_COPY, sem, 0x2345_6789_1234_abcd);
        push_sem_wait_32(&mut pb, SUBCH_COMPUTE, sem, 0xff00_ff00);
        assert_eq!(pb.words, [
            0x2005_8017, 0x1234_5678, 0x7f, 0x1234_abcd, 0x2345_6789, 0x0100_1002,
            0x2005_2017, 0x1234_5678, 0x7f, 0xff00_ff00, 0, 0x0000_1000,
        ]);
        assert_eq!(pushbuf::release_packet(sem, 1, true)[5], 0x0110_0001);
    }

    /// The packet with which `subch` waits for the semaphore at `va` to reach `seq`.
    fn acquire(subch: u32, va: u64, seq: u64) -> Vec<u32> {
        let mut pb = PushBuf::new();
        push_sem_wait_64(&mut pb, subch, va, seq);
        pb.words
    }

    /// Pass `i` renders into a target of its own, after clearing it or on what it holds.
    fn pass(p: &mut Push3d<'_>, i: u64, depth: Option<&Surface3d>, clear: bool) {
        let target = Surface3d::color_blocklinear(GpuPtr(LARGE_VA_BASE + (i << 25)), 1920, 1080, SurfaceFormat::Bgra8).unwrap();
        if i != 0 { p.pass_barrier(); }
        p.set_targets(&[&target], depth);
        if clear {
            p.clear(Some((0, [0.0; 4])), depth.map(|_| 1.0));
        }
        p.draw(0, 3, 0, 1);
    }

    /// `n` cleared passes without depth, as a blur pyramid's.
    fn flat_passes(n: u64) -> PushBuf {
        let mut frame = PushBuf::new();
        let mut p = Push3d::new(&mut frame);
        (0..n).for_each(|i| pass(&mut p, i, None, true));
        frame
    }

    /// Flat, depth-tested and cleared, flat, flat on what it holds, depth-tested on what it holds, flat.
    fn mixed_passes(d1: &Surface3d, d2: &Surface3d) -> PushBuf {
        let mut frame = PushBuf::new();
        let mut p = Push3d::new(&mut frame);
        for (i, depth, clear) in [(0, None, true), (1, Some(d1), true), (2, None, true), (3, None, false), (4, Some(d2), false), (5, None, true)] {
            pass(&mut p, i, depth, clear);
        }
        frame
    }

    /// A runtime on `tx` without GSP-RM, firmware or display: rings for both channels, and the
    /// heap at `heap_phys` as far as `user_pt` maps it.
    pub(super) fn bare_runtime<'a, T: NvTransport>(tx: &'a T, mut user_pt: SparsePageTables<'a, T>, heap_phys: u64, sm_count: u32) -> Gb202Runtime<'a, T> {
        let dma = |n| DmaBuf::new(tx, n, 0).unwrap();
        let channel = |token, push, va_push, va_sem| RingChannel {
            token, va_push, va_sem, ring: dma(PAGE), push: dma(push), userd: dma(PAGE),
            sem: Arc::new(dma(PAGE)), inst: dma(PAGE), _mthd: dma(PAGE), notify_irq: false,
            gp_put: 0, pb_put: 0, seq: 0, in_flight: VecDeque::new(),
        };
        let staging = ce::Staging::new(tx, VA_CE_STAGING, 2 * PAGE, |va, pa, len| {
            user_pt.map(va, pa, len, Aperture::Coherent)
        }).unwrap();
        let holder = BootHolder {
            guest: None,
            guard: None, irq_fence: None, display_probe: irq::DisplayProbe::default(),
            rm: OwnedRm::new(CLIENT), log: None, user_pt: Some(user_pt),
            ce: Some(channel(CE_CHANNEL, CE_PUSH_BYTES, VA_CE_PUSH, VA_CE_SEM)), ce_staging: Some(staging),
            gr: Some(channel(GR_CHANNEL, GR_PUSH_BYTES, VA_GR_PUSH, VA_GR_SEM)), gr_qmd: Some(dma(GR_QMD_BYTES)),
            gr_cbuf0: Some(dma(CBUF_DMA_BYTES)), nvenc: None,
        };
        let disp = DispRuntime {
            restore: WindowRestore::Surface,
            head: 0, display_id: 0, sor: 0, window: 0, vp_w: 0, vp_h: 0, gop_addr: 0, gop_pitch: 0, gop_w: 0, gop_h: 0,
            scan_format: SurfaceFormat::Bgra8, snapshot: HeadMirrorSnapshot::read(0, 0, |_| Ok(0)).unwrap(),
            pre_core_fmt: 0, pre_core_use: 0, pre_core_phys: 0,
            state: ScanoutState::Firmware, completed: 0, channels: None,
            inventory: None, policy: disp_gb202::DisplayPolicy::default(),
        };
        let disp = heads::Heads { primary: Box::new(disp), others: Vec::new(), layout: makepad_os_core::display_layout::DisplayLayout::empty() };
        let frames = VramPagePool::new(heap_phys + HEAP_BYTES, 256 << 20);
        Gb202Runtime::from_channels(tx, holder, &NvConfig::mock(), disp, heap_phys, sm_count, frames)
    }

    /// The words of every submission still in flight on `ring`, oldest first.
    fn in_flight<T: NvTransport>(ring: &RingChannel<'_, T>) -> Vec<Vec<u32>> {
        ring.in_flight.iter().map(|s| {
            let mut bytes = vec![0; s.end - s.start];
            ring.push.read(s.start, &mut bytes).unwrap();
            bytes.chunks_exact(4).map(|w| le32(w, 0)).collect()
        }).collect()
    }

    #[test]
    fn private_staging_rolls_back_a_partial_mapping_and_reuses_the_window() {
        use makepad_os_core::pci::{PCI_COMMAND, PCI_CMD_MEM_SPACE};
        let tx = crate::SimNvTransport::default();
        tx.pci_cfg_write32(PCI_COMMAND, u32::from(PCI_CMD_MEM_SPACE)).unwrap();
        let mut rt = bare_runtime(&tx, SparsePageTables::new(&tx).unwrap(), 0, 1);
        let (id, _) = rt.issue_domain_channel().unwrap();
        let step = 4 << 20;
        let pages = Arc::new(crate::gpu_exec::DomainPages {
            buf: crate::transport::DmaChunks::staging(&tx, step + PAGE).unwrap(), align: PAGE as u64,
        });
        let second = PINNED_VA_BASE + step as u64;
        rt.user_pt.map(second, 0x1000, PAGE, Aperture::Vram).unwrap();
        assert_eq!(rt.pin_private(id, pages.clone(), false), Err(NvError::Mmu("sparse VER3 mapping overlaps a live VA")));
        assert_eq!(tx.with_hw(|hw, _| hw.stats.tlb_invalidates), 1);
        assert_eq!(rt.pinned_live_count(), 0);
        rt.user_pt.unmap(second, PAGE).unwrap();
        let bus = pages.buf.buffers()[1].dma();
        assert_eq!(rt.pin_private(id, pages, false), Ok(GpuPtr(PINNED_VA_BASE)));
        assert_eq!(rt.domain_va_walk(id, second), Some((GmmuAperture::SysMemCoherent, bus, GpuPageSize::Page4K, false)));
        rt.release_domain_channel(id).unwrap();
        let one = rt.alloc_pinned(MAX_CONTIGUOUS_DMA_BYTES, 0).unwrap();
        assert_eq!(one.gpu_va, GpuPtr(PINNED_VA_BASE));
        rt.free_pinned(one.id).unwrap();
    }

    #[test]
    fn large_surfaces_are_disjoint_from_static_mappings() {
        let ranges = [
            (VA_NV_BITSTREAM, (NV_BS_STRIDE * NVENC_SLOTS) as u64),
            (VA_FIXED_VRAM_START, VA_FIXED_VRAM_LIMIT - VA_FIXED_VRAM_START),
            (VA_CE_STAGING, CE_STAGING_WINDOW as u64),
            (HEAP_VA_BASE, HEAP_BYTES),
            (PINNED_VA_BASE, PINNED_VA_BYTES),
            (SHADER_LOCAL_WINDOW, SHADER_SHARED_WINDOW - SHADER_LOCAL_WINDOW),
            (LARGE_VA_BASE, SPARSE_VA_LIMIT - LARGE_VA_BASE),
        ];
        for w in ranges.windows(2) {
            assert!(w[0].0 + w[0].1 <= w[1].0, "overlap {w:#x?}");
        }
        assert_eq!(LARGE_VA_BASE % (1 << 29), 0);
    }

    #[test]
    fn no_pushbuffer_encodes_an_inband_tlb_invalidate() {
        // GB202 PBDMA rejects the in-band MMU TLB invalidate (MEM_OP_D operation 9)
        // on a user channel with Xid 32. Static KIND=0x6 mappings never need it.
        let src = include_str!("gb202_runtime.rs");
        for needle in [concat!("9 ", "<< 27"), concat!("0x4800", "_0000"), concat!("TLB_", "INVALIDATE")] {
            assert!(!src.contains(needle), "{needle}");
        }
        let color = Surface3d::color_blocklinear(GpuPtr(LARGE_VA_BASE), 3440, 1440, SurfaceFormat::Bgra8).unwrap();
        let depth = Surface3d::depth(GpuPtr(HEAP_VA_BASE + (32 << 20)), 3440, 1440, 4).unwrap();
        let mut frame = PushBuf::new();
        let mut p = Push3d::new(&mut frame);
        p.set_targets(&[&color], Some(&depth));
        p.clear(Some((0, [0.0; 4])), Some(1.0));
        p.draw(0, 3, 0, 1);
        p.set_targets(&[&color], None);
        p.draw(0, 3, 0, 1);
        let mut all = vec![frame];
        for (subch, flush) in [(SUBCH_3D, false), (SUBCH_3D, true), (SUBCH_COPY, false), (SUBCH_COPY, true)] {
            let mut pb = PushBuf::new();
            push_membar(&mut pb, subch, flush);
            all.push(pb);
        }
        for pb in &all {
            for (_, method, val) in pushbuf::decode_methods(&pb.words).unwrap() {
                assert!(method != NVCA6F_MEM_OP_A + 12 || val >> 27 != 9, "MEM_OP_D {val:#x}");
            }
        }
    }

    #[test]
    fn coherent_dma_layout_keeps_both_picture_slots_disjoint() {
        let spec = Gb202NvencMemoryPlan::largest();
        let ranges = [
            (VA_CE_SEM, PAGE), (VA_CE_RING, PAGE), (VA_CE_USERD, PAGE), (VA_CE_PUSH, CE_PUSH_BYTES),
            (VA_GR_RING, PAGE), (VA_GR_USERD, PAGE), (VA_GR_SEM, PAGE), (VA_GR_QMD, GR_QMD_BYTES),
            (VA_GR_CBUF0, CBUF_DMA_BYTES), (VA_GR_PUSH, GR_PUSH_BYTES),
            (VA_NV_RING, PAGE), (VA_NV_PUSH, NV_PUSH_STRIDE * NVENC_SLOTS), (VA_NV_USERD, PAGE),
            (VA_NV_SEM, PAGE), (VA_NV_SETUP, SETUP_BYTES * NVENC_SLOTS), (VA_NV_STATUS, STATUS_BYTES * NVENC_SLOTS),
            (VA_NV_RC, RC_BYTES), (VA_NV_ZERO_AUX, spec.zero_aux.bytes),
            (VA_NV_BITSTREAM, NV_BS_STRIDE * NVENC_SLOTS), (VA_FIXED_VRAM_START, 0),
        ];
        for w in ranges.windows(2) {
            assert!(w[0].0 + w[0].1 as u64 <= w[1].0, "overlap {w:#x?}");
        }
        assert!(spec.bitstream.bytes <= NV_BS_STRIDE);
        assert!(QMD_STRIDE * (NVENC_SLOTS + 1 + LAUNCH_SLOTS) <= GR_QMD_BYTES);
        assert!(NV_SEM_STRIDE * NVENC_SLOTS <= PAGE);
    }

    #[cfg(feature = "mock-hw")]
    #[test]
    fn ticket_reads_only_its_released_slot_and_reported_bytes() {
        let tx = crate::transport::SimNvTransport::default();
        let dma = |bytes| DmaBuf::new(&tx, bytes, 0).unwrap();
        let output = Arc::new(NvencOutput {
            gr_sem: Arc::new(dma(PAGE)), ce_sem: Arc::new(dma(PAGE)),
            sem: dma(PAGE), status: dma(NVENC_SLOTS * STATUS_BYTES),
            bitstream: (0..NVENC_SLOTS * BS_CHUNKS).map(|_| dma(PAGE)).collect(),
        });
        let headers = Arc::new(nvenc_gb202::H264Headers::new(256, 256, 60, nvenc_gb202::Entropy::Cabac).unwrap());
        let mut ticket = NvencTicket {
            tx: &tx, output: output.clone(), headers: headers.clone(), slot: 1, expect_sem: 2,
            gr_seq: 10, ce_seq: 20, submit_ns: tx.monotonic_ns(),
            nv12_done_ns: None, tile_done_ns: None, enc_done_ns: None,
            deadline_ns: tx.monotonic_ns() + 1_000_000, bitstream_cap: PAGE, status: None, boost: None,
        };
        let mut packet = vec![0xaa; 10];
        output.sem.write_u32(0, 2).unwrap();
        output.sem.write_u32(NV_SEM_STRIDE, 0).unwrap();
        assert!(!ticket.poll_bitstream(&mut packet).unwrap());
        assert_eq!(packet, [0xaa; 10]);
        assert_eq!((ticket.nv12_done_ns, ticket.tile_done_ns, ticket.enc_done_ns), (None, None, None));
        tx.delay_us(100);
        output.gr_sem.write_u64(0, 11).unwrap();
        output.ce_sem.write_u64(0, 19).unwrap();
        assert!(!ticket.poll_bitstream(&mut packet).unwrap());
        assert_eq!((ticket.nv12_done_ns, ticket.tile_done_ns), (Some(100_000), None));
        tx.delay_us(150);
        output.ce_sem.write_u64(0, 20).unwrap();
        assert!(!ticket.poll_bitstream(&mut packet).unwrap());
        assert_eq!(ticket.tile_done_ns, Some(250_000));
        tx.delay_us(300);
        output.status.fill(STATUS_BYTES, STATUS_RECORD_BYTES, 0).unwrap();
        for (off, value) in [(0, 1), (8, 64), (12, 32), (16, 1 << 16), (36, 8), (40, 256)] {
            output.status.write_u32(STATUS_BYTES + off, value).unwrap();
        }
        let bytes = [0, 0, 0, 1, 0x61, 0x10, 4, 8, 0xff];
        output.bitstream[BS_CHUNKS].write(0, &bytes).unwrap();
        output.sem.write_u32(NV_SEM_STRIDE, 2).unwrap();
        assert!(ticket.poll_bitstream(&mut packet).unwrap());
        assert_eq!(packet, &bytes[..8]);
        assert_eq!((ticket.nv12_done_ns, ticket.tile_done_ns, ticket.enc_done_ns),
            (Some(100_000), Some(250_000), Some(550_000)));
        output.status.write_u32(STATUS_BYTES + 16, (1 << 16) | 3).unwrap();
        assert!(ticket.poll_bitstream(&mut packet).is_err());
        output.bitstream[BS_CHUNKS].write(4, &[0x65]).unwrap();
        assert!(ticket.poll_bitstream(&mut packet).unwrap());
        assert_eq!(&packet[..headers.sps.len()], headers.sps);
        assert!(packet.ends_with(&[0, 0, 0, 1, 0x65, 0x10, 4, 8]));
        output.sem.write_u32(NV_SEM_STRIDE, 3).unwrap();
        tx.delay_us(1001);
        assert!(matches!(ticket.poll_bitstream(&mut packet), Err(NvError::GspTimeout(_))));
    }

    #[cfg(feature = "mock-hw")]
    #[test]
    fn physical_domain_submits_sm120_batches_and_retires_only_after_both_engines() {
        use crate::gpu_exec::{NvGpuContext, NvIsaBackend};
        use crate::mock_hw::MockMem;
        use crate::{DeviceBackend, DmaAlloc, NvDevice, SimNvTransport};
        use makepad_os_core::abi::PciDeviceDesc;
        use makepad_os_core::gpu_types::GpuCmdEncoder;
        use makepad_os_gpu_exec::{Cmd, GpuContext, Placement};
        use std::sync::atomic::AtomicU64;

        // Acknowledge TLB invalidations and COPY4 uploads, leaving GR fences
        // under test control. No GSP firmware, BAR1 mapping or SASS emulator.
        struct Tx {
            sim: SimNvTransport,
            ce_sem: AtomicU64,
            copied: AtomicU64,
        }
        impl NvTransport for Tx {
            fn pci_desc(&self) -> PciDeviceDesc { self.sim.pci_desc() }
            fn pci_cfg_read32(&self, off: u16) -> Result<u32, NvError> { self.sim.pci_cfg_read32(off) }
            fn pci_cfg_write32(&self, off: u16, v: u32) -> Result<(), NvError> { self.sim.pci_cfg_write32(off, v) }
            fn bar0_read32(&self, _: u32) -> u32 { 0 }
            fn bar0_write32(&self, off: u32, v: u32) {
                if off == USERMODE_BASE + NV_USERMODE_NOTIFY_CHANNEL_PENDING && v == CE_CHANNEL {
                    let seq = self.copied.fetch_add(1, Ordering::Relaxed) + 1;
                    self.sim.with_hw(|_, mem| assert!(mem.sys_write(self.ce_sem.load(Ordering::Relaxed), &seq.to_le_bytes())));
                }
            }
            fn bar1_read(&self, _: u64, _: &mut [u8]) -> Result<(), NvError> { panic!("BAR1 read") }
            fn bar1_write(&self, _: u64, _: &[u8]) -> Result<(), NvError> { panic!("BAR1 write") }
            fn dma_alloc(&self, n: usize, flags: u32) -> Result<DmaAlloc, NvError> { self.sim.dma_alloc(n, flags) }
            fn dma_free(&self, a: DmaAlloc) { self.sim.dma_free(a) }
            fn enable_irq(&self, entry: u16) -> Result<u32, NvError> { self.sim.enable_irq(entry) }
            fn wait_irq(&self, _: u32, _: u32, _: u32) -> Result<u32, NvError> { panic!("IRQ wait") }
            fn monotonic_ns(&self) -> u64 { self.sim.monotonic_ns() }
            fn delay_us(&self, _: u64) { panic!("blocking wait") }
        }
        let tx = Tx { sim: SimNvTransport::default(), ce_sem: AtomicU64::new(0), copied: AtomicU64::new(0) };
        let cfg = NvConfig::mock();
        let probe = NvDevice::probe_and_boot_with(&tx.sim, None, cfg).unwrap();
        let info = probe.info().clone();
        probe.shutdown().unwrap();
        let mut pt = SparsePageTables::new(&tx).unwrap();
        let heap_phys = 1 << 26;
        pt.map(HEAP_VA_BASE, heap_phys, 32 << 20, Aperture::Vram).unwrap();
        let mut rt = bare_runtime(&tx, pt, heap_phys, info.sm_count);
        tx.ce_sem.store(rt.ce.sem.dma(), Ordering::Relaxed);
        rt.vram_heap = VramAllocator::new(32 << 20);
        let link = rt.guard.0.clone();
        let device = Arc::new(Mutex::new(NvDevice {
            tx: &tx, cfg, info, abi: &crate::regs::ABI_PROFILE_R570_144,
            fence_waits: 0, staging_fences: [0; 2], graph_owner: Arc::new(()), retired_graphs: Vec::new(),
            output: crate::output::Output::default(), backend: DeviceBackend::Gb202(Box::new(rt)),
        }));
        let mut ctx = NvGpuContext::new(device.clone(), 16 << 20).unwrap();
        let id = ctx.domain_id();
        let host = ctx.alloc(8, 8192, Placement::HostVisible).unwrap();
        let buf = ctx.alloc(8, 8, Placement::Device).unwrap();
        let sass = launch::canary_sass(17).unwrap();
        let mut desc = sass.to_qmd_desc().unwrap();
        desc.local_mem_bytes = 16;
        let kernel = ctx.load_kernel(&NvIsaBackend.native_kernel(&desc, sass.code_bytes().into())).unwrap();
        let params = buf.va.to_le_bytes();
        let dispatch = || Cmd::Dispatch { kernel, groups: [1; 3], params: &params };
        let commands = [
            Cmd::Write { dst: buf.id, off: 0, data: &[1; 4] }, Cmd::Barrier, dispatch(), Cmd::Barrier, dispatch(),
            Cmd::Copy { src: buf.id, src_off: 0, dst: host.id, dst_off: 0, len: 4 },
        ];
        // A busy GSP exchange leaves polling to the next tick.
        let busy = link.link.lock().unwrap();
        assert!(ctx.try_submit(&[Cmd::Dispatch { kernel, groups: [1, 1 << 16, 1], params: &params }]).is_err());
        ctx.write_host(host.id, 0, &[7; 8]).unwrap();
        let f = ctx.try_submit(&commands).unwrap().unwrap();
        {
            let mut d = device.lock().unwrap();
            let DeviceBackend::Gb202(rt) = &mut d.backend else { unreachable!() };
            rt.qmd_put = crate::DOMAIN_QMD_RING_BYTES;
        }
        assert_eq!(ctx.try_submit(&[dispatch()]), Ok(None));
        ctx.free(buf.id, f);
        ctx.free(host.id, f);
        let another = ctx.alloc(8, 8192, Placement::HostVisible).unwrap();
        assert_ne!(another.va, host.va);
        let charged = ctx.budget().used;
        assert_eq!(ctx.poll().done, 0);
        assert_eq!(ctx.budget().used, charged);
        {
            let mut d = device.lock().unwrap();
            assert_eq!(d.pinned_live_count(), 3);
            assert_eq!(host.va % 8192, 0);
            assert_eq!(d.domain_va_walk(id, host.va).unwrap().1, host.host.unwrap().bus);
            assert!(d.release_domain_channel(id).is_err());
            let DeviceBackend::Gb202(rt) = &mut d.backend else { unreachable!() };
            assert_eq!(rt.domain_local(id).unwrap().unwrap().layout.stride, 65536);
            assert_eq!((rt.gr.seq, rt.handoff, rt.qmd_put), (1, 3, crate::DOMAIN_QMD_RING_BYTES));
            let mut packet = vec![0; 1024];
            rt.gr_cbuf0.read(BATCH_QMD, &mut packet).unwrap();
            for (i, slot) in packet.chunks_exact(512).enumerate() {
                let q = Gb202QmdV5::from_bytes(slot[..384].try_into().unwrap());
                assert_eq!(q.get(qmd_gb202::QMD_MAJOR_VERSION), Ok(5));
                assert_eq!(q.get(qmd_gb202::SHADER_LOCAL_MEMORY_LOW_SIZE_SHIFTED4), Ok(1));
                assert_eq!(q.get(qmd_gb202::CONSTANT_BUFFER_ADDR_LOWER_SHIFTED6[0]).unwrap() << 6,
                    VA_GR_CBUF0 + (BATCH_CBUF + desc.cbuf0_size as usize * i) as u64);
                assert_eq!(slot[384..], [0; 128]);
            }
            let mut methods = vec![0; rt.gr.pb_put];
            rt.gr.push.read(0, &mut methods).unwrap();
            let words: Vec<_> = methods.chunks_exact(4).map(|w| le32(w, 0)).collect();
            for i in [0, 512] {
                let q = (VA_GR_CBUF0 + BATCH_QMD as u64 + i) >> 8;
                let mut expected = PushBuf::new();
                expected.inc(SUBCH_COMPUTE, qmd_gb202::SEND_PCAS_A, &[q as u32]);
                assert!(words.windows(2).any(|w| w == expected.words));
            }
            rt.gr.sem.write_u64(0, rt.gr.seq).unwrap();
            rt.ce.sem.write_u64(0, rt.ce.seq - 1).unwrap();
            assert_eq!(rt.domain_completed_fence(id), Ok(0));
            rt.ce.sem.write_u64(0, rt.ce.seq).unwrap();
        }
        assert_eq!(ctx.poll().done, f);
        drop(busy);
        assert_eq!(ctx.budget().used, charged - PAGE as u64);
        let reused = ctx.alloc(8, 8192, Placement::HostVisible).unwrap();
        assert_eq!(reused.va, host.va);
        assert_ne!(reused.id, host.id);
        let mut contents = [1; 8];
        ctx.read_host(reused.id, 0, &mut contents).unwrap();
        assert_eq!(contents, [0; 8]);
        assert_eq!(ctx.budget().used, charged - PAGE as u64);
        assert_eq!(Box::new(ctx).destroy().quarantined_bytes, 0);
        drop(link);
        let mut d = Arc::into_inner(device).unwrap().into_inner().unwrap();
        assert_eq!((d.pinned_live_count(), d.vram_live_allocs(), d.domain_channel_count()), (0, 0, 0));

        let id = d.create_domain_channel().unwrap();
        let out = d.alloc_vram(4096, 4096).unwrap();
        d.map_domain_vram(id, out, 4096, true).unwrap();
        let mut k = d.upload_sass(&sass).unwrap();
        k.desc.local_mem_bytes = 16;
        let code = k.program_va;
        assert!(d.try_launch_kernel_on(id, &k, [1; 3], &out.0.to_le_bytes()).is_err());
        d.map_domain_vram(id, code, 4096, false).unwrap();
        let reader = d.create_domain_channel().unwrap();
        d.map_domain_vram(reader, out, 4096, false).unwrap();
        assert!(d.domain_va_walk(id, out.0).unwrap().3);
        assert!(!d.domain_va_walk(reader, out.0).unwrap().3);
        assert!(d.map_domain_vram(reader, code, 4096, true).is_err());
        let pipe = d.register_kernel(k);
        let mut cmd = crate::cmd::NvCmdBuffer::new();
        cmd.memset32(out, 0, 1);
        cmd.barrier_all();
        cmd.dispatch_params(pipe, [1; 3], &out.0.to_le_bytes());
        assert!(d.create_domain_graph(id, &cmd).is_err());
        let primary = d.submit_cmd_buffer(&cmd).unwrap();
        assert!(d.completed_fence() < primary);
        let DeviceBackend::Gb202(rt) = &mut d.backend else { unreachable!() };
        assert_eq!(rt.qmd_put, QMD_STRIDE);
        assert!(rt.local_mem.is_some());
        rt.gr.sem.write_u64(0, rt.gr.seq).unwrap();
        assert_eq!(d.completed_fence(), primary);
        d.release_local_mem().unwrap();
        cmd.clear();
        cmd.dispatch_params(pipe, [1; 3], &out.0.to_le_bytes());
        cmd.barrier_all();
        let graph = d.create_domain_graph(id, &cmd).unwrap();
        let first = d.launch_domain_graph(id, &graph).unwrap();
        let last = d.launch_domain_graph(id, &graph).unwrap();
        assert!(last > first);
        let DeviceBackend::Gb202(rt) = &mut d.backend else { unreachable!() };
        rt.gr.sem.write_u64(0, rt.gr.seq).unwrap();
        rt.faulted = Some(code.0);
        assert!(matches!(d.free_graph(graph), Err(NvError::Mmu(_))));
        assert_eq!(d.pipeline_graph_refs(pipe), Some(1));
        assert!(d.release_domain_channel(id).is_err());
        let DeviceBackend::Gb202(rt) = &mut d.backend else { unreachable!() };
        rt.faulted = None;
        d.reclaim_graphs().unwrap();
        assert_eq!(d.domain_completed_fence(id), Ok(last));
        assert!(d.unregister_kernel(pipe).is_err());
        assert_eq!(d.pipeline_graph_refs(pipe), Some(0));
        d.destroy_domain_channel(id).unwrap();
        d.unregister_kernel(pipe).unwrap();
        assert!(d.free_vram(out).is_err());
        d.destroy_domain_channel(reader).unwrap();
        d.free_vram(out).unwrap();
        assert_eq!((d.vram_live_allocs(), d.domain_channel_count()), (0, 0));
        drop(d);
        assert_eq!(tx.sim.live_dma_allocs(), 0);
    }

    #[cfg(feature = "mock-hw")]
    #[test]
    fn ring_channel_wraps_past_gpfifo_entries_with_static_zero_gp_get() {
        use crate::transport::tap::{TapEvent, TapTransport};
        let sim = crate::transport::SimNvTransport::default();
        let tx = TapTransport::new(&sim, false);
        let mut ch = RingChannel {
            ring: DmaBuf::new(&tx, PAGE, 0).unwrap(),
            push: DmaBuf::new(&tx, CE_PUSH_BYTES, 0).unwrap(),
            userd: DmaBuf::new(&tx, PAGE, 0).unwrap(),
            sem: Arc::new(DmaBuf::new(&tx, PAGE, 0).unwrap()),
            inst: DmaBuf::new(&tx, PAGE, 0).unwrap(),
            notify_irq: false,
            _mthd: DmaBuf::new(&tx, PAGE, 0).unwrap(),
            va_push: VA_CE_PUSH,
            va_sem: VA_CE_SEM,
            token: 0x4004_0001,
            gp_put: 0,
            pb_put: 0,
            seq: 0,
            in_flight: VecDeque::new(),
        };
        ch.userd.fill(0, PAGE, 0).unwrap();
        ch.sem.fill(0, PAGE, 0).unwrap();

        // Fill all GPFIFO_ENTRIES - 1 slots without completing any: next submission must report full.
        for i in 1..GPFIFO_ENTRIES {
            let mut pb = PushBuf::new();
            pb.inc(SUBCH_COPY, 0x0300, &[0]);
            let seq = ch.try_submit(&tx, pb).unwrap();
            assert_eq!(seq, Some(u64::from(i)));
        }
        let mut extra = PushBuf::new();
        extra.inc(SUBCH_COPY, 0x0300, &[0]);
        assert_eq!(ch.try_submit(&tx, extra).unwrap(), None);

        // Complete via semaphore while USERD +0x88 remains 0: wraparound past 128 must succeed.
        ch.sem.write_u64(0, ch.seq).unwrap();
        for i in GPFIFO_ENTRIES..=(GPFIFO_ENTRIES * 2 + 10) {
            let mut pb = PushBuf::new();
            pb.inc(SUBCH_COPY, 0x0300, &[0]);
            let seq = ch.try_submit(&tx, pb).unwrap();
            assert_eq!(seq, Some(u64::from(i)));
            ch.sem.write_u64(0, u64::from(i)).unwrap();
        }
        assert_eq!(ch.gp_put, (GPFIFO_ENTRIES * 2 + 10) % GPFIFO_ENTRIES);

        // A single resident graph can wrap and occupy every usable entry, including its tail.
        let entries: Vec<_> = (0..GPFIFO_ENTRIES - 2)
            .map(|i| gpfifo_entry(HEAP_VA_BASE + u64::from(i) * 256, 64).unwrap()).collect();
        let start = ch.gp_put;
        tx.take_events();
        let seq = ch.try_submit_entries(&tx, &entries, &[]).unwrap().unwrap();
        assert_eq!(tx.take_events(), [TapEvent::Bar0Write(USERMODE_BASE + NV_USERMODE_NOTIFY_CHANNEL_PENDING, ch.token)]);
        for (i, &entry) in entries.iter().enumerate() {
            let slot = (start as usize + i) % GPFIFO_ENTRIES as usize;
            assert_eq!(ch.ring.read_u64(slot * 8).unwrap(), entry);
        }
        let tail = (start as usize + entries.len()) % GPFIFO_ENTRIES as usize;
        let mut release = PushBuf::new();
        release.sem_release(ch.va_sem, seq, true);
        assert_eq!(ch.ring.read_u64(tail * 8).unwrap(), gpfifo_entry(ch.va_push, release.words.len() as u32).unwrap());
        let mut actual = vec![0; release.words.len() * 4];
        ch.push.read(0, &mut actual).unwrap();
        assert_eq!(actual, release.bytes());
        assert_eq!(ch.userd.read_u32(USERD_GP_PUT).unwrap() as usize, (tail + 1) % GPFIFO_ENTRIES as usize);
        assert_eq!(ch.try_submit(&tx, PushBuf::new()).unwrap(), None);
        assert!(tx.take_events().is_empty());
        ch.sem.write_u64(0, seq).unwrap();
        ch.notify_irq = true;
        let slot = ch.gp_put as usize;
        assert_eq!(ch.try_submit(&tx, PushBuf::new()).unwrap(), Some(seq + 1));
        let start = ch.in_flight.back().unwrap().start;
        let mut wake = PushBuf::new();
        wake.sem_release(ch.va_sem, seq + 1, true).non_stall_interrupt();
        assert_eq!(ch.ring.read_u64(slot * 8).unwrap(), gpfifo_entry(ch.va_push + start as u64, FENCE_TAIL_WORDS as u32).unwrap());
        let mut actual = vec![0; FENCE_TAIL_WORDS * 4];
        ch.push.read(start, &mut actual).unwrap();
        assert_eq!(actual, wake.bytes());
    }

    /// The value at which a submission starting with `subch`'s acquire of the semaphore at `va` waits.
    fn acquired(sub: &[u32], subch: u32, va: u64) -> Option<u64> {
        let value = sub.get(3..5).map(|w| u64::from(w[0]) | u64::from(w[1]) << 32)?;
        (value != 0 && sub.starts_with(&acquire(subch, va, value))).then_some(value)
    }

    fn map_staging<T: NvTransport>(rt: &mut Gb202Runtime<'_, T>) -> (DomainChannelId, PinnedId) {
        let (id, _) = rt.issue_domain_channel().unwrap();
        rt.domains.get_mut(&id.0).unwrap().pinned_maps.insert(7, (PINNED_VA_BASE, 1 << 16));
        (id, PinnedId(7))
    }

    #[test]
    fn a_fault_of_the_shared_queue_stops_every_domain_until_a_new_boot() {
        let tx = crate::SimNvTransport::default();
        let boot = || {
            let mut rt = bare_runtime(&tx, SparsePageTables::new(&tx).unwrap(), 0, 1);
            let ids = [(); 2].map(|_| rt.issue_domain_channel().unwrap().0);
            for id in ids {
                let fence = rt.submit_3d_on(id, &flat_passes(1)).unwrap();
                rt.gr.sem.write_u64(0, rt.gr.seq).unwrap();
                rt.advance_fences();
                assert_eq!((rt.domain_completed_fence(id), rt.fault_va()), (Ok(fence), None));
            }
            (rt, ids)
        };
        let (mut rt, [guilty, other]) = boot();
        rt.submit_3d_on(guilty, &flat_passes(1)).unwrap();
        rt.guard.0.link.lock().unwrap().fault = Some(NvError::Mmu("test fault"));
        assert_eq!(rt.poll_events(), Err(NvError::Mmu("test fault")));
        assert!(rt.fault_va().is_some());
        for id in [guilty, other] {
            assert!(matches!(rt.submit_3d_on(id, &flat_passes(1)), Err(NvError::Mmu(_))));
            assert!(rt.release_domain_channel(id).is_err());
        }
        assert!(matches!(rt.shutdown(), Err(NvError::Mmu(_))));
        assert_eq!(tx.live_dma_allocs(), 0);

        let (rt, _) = boot();
        rt.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn eager_dispatch_reuses_only_completed_gr_slots() {
        let tx = crate::SimNvTransport::default();
        let mut rt = bare_runtime(&tx, SparsePageTables::new(&tx).unwrap(), 0, 1);
        let desc = launch::canary_sass(17).unwrap().to_qmd_desc().unwrap();
        let kernel = NvKernel { program_va: GpuPtr(HEAP_VA_BASE), code_len: desc.code_bytes_len as usize, desc };
        rt.ce.seq = 9;
        let params = |i: usize| (HEAP_VA_BASE + (i * PAGE) as u64).to_le_bytes();
        for i in 0..LAUNCH_SLOTS {
            rt.launch_kernel(None, &kernel, [1; 3], &params(i)).unwrap();
            assert_eq!(rt.launch_gr[i], i as u64 + 1);
        }
        let wait = acquire(SUBCH_COMPUTE, VA_CE_SEM, 9);
        let streams = in_flight(&rt.gr);
        for (i, stream) in streams.iter().enumerate() {
            assert!(stream.starts_with(&wait));
            let addr = VA_GR_QMD + ((NVENC_SLOTS + 1 + i) * QMD_STRIDE) as u64;
            assert!(stream.contains(&((addr >> 8) as u32)));
            let expected = launch::build_cbuf0(&kernel.desc, [1; 3], &params(i)).unwrap();
            let mut actual = vec![0; expected.len()];
            rt.gr_cbuf0.read(LAUNCH_CBUF + i * GR_CBUF0_BYTES, &mut actual).unwrap();
            assert_eq!(actual, expected);
        }
        rt.gr.sem.write_u64(0, 1).unwrap();
        rt.launch_kernel(None, &kernel, [1; 3], &params(LAUNCH_SLOTS)).unwrap();
        assert_eq!(rt.launch_gr[0], LAUNCH_SLOTS as u64 + 1);
        assert_eq!(rt.gr.in_flight.len(), LAUNCH_SLOTS);
        assert_eq!(rt.ce.completed_hw(), 0);
        assert_eq!(rt.drains, 0);
    }

    #[test]
    fn thousand_recycled_texture_and_buffer_uploads_use_persistent_mappings() {
        use makepad_os_core::pci::{PCI_COMMAND, PCI_CMD_MEM_SPACE};
        let tx = crate::SimNvTransport::default();
        tx.pci_cfg_write32(PCI_COMMAND, u32::from(PCI_CMD_MEM_SPACE)).unwrap();
        let mut rt = bare_runtime(&tx, SparsePageTables::new(&tx).unwrap(), 0, 1);
        let (ch, _) = rt.issue_domain_channel().unwrap();
        let stage = rt.alloc_pinned(PAGE, 0).unwrap();
        rt.map_domain_pinned(ch, stage.id).unwrap();
        let len = PAGE as u64;
        let warm = rt.alloc_surface_vram(len, len).unwrap();
        rt.release_extent(warm, true).unwrap();
        let free = rt.free_vram_bytes();
        let counters = |rt: &Gb202Runtime<'_, crate::SimNvTransport>| {
            (rt.drains, rt.pinned_allocations, tx.with_hw(|hw, _| hw.stats.tlb_invalidates))
        };
        let before = counters(&rt);
        assert!(before.1 > 0 && before.2 > 0);
        for i in 0..1000u32 {
            let image = rt.alloc_surface_vram(len, len).unwrap();
            let buffer = rt.alloc_vram(len, len).unwrap();
            for ptr in [image, buffer] { rt.map_domain_vram(ch, ptr, len, true).unwrap(); }
            rt.pinned_write(stage.id, 0, &i.to_le_bytes()).unwrap();
            let f = rt.try_upload_batch_on(ch, stage.id, &[(0, image, 4), (0, buffer, 4)], true).unwrap().unwrap();
            assert!(rt.domain_completed_fence(ch).unwrap() < f);
            rt.ce.sem.write_u64(0, rt.ce.seq).unwrap();
            rt.advance_fences();
            assert_eq!(rt.domain_completed_fence(ch).unwrap(), f);
            for ptr in [image, buffer] {
                rt.unmap_domain_vram(ch, ptr, len).unwrap();
                rt.release_extent(ptr, true).unwrap();
            }
        }
        assert_eq!(counters(&rt), before);
        assert_eq!(rt.vram_live_allocs(), 0);
        assert_eq!(rt.free_vram_bytes(), free);
        let linear = rt.alloc_vram_virtual(FRAME_BYTES).unwrap();
        for &phys in linear.frames.iter() {
            assert_eq!(rt.user_pt.large_physical(LARGE_VA_BASE + (phys - rt.frame_pool.base)), None);
        }
    }

    #[test]
    fn native_extents_share_only_live_boundary_pages() {
        use makepad_os_core::pci::{PCI_COMMAND, PCI_CMD_MEM_SPACE};
        let tx = crate::SimNvTransport::default();
        tx.pci_cfg_write32(PCI_COMMAND, u32::from(PCI_CMD_MEM_SPACE)).unwrap();
        let mut rt = bare_runtime(&tx, SparsePageTables::new(&tx).unwrap(), 0, 1);
        let before = rt.free_vram_bytes();
        let size = Surface3d::blocklinear_bytes(3840, 2160, SurfaceFormat::Bgra8);
        let a = rt.alloc_surface_vram(size, 4096).unwrap();
        let b = rt.alloc_surface_vram(PAGE as u64, 4096).unwrap();
        let c = rt.alloc_surface_vram(size, 4096).unwrap();
        assert_eq!(b.0, a.0 + size);
        assert_eq!(c.0, b.0 + PAGE as u64);
        assert_eq!(before - rt.free_vram_bytes(), 2 * size + PAGE as u64);
        let invalidations = || tx.with_hw(|hw, _| hw.stats.tlb_invalidates);
        let count = invalidations();
        rt.free_vram(b).unwrap();
        assert_eq!(rt.alloc_surface_vram(PAGE as u64, 4096).unwrap(), b);
        assert_eq!(invalidations(), count, "sharing a live page needs no PTE update");
        rt.free_vram(a).unwrap();
        assert_eq!(rt.user_pt.large_physical(a.0), None);
        assert_eq!(rt.user_pt.large_physical(b.0), Some(HEAP_BYTES + size));
        rt.free_vram(c).unwrap();
        assert_eq!(rt.user_pt.large_physical(c.0 + size - 1), None);
        assert_eq!(rt.user_pt.large_physical(b.0), Some(HEAP_BYTES + size));
        rt.free_vram(b).unwrap();
        assert_eq!(rt.user_pt.large_physical(b.0), None);
        assert_eq!(rt.free_vram_bytes(), before);
        assert_eq!(rt.vram_live_allocs(), 0);
    }

    #[test]
    fn depth_and_flat_passes_are_one_native_submission_without_copies() {
        let tx = crate::SimNvTransport::default();
        let mut rt = bare_runtime(&tx, SparsePageTables::new(&tx).unwrap(), 0, 1);
        let d1 = Surface3d::depth(GpuPtr(LARGE_VA_BASE + (192 << 20)), 1920, 1080, 1).unwrap();
        let d2 = Surface3d::depth(GpuPtr(LARGE_VA_BASE + (224 << 20)), 1920, 1080, 1).unwrap();
        let frame = mixed_passes(&d1, &d2);
        rt.submit_3d(&frame).unwrap();
        assert_eq!((rt.gr.seq, rt.ce.seq), (1, 0));
        assert!(in_flight(&rt.gr)[0].starts_with(&frame.words));
        let (id, staging) = map_staging(&mut rt);
        rt.upload_on(id, staging, 0, GpuPtr(HEAP_VA_BASE), 256).unwrap().unwrap();
        for _ in 0..2 { rt.try_submit_3d_on(id, &frame).unwrap().unwrap(); }
        let gr = in_flight(&rt.gr);
        assert_eq!(acquired(&gr[1], SUBCH_3D, VA_CE_SEM), Some(1));
        assert!(gr[1][6..].starts_with(&rt.init_3d.words));
        assert!(gr[2].starts_with(&frame.words), "one CE acquire and one init per switch");
        assert_eq!(rt.ce.seq, 1);
        rt.gr.sem.write_u64(0, rt.gr.seq).unwrap();
        let (other, _) = map_staging(&mut rt);
        let mut full = PushBuf::new();
        let cap = rt.domain_3d_submit_words(other).unwrap();
        assert_eq!(cap, 131064);
        for _ in 0..cap / 2 { full.inc(SUBCH_3D, NVCA6F_WFI, &[0]); }
        rt.try_submit_3d_on(other, &full).unwrap().unwrap();
        assert_eq!(rt.try_submit_3d_on(id, &frame), Ok(None));
        assert_eq!(rt.active_3d, Some(other));
    }

    #[test]
    fn batched_uploads_go_behind_one_doorbell_and_wait_for_gr0_only_when_asked() {
        let tx = crate::SimNvTransport::default();
        let mut rt = bare_runtime(&tx, SparsePageTables::new(&tx).unwrap(), 0, 1);
        let (id, staging) = map_staging(&mut rt);
        rt.submit_3d(&flat_passes(1)).unwrap();
        let copies = [
            (0, GpuPtr(HEAP_VA_BASE), 256), (0x1000, GpuPtr(HEAP_VA_BASE + 0x10_0000), 64),
            (0x8000, GpuPtr(HEAP_VA_BASE + 0x20_0000), 0x8000),
        ];
        let mut copied = PushBuf::new();
        for &(offset, dst, len) in &copies {
            ce::ce_copy(&mut copied, PINNED_VA_BASE + offset, dst.0, len);
        }
        let wait_gr = acquire(SUBCH_COPY, VA_GR_SEM, 1);
        let mut one = PushBuf::new();
        ce::ce_copy(&mut one, PINNED_VA_BASE, HEAP_VA_BASE, 256);
        assert!(rt.try_upload_batch_on(id, staging, &copies, false).unwrap().is_some());
        assert!(rt.try_upload_batch_on(id, staging, &copies, true).unwrap().is_some());
        assert!(rt.upload_on(id, staging, 0, GpuPtr(HEAP_VA_BASE), 256).unwrap().is_some());
        let subs = in_flight(&rt.ce);
        assert_eq!(subs.len(), 3, "one copy submission per batch");
        assert!(subs[0].starts_with(&copied.words), "without wait_gr the copies overlap GR0");
        assert!(subs[1].starts_with(&[&wait_gr[..], &copied.words].concat()));
        assert!(subs[2].starts_with(&[&wait_gr[..], &one.words].concat()), "upload_on is a batch of one that waits");
        assert_eq!(rt.domains[&id.0].pending.len(), 3);

        let rejected: [&[(u64, GpuPtr, u64)]; 4] = [&[], &[(0xFFC0, GpuPtr(HEAP_VA_BASE), 0x80)], &[(0, GpuPtr(HEAP_VA_BASE), 0)], &[(u64::MAX, GpuPtr(HEAP_VA_BASE), 2)]];
        for bad in rejected {
            assert!(matches!(rt.try_upload_batch_on(id, staging, bad, false), Err(NvError::InvalidArg(_))), "{bad:?}");
        }
        assert!(rt.try_upload_batch_on(id, PinnedId(8), &copies, false).is_err(), "a staging buffer the domain does not map");
        assert_eq!(rt.ce.seq, 3, "a rejected batch submits nothing");
    }

    #[test]
    fn perf_lease_holds_while_3d_frames_go_on_and_drops_after_all_work_idles() {
        use VideoBoost::{Renew, Start};
        let tx = crate::SimNvTransport::default();
        let mut rt = bare_runtime(&tx, SparsePageTables::new(&tx).unwrap(), 0, 1);
        let frame = flat_passes(2);
        let mut boosts = Vec::new();
        for s in 0..=130 {
            rt.submit_3d(&frame).unwrap();
            if let Some(job) = rt.take_perf_boost_job() {
                boosts.push((s, *rt.guard.due()));
                assert_eq!(job.run(), Err(NvError::NoDevice));
            }
            assert!(rt.take_perf_boost_job().is_none(), "a job is handed out once");
            rt.gr.sem.write_u64(0, rt.gr.seq).unwrap();
            rt.advance_fences();
            rt.poll_perf_lease();
            assert!(rt.perf.last_active.is_some(), "3D frames hold the lease at {s} s");
            assert!(rt.nvenc_stop().is_none(), "a video stream that ends leaves the clocks to the 3D work");
            tx.delay_us(1_000_000);
        }
        assert_eq!(boosts, [(0, Some(Start)), (60, Some(Renew)), (120, Some(Renew))]);

        let last = rt.perf.last_active.unwrap();
        tx.delay_us((last + IDLE_DROP_NS - tx.monotonic_ns()) / 1000 - 1);
        rt.poll_perf_lease();
        assert!(rt.perf.last_active.is_some(), "held until all work has idled for IDLE_DROP_NS");
        tx.delay_us(1);
        rt.poll_perf_lease();
        assert_eq!((rt.perf.last_active, *rt.guard.due()), (None, None), "released, and the release went out");
        rt.submit_3d(&frame).unwrap();
        assert!(rt.take_perf_boost_job().is_some());
        assert_eq!(*rt.guard.due(), Some(Start), "the next frame takes the lease again");
    }
}
