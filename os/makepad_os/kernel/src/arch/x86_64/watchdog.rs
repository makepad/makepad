//! Safety watchdog for Hard-RT cores. A deadline is a TSC value per core; an OsJit core's timer
//! tick checks it and, only when it was missed, sends the one IPI an RT core ever gets. In
//! normal operation the RT core receives nothing.

use super::idt::VEC_WATCHDOG;
use super::percpu::{self, cpu};
#[cfg(not(feature = "selftest"))]
use super::halt_forever;
use super::{apic, rdtsc, time};
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering};
use makepad_os_core::hal::{CoreRole, RtFaultReason, SafetyWatchdog};
use makepad_os_core::slab::MAX_CPUS;

static DEADLINE_TSC: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static TIMEOUT_TICKS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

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

#[cfg(feature = "selftest")]
pub fn is_armed(core_id: u32) -> bool {
    DEADLINE_TSC[core_id as usize].load(Ordering::Acquire) != 0
}

/// Called from an OsJit core's timer tick: an RT core that missed its deadline gets the
/// watchdog IPI, once.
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
}
