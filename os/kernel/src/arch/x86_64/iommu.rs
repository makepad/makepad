// SPDX-License-Identifier: MIT OR Apache-2.0
//! Host drivers use identity DMA. An assigned PCI function can only use a
//! dedicated remapper that serves no other source. Its VM owns the backing
//! until both DMA and remapped interrupt caches have been drained.
//! Hardware facts: docs/hw-specs/x86-pci-assignment.md.
#![deny(unsafe_op_in_unsafe_fn)]

use super::dmar;
use makepad_os_core::{drv::Mmio, hal::HalError, pci::PciDeviceDesc};

#[path = "iommu/firmware.rs"]
pub(super) mod firmware;
#[path = "iommu/tables.rs"]
mod tables;
#[path = "iommu/engine.rs"]
mod engine;
#[path = "iommu/intel.rs"]
mod intel;
#[path = "iommu/amd.rs"]
mod amd;
#[cfg(not(test))]
#[path = "iommu/hardware.rs"]
mod hardware;
#[cfg(test)]
#[path = "iommu/tests.rs"]
mod tests;
// The vector map and steering that remapping entries carry, for the host tests.
#[cfg(test)]
#[path = "interrupt_policy.rs"]
mod interrupt_policy;

#[cfg(not(test))]
pub(crate) use hardware::{dma_usable, init};
#[cfg(not(test))]
pub(crate) type Candidate = engine::Candidate<hardware::Physical>;
#[cfg(not(test))]
pub(crate) type Domain = engine::Domain<hardware::Physical>;

/// The PCI owner supplies a fully verified root-to-parent path and excludes
/// all competing users, peer paths, aliases and address translation services.
#[cfg(not(test))]
pub(crate) fn candidate(device: &PciDeviceDesc, path: &[PciDeviceDesc]) -> Result<Candidate, HalError> {
    hardware::candidate(device, path)
}

/// One zeroed, physically contiguous allocation. All offsets are aligned
/// byte offsets of 64-bit words. Its owner must release it only after the
/// remapper can no longer reach it.
pub(crate) trait Page {
    fn pa(&self) -> u64;
    fn read(&self, offset: usize) -> u64;
    fn write(&self, offset: usize, value: u64);
}

/// Exclusive access to a single remapper. No physical pointers in the
/// protocol, walker, or firmware parsers.
pub(crate) trait Platform {
    type Block: Page;
    type Registers: Mmio;
    fn regs(&self) -> &Self::Registers;
    fn alloc(&self, order: usize, limit: u64) -> Result<Self::Block, HalError>;
    fn is_ram(&self, start: u64, end: u64) -> bool;
    fn now_ns(&self) -> u64;
    fn spin(&self);
}

/// AMD-Vi boot control. A unit that was enabled at handoff is never eligible
/// for exclusive assignment, even when the host can use identity DMA.
pub const IOMMU_CONTROL: u32 = 0x18;
pub const IOMMU_CONTROL_ENABLE: u32 = 1 << 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Translation {
    WasOff,
    SwitchedOff,
    StaysOn,
}

pub fn translation_off(regs: &impl Mmio) -> Translation {
    let control = regs.r32(IOMMU_CONTROL);
    if control & IOMMU_CONTROL_ENABLE == 0 {
        return Translation::WasOff;
    }
    regs.w32(IOMMU_CONTROL, control & !IOMMU_CONTROL_ENABLE);
    if regs.r32(IOMMU_CONTROL) & IOMMU_CONTROL_ENABLE == 0 {
        Translation::SwitchedOff
    } else {
        Translation::StaysOn
    }
}
