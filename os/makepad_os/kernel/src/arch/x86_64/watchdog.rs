//! Safety watchdogs:
//! 1. Per-core Hard-RT watchdog: an OsJit core's timer tick checks each Hard-RT core's TSC
//!    deadline and sends the one IPI an RT core ever gets only on miss.
//! 2. System return-to-Linux failsafe watchdog (`watchdog_secs=<N>` in `makepados.net`):
//!    counts down on the monotonic TSC AND, when an AMD FCH/EFCH SP5100 TCO hardware watchdog
//!    (`PCI 1022:790b` rev `>= 0x51`) is present, arms the silicon watchdog (+15 s grace past
//!    the software timer so `pstore` flushes cleanly first, while hardware still recovers a
//!    wedged CPU). Fed by authenticated/valid OTA commands and active Desklink traffic.

use super::idt::VEC_WATCHDOG;
use super::percpu::{self, cpu};
#[cfg(not(feature = "selftest"))]
use super::halt_forever;
use super::{apic, cli, hardware_reboot, rdtsc, time};
use core::fmt::Write;
use core::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use makepad_os_core::hal::{CoreRole, PageFlags, RtFaultReason, SafetyWatchdog};
use makepad_os_core::slab::MAX_CPUS;

static DEADLINE_TSC: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static TIMEOUT_TICKS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

// --- System return-to-Linux failsafe watchdog ---
static SYSTEM_TIMEOUT_SECS: AtomicU16 = AtomicU16::new(0);
static SYSTEM_TIMEOUT_TICKS: AtomicU64 = AtomicU64::new(0);
static SYSTEM_DEADLINE_TSC: AtomicU64 = AtomicU64::new(0);
/// Mapped MMIO base of the AMD EFCH SP5100 TCO watchdog (`0xFEB0_0000`), or 0 if absent/disabled.
static SP5100_MMIO_VA: AtomicU64 = AtomicU64::new(0);

const PCI_VENDOR_AMD: u16 = 0x1022;
const PCI_DEVICE_FCH_SMBUS: u16 = 0x790B;
const EFCH_MIN_REV: u8 = 0x51;
/// Modern AMD FCH/EFCH (Zen/AM4/AM5) TCO watchdog MMIO register block.
const EFCH_WDT_PHYS: u64 = 0xFEB0_0000;
const EFCH_WDT_CONTROL: u64 = 0x00;
const EFCH_WDT_COUNT: u64 = 0x04;
const WDT_START_STOP_BIT: u32 = 1 << 0;
const WDT_FIRED_BIT: u32 = 1 << 1;
const WDT_ACTION_RESET_BIT: u32 = 1 << 2; // 0 = reset, 1 = power off
const WDT_DISABLED_BIT: u32 = 1 << 3;
const WDT_TRIGGER_BIT: u32 = 1 << 7;
/// Extra hardware grace seconds beyond the software TSC timeout so `pstore` records cleanly
/// before silicon forces a hard reset.
const HW_GRACE_SECS: u32 = 15;

pub struct X64Watchdog;

impl SafetyWatchdog for X64Watchdog {
    fn arm_deadline_ns(&self, core_id: u32, timeout_ns: u64) {
        let ticks = time::ns_to_ticks(timeout_ns).max(1);
        TIMEOUT_TICKS[core_id as usize].store(ticks, Ordering::Release);
        DEADLINE_TSC[core_id as usize].store(rdtsc() + ticks, Ordering::Release);
    }

    fn kick(&self, core_id: u32) {
        let ticks = TIMEOUT_TICKS[core_id as usize].load(Ordering::Acquire);
        if ticks != 0 && DEADLINE_TSC[core_id as usize].load(Ordering::Acquire) != 0 {
            DEADLINE_TSC[core_id as usize].store(rdtsc() + ticks, Ordering::Release);
        }
    }

    fn disarm(&self, core_id: u32) {
        DEADLINE_TSC[core_id as usize].store(0, Ordering::Release);
    }

    /// Stops this core for good, with the reason on the serial line and in the crash log. A
    /// self-test build ends the run as failed; a production build leaves the other cores up.
    fn trigger_safe_stop(&self, reason: RtFaultReason) -> ! {
        crate::record_fatal(|w| {
            let _ = writeln!(w, "[SAFE-STOP] core={} reason={:?}", percpu::core_id(), reason);
        });
        #[cfg(feature = "selftest")]
        crate::dev::qemu_exit::exit(false);
        #[cfg(not(feature = "selftest"))]
        halt_forever()
    }
}

/// Probes for an AMD EFCH SP5100 TCO hardware watchdog (`1022:790b` rev `>= 0x51`) and, when
/// present and enabled by firmware, arms it for `hw_secs` with action=RESET.
fn probe_and_arm_sp5100(hw_secs: u32) -> bool {
    let count = crate::dev::pci::count();
    let has_efch = (0..count).any(|i| {
        crate::dev::pci::info(i).is_ok_and(|d| {
            d.vendor_id == PCI_VENDOR_AMD && d.device_id == PCI_DEVICE_FCH_SMBUS && d.rev_id >= EFCH_MIN_REV
        })
    });
    if !has_efch {
        return false;
    }
    let Ok(va) = crate::mm::vmm::map_mmio(EFCH_WDT_PHYS, 4096, PageFlags::CACHE_UC) else {
        return false;
    };
    let ctrl = unsafe { (va as *const u32).read_volatile() };
    if ctrl == u32::MAX || (ctrl & WDT_DISABLED_BIT) != 0 {
        return false;
    }
    let count_val = hw_secs.clamp(2, 0xFFFF);
    unsafe {
        // Clear any latched fired status, ensure reset action (bit 2 = 0), load count, start & trigger.
        let base_ctrl = (ctrl & !WDT_ACTION_RESET_BIT) | WDT_FIRED_BIT;
        ((va + EFCH_WDT_CONTROL) as *mut u32).write_volatile(base_ctrl);
        ((va + EFCH_WDT_COUNT) as *mut u32).write_volatile(count_val);
        ((va + EFCH_WDT_CONTROL) as *mut u32).write_volatile((ctrl & !WDT_ACTION_RESET_BIT) | WDT_START_STOP_BIT | WDT_TRIGGER_BIT);
    }
    SP5100_MMIO_VA.store(va, Ordering::Release);
    true
}

/// Disarms both the software TSC failsafe timer and, if armed, the AMD EFCH SP5100 hardware
/// watchdog. Lock-free and allocation-free (safe from `power_off` with IRQs off).
pub fn system_disarm() {
    SYSTEM_DEADLINE_TSC.store(0, Ordering::Release);
    SYSTEM_TIMEOUT_TICKS.store(0, Ordering::Release);
    SYSTEM_TIMEOUT_SECS.store(0, Ordering::Release);
    let va = SP5100_MMIO_VA.load(Ordering::Acquire);
    if va != 0 {
        unsafe {
            let ctrl_reg = (va + EFCH_WDT_CONTROL) as *mut u32;
            let ctrl = (ctrl_reg as *const u32).read_volatile();
            if ctrl != u32::MAX {
                // Stop timer (bit 0 = 0), preserve RW1C FIRED (bit 1 = 0), do not re-trigger (bit 7 = 0).
                ctrl_reg.write_volatile(ctrl & !(WDT_START_STOP_BIT | WDT_FIRED_BIT | WDT_TRIGGER_BIT));
                // Flush posted MMIO write before quiesce / S5 entry.
                let _ = (ctrl_reg as *const u32).read_volatile();
            }
        }
    }
}

/// Arms the system-level return-to-Linux failsafe watchdog (`secs == 0` disables it).
pub fn system_arm(secs: u16) {
    if secs == 0 {
        system_disarm();
        return;
    }
    let timeout_ns = u64::from(secs).saturating_mul(1_000_000_000);
    let ticks = time::ns_to_ticks(timeout_ns).max(1);
    SYSTEM_TIMEOUT_SECS.store(secs, Ordering::Release);
    SYSTEM_TIMEOUT_TICKS.store(ticks, Ordering::Release);
    SYSTEM_DEADLINE_TSC.store(rdtsc().saturating_add(ticks), Ordering::Release);
    let hw_secs = u32::from(secs).saturating_add(HW_GRACE_SECS).min(0xFFFF);
    let hw_active = probe_and_arm_sp5100(hw_secs);
    if hw_active {
        kprintln!("[watchdog] return-to-Linux failsafe armed: {}s (hw=sp5100_tco {}s at {:#x})", secs, hw_secs, EFCH_WDT_PHYS);
    } else {
        kprintln!("[watchdog] return-to-Linux failsafe armed: {}s (sw-tsc)", secs);
    }
}

/// Extends the system return-to-Linux failsafe watchdog by its configured interval (no-op when
/// disarmed). Safe to call from any thread.
pub fn system_feed() {
    let ticks = SYSTEM_TIMEOUT_TICKS.load(Ordering::Acquire);
    if ticks == 0 || SYSTEM_DEADLINE_TSC.load(Ordering::Acquire) == 0 {
        return;
    }
    SYSTEM_DEADLINE_TSC.store(rdtsc().saturating_add(ticks), Ordering::Release);
    let va = SP5100_MMIO_VA.load(Ordering::Acquire);
    if va != 0 {
        unsafe {
            let ctrl = ((va + EFCH_WDT_CONTROL) as *const u32).read_volatile();
            if ctrl != u32::MAX {
                ((va + EFCH_WDT_CONTROL) as *mut u32).write_volatile((ctrl & !WDT_ACTION_RESET_BIT) | WDT_START_STOP_BIT | WDT_TRIGGER_BIT);
            }
        }
    }
}

#[cfg(feature = "selftest")]
pub fn is_armed(core_id: u32) -> bool {
    DEADLINE_TSC[core_id as usize].load(Ordering::Acquire) != 0
}

fn trigger_system_reboot(secs: u16) -> ! {
    cli();
    crate::dev::console::fatal_begin();
    crate::record_fatal(|w| {
        let _ = writeln!(w, "[WATCHDOG] return-to-Linux failsafe expired after {}s; rebooting", secs);
    });
    hardware_reboot()
}

/// Called from an OsJit core's timer tick: an RT core that missed its deadline gets the
/// watchdog IPI, once; and an expired system return-to-Linux watchdog records to `pstore` and
/// reboots immediately.
pub fn check_from_tick() {
    let now = rdtsc();
    for core in 0..percpu::cpu_count() {
        if cpu(core).role() != CoreRole::HardRt {
            continue;
        }
        let deadline = DEADLINE_TSC[core as usize].load(Ordering::Acquire);
        if deadline != 0 && now > deadline && DEADLINE_TSC[core as usize].compare_exchange(deadline, 0, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
            apic::send_ipi(core, VEC_WATCHDOG);
        }
    }
    let sys_deadline = SYSTEM_DEADLINE_TSC.load(Ordering::Acquire);
    if sys_deadline != 0 && now > sys_deadline && SYSTEM_DEADLINE_TSC.compare_exchange(sys_deadline, 0, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
        let secs = SYSTEM_TIMEOUT_SECS.load(Ordering::Acquire);
        trigger_system_reboot(secs);
    }
}
