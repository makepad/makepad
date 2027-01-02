//! Clean-room bare-metal ARM Mali-T860 MP4 (Midgard v5, r2p0) GPU driver for MakepadOS.
//!
//! Designed to run `#![no_std]` + `alloc` with zero external crates and zero `unsafe` code so
//! both the bare-metal `aarch64-unknown-none` kernel (Rigol DHO924S / RK3399) and `makepad-relax`
//! can link and drive the Mali-T860 directly through [`makepad_os_core::drv::Mmio`],
//! [`makepad_os_core::drv::Clock`], and [`GpuAlloc`].

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod desc;
pub mod draw;
pub mod jm;
pub mod mmu;
pub mod regs;
pub mod tiled;

#[cfg(any(test, feature = "mock-hw"))]
pub mod mock;

pub use desc::{
    AttrBufferMode, AttributeBuffer, AttributeMeta, BlendDescriptor, BlendMode, ColorTargetFormat,
    DrawMode, DrawPayload, FragmentJob, IndexType, JobHeader, JobType, MaliFormat, Mfbd,
    MfbdColorTarget, MidgardTiler, RendererStateDescriptor, Sampler, Texture2d, VertexTilerJob,
    VertexTilerPrefix, Viewport, WrapMode, WriteValueJob, WriteValueType,
};
pub use draw::{MaliDrawCall, MaliStageCode};
pub use jm::{FaultedJob, GpuInfo, MaliDevice, MaliFaultInfo, PassInfo};
pub use mmu::{MaliMmu, MapFlags, Shareability, PAGE_SIZE};
pub use regs::{JsStatus, GPU_BASE, GPU_ID_T860_R2P0, PRODUCT_T860};

use makepad_os_core::drv::Clock;
use makepad_os_core::safe_hw::poll_bounded;

/// A GPU allocation. Only physically contiguous buffers can be given to a
/// second DMA master (e.g. VOP) or used as page tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuBuf {
    /// CPU mapping or allocator handle. For paged buffers the GPU VA is the handle.
    pub va: u64,
    /// Physical bus address, zero for a list of physical runs.
    pub pa: u64,
    /// Buffer length in bytes.
    pub len: usize,
}

impl GpuBuf {
    /// Address for Midgard descriptors. Contiguous DMA uses the low identity aperture.
    pub const fn gpu_va(self) -> u64 {
        if self.pa == 0 { self.va } else { self.pa }
    }

    /// Walk both rows and backing extents monotonically. A row can span
    /// several runs; no registry lock is held during the copy or barrier.
    pub fn for_each_span(
        &self, alloc: &impl GpuAlloc, off: usize, stride: usize, width: usize, len: usize,
        mut copy: impl FnMut(u64, usize, usize),
    ) {
        if len == 0 { return; }
        assert!(width > 0 && width <= stride && len.is_multiple_of(width));
        let (width, stride) = if width == stride { (len, len) } else { (width, stride) };
        let rows = len / width;
        assert!((rows - 1).checked_mul(stride).and_then(|n| n.checked_add(off))
            .and_then(|last| last.checked_add(width)).is_some_and(|end| end <= self.len));
        let backing = alloc.page_runs(self);
        let runs = match &backing {
            Some(runs) => runs.as_slice(),
            None => {
                assert_ne!(self.pa, 0, "missing GPU backing");
                core::slice::from_ref(self)
            }
        };
        let mut run = 0;
        let mut base = 0;
        let mut copied = 0;
        for y in 0..rows {
            let mut start = off + y * stride;
            let end = start + width;
            while start < end {
                while start >= base + runs[run].len {
                    base += runs[run].len;
                    run += 1;
                }
                let n = end.min(base + runs[run].len) - start;
                copy(runs[run].va + (start - base) as u64, copied, n);
                copied += n;
                start += n;
            }
        }
    }
}

/// GPU DMA buffer allocator and CPU-side read/write seam.
///
/// Backed by `KernelDmaBuf` (Normal-NC DMA32 with `dsb sy`) in the bare-metal ARM64 kernel,
/// `pal.dma_alloc` in `makepad-relax`, or [`mock::MockGpuAlloc`] in host tests.
pub trait GpuAlloc {
    /// Allocate a zeroed, physically contiguous buffer of at least `size` bytes aligned to `align`.
    fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf>;

    /// Allocate contiguous GPU VA, allowing non-contiguous physical backing.
    fn alloc_pages(&mut self, size: usize) -> Option<GpuBuf> {
        self.alloc_gpu(size, PAGE_SIZE)
    }

    /// Resolve a paged allocation once per mapping or bulk transfer.
    fn page_runs(&self, _buf: &GpuBuf) -> Option<alloc::sync::Arc<alloc::vec::Vec<GpuBuf>>> {
        None
    }

    /// Release a previously allocated buffer.
    fn free_gpu(&mut self, _buf: GpuBuf) {}

    /// Read bytes starting at `offset` within `buf` (caller/impl guarantees DMA read barrier).
    fn read_buf(&self, buf: &GpuBuf, offset: usize, dst: &mut [u8]);

    /// Write bytes starting at `offset` within `buf` (caller/impl guarantees DMA write barrier).
    fn write_buf(&mut self, buf: &GpuBuf, offset: usize, src: &[u8]);

    /// CPU-owned page tables need a DMA barrier only at publication to the GPU.
    fn read_pte(&self, buf: &GpuBuf, offset: usize) -> u64 {
        self.read_u64(buf, offset)
    }

    fn write_pte(&mut self, buf: &GpuBuf, offset: usize, value: u64) {
        self.write_u64(buf, offset, value);
    }

    fn publish_ptes(&self) {}

    fn write_rows(&mut self, buf: &GpuBuf, off: usize, stride: usize, row_bytes: usize, src: &[u8]) {
        if stride == row_bytes {
            self.write_buf(buf, off, src);
        } else {
            for (y, row) in src.chunks_exact(row_bytes).enumerate() {
                self.write_buf(buf, off + y * stride, row);
            }
        }
    }

    fn read_rows(&self, buf: &GpuBuf, off: usize, stride: usize, row_bytes: usize, dst: &mut [u8]) {
        if stride == row_bytes {
            self.read_buf(buf, off, dst);
        } else {
            for (y, row) in dst.chunks_exact_mut(row_bytes).enumerate() {
                self.read_buf(buf, off + y * stride, row);
            }
        }
    }

    #[inline]
    fn read_u32(&self, buf: &GpuBuf, offset: usize) -> u32 {
        let mut raw = [0u8; 4];
        self.read_buf(buf, offset, &mut raw);
        u32::from_le_bytes(raw)
    }

    #[inline]
    fn write_u32(&mut self, buf: &GpuBuf, offset: usize, val: u32) {
        self.write_buf(buf, offset, &val.to_le_bytes());
    }

    #[inline]
    fn read_u64(&self, buf: &GpuBuf, offset: usize) -> u64 {
        let mut raw = [0u8; 8];
        self.read_buf(buf, offset, &mut raw);
        u64::from_le_bytes(raw)
    }

    #[inline]
    fn write_u64(&mut self, buf: &GpuBuf, offset: usize, val: u64) {
        self.write_buf(buf, offset, &val.to_le_bytes());
    }
}

/// Errors returned by Mali-T860 initialization, MMU setup, or job execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaliError {
    NotT860 { gpu_id: u32 },
    InvalidArg(&'static str),
    OutOfMemory,
    Timeout(&'static str),
    PowerTimeout { unit: &'static str },
    MmuFault(&'static str),
    JobFault(MaliFaultInfo),
    /// A slot failed to hard-stop. DMA ownership cannot be returned to callers.
    GpuHung(MaliFaultInfo),
    WriteValueMismatch { observed: u64 },
}

/// Polls `cond` every `step_ns` until it holds or `timeout_ns` elapses on `clock`.
pub fn poll(clock: &impl Clock, timeout_ns: u64, step_ns: u64, cond: impl FnMut() -> bool) -> bool {
    poll_backoff(clock, timeout_ns, 0, step_ns, step_ns, cond)
}

/// Poll frequently during a short job and sleep between probes for longer jobs.
pub fn poll_backoff(
    clock: &impl Clock,
    timeout_ns: u64,
    spin_ns: u64,
    fast_step_ns: u64,
    slow_step_ns: u64,
    mut cond: impl FnMut() -> bool,
) -> bool {
    let start = clock.now_ns();
    let step = fast_step_ns.min(slow_step_ns).max(1);
    let budget = timeout_ns.div_ceil(step).min(u64::from(u32::MAX)) as u32;
    poll_bounded(
        || clock.now_ns(),
        timeout_ns,
        budget,
        || Ok(cond().then_some(())),
        || {
            let elapsed = clock.now_ns().wrapping_sub(start);
            let step = if elapsed < spin_ns { fast_step_ns } else { slow_step_ns };
            clock.wait(step.min(timeout_ns.saturating_sub(elapsed)));
        },
    ).is_ok() || cond()
}
