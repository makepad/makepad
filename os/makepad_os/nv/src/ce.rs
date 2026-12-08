//! The copy engine (`BLACKWELL_DMA_COPY_A/B`, `0xC9B5`/`0xCAB5`, subchannel 4): pitch copies
//! between any two GPU virtual addresses (one line, or a 2D rectangle of lines with their own
//! source and destination pitches), a 32-bit memset through the remap unit, and the engine's
//! own semaphore. `NvDevice::dma_h2d`/`dma_d2h` stage through a coherent buffer.

use crate::pushbuf::{PushBuf, SUBCH_COPY};
#[cfg(test)]
use crate::pushbuf::decode_methods;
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

impl<T: NvTransport> NvDevice<'_, T> {
    /// Copies `src` into GPU memory at `dst_gpu` through the staging buffer; returns when the
    /// copy engine is done.
    pub fn dma_h2d(&mut self, dst_gpu: GpuPtr, src: &[u8]) -> Result<(), NvError> {
        let chunk = self.staging.buf.len();
        for (k, part) in src.chunks(chunk).enumerate() {
            self.staging.buf.write(0, part)?;
            let mut pb = PushBuf::new();
            ce_copy(&mut pb, self.staging.va, dst_gpu.0 + (k * chunk) as u64, part.len() as u64);
            let f = self.submit(pb)?;
            self.wait_fence(f, self.cfg.rpc_timeout_ms)?;
        }
        Ok(())
    }

    /// Copies GPU memory at `src_gpu` into `dst`.
    pub fn dma_d2h(&mut self, dst: &mut [u8], src_gpu: GpuPtr) -> Result<(), NvError> {
        let chunk = self.staging.buf.len();
        for (k, part) in dst.chunks_mut(chunk).enumerate() {
            let mut pb = PushBuf::new();
            ce_copy(&mut pb, src_gpu.0 + (k * chunk) as u64, self.staging.va, part.len() as u64);
            let f = self.submit(pb)?;
            self.wait_fence(f, self.cfg.rpc_timeout_ms)?;
            self.staging.buf.read(0, part)?;
        }
        Ok(())
    }

    /// GPU to GPU; returns the fence.
    pub fn dma_d2d(&mut self, dst_gpu: GpuPtr, src_gpu: GpuPtr, len: u64) -> Result<u64, NvError> {
        let mut pb = PushBuf::new();
        ce_copy(&mut pb, src_gpu.0, dst_gpu.0, len);
        self.submit(pb)
    }

    /// A 2D strided GPU-to-GPU copy (`ce_copy_2d`); returns the fence.
    pub fn dma_copy_2d(&mut self, src: GpuPtr, src_pitch: u32, dst: GpuPtr, dst_pitch: u32, width_bytes: u32, height_lines: u32) -> Result<u64, NvError> {
        let mut pb = PushBuf::new();
        ce_copy_2d(&mut pb, src.0, src_pitch, dst.0, dst_pitch, width_bytes, height_lines)?;
        self.submit(pb)
    }

    /// Fills `count` words at `dst_gpu`; returns the fence.
    pub fn memset32(&mut self, dst_gpu: GpuPtr, value: u32, count: u32) -> Result<u64, NvError> {
        let mut pb = PushBuf::new();
        ce_memset32(&mut pb, dst_gpu.0, value, count);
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
}
