//! ARM generic timer: `CNTVCT_EL0` is the monotonic clock (24 MHz on the RK3399), and the EL1
//! physical timer (`CNTP_*`, PPI 14 = interrupt 30) is each core's one-shot there. On Apple
//! with E2H and TGE, the same control and reload accesses target CNTHP_EL2 (host FIQ).

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};
use makepad_os_core::arm64::{ns_to_ticks, ns_tval, ticks_to_ns, DEFAULT_TICK_NS, MIN_ONESHOT_NS};
use makepad_os_core::safe_hw::wait_ticks;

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
#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "one counter read after an ISB"))]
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

/// Busy-waits `us` microseconds, or a moment if the counter stands still. Where the time matters,
/// use [`try_delay_us`].
pub fn delay_us(us: u64) {
    let _ = try_delay_us(us);
}

/// Busy-waits `us` microseconds. `false` if the counter stands still, so the time has not passed.
#[must_use]
pub fn try_delay_us(us: u64) -> bool {
    wait_ticks(counter, ns_to_ticks(us.saturating_mul(1000), freq_hz()))
}

/// Sets the tick length, and starts it on this core. It repeats until the scheduler is up, which
/// from then on programs what each core needs (`sched_arm64::program_timer`).
pub fn arm_tick_ms(ms: u64) {
    TICK_MS.store(ms, Ordering::Relaxed);
    arm_oneshot_ns(tick_ns());
}

pub fn tick_ns() -> u64 {
    let ms = TICK_MS.load(Ordering::Relaxed);
    if ms == 0 { DEFAULT_TICK_NS } else { ms.saturating_mul(1_000_000) }
}

/// Programs this core's timer for the absolute `deadline_ns`, `u64::MAX` for none. An interrupt
/// can come early: a one-shot has a longest interval. `now` is from just before: a caller that leaves
/// a passed deadline alone decides by the same time.
pub fn program(deadline_ns: u64, now: u64) {
    #[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
    let deadline_ns = crate::executive::timer::fold(deadline_ns, now);
    if deadline_ns == u64::MAX { stop() } else { arm_oneshot_ns(deadline_ns.saturating_sub(now)) }
}

/// The absolute deadline each core's timer is programmed for, so an executive deadline that is
/// not earlier never postpones it.
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
static ARMED_NS: [AtomicU64; super::MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; super::MAX_CPUS];

/// The longest one-shot the relative reload can hold: `TVAL` is a signed 32-bit count.
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
pub fn max_oneshot_ns() -> u64 {
    ticks_to_ns(i32::MAX as u64, freq_hz())
}

/// Programs this core's timer for the absolute `deadline_ns` when that is earlier than what it
/// waits for: the executive's one-shot hook. The guest writes the compare value itself
/// (`CNTV_CVAL_EL0`), which counts as `counter` does; the physical timer may be offset from
/// it, so there the relative reload is used.
#[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "two system-register writes"))]
pub fn arm_earlier_at(deadline_ns: u64) {
    use makepad_os_core::hal::Arch;
    let saved = super::Arm64::disable_irqs();
    let armed = &ARMED_NS[super::core_index()];
    if deadline_ns < armed.load(Ordering::Relaxed) {
        #[cfg(feature = "board-virt")]
        {
            let at_ns = deadline_ns.max(monotonic_ns().saturating_add(MIN_ONESHOT_NS));
            let cval = BOOT_TICKS.load(Ordering::Relaxed).wrapping_add(ns_to_ticks(at_ns, freq_hz()));
            // SAFETY: programs this core's virtual timer compare value and enables it, unmasked;
            // its interrupt is the tick's (PPI 11), which the tick handler already serves.
            unsafe { asm!("msr cntv_cval_el0, {}", "mov {t}, #1", "msr cntv_ctl_el0, {t}", "isb", in(reg) cval, t = out(reg) _, options(nomem, nostack)) };
            armed.store(at_ns, Ordering::Relaxed);
        }
        #[cfg(not(feature = "board-virt"))]
        arm_oneshot_ns(deadline_ns.saturating_sub(monotonic_ns()));
    }
    super::Arm64::restore_irqs(saved);
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "two system-register writes"))]
pub fn arm_oneshot_ns(ns: u64) {
    let tval = ns_tval(ns.max(MIN_ONESHOT_NS), freq_hz());
    #[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
    ARMED_NS[super::core_index()].store(monotonic_ns().saturating_add(ticks_to_ns(u64::from(tval), freq_hz())), Ordering::Relaxed);
    // SAFETY: program this core's timer. The VM receives CNTV on PPI 11.
    #[cfg(feature = "board-virt")]
    unsafe { asm!("msr cntv_tval_el0, {}", "mov {t}, #1", "msr cntv_ctl_el0, {t}", "isb", in(reg) u64::from(tval), t = out(reg) _, options(nomem, nostack)) };
    #[cfg(not(feature = "board-virt"))]
    unsafe { asm!("msr cntp_tval_el0, {}", "mov {t}, #1", "msr cntp_ctl_el0, {t}", "isb", in(reg) u64::from(tval), t = out(reg) _, options(nomem, nostack)) };
}

pub fn stop() {
    #[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
    ARMED_NS[super::core_index()].store(u64::MAX, Ordering::Relaxed);
    // SAFETY: as above.
    #[cfg(feature = "board-virt")]
    unsafe { asm!("msr cntv_ctl_el0, xzr", "isb", options(nomem, nostack)) };
    #[cfg(not(feature = "board-virt"))]
    unsafe { asm!("msr cntp_ctl_el0, xzr", "isb", options(nomem, nostack)) };
}

/// The timer interrupt: count it, serve what is due and program the next.
#[cfg_attr(relax, makepad::irq_context)]
pub fn on_tick() {
    if super::core_index() == 0 { TICKS.fetch_add(1, Ordering::Relaxed); }
    #[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
    crate::executive::timer::expire(monotonic_ns());
    super::sched_arm64::on_tick();
}

pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}
