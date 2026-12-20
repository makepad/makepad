//! VideoCore VII (BCM2712). Hardware contracts are in docs/hw-specs/rpi5-v3d-71-gpu.md.
//! The caller owns the clock, ordered device mapping and non-cacheable DMA allocator.
#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod cache;
pub mod cl;
pub mod desc;
pub mod enums;
pub mod golden;
pub mod irq;
pub mod job;
pub mod mmu;
pub mod regs;
pub mod reset;
pub mod tiling;

#[cfg(feature = "std")]
pub mod mock;

pub use job::Device;
pub use mmu::{Buffer, Dma, V3dPhysAlloc};
pub use reset::{Identity, V3dStepping};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Error {
    InvalidField,
    UnsupportedHardware,
    OutOfMemory,
    Timeout(u64),
    Fault(irq::Fault),
    DeviceLost,
}
pub type Result<T> = core::result::Result<T, Error>;

/// Device-nGnRnE, 32-bit accesses at CPU physical addresses. The platform may
/// translate these addresses to its verified aperture mappings in read/write.
pub trait V3dMmio {
    fn read(&mut self, pa: u64) -> u32;
    fn write(&mut self, pa: u64, value: u32);
    /// Enable the V3D clock or confirm the firmware already enabled it.
    fn enable_clock(&mut self) -> Result<()>;
    fn now_us(&self) -> u64;
    fn delay_us(&mut self, us: u32);
    /// Complete device and Normal-NC accesses, e.g. DSB SY on AArch64.
    fn barrier(&mut self);

    /// An IRQ owner can sleep until the GIC signals either line or the deadline.
    /// Leave status pending for irq::take, or return bits captured by the ISR.
    fn wait_irq(&mut self, remaining_us: u64) -> irq::Pending {
        self.delay_us(remaining_us.min(1) as u32);
        irq::Pending::default()
    }
}

fn poll(io: &mut impl V3dMmio, pa: u64, ready: impl Fn(u32) -> bool) -> Result<u32> {
    let start = io.now_us();
    for _ in 0..=100_000 {
        let value = io.read(pa);
        if ready(value) {
            return Ok(value);
        }
        if io.now_us().wrapping_sub(start) >= 100_000 {
            break;
        }
        io.delay_us(1);
    }
    Err(Error::Timeout(pa))
}
