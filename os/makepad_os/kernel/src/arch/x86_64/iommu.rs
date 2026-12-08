//! The IOMMU, kept out of the way: every driver gives its device physical addresses as bus
//! addresses, which is only true while no IOMMU translates them.
//!
//! The ACPI IVRS names each IOMMU's register block. Firmware normally hands the machine over
//! with translation off; when it is on, it is switched off here, before any driver starts,
//! and read back. An IOMMU that stays on makes every device address a lie, so the kernel then
//! refuses to hand out device memory at all (`mm::dma::usable`) and starts no driver that
//! would need it: the machine boots to its console and RAM disk instead of corrupting memory.

use core::sync::atomic::{AtomicBool, Ordering};
use makepad_os_core::abi::BootInfo;
use makepad_os_core::acpi;
use makepad_os_core::drv::Mmio;
use makepad_os_core::hal::PageFlags;

/// The control register and its translation-enable bit.
pub const IOMMU_CONTROL: u32 = 0x18;
pub const IOMMU_CONTROL_ENABLE: u32 = 1 << 0;

static DMA_USABLE: AtomicBool = AtomicBool::new(true);

/// What `translation_off` found and left behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Translation {
    /// It was off already; nothing was written.
    WasOff,
    /// It was on and is off now.
    SwitchedOff,
    /// It was on and the IOMMU keeps it on.
    StaysOn,
}

/// Switches one IOMMU's translation off and reads the register back. Only the enable bit is
/// changed; an IOMMU that is off is not written at all.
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

/// One IOMMU's register block, mapped uncached.
struct Registers {
    va: u64,
}

impl Mmio for Registers {
    fn r8(&self, off: u32) -> u8 {
        unsafe { ((self.va + u64::from(off)) as *const u8).read_volatile() }
    }
    fn r16(&self, off: u32) -> u16 {
        unsafe { ((self.va + u64::from(off)) as *const u16).read_volatile() }
    }
    fn r32(&self, off: u32) -> u32 {
        unsafe { ((self.va + u64::from(off)) as *const u32).read_volatile() }
    }
    fn w8(&self, off: u32, v: u8) {
        unsafe { ((self.va + u64::from(off)) as *mut u8).write_volatile(v) }
    }
    fn w16(&self, off: u32, v: u16) {
        unsafe { ((self.va + u64::from(off)) as *mut u16).write_volatile(v) }
    }
    fn w32(&self, off: u32, v: u32) {
        unsafe { ((self.va + u64::from(off)) as *mut u32).write_volatile(v) }
    }
}

/// Makes sure no IOMMU translates. Called once, before the first driver.
pub fn init(bi: &BootInfo) {
    if bi.acpi_rsdp_phys == 0 {
        return;
    }
    let reader = super::acpi_reader();
    if unsafe { acpi::table_present(bi.acpi_rsdp_phys, reader, b"DMAR") } {
        kprintln!("[iommu] warning: the firmware lists a DMAR table; its remapping units are not checked");
    }
    let Ok(ivrs) = (unsafe { acpi::parse_ivrs_from_rsdp(bi.acpi_rsdp_phys, reader) }) else { return };
    if ivrs.truncated {
        kprintln!("[iommu] warning: more than {} IOMMUs listed; the others are not checked", acpi::MAX_IVRS_IOMMUS);
        DMA_USABLE.store(false, Ordering::Release);
    }
    for &base in &ivrs.bases[..ivrs.count] {
        let state = match crate::mm::vmm::map_mmio(base, 4096, PageFlags::CACHE_UC) {
            Ok(va) => translation_off(&Registers { va }),
            Err(e) => {
                kprintln!("[iommu] registers at {:#x} not mapped: {:?}", base, e);
                Translation::StaysOn
            }
        };
        match state {
            Translation::WasOff => kprintln!("[iommu] at {:#x}: translation off", base),
            Translation::SwitchedOff => kprintln!("[iommu] at {:#x}: translation was on, switched off", base),
            Translation::StaysOn => {
                kprintln!("[iommu] at {:#x}: translation stays on", base);
                DMA_USABLE.store(false, Ordering::Release);
            }
        }
    }
}

/// True while a device's bus address is the physical address: no IOMMU translates.
pub fn dma_usable() -> bool {
    DMA_USABLE.load(Ordering::Acquire)
}
