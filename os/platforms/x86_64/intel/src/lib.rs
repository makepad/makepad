//! Clean-room bare-metal Intel GPU driver for MakepadOS:
//! - Gen12 / Xe-LP (Tiger Lake, Rocket Lake, Alder Lake, Raptor Lake, DG1)
//! - Xe-HPG (Intel Arc Alchemist A310/A380/A580/A750/A770, DG2)
//! - Xe-LPG / Xe-LPG+ (Meteor Lake, Arrow Lake)
//! - Xe2-LPG / Xe2-HPG (Lunar Lake, Panther Lake, Intel Arc Battlemage B570/B580)
//!
//! Designed `#![no_std]` + `alloc`, `#![forbid(unsafe_code)]`, zero external crates.
//! Hardware register and command contracts are documented in `os/docs/hw/intel/`.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod cs;
pub mod dev;
pub mod disp;
pub mod eng3d;
pub mod forcewake;
pub mod gtt;
pub mod pci;
pub mod regs;

#[cfg(any(test, feature = "mock-hw"))]
pub mod mock_hw;

pub use cs::{
    CmdBuf, Copy2d, EngineId, EngineRing, GucCtbChannel, GucCtbDesc, GucH2gAction, SubmissionMode,
};
pub use dev::IntelDevice;
pub use disp::{IntelDisplay, IntelPipeState};
pub use eng3d::{
    BindingTable, BlendMode, ColorTargetFormat, DrawMode, FilterMode, IndexType,
    IntelComputeDispatch, IntelDrawCall, IntelStageCode, RenderSurfaceState, RenderTarget,
    SamplerState, TexFormat, VertexBufferDesc, Viewport, WrapMode, UBO_ALIGN,
};
pub use forcewake::{ForcewakeDomain, ForcewakeGuard};
pub use gtt::{
    ExternalChunk, Ggtt, PpgttSpace, PteFlags, EXTERNAL_VA_BASE, EXTERNAL_VA_END, MAX_PPGTT_VA,
    PAGE_SIZE,
};
pub use pci::{
    fallback_profile, lookup_profile, GmdId, IntelGpuGen, IntelGpuProfile, IntelPciBars,
    PCI_VENDOR_INTEL,
};

use makepad_os_core::drv::Clock;

/// A physically contiguous, CPU-accessible, GPU-visible DMA buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuBuf {
    /// CPU virtual address (or handle/offset used by a mock [`GpuAlloc`]).
    pub va: u64,
    /// Physical (bus) address programmed into Intel GGTT and 4-level PPGTT page tables.
    pub pa: u64,
    /// Buffer length in bytes.
    pub len: usize,
}

/// GPU DMA buffer allocator, CPU read/write seam, and optional BAR2 (`GMADR` / `LMEM`) access.
///
/// Backed by `KernelPalTable::dma_alloc` + optional BAR2 WC mapping in `makepad-jit` (`hal_intel.rs`),
/// or [`mock_hw::MockGpuAlloc`] in host tests.
pub trait GpuAlloc {
    /// Allocate a zeroed, physically contiguous buffer of at least `size` bytes aligned to `align`.
    fn alloc_gpu(&mut self, size: usize, align: usize) -> Option<GpuBuf>;

    /// Release a previously allocated buffer. Outstanding buffers must stay pinned
    /// until explicitly released, even if the allocator handle itself is dropped.
    fn free_gpu(&mut self, _buf: GpuBuf) {}

    /// Read bytes starting at `offset` within `buf` (impl guarantees DMA read barrier).
    fn read_buf(&self, buf: &GpuBuf, offset: usize, dst: &mut [u8]);

    /// Write bytes starting at `offset` within `buf` (impl guarantees DMA write barrier).
    fn write_buf(&mut self, buf: &GpuBuf, offset: usize, src: &[u8]);

    /// Optional BAR2 aperture (`GMADR` / discrete `LMEM`) size in bytes (`0` if unavailable).
    fn lmem_size(&self) -> u64 {
        0
    }

    /// Optional direct read from BAR2 aperture at `offset`.
    fn read_lmem(&self, _offset: u64, _dst: &mut [u8]) -> bool {
        false
    }

    /// Optional direct write to BAR2 aperture at `offset`.
    fn write_lmem(&mut self, _offset: u64, _src: &[u8]) -> bool {
        false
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

/// Errors returned by Intel GPU probing, Forcewake, GGTT/PPGTT, command streaming, or Display ops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntelError {
    NotIntelDevice { vendor_id: u16 },
    UnsupportedDevice { device_id: u16 },
    InvalidBar(&'static str),
    ForcewakeTimeout(ForcewakeDomain),
    WxViolation { va: u64 },
    InvalidArg(&'static str),
    OutOfMemory,
    GgttOutOfSpace,
    Timeout(&'static str),
    RingFull(&'static str),
    FenceMismatch { expected: u64, observed: u64 },
    NoActiveDisplay,
    NoComputeEngine,
    NoFreeDomain,
}

/// Polls `cond` every `step_ns` until it holds or `timeout_ns` elapses on `clock`.
pub fn poll(
    clock: &impl Clock,
    timeout_ns: u64,
    step_ns: u64,
    mut cond: impl FnMut() -> bool,
) -> bool {
    let budget = timeout_ns.div_ceil(step_ns.max(1)).min(u64::from(u32::MAX)) as u32;
    makepad_os_core::safe_hw::poll_bounded(
        || clock.now_ns(),
        timeout_ns,
        budget,
        || Ok(cond().then_some(())),
        || clock.wait(step_ns),
    ).is_ok()
}

// Drop cannot borrow the caller's clock. Use only the same finite poll budget,
// without sleeping or depending on any timer service during teardown.
struct Teardown;

impl Clock for Teardown {
    fn now_ns(&self) -> u64 { 0 }
    fn wait(&self, _: u64) { core::hint::spin_loop() }
}
