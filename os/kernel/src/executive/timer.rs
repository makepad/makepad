//! Per-core executive timers on the one monotonic nanosecond timeline:
//! `makepad_os_core::timer::TimerQueue` bound to each architecture's one-shot timer.
//!
//! Each core owns one queue, touched only by that core with its interrupts masked, so arming
//! and expiring take no lock. The queue adds no tick: the scheduler keeps its preemption tick,
//! and whenever a core reprograms its timer the earliest executive deadline is folded in
//! ([`fold`]), so the core wakes for whichever comes first. Arming a deadline earlier than the
//! programmed one reprograms the hardware at once; an idle queue programs nothing.
//!
//! The one-shot hooks: x86_64 reloads the calibrated local APIC timer in one-shot mode; the
//! arm64 GIC boards write the generic timer, the virtual one its absolute compare value
//! (`CNTV_CVAL_EL0`, the guest's timer). Late expiries and clock regressions are counted per
//! core, readable from any core ([`stats`]), and each one writes a flight record.

use crate::arch::CurrentArch;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};
use makepad_os_core::drv::irq::RouteId;
use makepad_os_core::drv::resources::Generation;
use makepad_os_core::flight_format::event_tag;
use makepad_os_core::flight_ring::FlightEvent;
use makepad_os_core::hal::Arch;
use makepad_os_core::timer::{Expired, HwTimerLimits, TimerError, TimerProgram, TimerQueue, TimerStats, DEFAULT_LATE_THRESHOLD_NS, MIN_ONESHOT_NS};

/// Armed timers per core. A full queue refuses the arm; its caller falls back.
const SLOTS: usize = 32;
/// Timers one interrupt expires; the rest are due at once on the next programming.
const EXPIRE_BATCH: usize = 8;
const MAX_CPUS: usize = makepad_os_core::slab::MAX_CPUS;

/// The flight-ring source of the executive's timer records; the detail is the core.
pub const FLIGHT_SOURCE: u16 = 0x4558;
const FLIGHT_LATE: u16 = 1;
const FLIGHT_CLOCK_REGRESSION: u16 = 2;

/// What an expiry does. Encoded into the queue's payload word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// Unmask a device line the storm governor throttled, if its route still belongs to
    /// `generation` ([`event_generation`]).
    IrqUnthrottle { route: RouteId, generation: u64 },
    /// The boot self-test's probe.
    #[cfg(feature = "selftest")]
    Probe(u32),
}

/// The part of a device generation an event keeps: 40 bits beside the 16-bit route.
pub const fn event_generation(generation: Generation) -> u64 {
    generation.0 & ((1 << 40) - 1)
}

impl Event {
    pub const fn unthrottle(route: RouteId, generation: Generation) -> Self {
        Self::IrqUnthrottle { route, generation: event_generation(generation) }
    }

    const fn encode(self) -> u64 {
        match self {
            Self::IrqUnthrottle { route, generation } => 1 << 56 | generation << 16 | route.0 as u64,
            #[cfg(feature = "selftest")]
            Self::Probe(n) => 2 << 56 | n as u64,
        }
    }

    const fn decode(payload: u64) -> Option<Self> {
        match payload >> 56 {
            1 => Some(Self::IrqUnthrottle { route: RouteId(payload as u16), generation: payload >> 16 & ((1 << 40) - 1) }),
            #[cfg(feature = "selftest")]
            2 => Some(Self::Probe(payload as u32)),
            _ => None,
        }
    }
}

struct CoreTimers {
    queue: UnsafeCell<TimerQueue<SLOTS>>,
    expired: AtomicU64,
    late: AtomicU64,
    max_lateness_ns: AtomicU64,
    clock_regressions: AtomicU64,
}

// SAFETY: `queue` is reached only through `local`, by its own core with interrupts masked; the
// counters are atomics any core may read.
unsafe impl Sync for CoreTimers {}

impl CoreTimers {
    const fn new() -> Self {
        Self {
            queue: UnsafeCell::new(TimerQueue::new()),
            expired: AtomicU64::new(0),
            late: AtomicU64::new(0),
            max_lateness_ns: AtomicU64::new(0),
            clock_regressions: AtomicU64::new(0),
        }
    }
}

static CORES: [CoreTimers; MAX_CPUS] = [const { CoreTimers::new() }; MAX_CPUS];

fn core_index() -> usize {
    #[cfg(target_arch = "x86_64")]
    { crate::arch::x86_64::percpu::core_id() as usize }
    #[cfg(target_arch = "aarch64")]
    { crate::arch::arm64::core_index() }
}

/// Runs `f` on this core's queue with interrupts masked.
fn local<R>(f: impl FnOnce(&mut TimerQueue<SLOTS>, &CoreTimers, usize) -> R) -> R {
    let saved = CurrentArch::disable_irqs();
    let index = core_index();
    let core = &CORES[index];
    // SAFETY: interrupts are masked and no other core reaches this entry, so this is the only
    // reference to the queue while `f` runs; `f` never calls back into this module.
    let result = f(unsafe { &mut *core.queue.get() }, core, index);
    CurrentArch::restore_irqs(saved);
    result
}

/// Arms `event` for the absolute `deadline_ns` on this core, and reprograms the core's timer
/// when the deadline is earlier than what it waits for.
pub fn arm(deadline_ns: u64, event: Event) -> Result<(), TimerError> {
    local(|queue, _, _| queue.arm(deadline_ns, event.encode()))?;
    hw::arm_earlier(deadline_ns);
    Ok(())
}

/// The timer interrupt: expires this core's due timers (a bounded batch) and runs them after
/// the queue is released, so an expiry may arm again.
#[cfg_attr(relax, makepad::irq_context)]
pub fn expire(now_ns: u64) {
    let mut due = [None::<Expired>; EXPIRE_BATCH];
    local(|queue, core, index| {
        let regressions = queue.stats().clock_regressions;
        let mut n = 0;
        queue.expire(now_ns, EXPIRE_BATCH, |e| {
            due[n] = Some(e);
            n += 1;
        });
        publish(queue.stats(), core, index, regressions, now_ns);
    });
    for expired in due.iter().flatten() {
        if expired.lateness_ns > DEFAULT_LATE_THRESHOLD_NS {
            let tag = event_tag(FLIGHT_SOURCE, FLIGHT_LATE, core_index() as u32);
            crate::drv::record_event(FlightEvent { tsc_ns: now_ns, tag, arg0: expired.lateness_ns, arg1: expired.deadline_ns });
        }
        match Event::decode(expired.payload) {
            Some(Event::IrqUnthrottle { route, generation }) => crate::drv::irq::on_unthrottle(route, generation),
            #[cfg(feature = "selftest")]
            Some(Event::Probe(n)) => PROBE_FIRED.store(u64::from(n), Ordering::Release),
            None => {}
        }
    }
}

fn publish(stats: TimerStats, core: &CoreTimers, index: usize, regressions_before: u64, now_ns: u64) {
    core.expired.store(stats.expired, Ordering::Relaxed);
    core.late.store(stats.late_over_threshold, Ordering::Relaxed);
    core.max_lateness_ns.store(stats.max_lateness_ns, Ordering::Relaxed);
    core.clock_regressions.store(stats.clock_regressions, Ordering::Relaxed);
    if stats.clock_regressions != regressions_before {
        let tag = event_tag(FLIGHT_SOURCE, FLIGHT_CLOCK_REGRESSION, index as u32);
        crate::drv::record_event(FlightEvent { tsc_ns: now_ns, tag, arg0: stats.clock_regressions, arg1: 0 });
    }
}

/// The deadline to program this core's timer for: the scheduler's `sched_deadline_ns`, or the
/// earliest executive deadline when that comes first. Due timers left by a full batch fire at
/// once (the architecture clamps a past deadline to its minimum one-shot).
pub fn fold(sched_deadline_ns: u64, now_ns: u64) -> u64 {
    match local(|queue, _, _| queue.program(now_ns, hw::limits())) {
        TimerProgram::Idle => sched_deadline_ns,
        TimerProgram::FireNow => now_ns.min(sched_deadline_ns),
        TimerProgram::OneShot { at_ns, .. } => at_ns.min(sched_deadline_ns),
    }
}

/// Expiries, late ones and clock regressions over every core, and the worst lateness seen.
#[cfg(any(target_arch = "x86_64", feature = "board-virt"))]
pub fn stats() -> TimerStats {
    let mut total = TimerStats::default();
    for core in &CORES {
        total.expired += core.expired.load(Ordering::Relaxed);
        total.late_over_threshold += core.late.load(Ordering::Relaxed);
        total.max_lateness_ns = total.max_lateness_ns.max(core.max_lateness_ns.load(Ordering::Relaxed));
        total.clock_regressions += core.clock_regressions.load(Ordering::Relaxed);
    }
    total
}

#[cfg(feature = "selftest")]
static PROBE_FIRED: AtomicU64 = AtomicU64::new(0);

/// The self-test's probe `n` expired.
#[cfg(feature = "selftest")]
pub fn probe_fired(n: u32) -> bool {
    PROBE_FIRED.load(Ordering::Acquire) == u64::from(n)
}

#[cfg(target_arch = "x86_64")]
mod hw {
    use super::{HwTimerLimits, MIN_ONESHOT_NS};
    use crate::arch::x86_64::{apic, time, X64};
    use makepad_os_core::hal::Arch;

    /// The local APIC one-shot: a 32-bit count at the calibrated divide-by-16 rate.
    pub fn limits() -> HwTimerLimits {
        let per_ms = time::lapic_ticks_per_ms().max(1);
        HwTimerLimits { min_ns: MIN_ONESHOT_NS, max_ns: u64::from(u32::MAX) * 1_000_000 / per_ms }
    }

    pub fn arm_earlier(deadline_ns: u64) {
        let saved = X64::disable_irqs();
        apic::timer_arm_earlier_deadline(deadline_ns);
        X64::restore_irqs(saved);
    }
}

#[cfg(target_arch = "aarch64")]
mod hw {
    use super::{HwTimerLimits, MIN_ONESHOT_NS};
    use crate::arch::arm64::timer;

    /// The generic timer's compare value is 64-bit; the scheduler's relative reload is the
    /// tighter bound, kept for both.
    pub fn limits() -> HwTimerLimits {
        HwTimerLimits { min_ns: MIN_ONESHOT_NS, max_ns: timer::max_oneshot_ns() }
    }

    pub fn arm_earlier(deadline_ns: u64) {
        timer::arm_earlier_at(deadline_ns);
    }
}
