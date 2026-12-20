//! ARM64 direct mapping, bootstrap table layout and cache maintenance.
use super::RacyCell;
use core::arch::asm;
use makepad_os_core::abi::VA_HHDM_BASE;
#[cfg(not(feature = "board-apple"))]
pub use super::rk3399_mmu::*;

pub const OFF_L0_LO: usize = 0x0000;
pub const OFF_L1_LO: usize = 0x1000;
pub const OFF_L2_LO: usize = 0x2000;
pub const OFF_L0_HI: usize = 0x6000;
pub const OFF_L1_KERNEL: usize = 0x7000;
pub const OFF_L2_KERNEL: usize = 0x8000;
pub const OFF_L3_KERNEL: usize = 0x9000;

pub(super) type Table = [u64; 512];

/// The tables `entry` builds before the MMU is on.
#[repr(C, align(4096))]
pub struct BootTables {
    pub l0_lo: Table,
    pub l1_lo: Table,
    pub l2_lo: [Table; 4],
    pub l0_hi: Table,
    pub l1_kernel: Table,
    pub l2_kernel: Table,
    pub l3_kernel: [Table; 8],
}

pub static BOOT_TABLES: RacyCell<BootTables> = RacyCell::new(BootTables {
    l0_lo: [0; 512],
    l1_lo: [0; 512],
    l2_lo: [[0; 512]; 4],
    l0_hi: [0; 512],
    l1_kernel: [0; 512],
    l2_kernel: [0; 512],
    l3_kernel: [[0; 512]; 8],
});

pub fn phys_to_virt(pa: u64) -> u64 {
    VA_HHDM_BASE + pa
}

fn dline() -> usize {
    let ctr: usize;
    // SAFETY: reading the cache type register.
    unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags)) };
    4 << ((ctr >> 16) & 0xF)
}

macro_rules! dcache_op {
    ($name:ident, $op:literal, $doc:literal) => {
        #[doc = $doc]
        pub fn $name(va: u64, len: usize) {
            let line = dline();
            let end = va as usize + len;
            let mut a = va as usize & !(line - 1);
            while a < end {
                // SAFETY: cache maintenance by VA of mapped memory.
                unsafe { asm!(concat!("dc ", $op, ", {}"), in(reg) a, options(nostack, preserves_flags)) };
                a += line;
            }
            // SAFETY: a barrier.
            unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
        }
    };
}

#[cfg(not(feature = "board-apple"))]
dcache_op!(dcache_clean_invalidate_range, "civac", "Writes back and drops the lines over `[va, va + len)` (`dc civac`).");
dcache_op!(dcache_clean_range, "cvac", "Writes back the lines over `[va, va + len)` to the point of coherency (`dc cvac`), before a device reads them.");
dcache_op!(dcache_clean_pou_range, "cvau", "Writes back lines to the point of unification (`dc cvau`) for instruction fetch.");
#[cfg(not(feature = "board-apple"))]
dcache_op!(dcache_invalidate_range, "ivac", "Drops the lines over `[va, va + len)` (`dc ivac`), before the CPU reads what a device wrote. Partial lines at the ends are lost: buffers are line-aligned.");

/// Invalidates instruction caches across the inner-shareable domain after code is clean to PoU.
pub fn icache_invalidate_all() {
    // SAFETY: cache maintenance for instruction-fetch visibility.
    unsafe { asm!("dsb ish", "ic ialluis", "dsb ish", "isb", options(nostack, preserves_flags)) };
}

/// Makes freshly written code visible to instruction fetch on every core.
pub fn icache_sync_range(va: u64, len: usize) {
    use makepad_os_core::hal::{Arch, VirtAddr};
    // SAFETY: the range is mapped (the caller's contract).
    unsafe { super::Arm64::icache_sync_range(VirtAddr(va), len) }
}
