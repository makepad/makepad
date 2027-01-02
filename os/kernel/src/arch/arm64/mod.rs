//! ARM64 entry drops to EL1, enables the selected translation granule and
//! jumps to the high half. Each board owns device discovery, interrupt
//! setup and boot media. The Arch primitives and PAL are shared.

mod board;
#[cfg_attr(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))), path = "board/rpi5/store.rs")]
#[cfg_attr(feature = "board-rk3566", path = "board/rk3566/store.rs")]
mod boot_store;
// The shared PAL and loader still refer to the first 4 KiB board's service names.
#[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
use board::rpi5::{self as rk3399_boot, console as dho900_display, console as pstore_console, peripherals as dho900_hw};
#[cfg(feature = "board-rk3566")]
use board::rk3566::{self as rk3399_boot, headless as dho900_display, headless as dho900_hw, headless as pstore_console};
mod ota_patch;
mod raw_net;
mod run_queue;
mod usb_platform;
mod update;
pub mod context;
pub mod sched_arm64;
#[cfg(feature = "board-apple")]
#[path = "board/apple/apple_aic.rs"]
pub mod apple_aic;
#[cfg(feature = "board-apple")]
#[path = "board/apple/apple_boot.rs"]
pub mod apple_boot;
#[cfg(feature = "board-apple")]
#[path = "board/apple/apple_cpu_dvfs.rs"]
pub mod apple_cpu_dvfs;
#[cfg(feature = "board-apple")]
#[path = "board/apple/apple_mmu.rs"]
pub mod apple_mmu;
#[cfg(feature = "board-apple")]
#[path = "board/apple/apple_kexec.rs"]
pub mod apple_kexec;
#[cfg(feature = "board-apple")]
#[path = "board/apple/apple_uart.rs"]
pub mod apple_uart;
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
#[path = "board/rk3399/dho900_display.rs"]
mod dho900_display;
mod boot_prof;
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
#[path = "board/rk3399/dho900_hw.rs"]
mod dho900_hw;
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
#[path = "board/rk3399/dwc3_usb.rs"]
mod dwc3_usb;
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
#[path = "board/rk3399/dwc3_gadget.rs"]
mod dwc3_gadget;
pub mod entry;
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
#[path = "board/rk3399/gmac_safe.rs"]
mod gmac_safe;
mod hv_pal;
#[cfg(feature = "board-apple")]
mod apple_el2;
pub mod irq;
mod jit_image_load;
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
#[path = "board/rk3399/kexec.rs"]
mod kexec;
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
#[path = "board/rk3399/ota_safe.rs"]
mod ota_safe;
pub mod mm_heap;
#[cfg(not(feature = "board-apple"))]
#[path = "board/rk3399/mmu.rs"]
mod rk3399_mmu;
pub mod mmu;
pub mod pal_arm64;
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
#[path = "board/rk3399/pstore_console.rs"]
mod pstore_console;
pub mod psci;
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
#[path = "board/rk3399/rk3399_boot.rs"]
pub mod rk3399_boot;
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
#[path = "board/rk3399/rk3399_sd.rs"]
mod rk3399_sd;
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
#[path = "board/rk3399/sd_idmac_mem.rs"]
mod sd_idmac_mem;
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
#[path = "board/rk3399/vepu.rs"]
mod vepu;
#[cfg(feature = "board-apple")]
mod reclaim;
mod store_mmap;
pub mod timer;
#[cfg(feature = "uart8250")]
pub mod uart8250;
#[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
pub(crate) use board::rpi5::console as uart8250;
pub mod vectors;

use core::arch::asm;
use core::cell::UnsafeCell;
use makepad_os_core::arm64::tlbi_operand;
use makepad_os_core::hal::{Arch, VirtAddr};
use makepad_os_core::lockdep::LockCheckState;

/// The most cores the kernel keeps per-core state for (the RK3399 has six, Apple M-series
/// parts ten or more). Matches the core crate's per-CPU slab caches.
pub const MAX_CPUS: usize = 64;
const _: () = assert!(MAX_CPUS == makepad_os_core::slab::MAX_CPUS);
static LOCK_STATE: [LockCheckState; MAX_CPUS] = [const { LockCheckState::new() }; MAX_CPUS];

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
#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "one system-register read"))]
pub fn core_index() -> usize {
    let slot: usize;
    // SAFETY: reading a system register.
    unsafe { asm!("mrs {}, tpidr_el1", out(reg) slot, options(nomem, nostack, preserves_flags)) };
    slot
}

pub struct Arm64;

impl Arm64 {
    /// True when the interrupt class used by the scheduler (FIQ on `page-16k` Apple Silicon,
    /// IRQ+FIQ on GIC targets) was unmasked in `spsr`.
    #[inline]
    pub const fn spsr_irqs_enabled(spsr: u64) -> bool {
        #[cfg(feature = "board-apple")]
        { spsr & (1 << 6) == 0 }
        #[cfg(not(feature = "board-apple"))]
        { spsr & (3 << 6) == 0 }
    }

    /// Return with scheduler interrupts enabled and the registered peripheral policy.
    #[inline]
    pub fn spsr_enable_irqs(spsr: u64) -> u64 {
        #[cfg(feature = "board-apple")]
        {
            if apple_aic::media::ready() { spsr & !(3 << 6) }
            else { (spsr | (1 << 7)) & !(1 << 6) }
        }
        #[cfg(not(feature = "board-apple"))]
        { spsr & !(3 << 6) }
    }
}

impl Arch for Arm64 {
    /// Apple Silicon runs a 16 KiB translation granule; everything else here uses 4 KiB.
    const PAGE_SIZE: usize = if cfg!(feature = "board-apple") { 16384 } else { 4096 };
    const PAGE_SHIFT: usize = if cfg!(feature = "board-apple") { 14 } else { 12 };

    fn read_timestamp_ticks() -> u64 {
        let ticks: u64;
        unsafe { asm!("mrs {}, cntvct_el0", out(reg) ticks, options(nomem, nostack, preserves_flags)) }
        ticks
    }

    fn pause() {
        unsafe { asm!("yield", options(nomem, nostack, preserves_flags)) }
    }

    fn halt() {
        // On locked Apple M4+ (`page-16k`), `wfi` enters deep sleep and drops CPU state; `wfe`
        // still wakes on every unmasked IRQ/FIQ and `sev`.
        #[cfg(feature = "board-apple")]
        unsafe { asm!("wfe", options(nomem, nostack, preserves_flags)) }
        #[cfg(not(feature = "board-apple"))]
        unsafe { asm!("wfi", options(nomem, nostack, preserves_flags)) }
    }

    /// Masks IRQ and FIQ (Apple Silicon delivers its timer and fast IPIs as FIQs) and returns
    /// their previous mask bits.
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "reads DAIF and masks IRQ and FIQ"))]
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
    #[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "writes the paired DAIF bits back"))]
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
        // Apple timer and IPI sources use FIQ. Only allow IRQ after AIC registration.
        #[cfg(feature = "board-apple")]
        if !apple_aic::media::ready() {
            unsafe { asm!("msr daifclr, #1", options(nostack, preserves_flags)) }
            return;
        }
        unsafe { asm!("msr daifclr, #3", options(nostack, preserves_flags)) }
    }

    /// The core's slot, not its MPIDR: the RK3399's cores sit in two clusters (Aff1 0 and 1)
    /// whose Aff0 numbers repeat.
    fn local_core_id() -> u32 {
        core_index() as u32
    }

    #[inline]
    fn lock_state() -> Option<&'static LockCheckState> {
        // Entry installs the boot or secondary slot in TPIDR_EL1 before calling Rust.
        Some(&LOCK_STATE[core_index()])
    }

    #[inline]
    fn in_rt_mode() -> bool {
        sched_arm64::thread_is_rt() != 0
    }

    unsafe fn tlb_invalidate_page(va: VirtAddr) {
        // Publish the PTE before invalidating across all ASIDs in the inner-shareable domain.
        asm!("dsb ishst", "tlbi vaae1is, {}", "dsb ish", "isb", in(reg) tlbi_operand(va.0), options(nostack, preserves_flags))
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
