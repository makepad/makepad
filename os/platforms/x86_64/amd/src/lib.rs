//! Clean-room bare-metal AMD GPU driver for MakepadOS (`GFX9` Vega APUs, `GFX10.3` RDNA2,
//! `GFX11` RDNA3, `GFX11.5` RDNA3.5, and `GFX12` RDNA4).
//!
//! Designed to run `#![no_std]` + `alloc` with zero external crates and `#![forbid(unsafe_code)]`
//! so both the bare-metal x86_64 kernel and `makepad-relax` drive AMD hardware directly through
//! [`makepad_os_core::drv::Mmio`], [`makepad_os_core::drv::Clock`], and [`GpuAlloc`].
//!
//! Hardware register and discovery contracts are documented in `os/docs/hw/amd/`.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod dev;
pub mod discovery;
pub mod disp;
pub mod eng3d;
pub mod mec;
pub mod mmu;
pub mod pci;
pub mod pm4;
pub mod regs;
pub mod sdma;

#[cfg(any(test, feature = "mock-hw"))]
pub mod mock_hw;

pub use dev::AmdDevice;
pub use discovery::{GcInfo, HarvestInfo, IpBlockInfo, IpDiscoveryMap, IpVersion};
pub use disp::{DcnDisplay, DcnPipeState};
pub use eng3d::{
    AmdComputeDispatch, AmdDrawCall, AmdStageCode, BlendMode, ColorTargetFormat, DrawMode,
    FilterMode, IndexType, RenderTarget, SqBufRsrc, SqImgRsrc, SqImgSamp, TexFormat, Viewport,
    WrapMode,
};
pub use mec::{MecEngine, MecPriority, MecQueue};
pub use mmu::{
    AmdVmSpace, ExternalChunk, VmFlags, EXTERNAL_VA_BASE, EXTERNAL_VA_END, PAGE_SIZE,
};
pub use pci::{
    lookup_profile, AmdGpuFamily, AmdGpuProfile, AmdPciBars, PCI_VENDOR_AMD, PCI_VENDOR_AMD_FCH,
};
pub use pm4::{GfxRing, Pm4Buf};
pub use regs::RegBases;
pub use sdma::{Copy2d, SdmaRing};

use makepad_os_core::drv::Clock;

/// A physically contiguous, CPU-accessible, GPU-visible DMA buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuBuf {
    /// CPU virtual address (or handle/offset used by an abstract or mock [`GpuAlloc`]).
    pub va: u64,
    /// Physical (bus) address programmed into AMD 4-level GPU VM page tables.
    pub pa: u64,
    /// Buffer length in bytes.
    pub len: usize,
}

/// GPU DMA buffer allocator, CPU read/write seam, and optional BAR0 VRAM window access.
///
/// Backed by `KernelPalTable::dma_alloc` + BAR0 WC mapping in `makepad-relax` (`hal_amd.rs`),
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

    /// Optional total VRAM/UMA aperture size in bytes exposed through BAR0 (`0` if unavailable).
    fn vram_size(&self) -> u64 {
        0
    }

    /// Optional direct read from BAR0 VRAM at byte offset `offset` (used to fetch the VRAM-top
    /// IP Discovery binary table at `vram_size - 64 KiB`). Returns `false` if unavailable.
    fn read_vram(&self, _offset: u64, _dst: &mut [u8]) -> bool {
        false
    }

    /// Optional direct write to BAR0 VRAM at byte offset `offset`. Returns `false` if unavailable.
    fn write_vram(&mut self, _offset: u64, _src: &[u8]) -> bool {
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

/// Errors returned by AMD GPU discovery, VM setup, SDMA/PM4 ring submission, or DCN scanout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmdError {
    NotAmdDevice { vendor_id: u16 },
    UnsupportedDevice { device_id: u16 },
    InvalidBar(&'static str),
    DiscoveryBad(&'static str),
    InvalidArg(&'static str),
    OutOfMemory,
    Timeout(&'static str),
    VmFault { vmid: u8, addr: u64, status: u32 },
    RingFull(&'static str),
    FenceMismatch { expected: u64, observed: u64 },
    NoActiveDisplay,
    NoFreeVmid,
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

/// How long [`wait_done`] polls before it sleeps: short submissions finish within it.
const SPIN_NS: u64 = 30_000;
const SPIN_STEP_NS: u64 = 1_000;
/// Sleep bounds: the kernel timer's shortest shot, and what a lost or absent interrupt can add.
const SLEEP_MIN_NS: u64 = 50_000;
const SLEEP_MAX_NS: u64 = 250_000;

/// Waits for a fence or a vblank: polls for `SPIN_NS`, then sleeps an eighth of the time spent
/// so far between checks. A clock an interrupt can wake ends a sleep early; `done` decides, so
/// a spurious wake costs one check. `done` has the last word at the deadline, which a sleep
/// can overrun.
pub(crate) fn wait_done(clock: &impl Clock, timeout_ns: u64, mut done: impl FnMut() -> bool) -> bool {
    let start = clock.now_ns();
    let budget = timeout_ns.div_ceil(SPIN_STEP_NS).min(u64::from(u32::MAX)) as u32;
    makepad_os_core::safe_hw::poll_bounded(
        || clock.now_ns(),
        timeout_ns,
        budget,
        || Ok(done().then_some(())),
        || {
            let spent = clock.now_ns().wrapping_sub(start);
            let step = if spent < SPIN_NS { SPIN_STEP_NS } else { (spent / 8).clamp(SLEEP_MIN_NS, SLEEP_MAX_NS) };
            clock.wait(step.min(timeout_ns.saturating_sub(spent)));
        },
    ).is_ok() || done()
}

// Drop cannot borrow the caller's clock. Use only the same finite poll budget,
// without sleeping or depending on any timer service during teardown.
struct Teardown;

impl Clock for Teardown {
    fn now_ns(&self) -> u64 { 0 }
    fn wait(&self, _: u64) { core::hint::spin_loop() }
}

#[cfg(test)]
mod wait_tests {
    use super::{wait_done, SLEEP_MAX_NS, SLEEP_MIN_NS, SPIN_NS, SPIN_STEP_NS};
    use core::cell::{Cell, RefCell};
    use makepad_os_core::drv::Clock;

    /// Ends a sleep at `irq_ns` when that comes first.
    #[derive(Default)]
    struct IrqClock {
        now: Cell<u64>,
        irq_ns: Option<u64>,
        waits: RefCell<Vec<u64>>,
    }

    impl Clock for IrqClock {
        fn now_ns(&self) -> u64 { self.now.get() }
        fn wait(&self, ns: u64) {
            self.waits.borrow_mut().push(ns);
            let (now, end) = (self.now.get(), self.now.get() + ns);
            self.now.set(self.irq_ns.filter(|&at| at > now && at < end).unwrap_or(end));
        }
    }

    #[test]
    fn a_finished_fence_returns_without_waiting() {
        let clock = IrqClock::default();
        assert!(wait_done(&clock, 1_000_000, || true));
        assert!(clock.waits.borrow().is_empty());
    }

    #[test]
    fn a_refresh_long_wait_sleeps_and_a_missing_interrupt_costs_one_bounded_sleep() {
        let clock = IrqClock::default();
        let done_at = 16_666_667;
        assert!(wait_done(&clock, 50_000_000, || clock.now.get() >= done_at));
        assert!(clock.now.get() - done_at < SLEEP_MAX_NS);
        let waits = clock.waits.borrow();
        let spins = (SPIN_NS / SPIN_STEP_NS) as usize;
        assert!(waits[..spins].iter().all(|&ns| ns == SPIN_STEP_NS));
        assert!(waits[spins..].iter().all(|ns| (SLEEP_MIN_NS..=SLEEP_MAX_NS).contains(ns)));
        assert!(waits.len() < 150, "{} checks", waits.len());
    }

    #[test]
    fn an_interrupt_ends_the_sleep_at_the_completion() {
        let clock = IrqClock { irq_ns: Some(7_654_321), ..Default::default() };
        assert!(wait_done(&clock, 50_000_000, || clock.now.get() >= 7_654_321));
        assert_eq!(clock.now.get(), 7_654_321);
    }

    #[test]
    fn a_lost_completion_times_out_on_time_and_a_late_look_still_counts() {
        let clock = IrqClock::default();
        assert!(!wait_done(&clock, 50_000_000, || false));
        assert_eq!(clock.now.get(), 50_000_000);
        // It completes during the sleep that reaches the deadline.
        let clock = IrqClock::default();
        assert!(wait_done(&clock, 1_000_000, || clock.now.get() >= 1_000_000));
        // A stopped clock ends on the check budget.
        assert!(!wait_done(&super::Teardown, 1_000_000, || false));
    }
}
