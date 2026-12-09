//! ARM64 board entry selects Apple Silicon or Rockchip RK3399 from the device tree. `entry` drops to EL1, turns the MMU on
//! and jumps to the high half; `rk3399_boot` maps the device window, turns the fan on, brings
//! up the console, memory, the GICv3, the timer, the TSADC shutdown and the other cores, mounts
//! the store and builds the `KernelPalTable` (`pal_arm64`). The `Arch` primitives below serve
//! every arm64 board.

pub mod context;
pub mod sched_arm64;
pub mod apple_aic;
pub mod apple_boot;
pub mod apple_mmu;
pub mod apple_kexec;
pub mod apple_uart;
mod dho900_display;
mod boot_prof;
mod dho900_hw;
mod dwc3_usb;
pub mod entry;
mod gmac_safe;
pub mod irq;
mod jit_image_load;
mod kexec;
mod ota_safe;
pub mod mm_heap;
pub mod mmu;
pub mod pal_arm64;
mod pstore_console;
pub mod psci;
pub mod rk3399_boot;
mod rk3399_sd;
mod sd_idmac_mem;
mod store_mmap;
pub mod timer;
pub mod uart8250;
pub mod vectors;

use core::arch::asm;
use core::cell::UnsafeCell;
use makepad_os_core::hal::{Arch, VirtAddr};

/// The most cores the kernel keeps per-core state for (the RK3399 has six, Apple M-series
/// parts ten or more). Matches the core crate's per-CPU slab caches.
pub const MAX_CPUS: usize = 64;
const _: () = assert!(MAX_CPUS == makepad_os_core::slab::MAX_CPUS);

/// `DAIF.F` (bit 6) and `DAIF.I` (bit 7): the FIQ and IRQ masks.
const DAIF_IRQ_FIQ_MASK: usize = 0b11 << 6;

/// A static the boot code shares with assembly and with code that runs before other cores do;
/// each user says why its access is exclusive.
#[repr(transparent)]
pub struct RacyCell<T>(UnsafeCell<T>);

// SAFETY: every access is justified at its use (boot-time only, or per-core disjoint).
unsafe impl<T> Sync for RacyCell<T> {}

impl<T> RacyCell<T> {
    pub const fn new(v: T) -> Self {
        Self(UnsafeCell::new(v))
    }
    pub const fn get(&self) -> *mut T {
        self.0.get()
    }
}

/// This core's slot (0 the boot core), which the entry code keeps in `TPIDR_EL1`.
pub fn core_index() -> usize {
    let slot: usize;
    // SAFETY: reading a system register.
    unsafe { asm!("mrs {}, tpidr_el1", out(reg) slot, options(nomem, nostack, preserves_flags)) };
    slot
}

pub struct Arm64;

impl Arch for Arm64 {
    /// Apple Silicon runs a 16 KiB translation granule; everything else here uses 4 KiB.
    const PAGE_SIZE: usize = if cfg!(feature = "page-16k") { 16384 } else { 4096 };
    const PAGE_SHIFT: usize = if cfg!(feature = "page-16k") { 14 } else { 12 };

    fn read_timestamp_ticks() -> u64 {
        let ticks: u64;
        unsafe { asm!("mrs {}, cntvct_el0", out(reg) ticks, options(nomem, nostack, preserves_flags)) }
        ticks
    }

    fn pause() {
        unsafe { asm!("yield", options(nomem, nostack, preserves_flags)) }
    }

    fn halt() {
        unsafe { asm!("wfi", options(nomem, nostack, preserves_flags)) }
    }

    /// Masks IRQ and FIQ (Apple Silicon delivers its timer and fast IPIs as FIQs) and returns
    /// their previous mask bits.
    #[inline]
    fn disable_irqs() -> usize {
        let daif: usize;
        // SAFETY: reads DAIF and masks both IRQ (#2) and FIQ (#1); omitting `nomem` acts as a
        // compiler barrier, so per-CPU loads and stores stay inside the masked section.
        unsafe {
            asm!(
                "mrs {0}, daif",
                "msr daifset, #3",
                out(reg) daif,
                options(nostack, preserves_flags)
            );
        }
        daif & DAIF_IRQ_FIQ_MASK
    }

    /// Restores IRQ/FIQ masking from a paired `disable_irqs()` call: both `I` and `F` are masked
    /// at entry, so only the bits that were clear in `saved` are cleared. `D` and `A` are never
    /// touched (no `msr daif, saved`).
    #[inline]
    fn restore_irqs(saved: usize) {
        let clear_i = (saved & (1 << 7)) == 0;
        let clear_f = (saved & (1 << 6)) == 0;
        // SAFETY: unmasks only the IRQ/FIQ bits that were clear in `saved`, leaving D/A
        // untouched; omitting `nomem` acts as a compiler barrier.
        unsafe {
            match (clear_i, clear_f) {
                (true, true) => asm!("msr daifclr, #3", options(nostack, preserves_flags)),
                (true, false) => asm!("msr daifclr, #2", options(nostack, preserves_flags)),
                (false, true) => asm!("msr daifclr, #1", options(nostack, preserves_flags)),
                // Nested restore: still a compiler release barrier.
                (false, false) => core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::Release),
            }
        }
    }

    #[inline]
    fn enable_irqs() {
        // SAFETY: unmasks both IRQ and FIQ; omitting `nomem` acts as a compiler barrier.
        unsafe { asm!("msr daifclr, #3", options(nostack, preserves_flags)) }
    }

    /// The core's slot, not its MPIDR: the RK3399's cores sit in two clusters (Aff1 0 and 1)
    /// whose Aff0 numbers repeat.
    fn local_core_id() -> u32 {
        core_index() as u32
    }

    unsafe fn tlb_invalidate_page(va: VirtAddr) {
        // All ASIDs, every core of the inner-shareable domain. The operand is the page number.
        asm!("tlbi vaae1is, {}", "dsb ish", "isb", in(reg) va.0 >> 12, options(nostack, preserves_flags))
    }

    /// Makes the instruction cache see code just written: clean the data cache to the point of
    /// unification, then invalidate the instruction cache, by the line sizes `CTR_EL0` reports.
    unsafe fn icache_sync_range(va: VirtAddr, len: usize) {
        let (start, end) = (va.0 as usize, va.0 as usize + len);
        let ctr: usize;
        asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags));
        let dline = 4usize << ((ctr >> 16) & 0xF);
        let iline = 4usize << (ctr & 0xF);
        let mut a = start & !(dline - 1);
        while a < end {
            asm!("dc cvau, {}", in(reg) a, options(nostack, preserves_flags));
            a += dline;
        }
        asm!("dsb ish", options(nostack, preserves_flags));
        let mut a = start & !(iline - 1);
        while a < end {
            asm!("ic ivau, {}", in(reg) a, options(nostack, preserves_flags));
            a += iline;
        }
        asm!("dsb ish", "isb", options(nostack, preserves_flags));
    }
}
