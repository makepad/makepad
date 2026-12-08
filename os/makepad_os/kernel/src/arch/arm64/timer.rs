//! ARM generic timer: `CNTVCT_EL0` is the monotonic clock (24 MHz on the RK3399), and the EL1
//! physical timer (`CNTP_*`, PPI 14 = interrupt 30) is the periodic tick.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};
use makepad_os_core::arm64::{next_timer_interval_ns, ns_to_ticks, ns_tval, ticks_to_ns, DEFAULT_TICK_NS, MIN_ONESHOT_NS};

/// When `CNTFRQ_EL0` reads 0 (firmware did not set it): the RK3399's crystal.
pub const RK3399_TIMER_HZ: u64 = 24_000_000;

static FREQ: AtomicU64 = AtomicU64::new(RK3399_TIMER_HZ);
static BOOT_TICKS: AtomicU64 = AtomicU64::new(0);
static TICK_MS: AtomicU64 = AtomicU64::new(0);
static TICKS: AtomicU64 = AtomicU64::new(0);

pub fn init() {
    let f: u64;
    // SAFETY: reading the counter frequency register.
    unsafe { asm!("mrs {}, cntfrq_el0", out(reg) f, options(nomem, nostack, preserves_flags)) };
    FREQ.store(if f == 0 { RK3399_TIMER_HZ } else { f & 0xFFFF_FFFF }, Ordering::Relaxed);
    BOOT_TICKS.store(counter(), Ordering::Relaxed);
}

pub fn freq_hz() -> u64 {
    FREQ.load(Ordering::Relaxed)
}

/// The virtual counter, ordered after earlier instructions.
pub fn counter() -> u64 {
    let t: u64;
    // SAFETY: reading the counter.
    unsafe { asm!("isb", "mrs {}, cntvct_el0", out(reg) t, options(nomem, nostack, preserves_flags)) };
    t
}

/// Nanoseconds since `init`.
pub fn monotonic_ns() -> u64 {
    ticks_to_ns(counter().wrapping_sub(BOOT_TICKS.load(Ordering::Relaxed)), freq_hz())
}

pub fn delay_us(us: u64) {
    let start = counter();
    let wait = ns_to_ticks(us.saturating_mul(1000), freq_hz());
    while counter().wrapping_sub(start) < wait {
        core::hint::spin_loop();
    }
}

/// Starts the periodic tick on this core every `ms`.
pub fn arm_tick_ms(ms: u64) {
    TICK_MS.store(ms, Ordering::Relaxed);
    arm_oneshot_ns(tick_ns());
}

pub fn tick_ns() -> u64 {
    let ms = TICK_MS.load(Ordering::Relaxed);
    if ms == 0 { DEFAULT_TICK_NS } else { ms.saturating_mul(1_000_000) }
}

pub fn rearm_for_deadline(deadline_ns: u64) {
    arm_oneshot_ns(next_timer_interval_ns(monotonic_ns(), tick_ns(), deadline_ns));
}

pub fn arm_oneshot_ns(ns: u64) {
    let tval = ns_tval(ns.max(MIN_ONESHOT_NS), freq_hz());
    // SAFETY: programming this core's EL1 physical timer.
    unsafe { asm!("msr cntp_tval_el0, {}", "mov {t}, #1", "msr cntp_ctl_el0, {t}", "isb", in(reg) u64::from(tval), t = out(reg) _, options(nomem, nostack)) };
}

pub fn stop() {
    // SAFETY: as above.
    unsafe { asm!("msr cntp_ctl_el0, xzr", "isb", options(nomem, nostack)) };
}

/// The tick interrupt: count it and schedule the next.
pub fn on_tick() {
    if super::core_index() == 0 { TICKS.fetch_add(1, Ordering::Relaxed); }
    let deadline_ns = super::sched_arm64::on_tick();
    rearm_for_deadline(deadline_ns);
}

pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}
