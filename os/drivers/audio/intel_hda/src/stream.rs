//! Bus descriptor list and interleaved PCM buffers for one stream descriptor.
use crate::{alloc_dma, regs::*, wait_until, HdaError};
use alloc::{vec, vec::Vec};
use core::mem::ManuallyDrop;
use core::sync::atomic::{fence, Ordering};
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BdlEntry {
    pub addr: u64,
    pub len: u32,
    pub ioc: u32,
}
const _: () = assert!(core::mem::size_of::<BdlEntry>() == 16);
pub const DEFAULT_PERIOD_FRAMES: usize = 256;
pub const DEFAULT_PERIODS: usize = 4;

#[must_use = "close the stream to release its DMA buffers"]
pub struct HdaStream<B: DmaMem> {
    index: u8,
    // A transport buffer may free its DMA mapping in Drop. Only release after stopping the engine.
    bdl: ManuallyDrop<B>,
    pcm: ManuallyDrop<B>,
    sw_period: usize,
    periods: usize,
    cbl: u32,
    samples: Vec<i16>,
    bytes: Vec<u8>,
    wide: bool,
    running: bool,
}

impl<B: DmaMem> HdaStream<B> {
    pub fn open<M: Mmio, A: DmaAlloc<Buf = B>>(
        mmio: &M,
        dma: &mut A,
        clock: &impl Clock,
        sd_index: u8,
        stream_tag: u8,
        format: StreamFormat,
        period_frames: usize,
        periods: usize,
        below_4g: bool,
    ) -> Result<Self, HdaError> {
        let fmt = format.encode()?;
        if !(2..=256).contains(&periods)
            || !(1..=15).contains(&stream_tag)
            || sd_index >= 30
            || period_frames == 0
        {
            return Err(HdaError::InvalidFormat);
        }
        let size = format.frame_bytes().checked_mul(period_frames).ok_or(HdaError::InvalidFormat)?;
        let len =
            size.checked_mul(periods).and_then(|n| u32::try_from(n).ok()).ok_or(HdaError::InvalidFormat)?;
        if size % 128 != 0 {
            return Err(HdaError::BadAlignment);
        }
        let base = sd_base(sd_index);
        for ctl in [0, SD_SRST, 0] {
            mmio.w16(base + SD_CTL, ctl);
            if !wait_until(clock, 50_000_000, || mmio.r16(base + SD_CTL) & (SD_RUN | SD_SRST) == ctl) {
                return Err(HdaError::StreamResetTimeout);
            }
        }
        let bdl = alloc_dma(dma, periods * 16, below_4g)?;
        let pcm = match alloc_dma(dma, len as usize, below_4g) {
            Ok(b) => b,
            Err(e) => {
                dma.free(bdl);
                return Err(e);
            }
        };
        for idx in 0..periods {
            bdl.w64(idx * 16, pcm.bus() + (idx * size) as u64);
            bdl.w32(idx * 16 + 8, size as u32);
            bdl.w32(idx * 16 + 12, 1);
        }
        mmio.w8(base + SD_STS, SD_IRQS);
        mmio.w8(base + SD_TAG, stream_tag << 4);
        mmio.w16(base + SD_FMT, fmt);
        mmio.w32(base + SD_CBL, len);
        mmio.w16(base + SD_LVI, (periods - 1) as u16);
        mmio.w64(base + SD_BDPL, bdl.bus());
        Ok(Self {
            index: sd_index,
            bdl: ManuallyDrop::new(bdl),
            pcm: ManuallyDrop::new(pcm),
            sw_period: 0,
            periods,
            cbl: len,
            samples: vec![0; period_frames * usize::from(format.channels)],
            bytes: vec![0; size],
            wide: format.bits_per_sample > 16,
            running: false,
        })
    }

    pub fn start(&mut self, mmio: &impl Mmio) {
        fence(Ordering::Release);
        mmio.w16(sd_base(self.index) + SD_CTL, SD_RUN | u16::from(SD_IRQS));
        self.running = true;
    }

    pub fn stop(&mut self, mmio: &impl Mmio, clock: &impl Clock) -> Result<(), HdaError> {
        let reg = sd_base(self.index) + SD_CTL;
        mmio.w16(reg, 0);
        if !wait_until(clock, 50_000_000, || mmio.r16(reg) & SD_RUN == 0) {
            return Err(HdaError::StreamResetTimeout);
        }
        self.running = false;
        Ok(())
    }

    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::no_lock)]
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "Mmio and DmaMem are the hardware capability traits"))]
    pub fn hw_pos_bytes(&self, mmio: &impl Mmio, dpl: Option<&B>) -> u32 {
        if let Some(buf) = dpl {
            let off = usize::from(self.index) * 8;
            if buf.len() >= off + 4 {
                let pos = buf.r32(off);
                if pos < self.cbl {
                    return pos;
                }
            }
        }
        mmio.r32(sd_base(self.index) + SD_LPIB) % self.cbl
    }

    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::no_lock)]
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "Mmio and DmaMem are the hardware capability traits"))]
    fn completed(&self, mmio: &impl Mmio, dpl: Option<&B>) -> usize {
        if !self.running {
            return 0;
        }
        let hw_period = self.hw_pos_bytes(mmio, dpl) as usize / self.bytes.len();
        (hw_period + self.periods - self.sw_period) % self.periods
    }

    /// Service within one ring revolution; the hardware cursor is a modulo position.
    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::no_lock)]
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "Mmio and DmaMem are the hardware capability traits"))]
    pub fn pump_output<F>(&mut self, mmio: &impl Mmio, dpl: Option<&B>, mut render: F) -> usize
    where
        F: FnMut(&mut [i16]),
    {
        let count = self.completed(mmio, dpl);
        let size = self.bytes.len();
        for filled in 0..count {
            render(&mut self.samples);
            if self.wide {
                for (bytes, &s) in self.bytes.chunks_exact_mut(4).zip(&self.samples) {
                    bytes.copy_from_slice(&(i32::from(s) << 16).to_le_bytes());
                }
            } else {
                for (bytes, &s) in self.bytes.chunks_exact_mut(2).zip(&self.samples) {
                    bytes.copy_from_slice(&s.to_le_bytes());
                }
            }
            // Rendering can take longer than a period. Recheck ownership before copying.
            if self.completed(mmio, dpl) == 0 {
                return filled;
            }
            self.pcm.write(self.sw_period * size, &self.bytes);
            fence(Ordering::Release);
            self.sw_period = (self.sw_period + 1) % self.periods;
        }
        count
    }

    #[cfg_attr(relax, makepad::no_alloc)]
    #[cfg_attr(relax, makepad::no_lock)]
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "Mmio and DmaMem are the hardware capability traits"))]
    pub fn pump_input<F>(&mut self, mmio: &impl Mmio, dpl: Option<&B>, mut capture: F) -> usize
    where
        F: FnMut(&[i16]),
    {
        let count = self.completed(mmio, dpl);
        for taken in 0..count {
            if self.completed(mmio, dpl) == 0 {
                return taken;
            }
            fence(Ordering::Acquire);
            self.pcm.read(self.sw_period * self.bytes.len(), &mut self.bytes);
            let width = if self.wide { 4 } else { 2 };
            for (bytes, s) in self.bytes.chunks_exact(width).zip(&mut self.samples) {
                // Valid bits are left-aligned in the container.
                *s = i16::from_le_bytes([bytes[width - 2], bytes[width - 1]]);
            }
            self.sw_period = (self.sw_period + 1) % self.periods;
            capture(&self.samples);
        }
        count
    }

    pub fn close<M: Mmio, A: DmaAlloc<Buf = B>>(mut self, mmio: &M, dma: &mut A, clock: &impl Clock) {
        if self.stop(mmio, clock).is_err() {
            return;
        }
        mmio.w8(sd_base(self.index) + SD_STS, SD_IRQS);
        mmio.w64(sd_base(self.index) + SD_BDPL, 0);
        self.release(dma);
    }

    /// The caller has stopped DMA or completed a global controller reset.
    pub(crate) fn release<A: DmaAlloc<Buf = B>>(self, dma: &mut A) {
        dma.free(ManuallyDrop::into_inner(self.pcm));
        dma.free(ManuallyDrop::into_inner(self.bdl));
    }
}
