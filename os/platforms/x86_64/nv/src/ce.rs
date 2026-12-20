//! The copy engine (`BLACKWELL_DMA_COPY_A/B`, `0xC9B5`/`0xCAB5`, subchannel 4): pitch copies
//! between any two GPU virtual addresses (one line, or a 2D rectangle of lines with their own
//! source and destination pitches), a 32-bit memset through the remap unit, and the engine's
//! own semaphore. `NvDevice::dma_h2d`/`dma_d2h` stage through a coherent buffer.

use crate::pushbuf::{PushBuf, SUBCH_COPY};
#[cfg(test)]
use crate::pushbuf::decode_methods;
use crate::transport::DmaChunks;
use crate::{GpuPtr, NvDevice, NvError, NvTransport};

pub const NVC9B5_SET_SEMAPHORE_A: u32 = 0x0240;
pub const NVC9B5_SET_SEMAPHORE_B: u32 = 0x0244;
pub const NVC9B5_SET_SEMAPHORE_PAYLOAD: u32 = 0x0248;
pub const NVC9B5_LAUNCH_DMA: u32 = 0x0300;
pub const NVC9B5_OFFSET_IN_UPPER: u32 = 0x0400;
pub const NVC9B5_OFFSET_IN_LOWER: u32 = 0x0404;
pub const NVC9B5_OFFSET_OUT_UPPER: u32 = 0x0408;
pub const NVC9B5_OFFSET_OUT_LOWER: u32 = 0x040C;
pub const NVC9B5_PITCH_IN: u32 = 0x0410;
pub const NVC9B5_PITCH_OUT: u32 = 0x0414;
pub const NVC9B5_LINE_LENGTH_IN: u32 = 0x0418;
pub const NVC9B5_LINE_COUNT: u32 = 0x041C;
pub const NVC9B5_SET_REMAP_CONST_A: u32 = 0x0700;
pub const NVC9B5_SET_REMAP_CONST_B: u32 = 0x0704;
pub const NVC9B5_SET_REMAP_COMPONENTS: u32 = 0x0708;
// Blackwell 0xcab5 2D block-linear copy methods (gb202-gsp r21).
pub const NVCAB5_SET_DST_BLOCK_SIZE: u32 = 0x070C;
pub const NVCAB5_SET_DST_WIDTH: u32 = 0x0710;
pub const NVCAB5_SET_DST_HEIGHT: u32 = 0x0714;
pub const NVCAB5_SET_DST_DEPTH: u32 = 0x0718;
pub const NVCAB5_SET_DST_LAYER: u32 = 0x071C;
pub const NVCAB5_SET_SRC_BLOCK_SIZE: u32 = 0x0728;
pub const NVCAB5_SET_SRC_WIDTH: u32 = 0x072C;
pub const NVCAB5_SET_SRC_HEIGHT: u32 = 0x0730;
pub const NVCAB5_SET_SRC_DEPTH: u32 = 0x0734;
pub const NVCAB5_SET_SRC_LAYER: u32 = 0x0738;
pub const NVCAB5_SRC_ORIGIN_X: u32 = 0x0744;
pub const NVCAB5_SRC_ORIGIN_Y: u32 = 0x0748;
pub const NVCAB5_DST_ORIGIN_X: u32 = 0x074C;
pub const NVCAB5_DST_ORIGIN_Y: u32 = 0x0750;

/// `SET_DST/SRC_BLOCK_SIZE` words for 2-GOB (`y_log2 = 1`, 16 rows) blocks with `GOB_HEIGHT = FERMI_8 (1)`:
/// bits `17:16` select GB202 `KIND_BPP` on `PTE KIND = 0x6` surfaces (`BL_32 = 0`, `BL_8 = 1`, `BL_16 = 2`).
pub const CAB5_BLOCK_2GOBS_BL32: u32 = 0x0000_1010;
pub const CAB5_BLOCK_2GOBS_BL8: u32 = 0x0001_1010;
pub const CAB5_BLOCK_2GOBS_BL16: u32 = 0x0002_1010;

pub const LAUNCH_DMA_TRANSFER_NONE: u32 = 0;
pub const LAUNCH_DMA_TRANSFER_PIPELINED: u32 = 1;
pub const LAUNCH_DMA_TRANSFER_NON_PIPELINED: u32 = 2;
pub const LAUNCH_DMA_FLUSH: u32 = 1 << 2;
pub const LAUNCH_DMA_SEMAPHORE_RELEASE_ONE_WORD: u32 = 1 << 3;
pub const LAUNCH_DMA_SEMAPHORE_RELEASE_FOUR_WORD: u32 = 2 << 3;
pub const LAUNCH_DMA_INTERRUPT_NON_BLOCKING: u32 = 1 << 5;
pub const LAUNCH_DMA_SRC_PITCH: u32 = 1 << 7;
pub const LAUNCH_DMA_DST_PITCH: u32 = 1 << 8;
pub const LAUNCH_DMA_MULTI_LINE: u32 = 1 << 9;
pub const LAUNCH_DMA_REMAP: u32 = 1 << 10;
pub const LAUNCH_DMA_SRC_PHYSICAL: u32 = 1 << 12;
pub const LAUNCH_DMA_DST_PHYSICAL: u32 = 1 << 13;

pub const REMAP_DST_X_CONST_A: u32 = 4;
pub const REMAP_COMPONENT_SIZE_FOUR: u32 = 3 << 16;

/// The longest line one `LAUNCH_DMA` copies here; longer copies are split.
pub const CE_MAX_LINE: u32 = 1 << 30;

/// Copies `len` bytes from `src_va` to `dst_va` (one line per launch).
pub fn ce_copy(pb: &mut PushBuf, src_va: u64, dst_va: u64, len: u64) {
    let mut done = 0u64;
    while done < len {
        let n = (len - done).min(u64::from(CE_MAX_LINE));
        let (s, d) = (src_va + done, dst_va + done);
        pb.inc(SUBCH_COPY, NVC9B5_OFFSET_IN_UPPER, &[(s >> 32) as u32, s as u32, (d >> 32) as u32, d as u32]);
        pb.inc(SUBCH_COPY, NVC9B5_LINE_LENGTH_IN, &[n as u32]);
        pb.inc(SUBCH_COPY, NVC9B5_LAUNCH_DMA, &[LAUNCH_DMA_TRANSFER_NON_PIPELINED | LAUNCH_DMA_FLUSH | LAUNCH_DMA_SRC_PITCH | LAUNCH_DMA_DST_PITCH]);
        done += n;
    }
}

/// Copies a rectangle of `height_lines` lines of `width_bytes` each, line `k` from
/// `src_va + k * src_pitch` to `dst_va + k * dst_pitch`, in one multi-line launch. Bytes between
/// the lines (each pitch's padding) are not touched.
pub fn ce_copy_2d(pb: &mut PushBuf, src_va: u64, src_pitch: u32, dst_va: u64, dst_pitch: u32, width_bytes: u32, height_lines: u32) -> Result<(), NvError> {
    if width_bytes == 0 || height_lines == 0 || width_bytes > CE_MAX_LINE || src_pitch < width_bytes || dst_pitch < width_bytes {
        return Err(NvError::InvalidArg("a 2D copy of no lines, a line past the engine's limit, or a pitch under the line"));
    }
    let span = |va: u64, pitch: u32| u64::from(height_lines - 1).checked_mul(u64::from(pitch)).and_then(|o| o.checked_add(u64::from(width_bytes))).and_then(|o| va.checked_add(o));
    if span(src_va, src_pitch).is_none_or(|e| e >> 49 != 0) || span(dst_va, dst_pitch).is_none_or(|e| e >> 49 != 0) {
        return Err(NvError::InvalidArg("a 2D copy past the 49-bit GPU VA"));
    }
    pb.inc(SUBCH_COPY, NVC9B5_OFFSET_IN_UPPER, &[(src_va >> 32) as u32, src_va as u32, (dst_va >> 32) as u32, dst_va as u32]);
    pb.inc(SUBCH_COPY, NVC9B5_PITCH_IN, &[src_pitch, dst_pitch, width_bytes, height_lines]);
    pb.inc(SUBCH_COPY, NVC9B5_LAUNCH_DMA, &[LAUNCH_DMA_TRANSFER_NON_PIPELINED | LAUNCH_DMA_FLUSH | LAUNCH_DMA_SRC_PITCH | LAUNCH_DMA_DST_PITCH | LAUNCH_DMA_MULTI_LINE]);
    Ok(())
}

/// Descriptor for a 2D `0xcab5` transfer between a pitch-linear plane and a
/// `PTE KIND = 0x6` block-linear VRAM surface (`gb202-gsp` r21).
#[derive(Clone, Copy, Debug)]
pub struct BlockLinearCopy {
    pub pitch_va: u64,
    pub pitch_stride: u32,
    pub bl_va: u64,
    pub bl_pitch: u32,
    pub bl_height_aligned: u32,
    pub bl_block_size: u32,
    pub width_bytes: u32,
    pub height_lines: u32,
    pub origin_y: u32,
}

impl BlockLinearCopy {
    /// CAB5 addresses the block-linear side in byte columns and pixel rows.
    pub fn image(surface: &crate::surface::Surface3d, pitch_va: u64, pitch_stride: u32) -> Result<Self, NvError> {
        let crate::surface::SurfaceLayout::BlockLinear { gob_height_log2 } = surface.layout else {
            return Err(NvError::InvalidArg("CAB5 requires a block-linear image"));
        };
        Ok(Self {
            pitch_va, pitch_stride, bl_va: surface.ptr.0, bl_pitch: surface.pitch,
            bl_height_aligned: surface.h.next_multiple_of(crate::surface::GOB_HEIGHT << gob_height_log2),
            bl_block_size: 0x1000 | (u32::from(gob_height_log2) << 4),
            width_bytes: surface.w * surface.format.bytes_per_texel(), height_lines: surface.h, origin_y: 0,
        })
    }
}

/// Copies a 2D pitch-linear plane into a `PTE KIND = 0x6` block-linear VRAM surface (`0xcab5`).
pub fn ce_copy_pitch_to_bl(pb: &mut PushBuf, c: BlockLinearCopy) {
    ce_copy_pitch_to_bl_at(pb, c, 0)
}

/// Like `ce_copy_pitch_to_bl`, starting at byte column `x` on the tiled side.
pub fn ce_copy_pitch_to_bl_at(pb: &mut PushBuf, c: BlockLinearCopy, x: u32) {
    pb.inc(SUBCH_COPY, NVC9B5_OFFSET_IN_UPPER, &[
        (c.pitch_va >> 32) as u32, c.pitch_va as u32,
        (c.bl_va >> 32) as u32, c.bl_va as u32,
    ]);
    pb.inc(SUBCH_COPY, NVC9B5_PITCH_IN, &[c.pitch_stride, c.bl_pitch, c.width_bytes, c.height_lines]);
    pb.inc(SUBCH_COPY, NVCAB5_SET_DST_BLOCK_SIZE, &[c.bl_block_size, c.bl_pitch, c.bl_height_aligned, 1, 0]);
    pb.inc(SUBCH_COPY, NVCAB5_DST_ORIGIN_X, &[x, c.origin_y]);
    pb.inc(SUBCH_COPY, NVC9B5_LAUNCH_DMA, &[
        LAUNCH_DMA_TRANSFER_NON_PIPELINED | LAUNCH_DMA_FLUSH | LAUNCH_DMA_SRC_PITCH | LAUNCH_DMA_MULTI_LINE,
    ]);
}

/// Copies a 2D `PTE KIND = 0x6` block-linear VRAM surface back into a pitch-linear buffer (`0xcab5`).
pub fn ce_copy_bl_to_pitch(pb: &mut PushBuf, c: BlockLinearCopy) {
    pb.inc(SUBCH_COPY, NVC9B5_OFFSET_IN_UPPER, &[
        (c.bl_va >> 32) as u32, c.bl_va as u32,
        (c.pitch_va >> 32) as u32, c.pitch_va as u32,
    ]);
    pb.inc(SUBCH_COPY, NVC9B5_PITCH_IN, &[c.bl_pitch, c.pitch_stride, c.width_bytes, c.height_lines]);
    pb.inc(SUBCH_COPY, NVCAB5_SET_SRC_BLOCK_SIZE, &[c.bl_block_size, c.bl_pitch, c.bl_height_aligned, 1, 0]);
    pb.inc(SUBCH_COPY, NVCAB5_SRC_ORIGIN_X, &[0, c.origin_y]);
    pb.inc(SUBCH_COPY, NVC9B5_LAUNCH_DMA, &[
        LAUNCH_DMA_TRANSFER_NON_PIPELINED | LAUNCH_DMA_FLUSH | LAUNCH_DMA_DST_PITCH | LAUNCH_DMA_MULTI_LINE,
    ]);
}

/// Fills `count` 32-bit words at `dst_va` with `value`.
pub fn ce_memset32(pb: &mut PushBuf, dst_va: u64, value: u32, count: u32) {
    pb.inc(SUBCH_COPY, NVC9B5_SET_REMAP_CONST_A, &[value]);
    pb.inc(SUBCH_COPY, NVC9B5_SET_REMAP_COMPONENTS, &[REMAP_DST_X_CONST_A | REMAP_COMPONENT_SIZE_FOUR]);
    pb.inc(SUBCH_COPY, NVC9B5_OFFSET_OUT_UPPER, &[(dst_va >> 32) as u32, dst_va as u32]);
    pb.inc(SUBCH_COPY, NVC9B5_LINE_LENGTH_IN, &[count]);
    pb.inc(SUBCH_COPY, NVC9B5_LAUNCH_DMA, &[LAUNCH_DMA_TRANSFER_NON_PIPELINED | LAUNCH_DMA_FLUSH | LAUNCH_DMA_SRC_PITCH | LAUNCH_DMA_DST_PITCH | LAUNCH_DMA_REMAP]);
}

/// The engine writes the 32-bit `payload` to `va` once its earlier copies are done.
pub fn ce_semaphore_release(pb: &mut PushBuf, va: u64, payload: u32) {
    pb.inc(SUBCH_COPY, NVC9B5_SET_SEMAPHORE_A, &[(va >> 32) as u32, va as u32, payload]);
    pb.inc(SUBCH_COPY, NVC9B5_LAUNCH_DMA, &[LAUNCH_DMA_FLUSH | LAUNCH_DMA_SEMAPHORE_RELEASE_ONE_WORD]);
}

/// The two upload slots share one GPU VA range regardless of its physical layout.
pub(crate) struct Staging<'a, T: NvTransport> {
    pub(crate) va: u64,
    pub(crate) buf: DmaChunks<'a, T>,
}

impl<'a, T: NvTransport> Staging<'a, T> {
    /// Both boot paths own the unpublished page tables until all chunks map.
    pub(crate) fn new(
        tx: &'a T, va: u64, len: usize, mut map: impl FnMut(u64, u64, usize) -> Result<(), NvError>,
    ) -> Result<Self, NvError> {
        let buf = DmaChunks::staging(tx, len)?;
        for (off, chunk) in buf.segments() {
            map(va + off, chunk.dma(), chunk.len())?;
        }
        Ok(Self { va, buf })
    }
}

impl<T: NvTransport> NvDevice<'_, T> {
    fn ce_staging(&self) -> &Staging<'_, T> {
        match &self.backend {
            crate::DeviceBackend::Gb202(rt) => &rt.ce_staging,
            crate::DeviceBackend::Mock(m) => &m.staging,
        }
    }

    /// Stages a host slice through two coherent slots and returns the last channel-zero
    /// fence. Keep the destination live until that fence completes. A later upload can
    /// reuse each slot as soon as its own copy completes, including after a timeout.
    /// On error, any copies already submitted remain ordered through `last_fence()`.
    pub fn upload_vram_pipelined(&mut self, dst: GpuPtr, src: &[u8]) -> Result<u64, NvError> {
        if src.is_empty() {
            return Ok(self.last_fence());
        }
        if dst.0.checked_add(src.len() as u64).is_none_or(|end| end > 1 << crate::mmu::GMMU_VA_BITS) {
            return Err(NvError::InvalidArg("upload outside the GPU address space"));
        }
        let staging = self.ce_staging();
        let base = staging.va;
        let capacity = staging.buf.len.min(self.cfg.staging_bytes.max(4096));
        let stride = (capacity / 2).min(CE_MAX_LINE as usize);
        let mut va = dst.0;
        for chunk in src.chunks(stride) {
            let slot = usize::from(self.staging_fences[1] < self.staging_fences[0]);
            let prior = self.staging_fences[slot];
            if prior > self.completed_fence() {
                self.wait_fence(prior, self.cfg.rpc_timeout_ms)?;
            }
            let offset = slot * stride;
            self.ce_staging().buf.write(offset, chunk)?;
            let fence = self.dma_d2d(GpuPtr(va), GpuPtr(base + offset as u64), chunk.len() as u64)?;
            self.staging_fences[slot] = fence;
            va += chunk.len() as u64;
        }
        Ok(self.last_fence())
    }

    /// Copies `src` into GPU memory and returns when the last copy has finished.
    pub fn dma_h2d(&mut self, dst_gpu: GpuPtr, src: &[u8]) -> Result<(), NvError> {
        if src.is_empty() {
            return Ok(());
        }
        let fence = self.upload_vram_pipelined(dst_gpu, src)?;
        self.wait_fence(fence, self.cfg.rpc_timeout_ms)
    }

    /// Copies GPU memory at `src_gpu` into `dst`.
    pub fn dma_d2h(&mut self, dst: &mut [u8], src_gpu: GpuPtr) -> Result<(), NvError> {
        let staging = self.ce_staging();
        let base = staging.va;
        let capacity = staging.buf.len;
        let mut va = src_gpu.0;
        if va.checked_add(dst.len() as u64).is_none_or(|end| end > 1 << crate::mmu::GMMU_VA_BITS) {
            return Err(NvError::InvalidArg("readback outside the GPU address space"));
        }
        for chunk in dst.chunks_mut(capacity.min(CE_MAX_LINE as usize)) {
            // The same CE queue orders this overwrite after all prior reads of the slots.
            let fence = self.dma_d2d(GpuPtr(base), GpuPtr(va), chunk.len() as u64)?;
            self.staging_fences = [fence; 2];
            self.wait_fence(fence, self.cfg.rpc_timeout_ms)?;
            self.ce_staging().buf.read(0, chunk)?;
            va += chunk.len() as u64;
        }
        Ok(())
    }

    /// GPU to GPU; returns the fence.
    pub fn dma_d2d(&mut self, dst_gpu: GpuPtr, src_gpu: GpuPtr, len: u64) -> Result<u64, NvError> {
        let mut pb = PushBuf::new();
        ce_copy(&mut pb, src_gpu.0, dst_gpu.0, len);
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.submit_ce_ch0(pb);
        }
        self.submit(pb)
    }

    /// A 2D strided GPU-to-GPU copy (`ce_copy_2d`); returns the fence.
    pub fn dma_copy_2d(&mut self, src: GpuPtr, src_pitch: u32, dst: GpuPtr, dst_pitch: u32, width_bytes: u32, height_lines: u32) -> Result<u64, NvError> {
        let mut pb = PushBuf::new();
        ce_copy_2d(&mut pb, src.0, src_pitch, dst.0, dst_pitch, width_bytes, height_lines)?;
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.submit_ce_ch0(pb);
        }
        self.submit(pb)
    }

    /// Fills `count` words at `dst_gpu`; returns the fence.
    pub fn memset32(&mut self, dst_gpu: GpuPtr, value: u32, count: u32) -> Result<u64, NvError> {
        let mut pb = PushBuf::new();
        ce_memset32(&mut pb, dst_gpu.0, value, count);
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend {
            return rt.submit_ce_ch0(pb);
        }
        self.submit(pb)
    }

    /// Points the compute class's local memory at `local_mem_va` (`per_sm` bytes per SM; 0 and
    /// 0 for none) and waits until the GPU took it.
    pub fn update_compute_windows(&mut self, local_mem_va: u64, per_sm: u64) -> Result<(), NvError> {
        use crate::regs::{GPU_VA_LOCAL_WINDOW, GPU_VA_SHARED_WINDOW};
        let mut pb = PushBuf::new();
        pb.setup_compute_windows(GPU_VA_SHARED_WINDOW, GPU_VA_LOCAL_WINDOW, local_mem_va, per_sm, self.info.sm_count.max(1));
        let f = self.submit(pb)?;
        self.wait_fence(f, self.cfg.rpc_timeout_ms)
    }

    /// Binds the compute and copy classes to their subchannels and sets the compute class's
    /// memory windows (once, after the channel is made).
    pub(crate) fn bind_subchannels(&mut self) -> Result<(), NvError> {
        use crate::regs::{GPU_VA_LOCAL_WINDOW, GPU_VA_SHARED_WINDOW};
        let mut pb = PushBuf::new();
        pb.set_object(crate::pushbuf::SUBCH_COMPUTE, self.info.compute_class);
        // Where the SMs' shared and local memory appear; no local-memory backing store yet.
        pb.setup_compute_windows(GPU_VA_SHARED_WINDOW, GPU_VA_LOCAL_WINDOW, 0, 0, self.info.sm_count.max(1));
        pb.set_object(SUBCH_COPY, self.info.copy_class);
        let f = self.submit(pb)?;
        self.wait_fence(f, self.cfg.rpc_timeout_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::SimNvTransport;
    use crate::NvConfig;

    #[test]
    fn pipelined_upload_orders_slot_reuse_and_copies_unaligned_tail() {
        use crate::transport::tap::TapTransport;
        use std::sync::atomic::Ordering;

        let sim = SimNvTransport::default();
        let tx = TapTransport::new(&sim, false);
        let capacity = 8192;
        let cfg = NvConfig { staging_bytes: capacity, ..NvConfig::mock() };
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, cfg).unwrap();
        let data: Vec<u8> = (0..5 * capacity + 19).map(|i| (i / 251 + i * 7) as u8).collect();
        let allocation = dev.alloc_vram((data.len() + 2) as u64, 4096).unwrap();
        let dst = GpuPtr(allocation.0 + 1);
        let before = dev.last_fence();
        let waits = dev.fence_waits();
        tx.hold_work.store(true, Ordering::Release);
        let pair = dev.upload_vram_pipelined(dst, &data[..capacity]).unwrap();
        assert_eq!(pair, before + 2);
        assert!(dev.completed_fence() < pair);
        assert_eq!(dev.fence_waits(), waits, "both slots submit while the engine is stalled");

        assert!(matches!(dev.upload_vram_pipelined(dst, &[0; 31]), Err(NvError::GspTimeout(_))));
        assert_eq!(dev.last_fence(), pair, "a busy slot cannot be overwritten");
        tx.hold_work.store(false, Ordering::Release);
        let chan = &dev.mock().unwrap().chan;
        tx.bar0_write32(chan.doorbell_offset(), chan.token);
        assert_eq!(dev.completed_fence(), pair);
        let mut first = vec![0; capacity];
        dev.dma_d2h(&mut first, dst).unwrap();
        assert_eq!(first, data[..capacity], "the timed-out write preserved both in-flight chunks");

        let before = dev.last_fence();
        let waits = dev.fence_waits();
        let fence = dev.upload_vram_pipelined(dst, &data).unwrap();
        assert_eq!(fence - before, data.len().div_ceil(capacity / 2) as u64);
        assert_eq!(dev.fence_waits(), waits, "no wait for completed slots");
        dev.wait_fence(fence, 1000).unwrap();
        let mut actual = vec![0xff; data.len() + 2];
        dev.dma_d2h(&mut actual, allocation).unwrap();
        assert_eq!(&actual[1..actual.len() - 1], &data);
        assert_eq!((actual[0], actual[actual.len() - 1]), (0, 0));
        dev.free_vram(allocation).unwrap();
        dev.shutdown().unwrap();
        assert_eq!(sim.live_dma_allocs(), 0);
    }

    #[test]
    fn ce_copy_2d_strided_blit_and_validation() {
        // The methods, exactly.
        let mut pb = PushBuf::new();
        ce_copy_2d(&mut pb, 0x80_0000_1000, 256, 0x1_0002_0000, 320, 200, 7).unwrap();
        assert_eq!(
            decode_methods(&pb.words).unwrap(),
            vec![
                (SUBCH_COPY, NVC9B5_OFFSET_IN_UPPER, 0x80),
                (SUBCH_COPY, NVC9B5_OFFSET_IN_LOWER, 0x1000),
                (SUBCH_COPY, NVC9B5_OFFSET_OUT_UPPER, 1),
                (SUBCH_COPY, NVC9B5_OFFSET_OUT_LOWER, 0x2_0000),
                (SUBCH_COPY, NVC9B5_PITCH_IN, 256),
                (SUBCH_COPY, NVC9B5_PITCH_OUT, 320),
                (SUBCH_COPY, NVC9B5_LINE_LENGTH_IN, 200),
                (SUBCH_COPY, NVC9B5_LINE_COUNT, 7),
                (SUBCH_COPY, NVC9B5_LAUNCH_DMA, LAUNCH_DMA_TRANSFER_NON_PIPELINED | LAUNCH_DMA_FLUSH | LAUNCH_DMA_SRC_PITCH | LAUNCH_DMA_DST_PITCH | LAUNCH_DMA_MULTI_LINE),
            ]
        );
        // What it refuses, before writing anything.
        for (sp, dp, w, h) in [(100u32, 256u32, 200u32, 1u32), (256, 100, 200, 1), (256, 256, 0, 1), (256, 256, 16, 0)] {
            let mut pb = PushBuf::new();
            assert!(ce_copy_2d(&mut pb, 0x1000, sp, 0x2000, dp, w, h).is_err(), "pitches {sp}/{dp}, {w}x{h}");
            assert!(pb.words.is_empty());
        }
        assert!(ce_copy_2d(&mut PushBuf::new(), (1 << 49) - 4096, 4096, 0x1000, 4096, 16, 2).is_err(), "a source past 49 bits");

        // End to end on the Mock-Blackwell: a 40x9 sub-rectangle of a 64-byte-pitch image into a
        // 100-byte-pitch one; every byte outside the rectangle keeps its canary.
        let tx = SimNvTransport::default();
        let mut dev = crate::NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let (sp, dp, w, h) = (64u32, 100u32, 40u32, 9u32);
        let src_img: Vec<u8> = (0..sp * h).map(|i| (i * 7 + 3) as u8).collect();
        let (src, dst) = (dev.alloc_vram(4096, 256).unwrap(), dev.alloc_vram(4096, 256).unwrap());
        dev.dma_h2d(src, &src_img).unwrap();
        let f = dev.memset32(dst, 0xA5A5_A5A5, 1024).unwrap();
        dev.wait_fence(f, 1000).unwrap();
        let f = dev.dma_copy_2d(GpuPtr(src.0 + 8), sp, GpuPtr(dst.0 + 4), dp, w, h).unwrap();
        dev.wait_fence(f, 1000).unwrap();
        let mut out = vec![0u8; 4096];
        dev.dma_d2h(&mut out, dst).unwrap();
        for (i, &b) in out.iter().enumerate() {
            let (line, col) = (i / dp as usize, i % dp as usize);
            let inside = line < h as usize && (4..4 + w as usize).contains(&col);
            let want = if inside { src_img[line * sp as usize + 8 + col - 4] } else { 0xA5 };
            assert_eq!(b, want, "byte {i} (line {line}, column {col})");
        }
        assert!(dev.dma_copy_2d(src, 8, dst, 64, 16, 2).is_err(), "a pitch under the line is refused by the device API too");
        for p in [src, dst] {
            dev.free_vram(p).unwrap();
        }
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn cab5_pitch_blocklinear_methods_match_r21_spec() {
        let mut pb = PushBuf::new();
        ce_copy_pitch_to_bl(&mut pb, BlockLinearCopy {
            pitch_va: 0x20_0000, pitch_stride: 256, bl_va: 0x40_0000, bl_pitch: 256,
            bl_height_aligned: 256, bl_block_size: CAB5_BLOCK_2GOBS_BL8,
            width_bytes: 256, height_lines: 256, origin_y: 0,
        });
        assert_eq!(
            decode_methods(&pb.words).unwrap(),
            vec![
                (SUBCH_COPY, NVC9B5_OFFSET_IN_UPPER, 0),
                (SUBCH_COPY, NVC9B5_OFFSET_IN_LOWER, 0x20_0000),
                (SUBCH_COPY, NVC9B5_OFFSET_OUT_UPPER, 0),
                (SUBCH_COPY, NVC9B5_OFFSET_OUT_LOWER, 0x40_0000),
                (SUBCH_COPY, NVC9B5_PITCH_IN, 256),
                (SUBCH_COPY, NVC9B5_PITCH_OUT, 256),
                (SUBCH_COPY, NVC9B5_LINE_LENGTH_IN, 256),
                (SUBCH_COPY, NVC9B5_LINE_COUNT, 256),
                (SUBCH_COPY, NVCAB5_SET_DST_BLOCK_SIZE, 0x0001_1010),
                (SUBCH_COPY, NVCAB5_SET_DST_WIDTH, 256),
                (SUBCH_COPY, NVCAB5_SET_DST_HEIGHT, 256),
                (SUBCH_COPY, NVCAB5_SET_DST_DEPTH, 1),
                (SUBCH_COPY, NVCAB5_SET_DST_LAYER, 0),
                (SUBCH_COPY, NVCAB5_DST_ORIGIN_X, 0),
                (SUBCH_COPY, NVCAB5_DST_ORIGIN_Y, 0),
                (SUBCH_COPY, NVC9B5_LAUNCH_DMA, 0x0000_0286),
            ]
        );
        let mut pb_back = PushBuf::new();
        ce_copy_bl_to_pitch(&mut pb_back, BlockLinearCopy {
            pitch_va: 0x22_0000, pitch_stride: 3456, bl_va: 0x40_0000, bl_pitch: 3456,
            bl_height_aligned: 720, bl_block_size: CAB5_BLOCK_2GOBS_BL16,
            width_bytes: 3456, height_lines: 1, origin_y: 240,
        });
        let m = decode_methods(&pb_back.words).unwrap();
        assert_eq!(m.last(), Some(&(SUBCH_COPY, NVC9B5_LAUNCH_DMA, 0x0000_0306)));
        assert!(m.contains(&(SUBCH_COPY, NVCAB5_SET_SRC_BLOCK_SIZE, 0x0002_1010)));
        assert!(m.contains(&(SUBCH_COPY, NVCAB5_SRC_ORIGIN_Y, 240)));
    }
}
