//! Clean-room bare-metal ARM Mali-T860 MP4 (Midgard v5, r2p0) GPU driver for MakepadOS.
//!
//! Designed to run `#![no_std]` + `alloc` with zero external crates and zero `unsafe` code so
//! both the bare-metal `aarch64-unknown-none` kernel (Rigol DHO924S / RK3399) and `makepad-jit`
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

#[cfg(any(test, feature = "mock-hw"))]
pub mod mock;

pub use desc::{
    AttrBufferMode, AttributeBuffer, AttributeMeta, BlendDescriptor, BlendMode, ColorTargetFormat,
    DrawMode, DrawPayload, FragmentJob, IndexType, JobHeader, JobType, MaliFormat, Mfbd,
    MfbdColorTarget, MidgardTiler, RendererStateDescriptor, Sampler, Texture2d, VertexTilerJob,
    VertexTilerPrefix, Viewport, WrapMode, WriteValueJob, WriteValueType,
};
pub use draw::{MaliDrawCall, MaliStageCode};
pub use jm::{GpuInfo, MaliDevice, MaliFaultInfo};
pub use mmu::{MaliMmu, MapFlags, Shareability, PAGE_SIZE};
pub use regs::{JsStatus, GPU_BASE, GPU_ID_T860_R2P0, PRODUCT_T860};

use makepad_os_core::drv::Clock;

/// A physically contiguous, CPU-accessible, GPU-visible DMA buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuBuf {
    /// CPU virtual address (real kernel Normal-NC mapping on bare-metal ARM64, or handle/offset
    /// used by an abstract or mock [`GpuAlloc`]).
    pub va: u64,
    /// Physical (bus) address programmed into Mali LPAE page tables and descriptors.
    pub pa: u64,
    /// Buffer length in bytes.
    pub len: usize,
}

/// GPU DMA buffer allocator and CPU-side read/write seam.
///
/// Backed by `KernelDmaBuf` (Normal-NC DMA32 with `dsb sy`) in the bare-metal ARM64 kernel,
/// `pal.dma_alloc` in `makepad-jit`, or [`mock::MockGpuAlloc`] in host tests.
pub trait GpuAlloc {
    /// Allocate a zeroed, physically contiguous buffer of at least `size` bytes aligned to `align`.
    fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf>;

    /// Release a previously allocated buffer.
    fn free_gpu(&mut self, _buf: GpuBuf) {}

    /// Read bytes starting at `offset` within `buf` (caller/impl guarantees DMA read barrier).
    fn read_buf(&self, buf: &GpuBuf, offset: usize, dst: &mut [u8]);

    /// Write bytes starting at `offset` within `buf` (caller/impl guarantees DMA write barrier).
    fn write_buf(&mut self, buf: &GpuBuf, offset: usize, src: &[u8]);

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
pub fn poll(clock: &impl Clock, timeout_ns: u64, step_ns: u64, mut cond: impl FnMut() -> bool) -> bool {
    let start = clock.now_ns();
    loop {
        if cond() {
            return true;
        }
        if clock.now_ns().wrapping_sub(start) >= timeout_ns {
            return cond();
        }
        clock.wait(step_ns);
    }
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
    loop {
        if cond() { return true; }
        let elapsed = clock.now_ns().wrapping_sub(start);
        if elapsed >= timeout_ns { return cond(); }
        let step = if elapsed < spin_ns { fast_step_ns } else { slow_step_ns };
        clock.wait(step.min(timeout_ns - elapsed));
    }
}
