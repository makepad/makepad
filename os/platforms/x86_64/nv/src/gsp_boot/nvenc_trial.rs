// SPDX-License-Identifier: MIT OR Apache-2.0
//! GB202 0xcfb7 NVENC 9.0 H.264 IDR+P proof (nvidia.gb202-nvenc r5).
//! Uses static multi-window NV_MMU_VER3 page tables (Window 0 coherent SYSMEM,
//! Window 1 GDDR7 VRAM working set strictly inside FB[1] above UEFI GOP,
//! Window 2+ GDDR7 VRAM Falcon engine context promoted via 0x2080012b),
//! uploads GOB-swizzled block-linear 256x256 NV12 frames via the verified
//! 0xcab5 Copy Engine, brings up a dedicated 0xca6f + 0xcfb7 channel on a
//! live GB202 NVENC engine without 0xa0bc, encodes Frame 0 (IDR) and Frame 1
//! (P), validates 0x0718 completion status + Annex-B slices, and logs the
//! assembled SPS+PPS+IDR+P elementary stream for independent host decode.
#![forbid(unsafe_code)]

use super::m1d::{flush_tlb, method_buffer_capacity};
use super::{crc32, le32, validate_dma, DmaBuf, NvError, NvTransport, R570Boot, R570StaticInfo, PAGE};
use crate::ce::{
    self, BlockLinearCopy, CAB5_BLOCK_2GOBS_BL16, CAB5_BLOCK_2GOBS_BL8,
};
use crate::gb202_copy::VA_BASE;
use crate::gsp_rpc::gb202::mmu_v3::{Aperture, PageTables};
use crate::gsp_rpc::gb202::rm::{
    work_submit_token, Allocation, ChannelMemory, ChannelParent, MemoryList, Objects, FIRST_HW_CHID,
};
use crate::gsp_rpc::gb202::wire::ConstructedFalconInfo;
use crate::nvenc_gb202::{
    self, CompletionStatus, FrameKind, Gb202NvencMemoryPlan, Gb202NvencSession, Mapping,
    NvencBuffers, NvencEngine, RC_BYTES, SETUP_BYTES,
    STATUS_BYTES, STATUS_RECORD_BYTES,
};
use crate::pushbuf::{PushBuf, SUBCH_COPY, USERD_GP_GET, USERD_GP_PUT};
use crate::regs::{
    BLACKWELL_DMA_COPY_B, NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2, NV_CFB7_VIDEO_ENCODER, NV_OK,
    NV_USERMODE_NOTIFY_CHANNEL_PENDING, NV_VGPU_MSG_FUNCTION_GSP_RM_ALLOC,
};
use crate::GpuPtr;
use std::sync::atomic::{fence, Ordering};

const CLIENT: u32 = 0xc1d0_0001;
const DEVICE: u32 = 1;
const SUBDEVICE: u32 = 2;
const VASPACE: u32 = 3;
const USERMODE: u32 = 4;
const MEM_CE_RING: u32 = 5;
const MEM_CE_PUSH: u32 = 6;
const MEM_CE_USERD: u32 = 7;
const MEM_NV_RING: u32 = 8;
const MEM_NV_PUSH: u32 = 9;
const MEM_NV_USERD: u32 = 10;
const CE_CHANNEL: u32 = 11;
const CE_OBJ: u32 = 12;
const NV_CHANNEL: u32 = 22;
const NV_OBJ: u32 = 23;

const WIDTH: u32 = 256;
const HEIGHT: u32 = 256;
const FPS: u32 = 30;
const QP: u8 = 23;

const GOP_END: u64 = 0x0168_0000;
const VRAM_REGION_OFFSET: u64 = 0x0400_0000;
const VRAM_WORKING_BYTES: u64 = 0x0010_0000; // 1 MiB working set in FB[1]
const MAX_FALCON_CTX_BYTES: u32 = 8 * 1024 * 1024;
const VA_SIZE: u64 = 1 << 40;
const GPFIFO_ENTRIES: u32 = 128;
const USERMODE_BASE: u32 = 0x00bb_0000;
const CE_FENCE_BASE: u64 = 0xcafe_e300_0000_0000;
const NV_INIT_FENCE_BASE: u64 = 0xcafe_e310_0000_0000;
const TIMEOUT_NS: u64 = 2_000_000_000;
const CLASSLIST_SLOTS: usize = 200;
const CLASSLIST_BYTES: usize = 4 + 4 * CLASSLIST_SLOTS;

// Window 0 (0x0020_0000..0x0040_0000): Coherent SYSMEM (uncached GPU L2)
const CE_SRC_BYTES: usize = 0x2_0000; // 128 KiB: holds full 96 KiB packed NV12 or 64 KiB zero slab
const VA_CE_SRC: u64 = VA_BASE;
const VA_CE_DST: u64 = VA_BASE + 0x2_0000;
const VA_CE_SEM: u64 = VA_BASE + 0x2_1000;
const VA_CE_RING: u64 = VA_BASE + 0x2_2000;
const VA_CE_PUSH: u64 = VA_BASE + 0x2_3000;
const VA_CE_USERD: u64 = VA_BASE + 0x2_4000;

const VA_NV_RING: u64 = VA_BASE + 0x3_0000;
const VA_NV_PUSH: u64 = VA_BASE + 0x3_1000;
const VA_NV_USERD: u64 = VA_BASE + 0x3_2000;

const VA_NV_SETUP: u64 = VA_BASE + 0x4_0000;
const VA_NV_STATUS: u64 = VA_BASE + 0x5_0000;
const VA_NV_RC: u64 = VA_BASE + 0x5_1000;
const VA_NV_ZERO_AUX: u64 = VA_BASE + 0x5_4000;
const VA_NV_BITSTREAM: u64 = VA_BASE + 0x6_0000;
const VA_NV_SEM: u64 = VA_BASE + 0x8_0000;
const NV_HOST_SEM_OFFSET: usize = 0x100;

// Window 1 (0x0040_0000..0x0060_0000): GDDR7 VRAM working set (vram_base + 0..0xf_0000)
const VA_VRAM_BASE: u64 = VA_BASE + 0x20_0000;
const OFF_INPUT: u64 = 0x0_0000; // 0x18000
const OFF_DPB0: u64 = 0x2_0000; // 0x18000
const OFF_DPB1: u64 = 0x4_0000; // 0x18000
const OFF_SCRATCH: u64 = 0x6_0000; // 0x20000
const OFF_COLOC: u64 = 0x8_0000; // 0x50000
const OFF_ME_AUX0: u64 = 0xd_0000; // 0x10000
const OFF_ME_AUX1: u64 = 0xe_0000; // 0x10000
const VRAM_USED_BYTES: u64 = 0xf_0000;

// Window 2+ (0x0060_0000..): GDDR7 VRAM Falcon engine context (vram_base + 0x10_0000..)
const VA_NV_CTX: u64 = VA_BASE + 0x40_0000;
const OFF_CTX: u64 = VRAM_WORKING_BYTES;

const ZERO_CHUNK: usize = 0x1_0000; // 64 KiB
const MAX_B64_DUMP_BYTES: usize = 24 * 1024;

// Milestone 4A (3440x1440@60 Level 5.2 multi-frame streaming proof):
const WIDE_WIDTH: u32 = 3440;
const WIDE_HEIGHT: u32 = 1440;
const WIDE_PITCH: u32 = 3456;
const WIDE_FPS: u32 = 60;
const WIDE_FRAMES: u32 = 12;
const WIDE_BAND_ROWS: u32 = 240; // divides 1440 (6 bands) and 720 (3 bands), multiple of 16 rows
const WIDE_CE_SRC_BYTES: usize = 0x10_0000; // 1 MiB staging (> 240 * 3456 = 829,440 B)
const WIDE_BS_CHUNK_BYTES: usize = 0x20_0000; // 2 MiB coherent chunks (4 x 2 MiB = 8 MiB >= 0x739000)
#[cfg(test)]
const WIDE_BS_CHUNKS: usize = 4;

// Wide Window 0 (0x0020_0000..0x0040_0000): Coherent SYSMEM control + 1 MiB CE staging
const VA_W_CE_SRC: u64 = VA_BASE;
const VA_W_CE_DST: u64 = VA_BASE + 0x10_0000;
const VA_W_CE_SEM: u64 = VA_BASE + 0x10_1000;
const VA_W_CE_RING: u64 = VA_BASE + 0x10_2000;
const VA_W_CE_PUSH: u64 = VA_BASE + 0x10_3000;
const VA_W_CE_USERD: u64 = VA_BASE + 0x10_4000;
const VA_W_NV_RING: u64 = VA_BASE + 0x11_0000;
const VA_W_NV_PUSH: u64 = VA_BASE + 0x11_1000;
const VA_W_NV_USERD: u64 = VA_BASE + 0x11_2000;
const VA_W_NV_SETUP: u64 = VA_BASE + 0x12_0000;
const VA_W_NV_STATUS: u64 = VA_BASE + 0x13_0000;
const VA_W_NV_RC: u64 = VA_BASE + 0x13_1000;
const VA_W_NV_ZERO_AUX: u64 = VA_BASE + 0x13_4000;
const VA_W_NV_SEM: u64 = VA_BASE + 0x14_0000;

// Wide Windows 1..=4 (0x0040_0000..0x00c0_0000): 4 x 2 MiB contiguous coherent bitstream
const VA_W_NV_BITSTREAM: u64 = VA_BASE + 0x20_0000;

// Wide Windows 5..=25+ (0x00c0_0000..): GDDR7 VRAM working set + Falcon ctx inside FB[1]
const VA_W_VRAM_BASE: u64 = VA_BASE + 0xa0_0000;
const OFF_W_INPUT: u64 = 0x0000_0000;   // 0x72c000 (KIND=0x6)
const OFF_W_DPB0: u64 = 0x0080_0000;    // 0x72c000 (KIND=0x6)
const OFF_W_DPB1: u64 = 0x0100_0000;    // 0x72c000 (KIND=0x6)
const OFF_W_SCRATCH: u64 = 0x0180_0000; // 0x150000 (linear)
const OFF_W_ME0: u64 = 0x01a0_0000;     // 0x140000 (linear)
const OFF_W_ME1: u64 = 0x01c0_0000;     // 0x140000 (linear)
const OFF_W_COLOC: u64 = 0x0200_0000;   // 0x800000 (linear)
const OFF_W_CTX: u64 = 0x0280_0000;     // ctx_mapped_bytes (linear)
const VA_W_NV_CTX: u64 = VA_W_VRAM_BASE + OFF_W_CTX;
const WIDE_BASE_WINDOWS: usize = ((VA_W_NV_CTX - VA_BASE) / (1 << 21)) as usize;

pub(super) fn vram_nvenc_base(info: &R570StaticInfo, total_bytes: u64) -> Result<u64, NvError> {
    let free = info.fb_regions.get(1).ok_or(NvError::FirmwareBad("missing GB202 FB[1]"))?;
    let lo = free.base.max(GOP_END);
    let hi = free.limit;
    if free.b_protected
        || free.reserved != 0
        || hi >= info.fb_length
        || info.fb_regions.iter().enumerate().any(|(i, r)| i != 1 && r.base <= hi && lo <= r.limit)
        || [info.bar1_pde_base, info.bar2_pde_base, info.non_wpr_heap_offset, info.frts_offset]
            .into_iter()
            .any(|offset| (lo..=hi).contains(&offset))
    {
        return Err(NvError::FirmwareBad("GB202 FB[1] unavailable or overlaps reserved memory"));
    }
    let base = lo.max(VRAM_REGION_OFFSET).next_multiple_of(0x0010_0000);
    let last = base
        .checked_add(total_bytes.saturating_sub(1))
        .ok_or(NvError::FirmwareBad("GB202 M3 VRAM region wraps"))?;
    if base < lo || total_bytes < VRAM_USED_BYTES || last > hi {
        return Err(NvError::FirmwareBad("GB202 M3 VRAM region exceeds FB[1]"));
    }
    Ok(base)
}

fn build_nvenc_mappings(plan: &Gb202NvencMemoryPlan) -> NvencBuffers<Mapping> {
    let b = plan.buffers;
    NvencBuffers {
        input: Mapping { va: GpuPtr(VA_VRAM_BASE + OFF_INPUT), bytes: b.input.bytes },
        dpb: [
            Mapping { va: GpuPtr(VA_VRAM_BASE + OFF_DPB0), bytes: b.dpb[0].bytes },
            Mapping { va: GpuPtr(VA_VRAM_BASE + OFF_DPB1), bytes: b.dpb[1].bytes },
        ],
        scratch: Mapping { va: GpuPtr(VA_VRAM_BASE + OFF_SCRATCH), bytes: b.scratch.bytes },
        coloc: Mapping { va: GpuPtr(VA_VRAM_BASE + OFF_COLOC), bytes: b.coloc.bytes },
        me_aux: [
            Mapping { va: GpuPtr(VA_VRAM_BASE + OFF_ME_AUX0), bytes: b.me_aux[0].bytes },
            Mapping { va: GpuPtr(VA_VRAM_BASE + OFF_ME_AUX1), bytes: b.me_aux[1].bytes },
        ],
        setup: Mapping { va: GpuPtr(VA_NV_SETUP), bytes: b.setup.bytes },
        status: Mapping { va: GpuPtr(VA_NV_STATUS), bytes: b.status.bytes },
        rc: Mapping { va: GpuPtr(VA_NV_RC), bytes: b.rc.bytes },
        zero_aux: Mapping { va: GpuPtr(VA_NV_ZERO_AUX), bytes: b.zero_aux.bytes },
        bitstream: Mapping { va: GpuPtr(VA_NV_BITSTREAM), bytes: b.bitstream.bytes },
        semaphore: Mapping { va: GpuPtr(VA_NV_SEM), bytes: b.semaphore.bytes },
    }
}

fn build_wide_mappings(plan: &Gb202NvencMemoryPlan) -> NvencBuffers<Mapping> {
    let b = plan.buffers;
    NvencBuffers {
        input: Mapping { va: GpuPtr(VA_W_VRAM_BASE + OFF_W_INPUT), bytes: b.input.bytes },
        dpb: [
            Mapping { va: GpuPtr(VA_W_VRAM_BASE + OFF_W_DPB0), bytes: b.dpb[0].bytes },
            Mapping { va: GpuPtr(VA_W_VRAM_BASE + OFF_W_DPB1), bytes: b.dpb[1].bytes },
        ],
        scratch: Mapping { va: GpuPtr(VA_W_VRAM_BASE + OFF_W_SCRATCH), bytes: b.scratch.bytes },
        coloc: Mapping { va: GpuPtr(VA_W_VRAM_BASE + OFF_W_COLOC), bytes: b.coloc.bytes },
        me_aux: [
            Mapping { va: GpuPtr(VA_W_VRAM_BASE + OFF_W_ME0), bytes: b.me_aux[0].bytes },
            Mapping { va: GpuPtr(VA_W_VRAM_BASE + OFF_W_ME1), bytes: b.me_aux[1].bytes },
        ],
        setup: Mapping { va: GpuPtr(VA_W_NV_SETUP), bytes: b.setup.bytes },
        status: Mapping { va: GpuPtr(VA_W_NV_STATUS), bytes: b.status.bytes },
        rc: Mapping { va: GpuPtr(VA_W_NV_RC), bytes: b.rc.bytes },
        zero_aux: Mapping { va: GpuPtr(VA_W_NV_ZERO_AUX), bytes: b.zero_aux.bytes },
        bitstream: Mapping { va: GpuPtr(VA_W_NV_BITSTREAM), bytes: b.bitstream.bytes },
        semaphore: Mapping { va: GpuPtr(VA_W_NV_SEM), bytes: b.semaphore.bytes },
    }
}

/// Fill one 3456-byte pitched luma row (`[3440..3456)` zero-padded) for the 3440x1440
/// multi-frame calibration scene. All edges sit on 16-pixel macroblock boundaries.
fn fill_wide_y_row(frame_idx: u32, y: usize, row: &mut [u8]) {
    let mid_x = 1712usize;
    let w = WIDE_WIDTH as usize;
    row.fill(0);
    if y < 720 {
        row[..mid_x].fill(180);
        row[mid_x..w].fill(140);
    } else {
        row[..mid_x].fill(58);
        row[mid_x..w].fill(210);
    }
    if (64..96).contains(&y) {
        row[..w].fill(220);
    }
    if y < 64 {
        row[..64].fill(16);
    }
    if frame_idx != 0 {
        let step = (frame_idx - 1) as usize;
        let hy = 192 + step * 96;
        if (hy..hy + 64).contains(&y) {
            row[..w].fill(32);
        }
        let vx = 256 + step * 192;
        if vx + 64 <= w {
            row[vx..vx + 64].fill(235);
        }
    }
}

/// Fill one 3456-byte pitched interleaved-UV row (`cy = y / 2`, `[3440..3456)` zero-padded).
fn fill_wide_uv_row(frame_idx: u32, cy: usize, row: &mut [u8]) {
    let fill_uv = |dst: &mut [u8], u: u8, v: u8| {
        for pair in dst.chunks_exact_mut(2) {
            pair[0] = u;
            pair[1] = v;
        }
    };
    let y = cy * 2;
    let mid_x = 1712usize;
    let w = WIDE_WIDTH as usize;
    row.fill(0);
    if y < 720 {
        fill_uv(&mut row[..mid_x], 64, 200);
        fill_uv(&mut row[mid_x..w], 192, 64);
    } else {
        fill_uv(&mut row[..mid_x], 128, 128);
        fill_uv(&mut row[mid_x..w], 128, 128);
    }
    if (64..96).contains(&y) {
        fill_uv(&mut row[..w], 112, 160);
    }
    if y < 64 {
        fill_uv(&mut row[..64], 240, 240);
    }
    if frame_idx != 0 {
        let step = (frame_idx - 1) as usize;
        let hy = 192 + step * 96;
        if (hy..hy + 64).contains(&y) {
            fill_uv(&mut row[..w], 200, 96);
        }
        let vx = 256 + step * 192;
        if vx + 64 <= w {
            fill_uv(&mut row[vx..vx + 64], 96, 180);
        }
    }
}

/// Deterministic 256x256 linear NV12 calibration frames.
/// Frame 0 (IDR): four crisp 128x128 color quadrants with a deterministic geometric
/// luma texture + 16x16 top-left dark corner marker.
/// Frame 1 (P): adds a horizontal bright bar and vertical dark stripe to force real P-frame motion/residual.
fn synthetic_nv12_frame(frame_idx: u32) -> Vec<u8> {
    let w = WIDTH as usize;
    let h = HEIGHT as usize;
    let mut out = vec![0u8; w * (h + h / 2)];
    let (y_plane, uv_plane) = out.split_at_mut(w * h);

    let pixel_yuv = |x: usize, y: usize| -> (u8, u8, u8) {
        if x < 16 && y < 16 {
            return (16, 240, 240);
        }
        if frame_idx != 0 {
            if (96..128).contains(&y) {
                return (220, 96, 180);
            }
            if (160..192).contains(&x) {
                return (32, 200, 96);
            }
        }
        // Deterministic low/medium-frequency geometric pattern (keeps quadrants unmistakable,
        // exercises real intra/inter prediction, and keeps the 2-frame stream compact for console dump).
        let checker = if ((x >> 4) ^ (y >> 4)) & 1 != 0 { 16i32 } else { -16i32 };
        let stripe = (((x + y) & 0x1f) as i32 - 16) / 2;
        let delta = checker + stripe;
        let (base_y, u, v) = match (x >= w / 2, y >= h / 2) {
            (false, false) => (180i32, 64u8, 200u8),  // Top-left: warm amber
            (true, false) => (140, 192, 64),          // Top-right: cool teal
            (false, true) => (58, 128, 128),          // Bottom-left: deep slate
            (true, true) => (210, 128, 128),          // Bottom-right: bright white
        };
        let y_val = (base_y + delta).clamp(16, 235) as u8;
        (y_val, u, v)
    };

    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            y_plane[row + x] = pixel_yuv(x, y).0;
        }
    }
    for cy in 0..h / 2 {
        let row = cy * w;
        for cx in 0..w / 2 {
            let (_, u, v) = pixel_yuv(cx * 2, cy * 2);
            uv_plane[row + cx * 2] = u;
            uv_plane[row + cx * 2 + 1] = v;
        }
    }
    out
}

pub(super) fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
        let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((triple >> 6) & 0x3f) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(triple & 0x3f) as usize] as char } else { '=' });
    }
    out
}

pub(super) struct CeChannel {
    pub(super) src: usize,
    pub(super) dst: usize,
    pub(super) sem: usize,
    pub(super) ring: usize,
    pub(super) push: usize,
    pub(super) userd: usize,
    pub(super) va_src: u64,
    pub(super) va_dst: u64,
    pub(super) va_sem: u64,
    pub(super) va_push: u64,
    pub(super) token: u32,
    pub(super) gp_put: u32,
    pub(super) fence_seq: u64,
}

impl CeChannel {
    pub(super) fn emit_copy(pb: &mut PushBuf, src_va: u64, dst_va: u64, len: u32) {
        pb.inc(SUBCH_COPY, ce::NVC9B5_OFFSET_IN_UPPER, &[
            (src_va >> 32) as u32,
            src_va as u32,
            (dst_va >> 32) as u32,
            dst_va as u32,
            len,
            len,
            len,
            1,
        ]);
        pb.inc(SUBCH_COPY, ce::NVC9B5_LAUNCH_DMA, &[
            ce::LAUNCH_DMA_TRANSFER_NON_PIPELINED
                | ce::LAUNCH_DMA_FLUSH
                | ce::LAUNCH_DMA_SRC_PITCH
                | ce::LAUNCH_DMA_DST_PITCH,
        ]);
    }

    pub(super) fn submit_and_wait<T: NvTransport>(
        &mut self,
        tx: &T,
        rm: &mut Objects<'_, '_, T>,
        pinned: &[DmaBuf<'_, T>],
        pb: &mut PushBuf,
    ) -> Result<(), NvError> {
        self.fence_seq += 1;
        let target = CE_FENCE_BASE + self.fence_seq;
        pb.sem_release(self.va_sem, target, true);
        let bytes = pb.bytes();
        if bytes.len() > PAGE {
            return Err(NvError::InvalidArg("GB202 M3 CE pushbuffer exceeds 4 KiB"));
        }
        let push = &pinned[self.push];
        let ring = &pinned[self.ring];
        let userd = &pinned[self.userd];
        let sem = &pinned[self.sem];

        push.write(0, &bytes)?;
        push.sync_range(0, bytes.len())?;

        let slot = (self.gp_put % GPFIFO_ENTRIES) as usize;
        ring.write_u32(slot * 8, self.va_push as u32)?;
        ring.write_u32(slot * 8 + 4, (self.va_push >> 32) as u32 | (pb.words.len() as u32) << 10)?;
        ring.sync_range(slot * 8, 8)?;

        fence(Ordering::SeqCst);
        rm.set_pending(true);
        self.gp_put = (self.gp_put + 1) % GPFIFO_ENTRIES;
        userd.write_u32(USERD_GP_PUT, self.gp_put)?;
        userd.sync_range(USERD_GP_PUT, 4)?;
        fence(Ordering::SeqCst);
        let _flush = userd.read_u32(0)?;
        tx.bar0_write32(USERMODE_BASE + NV_USERMODE_NOTIFY_CHANNEL_PENDING, self.token);

        let deadline = tx.monotonic_ns().saturating_add(TIMEOUT_NS);
        loop {
            sem.sync_range(0, 8)?;
            if sem.read_u64(0)? == target {
                rm.set_pending(false);
                rm.check_channel_events()?;
                return Ok(());
            }
            if tx.monotonic_ns() >= deadline {
                let _ = rm.check_channel_events();
                return Err(NvError::GspTimeout("GB202 M3 CE transfer fence"));
            }
            tx.delay_us(100);
        }
    }

    fn zero_vram_working_set<T: NvTransport>(
        &mut self,
        tx: &T,
        rm: &mut Objects<'_, '_, T>,
        pinned: &[DmaBuf<'_, T>],
        plan: &Gb202NvencMemoryPlan,
        y_block_size: u32,
        uv_block_size: u32,
    ) -> Result<(), NvError> {
        pinned[self.src].fill(0, ZERO_CHUNK, 0)?;
        pinned[self.src].sync_range(0, ZERO_CHUNK)?;
        pinned[self.dst].fill(0, PAGE, 0xa5)?;
        pinned[self.dst].sync()?;

        let mut pb = PushBuf::new();
        pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
        let pitch = plan.surface.pitch() as u32;
        let uv_off = plan.surface.uv_offset() as u64;
        for dpb_va in [VA_VRAM_BASE + OFF_DPB0, VA_VRAM_BASE + OFF_DPB1] {
            ce::ce_copy_pitch_to_bl(&mut pb, BlockLinearCopy {
                pitch_va: self.va_src, pitch_stride: WIDTH, bl_va: dpb_va, bl_pitch: pitch,
                bl_height_aligned: HEIGHT, bl_block_size: y_block_size,
                width_bytes: WIDTH, height_lines: HEIGHT, origin_y: 0,
            });
            ce::ce_copy_pitch_to_bl(&mut pb, BlockLinearCopy {
                pitch_va: self.va_src, pitch_stride: WIDTH, bl_va: dpb_va + uv_off, bl_pitch: pitch,
                bl_height_aligned: HEIGHT / 2, bl_block_size: uv_block_size,
                width_bytes: WIDTH, height_lines: HEIGHT / 2, origin_y: 0,
            });
        }
        for (base_va, total) in [
            (VA_VRAM_BASE + OFF_SCRATCH, plan.buffers.scratch.bytes),
            (VA_VRAM_BASE + OFF_COLOC, plan.buffers.coloc.bytes),
            (VA_VRAM_BASE + OFF_ME_AUX0, plan.buffers.me_aux[0].bytes),
            (VA_VRAM_BASE + OFF_ME_AUX1, plan.buffers.me_aux[1].bytes),
        ] {
            let mut off = 0usize;
            while off < total {
                let len = (total - off).min(ZERO_CHUNK);
                Self::emit_copy(&mut pb, self.va_src, base_va + off as u64, len as u32);
                off += len;
            }
        }
        ce::ce_copy_bl_to_pitch(&mut pb, BlockLinearCopy {
            pitch_va: self.va_dst, pitch_stride: WIDTH, bl_va: VA_VRAM_BASE + OFF_DPB0,
            bl_pitch: pitch, bl_height_aligned: HEIGHT, bl_block_size: y_block_size,
            width_bytes: WIDTH, height_lines: (PAGE / WIDTH as usize) as u32, origin_y: 0,
        });
        self.submit_and_wait(tx, rm, pinned, &mut pb)?;

        pinned[self.dst].sync()?;
        let mut back = [0u8; PAGE];
        pinned[self.dst].read(0, &mut back)?;
        if back.iter().any(|&b| b != 0) {
            return Err(NvError::FirmwareBad("GB202 M3 VRAM zero readback mismatch"));
        }
        Ok(())
    }

    pub(super) fn zero_vram_region<T: NvTransport>(
        &mut self,
        tx: &T,
        rm: &mut Objects<'_, '_, T>,
        pinned: &[DmaBuf<'_, T>],
        base_va: u64,
        total: usize,
    ) -> Result<(), NvError> {
        let zero_chunk = pinned[self.src].len().min(WIDE_CE_SRC_BYTES);
        pinned[self.src].fill(0, zero_chunk, 0)?;
        pinned[self.src].sync_range(0, zero_chunk)?;
        let mut off = 0usize;
        while off < total {
            let mut pb = PushBuf::new();
            pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
            let mut copies = 0usize;
            while off < total && copies < 32 {
                let len = (total - off).min(zero_chunk);
                Self::emit_copy(&mut pb, self.va_src, base_va + off as u64, len as u32);
                off += len;
                copies += 1;
            }
            if off >= total {
                pinned[self.dst].fill(0, PAGE, 0xa5)?;
                pinned[self.dst].sync()?;
                Self::emit_copy(&mut pb, base_va, self.va_dst, PAGE as u32);
            }
            self.submit_and_wait(tx, rm, pinned, &mut pb)?;
        }
        pinned[self.dst].sync()?;
        let mut back = [0u8; PAGE];
        pinned[self.dst].read(0, &mut back)?;
        if back.iter().any(|&b| b != 0) {
            return Err(NvError::FirmwareBad("GB202 Falcon context VRAM zero readback mismatch"));
        }
        Ok(())
    }

    pub(super) fn upload_bytes<T: NvTransport>(
        &mut self,
        tx: &T,
        rm: &mut Objects<'_, '_, T>,
        pinned: &[DmaBuf<'_, T>],
        dst_va: u64,
        data: &[u8],
    ) -> Result<(), NvError> {
        let cap = pinned[self.src].len();
        let mut off = 0usize;
        while off < data.len() {
            let chunk = (data.len() - off).min(cap);
            pinned[self.src].write(0, &data[off..off + chunk])?;
            pinned[self.src].sync_range(0, chunk)?;
            let mut pb = PushBuf::new();
            pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
            Self::emit_copy(&mut pb, self.va_src, dst_va + off as u64, chunk as u32);
            self.submit_and_wait(tx, rm, pinned, &mut pb)?;
            off += chunk;
        }
        Ok(())
    }

    pub(super) fn read_bytes<T: NvTransport>(
        &mut self,
        tx: &T,
        rm: &mut Objects<'_, '_, T>,
        pinned: &[DmaBuf<'_, T>],
        src_va: u64,
        dst: &mut [u8],
    ) -> Result<(), NvError> {
        let cap = pinned[self.dst].len();
        let mut off = 0usize;
        while off < dst.len() {
            let chunk = (dst.len() - off).min(cap);
            let mut pb = PushBuf::new();
            pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
            Self::emit_copy(&mut pb, src_va + off as u64, self.va_dst, chunk as u32);
            self.submit_and_wait(tx, rm, pinned, &mut pb)?;
            pinned[self.dst].sync_range(0, chunk)?;
            pinned[self.dst].read(0, &mut dst[off..off + chunk])?;
            off += chunk;
        }
        Ok(())
    }

    fn upload_nv12_bl<T: NvTransport>(
        &mut self,
        tx: &T,
        rm: &mut Objects<'_, '_, T>,
        pinned: &[DmaBuf<'_, T>],
        plan: &Gb202NvencMemoryPlan,
        linear: &[u8],
        y_block_size: u32,
        uv_block_size: u32,
        verify_first_page: bool,
    ) -> Result<(), NvError> {
        let y_bytes = (WIDTH * HEIGHT) as usize;
        let expected = y_bytes + y_bytes / 2;
        if linear.len() != expected || linear.len() > CE_SRC_BYTES {
            return Err(NvError::InvalidArg("GB202 M3 linear NV12 exceeds CE staging buffer"));
        }
        pinned[self.src].write(0, linear)?;
        pinned[self.src].sync_range(0, linear.len())?;

        let pitch = plan.surface.pitch() as u32;
        let uv_off = plan.surface.uv_offset() as u64;
        let mut pb = PushBuf::new();
        pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
        ce::ce_copy_pitch_to_bl(&mut pb, BlockLinearCopy {
            pitch_va: self.va_src, pitch_stride: WIDTH, bl_va: VA_VRAM_BASE + OFF_INPUT,
            bl_pitch: pitch, bl_height_aligned: HEIGHT, bl_block_size: y_block_size,
            width_bytes: WIDTH, height_lines: HEIGHT, origin_y: 0,
        });
        ce::ce_copy_pitch_to_bl(&mut pb, BlockLinearCopy {
            pitch_va: self.va_src + y_bytes as u64, pitch_stride: WIDTH,
            bl_va: VA_VRAM_BASE + OFF_INPUT + uv_off, bl_pitch: pitch,
            bl_height_aligned: HEIGHT / 2, bl_block_size: uv_block_size,
            width_bytes: WIDTH, height_lines: HEIGHT / 2, origin_y: 0,
        });
        if verify_first_page {
            pinned[self.dst].fill(0, PAGE, 0x5a)?;
            pinned[self.dst].sync()?;
            ce::ce_copy_bl_to_pitch(&mut pb, BlockLinearCopy {
                pitch_va: self.va_dst, pitch_stride: WIDTH, bl_va: VA_VRAM_BASE + OFF_INPUT,
                bl_pitch: pitch, bl_height_aligned: HEIGHT, bl_block_size: y_block_size,
                width_bytes: WIDTH, height_lines: (PAGE / WIDTH as usize) as u32, origin_y: 0,
            });
        }
        self.submit_and_wait(tx, rm, pinned, &mut pb)?;

        if verify_first_page {
            pinned[self.dst].sync()?;
            let mut back = [0u8; PAGE];
            pinned[self.dst].read(0, &mut back)?;
            if back != linear[..PAGE] {
                return Err(NvError::FirmwareBad("GB202 M3 NV12 block-linear upload readback mismatch"));
            }
        }
        Ok(())
    }

    fn zero_wide_working_set<T: NvTransport>(
        &mut self,
        tx: &T,
        rm: &mut Objects<'_, '_, T>,
        pinned: &[DmaBuf<'_, T>],
        plan: &Gb202NvencMemoryPlan,
    ) -> Result<(), NvError> {
        pinned[self.src].fill(0, WIDE_CE_SRC_BYTES, 0)?;
        pinned[self.src].sync_range(0, WIDE_CE_SRC_BYTES)?;
        pinned[self.dst].fill(0, PAGE, 0xa5)?;
        pinned[self.dst].sync()?;

        let uv_off = plan.surface.uv_offset() as u64;
        let mut pb = PushBuf::new();
        pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
        for dpb_va in [VA_W_VRAM_BASE + OFF_W_DPB0, VA_W_VRAM_BASE + OFF_W_DPB1] {
            for origin_y in (0..WIDE_HEIGHT).step_by(WIDE_BAND_ROWS as usize) {
                ce::ce_copy_pitch_to_bl(&mut pb, BlockLinearCopy {
                    pitch_va: self.va_src, pitch_stride: WIDE_PITCH, bl_va: dpb_va,
                    bl_pitch: WIDE_PITCH, bl_height_aligned: WIDE_HEIGHT,
                    bl_block_size: CAB5_BLOCK_2GOBS_BL8, width_bytes: WIDE_PITCH,
                    height_lines: WIDE_BAND_ROWS, origin_y,
                });
            }
            for origin_y in (0..WIDE_HEIGHT / 2).step_by(WIDE_BAND_ROWS as usize) {
                ce::ce_copy_pitch_to_bl(&mut pb, BlockLinearCopy {
                    pitch_va: self.va_src, pitch_stride: WIDE_PITCH, bl_va: dpb_va + uv_off,
                    bl_pitch: WIDE_PITCH, bl_height_aligned: WIDE_HEIGHT / 2,
                    bl_block_size: CAB5_BLOCK_2GOBS_BL16, width_bytes: WIDE_PITCH,
                    height_lines: WIDE_BAND_ROWS, origin_y,
                });
            }
        }
        for (base_va, total) in [
            (VA_W_VRAM_BASE + OFF_W_SCRATCH, plan.buffers.scratch.bytes),
            (VA_W_VRAM_BASE + OFF_W_ME0, plan.buffers.me_aux[0].bytes),
            (VA_W_VRAM_BASE + OFF_W_ME1, plan.buffers.me_aux[1].bytes),
            (VA_W_VRAM_BASE + OFF_W_COLOC, plan.buffers.coloc.bytes),
        ] {
            let mut off = 0usize;
            while off < total {
                let len = (total - off).min(WIDE_CE_SRC_BYTES);
                Self::emit_copy(&mut pb, self.va_src, base_va + off as u64, len as u32);
                off += len;
            }
        }
        ce::ce_copy_bl_to_pitch(&mut pb, BlockLinearCopy {
            pitch_va: self.va_dst, pitch_stride: WIDE_PITCH, bl_va: VA_W_VRAM_BASE + OFF_W_DPB0,
            bl_pitch: WIDE_PITCH, bl_height_aligned: WIDE_HEIGHT,
            bl_block_size: CAB5_BLOCK_2GOBS_BL8, width_bytes: WIDE_PITCH,
            height_lines: 1, origin_y: WIDE_BAND_ROWS,
        });
        self.submit_and_wait(tx, rm, pinned, &mut pb)?;

        pinned[self.dst].sync_range(0, WIDE_PITCH as usize)?;
        let mut back = vec![0u8; WIDE_PITCH as usize];
        pinned[self.dst].read(0, &mut back)?;
        if back.iter().any(|&b| b != 0) {
            return Err(NvError::FirmwareBad("GB202 wide VRAM zero readback mismatch"));
        }
        Ok(())
    }

    fn upload_wide_nv12_bl<T: NvTransport>(
        &mut self,
        tx: &T,
        rm: &mut Objects<'_, '_, T>,
        pinned: &[DmaBuf<'_, T>],
        plan: &Gb202NvencMemoryPlan,
        frame_idx: u32,
        band_scratch: &mut [u8],
        verify_bands: bool,
    ) -> Result<(), NvError> {
        let pitch = WIDE_PITCH as usize;
        let band_bytes = WIDE_BAND_ROWS as usize * pitch;
        if band_scratch.len() < band_bytes {
            return Err(NvError::InvalidArg("wide NV12 band scratch buffer too small"));
        }
        let uv_off = plan.surface.uv_offset() as u64;
        let input_va = VA_W_VRAM_BASE + OFF_W_INPUT;

        // Upload 6 Y bands (240 rows each) with BL_8 into KIND=0x6 VRAM.
        for origin_y in (0..WIDE_HEIGHT).step_by(WIDE_BAND_ROWS as usize) {
            for dy in 0..WIDE_BAND_ROWS as usize {
                let off = dy * pitch;
                fill_wide_y_row(frame_idx, origin_y as usize + dy, &mut band_scratch[off..off + pitch]);
            }
            pinned[self.src].write(0, &band_scratch[..band_bytes])?;
            pinned[self.src].sync_range(0, band_bytes)?;
            let mut pb = PushBuf::new();
            pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
            ce::ce_copy_pitch_to_bl(&mut pb, BlockLinearCopy {
                pitch_va: self.va_src, pitch_stride: WIDE_PITCH, bl_va: input_va,
                bl_pitch: WIDE_PITCH, bl_height_aligned: WIDE_HEIGHT,
                bl_block_size: CAB5_BLOCK_2GOBS_BL8, width_bytes: WIDE_PITCH,
                height_lines: WIDE_BAND_ROWS, origin_y,
            });
            let check = verify_bands && (origin_y == 0 || origin_y == WIDE_BAND_ROWS);
            if check {
                pinned[self.dst].fill(0, pitch, 0x5a)?;
                pinned[self.dst].sync_range(0, pitch)?;
                ce::ce_copy_bl_to_pitch(&mut pb, BlockLinearCopy {
                    pitch_va: self.va_dst, pitch_stride: WIDE_PITCH, bl_va: input_va,
                    bl_pitch: WIDE_PITCH, bl_height_aligned: WIDE_HEIGHT,
                    bl_block_size: CAB5_BLOCK_2GOBS_BL8, width_bytes: WIDE_PITCH,
                    height_lines: 1, origin_y,
                });
            }
            self.submit_and_wait(tx, rm, pinned, &mut pb)?;
            if check {
                pinned[self.dst].sync_range(0, pitch)?;
                let mut back = vec![0u8; pitch];
                pinned[self.dst].read(0, &mut back)?;
                if back != band_scratch[..pitch] {
                    return Err(NvError::FirmwareBad("GB202 wide Y band block-linear readback mismatch"));
                }
            }
        }

        // Upload 3 UV bands (240 rows each) with BL_16 into KIND=0x6 VRAM.
        for origin_y in (0..WIDE_HEIGHT / 2).step_by(WIDE_BAND_ROWS as usize) {
            for dy in 0..WIDE_BAND_ROWS as usize {
                let off = dy * pitch;
                fill_wide_uv_row(frame_idx, origin_y as usize + dy, &mut band_scratch[off..off + pitch]);
            }
            pinned[self.src].write(0, &band_scratch[..band_bytes])?;
            pinned[self.src].sync_range(0, band_bytes)?;
            let mut pb = PushBuf::new();
            pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
            ce::ce_copy_pitch_to_bl(&mut pb, BlockLinearCopy {
                pitch_va: self.va_src, pitch_stride: WIDE_PITCH, bl_va: input_va + uv_off,
                bl_pitch: WIDE_PITCH, bl_height_aligned: WIDE_HEIGHT / 2,
                bl_block_size: CAB5_BLOCK_2GOBS_BL16, width_bytes: WIDE_PITCH,
                height_lines: WIDE_BAND_ROWS, origin_y,
            });
            let check = verify_bands && (origin_y == 0 || origin_y == WIDE_BAND_ROWS);
            if check {
                pinned[self.dst].fill(0, pitch, 0xa5)?;
                pinned[self.dst].sync_range(0, pitch)?;
                ce::ce_copy_bl_to_pitch(&mut pb, BlockLinearCopy {
                    pitch_va: self.va_dst, pitch_stride: WIDE_PITCH, bl_va: input_va + uv_off,
                    bl_pitch: WIDE_PITCH, bl_height_aligned: WIDE_HEIGHT / 2,
                    bl_block_size: CAB5_BLOCK_2GOBS_BL16, width_bytes: WIDE_PITCH,
                    height_lines: 1, origin_y,
                });
            }
            self.submit_and_wait(tx, rm, pinned, &mut pb)?;
            if check {
                pinned[self.dst].sync_range(0, pitch)?;
                let mut back = vec![0u8; pitch];
                pinned[self.dst].read(0, &mut back)?;
                if back != band_scratch[..pitch] {
                    return Err(NvError::FirmwareBad("GB202 wide UV band block-linear readback mismatch"));
                }
            }
        }
        Ok(())
    }
}

pub(super) struct NvencChannel {
    pub(super) ring: usize,
    pub(super) push: usize,
    pub(super) userd: usize,
    pub(super) setup: usize,
    pub(super) status: usize,
    pub(super) rc: usize,
    pub(super) zero_aux: usize,
    pub(super) bitstream: Vec<usize>,
    pub(super) bitstream_cap: usize,
    pub(super) last_bs_dirty: usize,
    pub(super) sem: usize,
    pub(super) va_push: u64,
    pub(super) va_sem: u64,
    pub(super) token: u32,
    pub(super) gp_put: u32,
}

impl NvencChannel {
    fn zero_bitstream<T: NvTransport>(&self, pinned: &[DmaBuf<'_, T>], bytes: usize) -> Result<(), NvError> {
        let mut rem = bytes.min(self.bitstream_cap);
        for &idx in &self.bitstream {
            if rem == 0 { break; }
            let n = rem.min(pinned[idx].len());
            pinned[idx].fill(0, n, 0)?;
            pinned[idx].sync_range(0, n)?;
            rem -= n;
        }
        Ok(())
    }

    fn read_bitstream<T: NvTransport>(&self, pinned: &[DmaBuf<'_, T>], bytes: usize) -> Result<Vec<u8>, NvError> {
        let total = bytes.min(self.bitstream_cap);
        let mut out = vec![0u8; total];
        let mut off = 0usize;
        for &idx in &self.bitstream {
            if off >= total { break; }
            let n = (total - off).min(pinned[idx].len());
            pinned[idx].sync_range(0, n)?;
            pinned[idx].read(0, &mut out[off..off + n])?;
            off += n;
        }
        Ok(out)
    }

    fn submit_host_step<T: NvTransport>(
        &mut self,
        tx: &T,
        rm: &mut Objects<'_, '_, T>,
        pinned: &[DmaBuf<'_, T>],
        pb: &mut PushBuf,
        fence_val: u64,
        wfi: bool,
        step_name: &str,
        log: Option<fn(&str)>,
    ) -> Result<(), NvError> {
        pb.sem_release(self.va_sem + NV_HOST_SEM_OFFSET as u64, fence_val, wfi);
        let bytes = pb.bytes();
        let entry = nvenc_gb202::channel_segment(GpuPtr(self.va_push), pb.words.len() as u32)?;

        let push = &pinned[self.push];
        let ring = &pinned[self.ring];
        let userd = &pinned[self.userd];
        let sem = &pinned[self.sem];

        push.write(0, &bytes)?;
        push.sync_range(0, bytes.len())?;

        let slot = (self.gp_put % GPFIFO_ENTRIES) as usize;
        ring.write_u64(slot * 8, entry)?;
        ring.sync_range(slot * 8, 8)?;

        if let Some(log) = log {
            log(&format!(
                "[nv-enc] submitting {step_name} words={} entry={entry:#018x} gp_put={}",
                pb.words.len(),
                (self.gp_put + 1) % GPFIFO_ENTRIES
            ));
        }

        let t0 = tx.monotonic_ns();
        fence(Ordering::SeqCst);
        rm.set_pending(true);
        self.gp_put = (self.gp_put + 1) % GPFIFO_ENTRIES;
        userd.write_u32(USERD_GP_PUT, self.gp_put)?;
        userd.sync_range(USERD_GP_PUT, 4)?;
        fence(Ordering::SeqCst);
        let _flush = userd.read_u32(0)?;
        tx.bar0_write32(USERMODE_BASE + NV_USERMODE_NOTIFY_CHANNEL_PENDING, self.token);

        let deadline = t0.saturating_add(TIMEOUT_NS);
        loop {
            rm.check_channel_events()?;
            sem.sync_range(NV_HOST_SEM_OFFSET, 8)?;
            let got = sem.read_u64(NV_HOST_SEM_OFFSET)?;
            if got == fence_val {
                rm.set_pending(false);
                rm.check_channel_events()?;
                let us = tx.monotonic_ns().saturating_sub(t0) / 1_000;
                if let Some(log) = log {
                    log(&format!("[nv-enc] {step_name} ok sem64={got:#018x} gp_put={} ({us} us)", self.gp_put));
                }
                return Ok(());
            }
            if tx.monotonic_ns() >= deadline {
                let _ = userd.sync_range(USERD_GP_GET, 8);
                let g = userd.read_u32(USERD_GP_GET).unwrap_or(u32::MAX);
                let p = userd.read_u32(USERD_GP_PUT).unwrap_or(u32::MAX);
                if let Some(log) = log {
                    log(&format!(
                        "[nv-enc] {step_name} timeout USERD GPGet={g:#x} GPPut={p:#x} sem64={got:#018x} entry={entry:#018x}"
                    ));
                }
                let _ = rm.check_channel_events();
                return Err(NvError::GspTimeout("GB202 M3 NVENC channel_init"));
            }
            tx.delay_us(100);
        }
    }

    pub(super) fn submit_init<T: NvTransport>(
        &mut self,
        tx: &T,
        rm: &mut Objects<'_, '_, T>,
        pinned: &[DmaBuf<'_, T>],
        log: Option<fn(&str)>,
    ) -> Result<(), NvError> {
        let sem = &pinned[self.sem];
        sem.write_u64(NV_HOST_SEM_OFFSET, 0)?;
        sem.sync_range(NV_HOST_SEM_OFFSET, 8)?;

        // Step A: pure host semaphore release (proves NVENC0 0xca6f PBDMA + doorbell without engine methods).
        let mut pb_a = PushBuf::new();
        self.submit_host_step(tx, rm, pinned, &mut pb_a, NV_INIT_FENCE_BASE + 1, false, "init_stepA_host_sem", log)?;

        // Step B: SET_OBJECT(subch=4, 0xcfb7) + host WFI release.
        let mut pb_b = PushBuf::new();
        pb_b.set_object(4, NV_CFB7_VIDEO_ENCODER);
        self.submit_host_step(tx, rm, pinned, &mut pb_b, NV_INIT_FENCE_BASE + 2, true, "init_stepB_set_object", log)?;

        // Step C: 0xcfb7 channel init method 0x204 = 1_600_000 + host WFI release.
        let mut pb_c = PushBuf::new();
        pb_c.inc(4, 0x204, &[1_600_000]);
        self.submit_host_step(tx, rm, pinned, &mut pb_c, NV_INIT_FENCE_BASE + 3, true, "init_stepC_mthd204", log)?;
        Ok(())
    }

    pub(super) fn submit_frame<T: NvTransport>(
        &mut self,
        tx: &T,
        rm: &mut Objects<'_, '_, T>,
        pinned: &[DmaBuf<'_, T>],
        session: &mut Gb202NvencSession,
        kind: FrameKind,
        label: &str,
        log: Option<fn(&str)>,
    ) -> Result<(Vec<u8>, u64, CompletionStatus), NvError> {
        let mut setup_bytes = vec![0u8; SETUP_BYTES];
        let prepared = session.prepare_frame(kind, QP, &mut setup_bytes)?;
        let pb_bytes = prepared.pushbuffer.bytes();
        if pb_bytes.len() > PAGE {
            return Err(NvError::InvalidArg("GB202 M3 NVENC pushbuffer exceeds 4 KiB"));
        }

        let setup = &pinned[self.setup];
        let status = &pinned[self.status];
        let push = &pinned[self.push];
        let ring = &pinned[self.ring];
        let userd = &pinned[self.userd];
        let sem = &pinned[self.sem];

        setup.write(0, &setup_bytes)?;
        setup.sync()?;
        status.fill(0, STATUS_BYTES, 0)?;
        status.sync()?;
        if self.last_bs_dirty > 0 {
            self.zero_bitstream(pinned, self.last_bs_dirty)?;
        }
        push.write(0, &pb_bytes)?;
        push.sync_range(0, pb_bytes.len())?;

        let slot = (self.gp_put % GPFIFO_ENTRIES) as usize;
        let entry = nvenc_gb202::channel_segment(GpuPtr(self.va_push), prepared.pushbuffer.words.len() as u32)?;
        ring.write_u64(slot * 8, entry)?;
        ring.sync_range(slot * 8, 8)?;

        let t0 = tx.monotonic_ns();
        fence(Ordering::SeqCst);
        rm.set_pending(true);
        self.gp_put = (self.gp_put + 1) % GPFIFO_ENTRIES;
        userd.write_u32(USERD_GP_PUT, self.gp_put)?;
        userd.sync_range(USERD_GP_PUT, 4)?;
        fence(Ordering::SeqCst);
        let _flush = userd.read_u32(0)?;
        tx.bar0_write32(USERMODE_BASE + NV_USERMODE_NOTIFY_CHANNEL_PENDING, self.token);

        let deadline = t0.saturating_add(TIMEOUT_NS);
        let encode_us = loop {
            rm.check_channel_events()?;
            sem.sync_range(0, 4)?;
            let val = sem.read_u32(0)?;
            if session.observe_release(val)? {
                rm.set_pending(false);
                rm.check_channel_events()?;
                break tx.monotonic_ns().saturating_sub(t0) / 1_000;
            }
            if tx.monotonic_ns() >= deadline {
                let _ = userd.sync_range(USERD_GP_GET, 8);
                let g = userd.read_u32(USERD_GP_GET).unwrap_or(u32::MAX);
                let p = userd.read_u32(USERD_GP_PUT).unwrap_or(u32::MAX);
                if let Some(log) = log {
                    log(&format!(
                        "[nv-enc] pic={} ({label}) timeout sem32={val:#x} want={:#x} USERD GPGet={g:#x} GPPut={p:#x}",
                        prepared.picture.index, prepared.release_payload
                    ));
                }
                let _ = rm.check_channel_events();
                return Err(NvError::GspTimeout("GB202 M3 NVENC frame completion"));
            }
            tx.delay_us(50);
        };

        status.sync_range(0, STATUS_RECORD_BYTES)?;
        let mut status_raw = [0u8; STATUS_RECORD_BYTES];
        status.read(0, &mut status_raw)?;

        let mut words = [0u32; 32];
        for (i, w) in words.iter_mut().enumerate() {
            *w = le32(&status_raw, i * 4);
        }
        let raw_bytes = words[9] as usize;
        if let Some(log) = log {
            let preview_len = raw_bytes.clamp(16, 32).min(self.bitstream_cap);
            let preview = self.read_bitstream(pinned, preview_len).unwrap_or_default();
            log(&format!(
                "[nv-enc] pic={:02} ({label:3}) {encode_us:5} us st0718 idx={} st1={:#x} tot_bits={} pay_bits={} pic_w={:#010x} qp_w={:#010x} rc={:#x} off={} bytes={} mbs={:#010x} bs_head={:02x?}",
                prepared.picture.index,
                words[0], words[1], words[2], words[3], words[4], words[5],
                words[7], words[8], words[9], words[10], &preview[..preview.len().min(16)]
            ));
        }
        let parsed = CompletionStatus::parse(&status_raw, self.bitstream_cap)?;
        let bs_raw = self.read_bitstream(pinned, parsed.bytes)?;
        self.last_bs_dirty = parsed.bytes.next_multiple_of(PAGE);
        let packet = session.finish_frame(&status_raw, &bs_raw)?;
        if let Some(log) = log {
            log(&format!(
                "[nv-enc] pic={:02} ({label:3}) verified: avg_qp={} err_stat={} mbs={} slice={}B pkt={}B crc32={:#010x}",
                parsed.index, parsed.avg_qp, parsed.error_status, parsed.macroblocks,
                parsed.bytes, packet.len(), crc32(&packet)
            ));
        }
        Ok((packet, encode_us, parsed))
    }
}

fn parse_classlist(reply: &[u8]) -> Result<Vec<u32>, NvError> {
    if reply.len() != CLASSLIST_BYTES {
        return Err(NvError::FirmwareBad("invalid GB202 GET_CLASSLIST_V2 reply size"));
    }
    let count = le32(reply, 0) as usize;
    if count > CLASSLIST_SLOTS {
        return Err(NvError::FirmwareBad("invalid GB202 GET_CLASSLIST_V2 count"));
    }
    Ok((0..count).map(|i| le32(reply, 4 + i * 4)).collect())
}

fn reset_backing<T: NvTransport>(
    pinned: &[DmaBuf<'_, T>],
    inst: usize,
    userd: usize,
    methods: usize,
) -> Result<(), NvError> {
    for idx in [inst, userd, methods] {
        pinned[idx].fill(0, pinned[idx].len(), 0)?;
        pinned[idx].sync()?;
    }
    Ok(())
}

pub(super) fn activate_nvenc_channel<T: NvTransport>(
    rm: &mut Objects<'_, '_, T>,
    pinned: &[DmaBuf<'_, T>],
    inst: usize,
    userd: usize,
    methods: usize,
    backing: ChannelMemory,
    ring_va: u64,
    nvenc: NvencEngine,
    ctx_gpu_va: u64,
    ctx_bytes: u32,
    log: Option<fn(&str)>,
) -> Result<u32, NvError> {
    let engine_type = nvenc.engine_type();
    let direct = ChannelParent::Device { device: DEVICE, vaspace: VASPACE };

    let mut chosen_chid = FIRST_HW_CHID;
    let alloc_direct = |rm: &mut Objects<'_, '_, T>, chid: u32| -> Result<(), NvError> {
        let reply = rm.alloc(DEVICE, NV_CHANNEL, Allocation::ChannelPinned {
            memory: backing,
            ring_va,
            parent: direct,
            engine_type,
            hw_chid: chid,
            admin: false,
        })?;
        if reply.len() != 368 {
            return Err(NvError::FirmwareBad("GB202 invalid V570 NVENC channel reply"));
        }
        if let Some(log) = log {
            log(&format!(
                "[nv-enc] nv_channel direct ok cid={} hw_chid={chid} engine={engine_type:#x}",
                le32(&reply, 0x84)
            ));
        }
        Ok(())
    };

    match alloc_direct(rm, FIRST_HW_CHID) {
        Ok(()) => {}
        Err(NvError::GspRpc { function: NV_VGPU_MSG_FUNCTION_GSP_RM_ALLOC, status }) if status != NV_OK => {
            if let Some(log) = log {
                log(&format!("[nv-enc] direct hw_chid=1 rejected ({status:#x}), retrying hw_chid=2"));
            }
            reset_backing(pinned, inst, userd, methods)?;
            chosen_chid = FIRST_HW_CHID + 1;
            alloc_direct(rm, chosen_chid)?;
        }
        Err(e) => return Err(e),
    }

    // Exact R570.144 Falcon engine setup order (gb202-nvenc r5 + gb202-gsp r20):
    // 0xca6f -> 0xa06f0104 BIND -> 0xa06f0103 SCHEDULE [1, 0] ->
    // 0x2080012b PROMOTE_CTX (560 B, entryCount=0) -> 0xcfb7 (12 B params).
    rm.bind_channel(NV_CHANNEL, engine_type)?;
    rm.schedule(NV_CHANNEL)?;
    rm.promote_ctx(SUBDEVICE, engine_type, chosen_chid, NV_CHANNEL, ctx_gpu_va, u64::from(ctx_bytes))?;
    let instance = nvenc.instance();
    rm.alloc(NV_CHANNEL, NV_OBJ, Allocation::Nvenc { instance, send_params: true })?;
    if let Some(log) = log {
        log(&format!("[nv-enc] 0xcfb7 alloc ok instance={instance} params=12B"));
    }
    Ok(chosen_chid)
}

pub(crate) fn resolve_nvenc_falcon(
    nvencs: &[(NvencEngine, u32, [u32; 16])],
    falcons: &[ConstructedFalconInfo],
) -> Result<(ConstructedFalconInfo, &'static str), NvError> {
    let first = nvencs.first().ok_or(NvError::FirmwareBad("missing NVENC engine"))?;
    // 1. Primary spec match (gb202-gsp r21): engineData[0] == constructedFalconsTable[i].engDesc.
    if let Some(&f) = falcons.iter().find(|f| f.eng_desc == first.2[0]) {
        return Ok((f, "engineData[0]->eng_desc"));
    }
    // Helper: require every discovered NVENC instance to match a distinct Falcon
    // entry sharing the same non-zero ctx_buffer_size.
    let match_all = |keys: Vec<u32>, by_reg: bool| -> Option<ConstructedFalconInfo> {
        if keys.is_empty() || keys.iter().any(|&k| k == 0 || (by_reg && k < 0x1000)) {
            return None;
        }
        for i in 0..keys.len() {
            if keys[i + 1..].contains(&keys[i]) {
                return None;
            }
        }
        let mut matched = Vec::with_capacity(keys.len());
        for k in keys {
            let f = falcons.iter().copied().find(|f| {
                (if by_reg { f.register_base } else { f.eng_desc }) == k && f.ctx_buffer_size > 0
            })?;
            matched.push(f);
        }
        let sz = matched[0].ctx_buffer_size;
        if matched.iter().all(|f| f.ctx_buffer_size == sz) {
            Some(matched[0])
        } else {
            None
        }
    };
    // 2. Match engineData[k] against eng_desc across all discovered NVENC instances.
    for k in 0..16 {
        if matches!(k, 3 | 11 | 14) { continue; }
        let keys: Vec<u32> = nvencs.iter().map(|(_, _, d)| d[k]).collect();
        if let Some(f) = match_all(keys, false) {
            return Ok((f, "engineData[k]->eng_desc"));
        }
    }
    // 3. Match NV2080_ENGINE_TYPE against eng_desc across all discovered NVENC instances.
    let nv2080_keys: Vec<u32> = nvencs.iter().map(|(nv, _, _)| nv.engine_type()).collect();
    if let Some(f) = match_all(nv2080_keys, false) {
        return Ok((f, "nv2080_engine_type->eng_desc"));
    }
    // 4. Match engineData[k] (>= 0x1000) against register_base across all discovered NVENC instances.
    for k in 0..16 {
        if matches!(k, 3 | 11 | 14) { continue; }
        let keys: Vec<u32> = nvencs.iter().map(|(_, _, d)| d[k]).collect();
        if let Some(f) = match_all(keys, true) {
            return Ok((f, "engineData[k]->register_base"));
        }
    }
    Err(NvError::FirmwareBad("R570 constructed falcon table omits NVENC"))
}

pub(super) fn run<'a, T: NvTransport>(
    tx: &'a T,
    state: &mut R570Boot<'a, T>,
    info: &R570StaticInfo,
    log: Option<fn(&str)>,
) -> Result<(), NvError> {
    let R570Boot { rpc, logs, pinned, m2_tables, .. } = state;
    let plan = Gb202NvencMemoryPlan::new(WIDTH, HEIGHT)?;
    let maps = build_nvenc_mappings(&plan);

    Objects::with_client(rpc, CLIENT, |rm| {
        rm.alloc_root()?;
        rm.alloc(CLIENT, DEVICE, Allocation::Device {
            id: 0,
            client_share: 0,
            target_client: 0,
            target_device: 0,
            flags: 0,
            va_size: 0,
            va_start_internal: 0,
            va_limit_internal: 0,
            va_mode: 0,
        })?;
        rm.alloc(DEVICE, SUBDEVICE, Allocation::Subdevice)?;

        // 1. Diagnostic 0x00800292 class list check (non-fatal if CPU-RM-only) and live NVENC discovery.
        let mut class_req = [0u8; CLASSLIST_BYTES];
        class_req[..4].copy_from_slice(&(CLASSLIST_SLOTS as u32).to_le_bytes());
        match rm.control(DEVICE, NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2, &class_req) {
            Ok(cl_reply) => {
                let classes = parse_classlist(&cl_reply)?;
                if !classes.contains(&NV_CFB7_VIDEO_ENCODER) {
                    return Err(NvError::FirmwareBad("GB202 class list omits 0xcfb7 NVENC"));
                }
                if let Some(log) = log {
                    log(&format!(
                        "[nv-enc] classlist count={} has_cfb7=true has_a0bc={}",
                        classes.len(),
                        classes.contains(&0xa0bc)
                    ));
                }
            }
            Err(err) => {
                if let Some(log) = log {
                    log(&format!("[nv-enc] classlist 0x00800292 skipped ({err})"));
                }
            }
        }

        let nvencs = rm.nvenc_engines(SUBDEVICE)?;
        let (nvenc, nv_runlist_id, _) = nvencs[0];
        let falcons = rm.constructed_falcons(SUBDEVICE)?;
        let (falcon, match_how) = resolve_nvenc_falcon(&nvencs, &falcons)?;
        let ctx_bytes = falcon.ctx_buffer_size;
        if ctx_bytes == 0 || ctx_bytes > MAX_FALCON_CTX_BYTES {
            return Err(NvError::FirmwareBad("GB202 invalid NVENC Falcon context buffer size"));
        }
        let ctx_mapped_bytes = (ctx_bytes as usize).next_multiple_of(PAGE);
        let total_vram_bytes = OFF_CTX + ctx_mapped_bytes as u64;
        let vram_base = vram_nvenc_base(info, total_vram_bytes)?;
        let vram_ctx_phys = vram_base + OFF_CTX;
        if let Some(log) = log {
            log(&format!(
                "[nv-enc] selected NVENC count={} engine_type={:#x} inst={} rl={nv_runlist_id:#06x} falcon_match={match_how} eng_desc={:#010x} ctx_bytes={ctx_bytes:#x} (mapped={ctx_mapped_bytes:#x}) vram_base={vram_base:#010x} ctx_vram={vram_ctx_phys:#010x}",
                nvencs.len(),
                nvenc.engine_type(),
                nvenc.instance(),
                falcon.eng_desc
            ));
        }

        // 2. Allocate all DMA buffers and static multi-window NV_MMU_VER3 page tables up front.
        let method_bytes = rm.fault_method_buffer_size(SUBDEVICE)?;
        let method_cap = method_buffer_capacity(method_bytes)?;

        let ctx_windows = ctx_mapped_bytes.div_ceil(1 << 21);
        let mut tables = PageTables::new_windows(tx, VA_BASE, 2 + ctx_windows)?;
        let ce_src = DmaBuf::new(tx, CE_SRC_BYTES, 0)?;
        let ce_dst = DmaBuf::new(tx, PAGE, 0)?;
        let ce_sem = DmaBuf::new(tx, PAGE, 0)?;
        let ce_ring = DmaBuf::new(tx, PAGE, 0)?;
        let ce_push = DmaBuf::new(tx, PAGE, 0)?;
        let ce_userd = DmaBuf::new(tx, PAGE, 0)?;
        let ce_inst = DmaBuf::new(tx, PAGE, 0)?;
        let ce_mthd = DmaBuf::new(tx, method_cap, 0)?;

        let nv_ring = DmaBuf::new(tx, PAGE, 0)?;
        let nv_push = DmaBuf::new(tx, PAGE, 0)?;
        let nv_userd = DmaBuf::new(tx, PAGE, 0)?;
        let nv_inst = DmaBuf::new(tx, PAGE, 0)?;
        let nv_mthd = DmaBuf::new(tx, method_cap, 0)?;

        let nv_setup = DmaBuf::new(tx, SETUP_BYTES, 0)?;
        let nv_status = DmaBuf::new(tx, STATUS_BYTES, 0)?;
        let nv_rc = DmaBuf::new(tx, RC_BYTES, 0)?;
        let nv_zero_aux = DmaBuf::new(tx, plan.buffers.zero_aux.bytes, 0)?;
        let nv_bitstream = DmaBuf::new(tx, plan.buffers.bitstream.bytes, 0)?;
        let nv_sem = DmaBuf::new(tx, PAGE, 0)?;

        let new_bufs = [
            &ce_src, &ce_dst, &ce_sem, &ce_ring, &ce_push, &ce_userd, &ce_inst, &ce_mthd,
            &nv_ring, &nv_push, &nv_userd, &nv_inst, &nv_mthd,
            &nv_setup, &nv_status, &nv_rc, &nv_zero_aux, &nv_bitstream, &nv_sem,
        ];
        validate_dma(
            &tx.pci_desc(),
            pinned
                .iter()
                .chain(logs.iter())
                .chain(tables.buffers())
                .chain([rm.shared_dma()?])
                .chain(new_bufs),
        )?;
        for buf in new_bufs {
            buf.fill(0, buf.len(), 0)?;
            buf.sync()?;
        }

        // Map Window 0 (Coherent SYSMEM, uncached GPU L2)
        for (va, phys, len) in [
            (VA_CE_SRC, ce_src.dma(), CE_SRC_BYTES),
            (VA_CE_DST, ce_dst.dma(), PAGE),
            (VA_CE_SEM, ce_sem.dma(), PAGE),
            (VA_CE_RING, ce_ring.dma(), PAGE),
            (VA_CE_PUSH, ce_push.dma(), PAGE),
            (VA_CE_USERD, ce_userd.dma(), PAGE),
            (VA_NV_RING, nv_ring.dma(), PAGE),
            (VA_NV_PUSH, nv_push.dma(), PAGE),
            (VA_NV_USERD, nv_userd.dma(), PAGE),
            (VA_NV_SETUP, nv_setup.dma(), SETUP_BYTES),
            (VA_NV_STATUS, nv_status.dma(), STATUS_BYTES),
            (VA_NV_RC, nv_rc.dma(), RC_BYTES),
            (VA_NV_ZERO_AUX, nv_zero_aux.dma(), plan.buffers.zero_aux.bytes),
            (VA_NV_BITSTREAM, nv_bitstream.dma(), plan.buffers.bitstream.bytes),
            (VA_NV_SEM, nv_sem.dma(), PAGE),
        ] {
            tables.map(va, phys, len, Aperture::Coherent)?;
        }

        // Map Window 1 (GDDR7 VRAM working set inside FB[1]):
        // Uncompressed block-linear NV12 input and DPB recon surfaces require PTE KIND = 0x6
        // (NV_MMU_PTE_KIND_GENERIC_MEMORY, vram_phys | 0x681); scratch/coloc/ME aux are linear.
        for (off, len, ap) in [
            (OFF_INPUT, plan.buffers.input.bytes, Aperture::VramBlockLinear),
            (OFF_DPB0, plan.buffers.dpb[0].bytes, Aperture::VramBlockLinear),
            (OFF_DPB1, plan.buffers.dpb[1].bytes, Aperture::VramBlockLinear),
            (OFF_SCRATCH, plan.buffers.scratch.bytes, Aperture::Vram),
            (OFF_COLOC, plan.buffers.coloc.bytes, Aperture::Vram),
            (OFF_ME_AUX0, plan.buffers.me_aux[0].bytes, Aperture::Vram),
            (OFF_ME_AUX1, plan.buffers.me_aux[1].bytes, Aperture::Vram),
        ] {
            tables.map(VA_VRAM_BASE + off, vram_base + off, len, ap)?;
        }
        // Map Window 2+ (GDDR7 VRAM Falcon engine context buffer inside FB[1])
        tables.map(VA_NV_CTX, vram_ctx_phys, ctx_mapped_bytes, Aperture::Vram)?;
        tables.sync()?;
        let pgd = tables.root_dma();

        let ce_backing = ChannelMemory {
            instance: ce_inst.dma(),
            userd: ce_userd.dma(),
            methods: ce_mthd.dma(),
            method_bytes,
        };
        let nv_backing = ChannelMemory {
            instance: nv_inst.dma(),
            userd: nv_userd.dma(),
            methods: nv_mthd.dma(),
            method_bytes,
        };
        let reg_pages = [
            (MEM_CE_RING, ce_ring.dma()),
            (MEM_CE_PUSH, ce_push.dma()),
            (MEM_CE_USERD, ce_userd.dma()),
            (MEM_NV_RING, nv_ring.dma()),
            (MEM_NV_PUSH, nv_push.dma()),
            (MEM_NV_USERD, nv_userd.dma()),
        ];

        let base_idx = pinned.len();
        pinned.extend([
            ce_src, ce_dst, ce_sem, ce_ring, ce_push, ce_userd, ce_inst, ce_mthd,
            nv_ring, nv_push, nv_userd, nv_inst, nv_mthd,
            nv_setup, nv_status, nv_rc, nv_zero_aux, nv_bitstream, nv_sem,
        ]);
        *m2_tables = Some(tables);

        let idx_ce_src = base_idx;
        let idx_ce_dst = base_idx + 1;
        let idx_ce_sem = base_idx + 2;
        let idx_ce_ring = base_idx + 3;
        let idx_ce_push = base_idx + 4;
        let idx_ce_userd = base_idx + 5;
        let idx_nv_ring = base_idx + 8;
        let idx_nv_push = base_idx + 9;
        let idx_nv_userd = base_idx + 10;
        let idx_nv_inst = base_idx + 11;
        let idx_nv_mthd = base_idx + 12;
        let idx_nv_setup = base_idx + 13;
        let idx_nv_status = base_idx + 14;
        let idx_nv_rc = base_idx + 15;
        let idx_nv_zero_aux = base_idx + 16;
        let idx_nv_bitstream = base_idx + 17;
        let idx_nv_sem = base_idx + 18;

        // 3. Bind GMMU v3 page directory and flush TLB.
        rm.bind_vaspace(DEVICE, VASPACE, pgd, (VA_BASE, VA_SIZE))?;
        flush_tlb(tx, pgd, log)?;
        for (handle, phys) in reg_pages {
            rm.register_memory(DEVICE, handle, MemoryList::System, phys, PAGE)?;
        }
        rm.alloc(SUBDEVICE, USERMODE, Allocation::Usermode)?;

        // 4. Bring up async CE (0xcab5) and zero NVENC VRAM working set.
        let ce_engine = rm.copy_engine(SUBDEVICE)?;
        let ce_runlist_id = rm.runlist_id(SUBDEVICE, ce_engine)?;
        let direct = ChannelParent::Device { device: DEVICE, vaspace: VASPACE };
        let ce_reply = rm.alloc(DEVICE, CE_CHANNEL, Allocation::Channel {
            memory: ce_backing,
            ring_va: VA_CE_RING,
            parent: direct,
            engine_type: ce_engine,
            admin: false,
        })?;
        if ce_reply.len() != 368 {
            return Err(NvError::FirmwareBad("GB202 invalid V570 CE channel reply"));
        }
        rm.bind_channel(CE_CHANNEL, ce_engine)?;
        rm.schedule(CE_CHANNEL)?;
        rm.alloc(CE_CHANNEL, CE_OBJ, Allocation::CopyEngine { engine_type: ce_engine })?;
        let ce_token = work_submit_token(ce_runlist_id, FIRST_HW_CHID);
        let mut ce = CeChannel {
            src: idx_ce_src,
            dst: idx_ce_dst,
            sem: idx_ce_sem,
            ring: idx_ce_ring,
            push: idx_ce_push,
            userd: idx_ce_userd,
            va_src: VA_CE_SRC,
            va_dst: VA_CE_DST,
            va_sem: VA_CE_SEM,
            va_push: VA_CE_PUSH,
            token: ce_token,
            gp_put: 0,
            fence_seq: 0,
        };
        ce.zero_vram_working_set(tx, rm, pinned, &plan, CAB5_BLOCK_2GOBS_BL8, CAB5_BLOCK_2GOBS_BL16)?;
        ce.zero_vram_region(tx, rm, pinned, VA_NV_CTX, ctx_mapped_bytes)?;
        if let Some(log) = log {
            log(&format!(
                "[nv-enc] ce ready engine={ce_engine:#x} rl={ce_runlist_id:#06x} token={ce_token:#010x}; NVENC KIND=0x6 VRAM + Falcon ctx ({ctx_mapped_bytes:#x}B) zeroed"
            ));
        }

        // 5. Bring up NVENC0 channel (0xca6f) + Falcon context promotion (0x2080012b) + encoder (0xcfb7), without 0xa0bc.
        let nv_hw_chid = activate_nvenc_channel(
            rm, pinned, idx_nv_inst, idx_nv_userd, idx_nv_mthd, nv_backing, VA_NV_RING, nvenc, VA_NV_CTX, ctx_bytes, log,
        )?;
        let nv_token = work_submit_token(nv_runlist_id, nv_hw_chid);
        if let Some(log) = log {
            log(&format!(
                "[nv-enc] nvenc ready engine={:#x} inst={} rl={nv_runlist_id:#06x} hw_chid={nv_hw_chid} token={nv_token:#010x}",
                nvenc.engine_type(),
                nvenc.instance()
            ));
        }

        let mut nv = NvencChannel {
            ring: idx_nv_ring,
            push: idx_nv_push,
            userd: idx_nv_userd,
            setup: idx_nv_setup,
            status: idx_nv_status,
            rc: idx_nv_rc,
            zero_aux: idx_nv_zero_aux,
            bitstream: vec![idx_nv_bitstream],
            bitstream_cap: plan.buffers.bitstream.bytes,
            last_bs_dirty: 0,
            sem: idx_nv_sem,
            va_push: VA_NV_PUSH,
            va_sem: VA_NV_SEM,
            token: nv_token,
            gp_put: 0,
        };

        // 6. Execute 0xcfb7 channel_init + host WFI semaphore proof.
        nv.submit_init(tx, rm, pinned, log)?;

        // 7. Initialize persistent RC state, create session, upload pitch NV12 through 0xcab5
        // (PTE KIND = 0x6, Y = BL_8 0x0001_1010, UV = BL_16 0x0002_1010), and encode Frame 0 (IDR) + Frame 1 (P).
        let mut rc_init = vec![0u8; RC_BYTES];
        nvenc_gb202::initialize_rc(&mut rc_init)?;
        pinned[nv.rc].write(0, &rc_init)?;
        pinned[nv.rc].sync()?;
        pinned[nv.zero_aux].fill(0, pinned[nv.zero_aux].len(), 0)?;
        pinned[nv.zero_aux].sync()?;
        pinned[nv.sem].write_u32(0, 0)?;
        pinned[nv.sem].sync_range(0, 4)?;

        let mut session = Gb202NvencSession::new(WIDTH, HEIGHT, FPS, maps)?;
        let mut stream = Vec::new();
        for (frame_idx, kind, label) in [(0u32, FrameKind::Idr, "IDR"), (1u32, FrameKind::P, "P")] {
            let linear = synthetic_nv12_frame(frame_idx);
            ce.upload_nv12_bl(
                tx, rm, pinned, &plan, &linear,
                CAB5_BLOCK_2GOBS_BL8, CAB5_BLOCK_2GOBS_BL16, frame_idx == 0,
            )?;
            if let Some(log) = log {
                log(&format!(
                    "[nv-enc] BL8/BL16 uploaded NV12 pic={frame_idx} ({label}) bytes={} crc32={:#010x}",
                    linear.len(),
                    crc32(&linear)
                ));
            }
            let (packet, _, _) = nv.submit_frame(tx, rm, pinned, &mut session, kind, label, log)?;
            stream.extend_from_slice(&packet);
        }
        if let Some(log) = log {
            log(&format!(
                "[nv-enc] BL8/BL16 stream complete: 2 frames (IDR+P) total={}B crc32={:#010x}",
                stream.len(),
                crc32(&stream)
            ));
            if stream.len() <= MAX_B64_DUMP_BYTES {
                let b64 = encode_base64(&stream);
                for chunk in b64.as_bytes().chunks(120) {
                    if let Ok(line) = core::str::from_utf8(chunk) {
                        log(&format!("[nv-enc-h264] {line}"));
                    }
                }
                log("[nv-enc-h264] END");
            }
        }
        Ok(())
    })
}

/// Milestone 4A: 3440x1440@60 Level 5.2 multi-frame (1 IDR + 11 P-frames) 0xcfb7 proof
/// using banded 0xcab5 DST_ORIGIN_Y / SRC_ORIGIN_Y (BL_8 Y + BL_16 UV) into PTE KIND = 0x6 VRAM.
pub(super) fn run_wide<'a, T: NvTransport>(
    tx: &'a T,
    state: &mut R570Boot<'a, T>,
    info: &R570StaticInfo,
    log: Option<fn(&str)>,
) -> Result<(), NvError> {
    let R570Boot { rpc, logs, pinned, m2_tables, .. } = state;
    let plan = Gb202NvencMemoryPlan::new(WIDE_WIDTH, WIDE_HEIGHT)?;
    let maps = build_wide_mappings(&plan);

    Objects::with_client(rpc, CLIENT, |rm| {
        rm.alloc_root()?;
        rm.alloc(CLIENT, DEVICE, Allocation::Device {
            id: 0, client_share: 0, target_client: 0, target_device: 0, flags: 0,
            va_size: 0, va_start_internal: 0, va_limit_internal: 0, va_mode: 0,
        })?;
        rm.alloc(DEVICE, SUBDEVICE, Allocation::Subdevice)?;

        let nvencs = rm.nvenc_engines(SUBDEVICE)?;
        let (nvenc, nv_runlist_id, _) = nvencs[0];
        let falcons = rm.constructed_falcons(SUBDEVICE)?;
        let (falcon, match_how) = resolve_nvenc_falcon(&nvencs, &falcons)?;
        let ctx_bytes = falcon.ctx_buffer_size;
        if ctx_bytes == 0 || ctx_bytes > MAX_FALCON_CTX_BYTES {
            return Err(NvError::FirmwareBad("GB202 invalid NVENC Falcon context buffer size"));
        }
        let ctx_mapped_bytes = (ctx_bytes as usize).next_multiple_of(PAGE);
        let total_vram_bytes = OFF_W_CTX + ctx_mapped_bytes as u64;
        let vram_base = vram_nvenc_base(info, total_vram_bytes)?;
        if let Some(log) = log {
            log(&format!(
                "[nv-enc] wide 3440x1440@60 selected NVENC engine={:#x} inst={} rl={nv_runlist_id:#06x} match={match_how} ctx={ctx_bytes:#x} vram_base={vram_base:#010x} total_vram={total_vram_bytes:#x}",
                nvenc.engine_type(), nvenc.instance()
            ));
        }

        let method_bytes = rm.fault_method_buffer_size(SUBDEVICE)?;
        let method_cap = method_buffer_capacity(method_bytes)?;

        let ctx_windows = ctx_mapped_bytes.div_ceil(1 << 21);
        let mut tables = PageTables::new_windows(tx, VA_BASE, WIDE_BASE_WINDOWS + ctx_windows)?;

        let ce_src = DmaBuf::new(tx, WIDE_CE_SRC_BYTES, 0)?;
        let ce_dst = DmaBuf::new(tx, PAGE, 0)?;
        let ce_sem = DmaBuf::new(tx, PAGE, 0)?;
        let ce_ring = DmaBuf::new(tx, PAGE, 0)?;
        let ce_push = DmaBuf::new(tx, PAGE, 0)?;
        let ce_userd = DmaBuf::new(tx, PAGE, 0)?;
        let ce_inst = DmaBuf::new(tx, PAGE, 0)?;
        let ce_mthd = DmaBuf::new(tx, method_cap, 0)?;

        let nv_ring = DmaBuf::new(tx, PAGE, 0)?;
        let nv_push = DmaBuf::new(tx, PAGE, 0)?;
        let nv_userd = DmaBuf::new(tx, PAGE, 0)?;
        let nv_inst = DmaBuf::new(tx, PAGE, 0)?;
        let nv_mthd = DmaBuf::new(tx, method_cap, 0)?;

        let nv_setup = DmaBuf::new(tx, SETUP_BYTES, 0)?;
        let nv_status = DmaBuf::new(tx, STATUS_BYTES, 0)?;
        let nv_rc = DmaBuf::new(tx, RC_BYTES, 0)?;
        let nv_zero_aux = DmaBuf::new(tx, plan.buffers.zero_aux.bytes, 0)?;
        let nv_sem = DmaBuf::new(tx, PAGE, 0)?;
        let bs0 = DmaBuf::new(tx, WIDE_BS_CHUNK_BYTES, 0)?;
        let bs1 = DmaBuf::new(tx, WIDE_BS_CHUNK_BYTES, 0)?;
        let bs2 = DmaBuf::new(tx, WIDE_BS_CHUNK_BYTES, 0)?;
        let bs3 = DmaBuf::new(tx, WIDE_BS_CHUNK_BYTES, 0)?;

        let new_bufs = [
            &ce_src, &ce_dst, &ce_sem, &ce_ring, &ce_push, &ce_userd, &ce_inst, &ce_mthd,
            &nv_ring, &nv_push, &nv_userd, &nv_inst, &nv_mthd,
            &nv_setup, &nv_status, &nv_rc, &nv_zero_aux, &nv_sem,
            &bs0, &bs1, &bs2, &bs3,
        ];
        validate_dma(
            &tx.pci_desc(),
            pinned.iter().chain(logs.iter()).chain(tables.buffers()).chain([rm.shared_dma()?]).chain(new_bufs),
        )?;
        for buf in new_bufs {
            buf.fill(0, buf.len(), 0)?;
            buf.sync()?;
        }

        // Map Window 0 (control + 1 MiB CE staging) and Windows 1..=4 (8 MiB contiguous bitstream).
        for (va, phys, len) in [
            (VA_W_CE_SRC, ce_src.dma(), WIDE_CE_SRC_BYTES),
            (VA_W_CE_DST, ce_dst.dma(), PAGE),
            (VA_W_CE_SEM, ce_sem.dma(), PAGE),
            (VA_W_CE_RING, ce_ring.dma(), PAGE),
            (VA_W_CE_PUSH, ce_push.dma(), PAGE),
            (VA_W_CE_USERD, ce_userd.dma(), PAGE),
            (VA_W_NV_RING, nv_ring.dma(), PAGE),
            (VA_W_NV_PUSH, nv_push.dma(), PAGE),
            (VA_W_NV_USERD, nv_userd.dma(), PAGE),
            (VA_W_NV_SETUP, nv_setup.dma(), SETUP_BYTES),
            (VA_W_NV_STATUS, nv_status.dma(), STATUS_BYTES),
            (VA_W_NV_RC, nv_rc.dma(), RC_BYTES),
            (VA_W_NV_ZERO_AUX, nv_zero_aux.dma(), plan.buffers.zero_aux.bytes),
            (VA_W_NV_SEM, nv_sem.dma(), PAGE),
            (VA_W_NV_BITSTREAM, bs0.dma(), WIDE_BS_CHUNK_BYTES),
            (VA_W_NV_BITSTREAM + WIDE_BS_CHUNK_BYTES as u64, bs1.dma(), WIDE_BS_CHUNK_BYTES),
            (VA_W_NV_BITSTREAM + 2 * WIDE_BS_CHUNK_BYTES as u64, bs2.dma(), WIDE_BS_CHUNK_BYTES),
            (VA_W_NV_BITSTREAM + 3 * WIDE_BS_CHUNK_BYTES as u64, bs3.dma(), WIDE_BS_CHUNK_BYTES),
        ] {
            tables.map(va, phys, len, Aperture::Coherent)?;
        }

        // Map GDDR7 VRAM working set (KIND = 0x6 for input/DPB, KIND = 0x0 for scratch/coloc/ME/ctx).
        for (off, len, ap) in [
            (OFF_W_INPUT, plan.buffers.input.bytes, Aperture::VramBlockLinear),
            (OFF_W_DPB0, plan.buffers.dpb[0].bytes, Aperture::VramBlockLinear),
            (OFF_W_DPB1, plan.buffers.dpb[1].bytes, Aperture::VramBlockLinear),
            (OFF_W_SCRATCH, plan.buffers.scratch.bytes, Aperture::Vram),
            (OFF_W_ME0, plan.buffers.me_aux[0].bytes, Aperture::Vram),
            (OFF_W_ME1, plan.buffers.me_aux[1].bytes, Aperture::Vram),
            (OFF_W_COLOC, plan.buffers.coloc.bytes, Aperture::Vram),
            (OFF_W_CTX, ctx_mapped_bytes, Aperture::Vram),
        ] {
            tables.map(VA_W_VRAM_BASE + off, vram_base + off, len, ap)?;
        }
        tables.sync()?;
        let pgd = tables.root_dma();

        let ce_backing = ChannelMemory { instance: ce_inst.dma(), userd: ce_userd.dma(), methods: ce_mthd.dma(), method_bytes };
        let nv_backing = ChannelMemory { instance: nv_inst.dma(), userd: nv_userd.dma(), methods: nv_mthd.dma(), method_bytes };
        let reg_pages = [
            (MEM_CE_RING, ce_ring.dma()), (MEM_CE_PUSH, ce_push.dma()), (MEM_CE_USERD, ce_userd.dma()),
            (MEM_NV_RING, nv_ring.dma()), (MEM_NV_PUSH, nv_push.dma()), (MEM_NV_USERD, nv_userd.dma()),
        ];

        let base_idx = pinned.len();
        pinned.extend([
            ce_src, ce_dst, ce_sem, ce_ring, ce_push, ce_userd, ce_inst, ce_mthd,
            nv_ring, nv_push, nv_userd, nv_inst, nv_mthd,
            nv_setup, nv_status, nv_rc, nv_zero_aux, nv_sem,
            bs0, bs1, bs2, bs3,
        ]);
        *m2_tables = Some(tables);

        rm.bind_vaspace(DEVICE, VASPACE, pgd, (VA_BASE, VA_SIZE))?;
        flush_tlb(tx, pgd, log)?;
        for (handle, phys) in reg_pages {
            rm.register_memory(DEVICE, handle, MemoryList::System, phys, PAGE)?;
        }
        rm.alloc(SUBDEVICE, USERMODE, Allocation::Usermode)?;

        let ce_engine = rm.copy_engine(SUBDEVICE)?;
        let ce_runlist_id = rm.runlist_id(SUBDEVICE, ce_engine)?;
        let direct = ChannelParent::Device { device: DEVICE, vaspace: VASPACE };
        let ce_reply = rm.alloc(DEVICE, CE_CHANNEL, Allocation::Channel {
            memory: ce_backing, ring_va: VA_W_CE_RING, parent: direct, engine_type: ce_engine, admin: false,
        })?;
        if ce_reply.len() != 368 {
            return Err(NvError::FirmwareBad("GB202 invalid V570 CE channel reply"));
        }
        rm.bind_channel(CE_CHANNEL, ce_engine)?;
        rm.schedule(CE_CHANNEL)?;
        rm.alloc(CE_CHANNEL, CE_OBJ, Allocation::CopyEngine { engine_type: ce_engine })?;
        let ce_token = work_submit_token(ce_runlist_id, FIRST_HW_CHID);
        let mut ce = CeChannel {
            src: base_idx, dst: base_idx + 1, sem: base_idx + 2,
            ring: base_idx + 3, push: base_idx + 4, userd: base_idx + 5,
            va_src: VA_W_CE_SRC, va_dst: VA_W_CE_DST, va_sem: VA_W_CE_SEM, va_push: VA_W_CE_PUSH,
            token: ce_token, gp_put: 0, fence_seq: 0,
        };
        ce.zero_wide_working_set(tx, rm, pinned, &plan)?;
        ce.zero_vram_region(tx, rm, pinned, VA_W_NV_CTX, ctx_mapped_bytes)?;
        if let Some(log) = log {
            log(&format!(
                "[nv-enc] wide CE ready engine={ce_engine:#x} rl={ce_runlist_id:#06x} token={ce_token:#010x}; 40 MiB KIND=0x6 VRAM + Falcon ctx zeroed"
            ));
        }

        let nv_hw_chid = activate_nvenc_channel(
            rm, pinned, base_idx + 11, base_idx + 10, base_idx + 12,
            nv_backing, VA_W_NV_RING, nvenc, VA_W_NV_CTX, ctx_bytes, log,
        )?;
        let nv_token = work_submit_token(nv_runlist_id, nv_hw_chid);
        let mut nv = NvencChannel {
            ring: base_idx + 8, push: base_idx + 9, userd: base_idx + 10,
            setup: base_idx + 13, status: base_idx + 14, rc: base_idx + 15,
            zero_aux: base_idx + 16,
            bitstream: vec![base_idx + 18, base_idx + 19, base_idx + 20, base_idx + 21],
            bitstream_cap: plan.buffers.bitstream.bytes,
            last_bs_dirty: 0,
            sem: base_idx + 17,
            va_push: VA_W_NV_PUSH,
            va_sem: VA_W_NV_SEM,
            token: nv_token,
            gp_put: 0,
        };
        nv.submit_init(tx, rm, pinned, log)?;

        let mut rc_init = vec![0u8; RC_BYTES];
        nvenc_gb202::initialize_rc(&mut rc_init)?;
        pinned[nv.rc].write(0, &rc_init)?;
        pinned[nv.rc].sync()?;
        pinned[nv.zero_aux].fill(0, pinned[nv.zero_aux].len(), 0)?;
        pinned[nv.zero_aux].sync()?;
        pinned[nv.sem].write_u32(0, 0)?;
        pinned[nv.sem].sync_range(0, 4)?;

        let mut session = Gb202NvencSession::new(WIDE_WIDTH, WIDE_HEIGHT, WIDE_FPS, maps)?;
        let mut band_scratch = vec![0u8; WIDE_BAND_ROWS as usize * WIDE_PITCH as usize];
        let mut stream = Vec::new();
        let mut dump_end = 0usize;
        let mut dump_frames = 0u32;
        let mut sum_us = 0u64;
        let mut p_sum_us = 0u64;
        let mut p_min_us = u64::MAX;
        let mut p_max_us = 0u64;
        let mut idr_us = 0u64;

        for frame_idx in 0..WIDE_FRAMES {
            let (kind, label) = if frame_idx == 0 { (FrameKind::Idr, "IDR") } else { (FrameKind::P, "P") };
            ce.upload_wide_nv12_bl(tx, rm, pinned, &plan, frame_idx, &mut band_scratch, frame_idx == 0)?;
            let (packet, encode_us, _parsed) = nv.submit_frame(tx, rm, pinned, &mut session, kind, label, log)?;
            sum_us += encode_us;
            if frame_idx == 0 {
                idr_us = encode_us;
            } else {
                p_sum_us += encode_us;
                p_min_us = p_min_us.min(encode_us);
                p_max_us = p_max_us.max(encode_us);
            }
            stream.extend_from_slice(&packet);
            if stream.len() <= MAX_B64_DUMP_BYTES && dump_frames == frame_idx {
                dump_end = stream.len();
                dump_frames = frame_idx + 1;
            }
        }
        let p_count = u64::from(WIDE_FRAMES - 1);
        let p_avg_us = p_sum_us / p_count.max(1);
        let max_fps = 1_000_000u64.checked_div(p_avg_us.max(1)).unwrap_or(0);
        if let Some(log) = log {
            log(&format!(
                "[nv-enc] wide 3440x1440@60 Level 5.2 complete: frames={WIDE_FRAMES} total={}B crc32={:#010x} idr={idr_us}us p_min/avg/max={p_min_us}/{p_avg_us}/{p_max_us}us sum={sum_us}us implied_p_fps={max_fps} dump={dump_frames}frames/{dump_end}B",
                stream.len(), crc32(&stream)
            ));
            if dump_end > 0 {
                let b64 = encode_base64(&stream[..dump_end]);
                for chunk in b64.as_bytes().chunks(120) {
                    if let Ok(line) = core::str::from_utf8(chunk) {
                        log(&format!("[nv-enc-wide] {line}"));
                    }
                }
                log("[nv-enc-wide] END");
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m3_memory_plan_and_mappings_validate_disjoint_in_two_windows() {
        let plan = Gb202NvencMemoryPlan::new(WIDTH, HEIGHT).unwrap();
        let maps = build_nvenc_mappings(&plan);
        let session = Gb202NvencSession::new(WIDTH, HEIGHT, FPS, maps).unwrap();
        assert_eq!(session.plan().surface.bytes(), 0x18000);
        assert_eq!(session.plan().surface.uv_offset(), 0x10000);
        assert_eq!(VA_VRAM_BASE + VRAM_USED_BYTES, 0x004f_0000);
        assert!(VA_VRAM_BASE + VRAM_USED_BYTES <= VA_NV_CTX);
        assert_eq!(VA_NV_CTX, 0x0060_0000);
        assert!(VA_NV_SEM + PAGE as u64 <= VA_VRAM_BASE);
    }

    #[test]
    fn m3_vram_region_respects_fb1_and_gop_boundary() {
        let mut info = R570StaticInfo {
            reply_len: 2416,
            anchor_f: 1224,
            fb_length: 32_607 << 20,
            gpu_name: "GB202".into(),
            bar1_pde_base: 0x7e7996000,
            bar2_pde_base: 0x7e7ba2000,
            non_wpr_heap_offset: 0x7e7c00000,
            frts_offset: 0x7f4200000,
            fb_regions: vec![
                crate::R570FbRegion {
                    base: 0,
                    limit: 0x1ffff,
                    reserved: 0x20000,
                    performance: 0,
                    support_compressed: false,
                    support_iso: false,
                    b_protected: false,
                },
                crate::R570FbRegion {
                    base: 0x20000,
                    limit: 0x7e192ffff,
                    reserved: 0,
                    performance: 0,
                    support_compressed: true,
                    support_iso: true,
                    b_protected: false,
                },
            ],
        };
        assert_eq!(vram_nvenc_base(&info, VRAM_WORKING_BYTES + 0x1_0000), Ok(0x0400_0000));
        info.fb_regions[1].limit = 0x0410_fffe;
        assert!(vram_nvenc_base(&info, VRAM_WORKING_BYTES + 0x1_0000).is_err());
        info.fb_regions[1].limit = 0x0410_ffff;
        assert_eq!(vram_nvenc_base(&info, VRAM_WORKING_BYTES + 0x1_0000), Ok(0x0400_0000));
    }

    #[test]
    fn m3_synthetic_nv12_frames_are_distinct_and_pack_cleanly() {
        let layout = crate::nvenc_gb202::Nv12Layout::new(WIDTH, HEIGHT).unwrap();
        let f0 = synthetic_nv12_frame(0);
        let f1 = synthetic_nv12_frame(1);
        assert_eq!(f0.len(), 256 * 384);
        assert_eq!(f1.len(), 256 * 384);
        assert_ne!(f0, f1);
        assert_eq!(f0[0], 16);
        assert!(f0[20] >= 140 && f0[20] <= 220);
        assert!(f0[140] >= 100 && f0[140] <= 180);
        assert!(f0[140 * 256 + 20] >= 20 && f0[140 * 256 + 20] <= 100);
        assert!(f0[140 * 256 + 140] >= 170 && f0[140 * 256 + 140] <= 235);
        let mut p0 = vec![0u8; layout.bytes()];
        let mut p1 = vec![0u8; layout.bytes()];
        layout.pack(&f0, 256, &mut p0).unwrap();
        layout.pack(&f1, 256, &mut p1).unwrap();
        assert_ne!(p0, p1);
    }

    #[test]
    fn wide_3440_memory_plan_and_mappings_validate_at_60hz_level52() {
        let plan = Gb202NvencMemoryPlan::new(WIDE_WIDTH, WIDE_HEIGHT).unwrap();
        let maps = build_wide_mappings(&plan);
        let session = Gb202NvencSession::new(WIDE_WIDTH, WIDE_HEIGHT, WIDE_FPS, maps).unwrap();
        assert_eq!(session.plan().surface.pitch(), WIDE_PITCH);
        assert_eq!(session.plan().surface.uv_offset(), 0x4bf000);
        assert_eq!(session.plan().surface.bytes(), 0x72c000);
        assert_eq!(plan.buffers.bitstream.bytes, 0x739000);
        assert!(plan.buffers.bitstream.bytes <= WIDE_BS_CHUNKS * WIDE_BS_CHUNK_BYTES);
        assert!(VA_W_NV_SEM + PAGE as u64 <= VA_W_NV_BITSTREAM);
        assert_eq!(VA_W_NV_BITSTREAM + (WIDE_BS_CHUNKS * WIDE_BS_CHUNK_BYTES) as u64, VA_W_VRAM_BASE);
        assert_eq!(WIDE_BASE_WINDOWS, 25);
        assert_eq!(WIDE_HEIGHT % WIDE_BAND_ROWS, 0);
        assert_eq!((WIDE_HEIGHT / 2) % WIDE_BAND_ROWS, 0);
        assert!((WIDE_BAND_ROWS * WIDE_PITCH) as usize <= WIDE_CE_SRC_BYTES);
        let mut r0 = vec![0u8; WIDE_PITCH as usize];
        let mut r1 = vec![0u8; WIDE_PITCH as usize];
        fill_wide_y_row(0, 200, &mut r0);
        fill_wide_y_row(1, 200, &mut r1);
        assert_ne!(r0, r1);
        assert!(r0[WIDE_WIDTH as usize..].iter().all(|&b| b == 0));
    }

    #[test]
    fn m3_base64_encodes_rfc4648_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(encode_base64(&[0, 0, 0, 1, 0x67]), "AAAAAWc=");
    }
}
