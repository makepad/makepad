//! Scheduler deadlines and hardware timer programming.
//!
//! Two layers live here. The tick helpers ([`next_timer_interval_ns`], [`lapic_oneshot_ticks`])
//! keep a periodic preemption tick of [`DEFAULT_TICK_NS`] and bound how close a oneshot may
//! be; the x86_64 kernel programs its LAPIC with them today.
//!
//! The tickless layer is one [`TimerQueue`] per CPU on a single monotonic nanosecond
//! timeline: absolute deadlines in a bounded min-heap, cancellation by generation-checked
//! [`TimerToken`]s, bounded expiry with lateness accounting, and [`TimerQueue::program`],
//! which asks the hardware for exactly one interrupt at the earliest deadline and for none at
//! all when nothing is armed. Other CPUs never touch a queue: they lower its owner's
//! [`DeadlineHint`] so the owner reprograms early enough, and post the timer itself through
//! the scheduler. Periodic releases are computed against their original phase
//! ([`next_periodic`]), so a late service never drifts the period.
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

pub const MIN_ONESHOT_NS: u64 = 50_000;
pub const DEFAULT_TICK_NS: u64 = 4_000_000;

/// The one core whose timer serves the scheduler's shared deadline queue. Every change happens
/// under the scheduler's lock, which also picks the core to hint; timer programming only reads.
///
/// A core that queues a new earliest deadline takes the queue over and programs itself, so a
/// timed sleep needs no interrupt on any other core. The former owner's compare fires once for
/// nothing. A core that leaves the pool hands the queue to core 0, which never leaves.
pub struct TimerOwner {
    core: AtomicUsize,
    deadline_ns: AtomicU64,
}

impl TimerOwner {
    pub const fn new() -> Self {
        Self { core: AtomicUsize::new(0), deadline_ns: AtomicU64::new(u64::MAX) }
    }

    /// The queue's earliest deadline; `u64::MAX` without one.
    pub fn deadline_ns(&self) -> u64 {
        self.deadline_ns.load(Ordering::Acquire)
    }

    /// The deadline `core` has to program for the queue: `u64::MAX` unless it is the owner.
    pub fn deadline_for(&self, core: usize) -> u64 {
        if self.core.load(Ordering::Acquire) == core { self.deadline_ns() } else { u64::MAX }
    }

    /// `here` queued a deadline and the earliest is now `min_ns`. `serves`: `here` may own the
    /// queue. It reprograms its timer before it unmasks interrupts. A core returned here gets a
    /// hint before the lock is released, and reprograms when that arrives, whatever it runs.
    #[must_use]
    pub fn inserted(&self, min_ns: u64, here: usize, serves: bool) -> Option<usize> {
        if min_ns >= self.deadline_ns() { return None; }
        self.deadline_ns.store(min_ns, Ordering::Release);
        if serves { self.core.store(here, Ordering::Release); }
        let owner = self.core.load(Ordering::Relaxed);
        (owner != here).then_some(owner)
    }

    /// Deadlines left the queue. A compare that is early now costs one interrupt.
    pub fn removed(&self, min_ns: u64) {
        self.deadline_ns.store(min_ns, Ordering::Release);
    }

    /// `core` stops serving the queue. Returns the new owner when it has a deadline to program:
    /// the hint makes it read the deadline again after this store.
    #[must_use]
    pub fn hand_over(&self, core: usize) -> Option<usize> {
        if core == 0 || self.core.load(Ordering::Relaxed) != core { return None; }
        self.core.store(0, Ordering::Release);
        (self.deadline_ns() != u64::MAX).then_some(0)
    }
}

impl Default for TimerOwner {
    fn default() -> Self { Self::new() }
}

/// What a core runs, as far as its next timer interrupt goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreLoad {
    /// Nothing. `wake_ns` is the core's own housekeeping, or `u64::MAX`.
    Idle { wake_ns: u64 },
    /// An OS thread, whose slice ends at `slice_end_ns`.
    Busy { slice_end_ns: u64 },
    /// A Hard-RT thread, stopped at `watchdog_ns`. `retry`: a stop could not be served yet.
    Rt { watchdog_ns: u64, retry: bool },
}

/// The absolute time of a core's next timer interrupt, `u64::MAX` for none. `shared_ns` is
/// [`TimerOwner::deadline_for`] that core.
///
/// A busy core always gets one within a tick, also when its slice is over: whatever an interrupt
/// inside the kernel had to decline (a reschedule, a kick, a park) is looked at again.
pub const fn next_compare_ns(now_ns: u64, tick_ns: u64, shared_ns: u64, load: CoreLoad) -> u64 {
    const fn min(a: u64, b: u64) -> u64 { if a < b { a } else { b } }
    let tick = now_ns.saturating_add(tick_ns);
    match load {
        CoreLoad::Idle { wake_ns } => min(shared_ns, wake_ns),
        CoreLoad::Busy { slice_end_ns } => min(shared_ns, if slice_end_ns > now_ns { min(slice_end_ns, tick) } else { tick }),
        CoreLoad::Rt { retry: true, .. } => tick,
        CoreLoad::Rt { watchdog_ns, .. } => watchdog_ns,
    }
}

/// The boot core's own periodic wake, for what its timer interrupt alone does: feeding a watchdog,
/// ending a boot trial, backing up the Hard-RT watchdogs. Only that core uses it, with interrupts
/// masked.
///
/// The deadline is absolute and stays until an interrupt has served it. A core may program its timer
/// far more often than once a period, as anything can end a wait for an event. Counted from each of
/// those times, the period would never end.
pub struct HousekeepingWake(AtomicU64);

impl HousekeepingWake {
    const UNSET: u64 = 0;
    /// `u64::MAX` turns a timer off.
    const LAST: u64 = u64::MAX - 1;

    pub const fn new() -> Self { Self(AtomicU64::new(Self::UNSET)) }

    fn after(now_ns: u64, period_ns: u64) -> u64 { now_ns.saturating_add(period_ns).min(Self::LAST) }

    /// The timer interrupt came. One that came for something else leaves the deadline alone.
    pub fn serve(&self, now_ns: u64, period_ns: u64) {
        if now_ns >= self.0.load(Ordering::Relaxed) { self.0.store(Self::after(now_ns, period_ns), Ordering::Relaxed); }
    }

    /// What to program when `compare_ns` is all else the core waits for. `None`: the timer is
    /// already programmed for a deadline that has passed, and programming it again would withdraw
    /// its interrupt. So `now_ns` has to be the time the timer is programmed at, not an earlier one.
    #[must_use]
    pub fn fold(&self, now_ns: u64, period_ns: u64, compare_ns: u64) -> Option<u64> {
        let mut due = self.0.load(Ordering::Relaxed);
        if due == Self::UNSET {
            due = Self::after(now_ns, period_ns);
            self.0.store(due, Ordering::Relaxed);
        }
        (now_ns < due).then(|| due.min(compare_ns))
    }
}

impl Default for HousekeepingWake {
    fn default() -> Self { Self::new() }
}

/// A Hard-RT thread's deadline on its own core. The thread moves it on, its core's timer
/// interrupt finds it passed, and from then on it stays expired: a late kick revives nothing.
pub struct RtWatchdog(AtomicU64);

impl RtWatchdog {
    const OFF: u64 = 0;
    const EXPIRED: u64 = u64::MAX;

    pub const fn new() -> Self { Self(AtomicU64::new(Self::OFF)) }

    /// Moves the deadline to `budget_ns` from now. False once expired, or without a budget.
    pub fn kick(&self, now_ns: u64, budget_ns: u64) -> bool {
        if budget_ns == 0 { return false; }
        let end = now_ns.saturating_add(budget_ns).clamp(1, Self::EXPIRED - 1);
        let seen = self.0.load(Ordering::Relaxed);
        // The core's own interrupt can expire it between the load and the exchange.
        seen != Self::EXPIRED && self.0.compare_exchange(seen, end, Ordering::AcqRel, Ordering::Relaxed).is_ok()
    }

    /// Whether the deadline has passed. For the core that runs the thread: it stays expired.
    pub fn poll(&self, now_ns: u64) -> bool {
        let due = self.due(now_ns);
        if due { self.0.store(Self::EXPIRED, Ordering::Release); }
        due
    }

    /// [`Self::poll`] for any other core: changes nothing.
    pub fn due(&self, now_ns: u64) -> bool {
        let end = self.0.load(Ordering::Acquire);
        end == Self::EXPIRED || (end != Self::OFF && end <= now_ns)
    }

    pub fn expired(&self) -> bool { self.0.load(Ordering::Acquire) == Self::EXPIRED }

    /// What to program: `u64::MAX` for nothing.
    pub fn deadline_ns(&self) -> u64 {
        match self.0.load(Ordering::Acquire) { Self::OFF => u64::MAX, end => end }
    }

    /// The thread is off the core.
    pub fn disarm(&self) { self.0.store(Self::OFF, Ordering::Release); }
}

impl Default for RtWatchdog {
    fn default() -> Self { Self::new() }
}

/// Interrupts without a source, on one core. Each adds to a level that drains over
/// [`Self::WINDOW_NS`], so a stuck line reaches the limit at once and strays never do, however
/// long the core runs without a served interrupt between them.
pub struct SpuriousIrqs(AtomicU64);

impl SpuriousIrqs {
    pub const LIMIT: u64 = 64;
    pub const WINDOW_NS: u64 = 10_000_000;
    const DRAIN_NS: u64 = Self::WINDOW_NS / Self::LIMIT;

    pub const fn new() -> Self { Self(AtomicU64::new(0)) }

    /// Counts one, on its own core. True: they come as a storm.
    pub fn note(&self, now_ns: u64) -> bool {
        let empty_at = self.0.load(Ordering::Relaxed).max(now_ns).saturating_add(Self::DRAIN_NS);
        self.0.store(empty_at, Ordering::Relaxed);
        empty_at - now_ns > Self::DRAIN_NS * (Self::LIMIT - 1)
    }

    /// An interrupt with a source was served.
    pub fn served(&self) { self.0.store(0, Ordering::Relaxed); }
}

impl Default for SpuriousIrqs {
    fn default() -> Self { Self::new() }
}

/// What an idle core waits for, which decides when it unmasks its interrupts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleWait {
    /// An event (`wfe`), with interrupts on. An interrupt taken before the wait sets the event that
    /// ends it. So does anything else that leaves an event, such as a lock on some cores.
    Event,
    /// An interrupt (`wfi`), with interrupts still masked. A pending one ends the wait all the same,
    /// and is taken after it. Only for a core whose `wfi` keeps its state.
    Interrupt,
}

/// One pass of a core's dispatcher, in an order that loses no wake. `dispatch` runs with
/// interrupts masked: it looks for work under the scheduler's lock, which is also what tells
/// wakers that this core idles, and gives the lock back. A waker that comes later sends an
/// interrupt, and `idle` says how that one ends the `wait`, whenever it comes. The two orders do not
/// mix: a `wfi` after the unmask sleeps through an interrupt taken just before it, and a masked `wfe`
/// through one that is pending. One `wait` only.
pub fn dispatch_pass<T>(idle: IdleWait, mask: impl FnOnce() -> usize, dispatch: impl FnOnce() -> Option<T>,
                        unmask: impl FnOnce(usize), wait: impl FnOnce()) -> Option<T> {
    let saved = mask();
    let ran = dispatch();
    match idle {
        IdleWait::Event => {
            unmask(saved);
            if ran.is_none() { wait(); }
        }
        IdleWait::Interrupt => {
            if ran.is_none() { wait(); }
            unmask(saved);
        }
    }
    ran
}

/// Keep preemption running even with no timed waits. Bound the interrupt rate
/// when a deadline has already passed or is too close to program reliably.
pub const fn next_timer_interval_ns(now_ns: u64, tick_ns: u64, next_deadline_ns: u64) -> u64 {
    let remaining = next_deadline_ns.saturating_sub(now_ns);
    if next_deadline_ns == u64::MAX || remaining >= tick_ns {
        tick_ns
    } else if remaining < MIN_ONESHOT_NS {
        MIN_ONESHOT_NS
    } else {
        remaining
    }
}

/// Round up to a LAPIC initial count. A count of zero stops the timer.
pub const fn lapic_oneshot_ticks(interval_ns: u64, ticks_per_ms: u64) -> u32 {
    let ticks = (interval_ns as u128 * ticks_per_ms as u128).div_ceil(1_000_000);
    if ticks == 0 {
        1
    } else if ticks > u32::MAX as u128 {
        u32::MAX
    } else {
        ticks as u32
    }
}

/// An expiry later than this counts in [`TimerStats::late_over_threshold`]. Diagnostic only:
/// nothing is dropped or refused because of it.
pub const DEFAULT_LATE_THRESHOLD_NS: u64 = 100_000;

/// Names one armed timer. A slot's generation moves on every time it is freed, so a token kept
/// past its timer's cancellation or expiry can never cancel or move the slot's next occupant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TimerToken {
    slot: u16,
    generation: u32,
}

impl TimerToken {
    pub const fn slot(self) -> u16 {
        self.slot
    }

    pub const fn generation(self) -> u32 {
        self.generation
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerError {
    /// Every slot is armed. The caller keeps its request and retries or spills it.
    Full,
}

/// One timer [`TimerQueue::expire`] took off the queue. Its token is already retired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Expired {
    pub token: TimerToken,
    pub payload: u64,
    pub deadline_ns: u64,
    /// How long after its deadline the timer was serviced.
    pub lateness_ns: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimerStats {
    pub expired: u64,
    pub max_lateness_ns: u64,
    /// Expiries later than the queue's lateness threshold.
    pub late_over_threshold: u64,
    /// Times `now_ns` went backwards; the timeline stayed at the latest value seen.
    pub clock_regressions: u64,
    /// Remote hints folded into a programming decision.
    pub remote_hints: u64,
}

/// The intervals the CPU's timer hardware can program reliably.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HwTimerLimits {
    /// Anything nearer is handled at once instead of programmed.
    pub min_ns: u64,
    /// The longest interval the counter can hold.
    pub max_ns: u64,
}

/// What to ask of the hardware timer next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerProgram {
    /// Nothing is armed: stop the timer. No periodic tick runs on an idle CPU.
    Idle,
    /// The earliest deadline is due: run the expiry path now.
    FireNow,
    /// One interrupt at `at_ns`. A deadline nearer than `min_ns` is programmed `min_ns` away
    /// (late by at most that, and reported as lateness) rather than spun out; one beyond the
    /// hardware's range is programmed `max_ns` away and reprogrammed then: range, not a tick.
    OneShot { at_ns: u64, interval_ns: u64 },
}

const NO_HINT: u64 = u64::MAX;

/// The earliest deadline other CPUs want the owning CPU to wake for. Any CPU may lower it; the
/// owner takes it when it programs its timer.
pub struct DeadlineHint(AtomicU64);

impl DeadlineHint {
    pub const fn new() -> Self {
        Self(AtomicU64::new(NO_HINT))
    }

    /// Lowers the hint to `deadline_ns` unless it is already earlier.
    pub fn hint_earlier(&self, deadline_ns: u64) {
        self.0.fetch_min(deadline_ns, Ordering::AcqRel);
    }

    /// The pending hint, without consuming it.
    pub fn peek(&self) -> Option<u64> {
        let hint = self.0.load(Ordering::Acquire);
        (hint != NO_HINT).then_some(hint)
    }

    /// Consumes the pending hint.
    pub fn take(&self) -> Option<u64> {
        let hint = self.0.swap(NO_HINT, Ordering::AcqRel);
        (hint != NO_HINT).then_some(hint)
    }
}

impl Default for DeadlineHint {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy)]
struct Slot {
    deadline_ns: u64,
    payload: u64,
    generation: u32,
}

/// Marks a slot that is not in the heap.
const FREE: u16 = u16::MAX;

/// One CPU's absolute deadlines: a bounded binary min-heap over slot indices with a position
/// map, so arming, cancelling and moving a timer cost O(log N) and the earliest is O(1).
/// Owned by its CPU; no allocation, no lock.
pub struct TimerQueue<const N: usize> {
    slots: [Slot; N],
    /// Slot indices ordered by `(deadline, slot)`.
    heap: [u16; N],
    /// Each slot's index in `heap`, or [`FREE`].
    pos: [u16; N],
    len: usize,
    /// Unarmed slots; the top is reused first.
    free: [u16; N],
    free_len: usize,
    last_now_ns: u64,
    late_threshold_ns: u64,
    stats: TimerStats,
}

impl<const N: usize> TimerQueue<N> {
    pub const fn new() -> Self {
        assert!(N < FREE as usize, "slot indices are u16 and u16::MAX marks a free slot");
        let mut free = [0u16; N];
        let mut i = 0;
        while i < N {
            free[i] = (N - 1 - i) as u16;
            i += 1;
        }
        Self {
            slots: [Slot { deadline_ns: 0, payload: 0, generation: 0 }; N],
            heap: [0; N],
            pos: [FREE; N],
            len: 0,
            free,
            free_len: N,
            last_now_ns: 0,
            late_threshold_ns: DEFAULT_LATE_THRESHOLD_NS,
            stats: TimerStats { expired: 0, max_lateness_ns: 0, late_over_threshold: 0, clock_regressions: 0, remote_hints: 0 },
        }
    }

    /// The same queue, counting expiries later than `ns` as late.
    pub const fn with_late_threshold(mut self, ns: u64) -> Self {
        self.late_threshold_ns = ns;
        self
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub const fn stats(&self) -> TimerStats {
        self.stats
    }

    /// The earliest armed deadline.
    pub fn next_deadline(&self) -> Option<u64> {
        (self.len > 0).then(|| self.slots[usize::from(self.heap[0])].deadline_ns)
    }

    /// The armed deadline `token` names, or `None` once it was cancelled or expired.
    pub fn deadline_of(&self, token: TimerToken) -> Option<u64> {
        self.heap_index(token).map(|_| self.slots[usize::from(token.slot)].deadline_ns)
    }

    /// Arms a timer for the absolute `deadline_ns`. A deadline already past fires on the next
    /// expiry pass.
    pub fn arm(&mut self, deadline_ns: u64, payload: u64) -> Result<TimerToken, TimerError> {
        if self.free_len == 0 {
            return Err(TimerError::Full);
        }
        self.free_len -= 1;
        let slot = self.free[self.free_len];
        let entry = &mut self.slots[usize::from(slot)];
        entry.deadline_ns = deadline_ns;
        entry.payload = payload;
        let token = TimerToken { slot, generation: entry.generation };
        self.heap[self.len] = slot;
        self.pos[usize::from(slot)] = self.len as u16;
        self.len += 1;
        self.sift_up(self.len - 1);
        Ok(token)
    }

    /// Disarms the timer `token` names. `false` when it already expired or was cancelled.
    pub fn cancel(&mut self, token: TimerToken) -> bool {
        let Some(i) = self.heap_index(token) else { return false };
        self.remove_at(i);
        true
    }

    /// Moves the timer `token` names to `deadline_ns`; the token stays valid.
    pub fn rearm(&mut self, token: TimerToken, deadline_ns: u64) -> bool {
        let Some(i) = self.heap_index(token) else { return false };
        self.slots[usize::from(token.slot)].deadline_ns = deadline_ns;
        self.repair(i);
        true
    }

    /// Hands the due timers to `on_expired`, earliest first, at most `max` of them, and
    /// returns how many. Timers still due afterwards wait for the next pass ([`Self::overdue`]).
    pub fn expire(&mut self, now_ns: u64, max: usize, mut on_expired: impl FnMut(Expired)) -> usize {
        let now = self.observe(now_ns);
        let mut count = 0;
        while count < max {
            let Some(deadline_ns) = self.next_deadline().filter(|&d| d <= now) else { break };
            let (slot, entry) = self.remove_at(0);
            let lateness_ns = now - deadline_ns;
            self.stats.expired += 1;
            self.stats.max_lateness_ns = self.stats.max_lateness_ns.max(lateness_ns);
            if lateness_ns > self.late_threshold_ns {
                self.stats.late_over_threshold += 1;
            }
            let token = TimerToken { slot, generation: entry.generation };
            on_expired(Expired { token, payload: entry.payload, deadline_ns, lateness_ns });
            count += 1;
        }
        count
    }

    /// Armed timers whose deadline is at or before `now_ns`: due work an expiry pass left.
    pub fn overdue(&self, now_ns: u64) -> usize {
        let now = now_ns.max(self.last_now_ns);
        self.heap[..self.len].iter().filter(|&&slot| self.slots[usize::from(slot)].deadline_ns <= now).count()
    }

    /// The hardware request for the earliest armed deadline.
    pub fn program(&mut self, now_ns: u64, limits: HwTimerLimits) -> TimerProgram {
        let now = self.observe(now_ns);
        plan(now, self.next_deadline(), limits)
    }

    /// [`Self::program`], folding in what other CPUs asked through `hint`.
    pub fn program_with_hint(&mut self, now_ns: u64, limits: HwTimerLimits, hint: &DeadlineHint) -> TimerProgram {
        let now = self.observe(now_ns);
        let mut earliest = self.next_deadline();
        if let Some(remote) = hint.take() {
            self.stats.remote_hints += 1;
            earliest = Some(earliest.map_or(remote, |local| local.min(remote)));
        }
        plan(now, earliest, limits)
    }

    /// Keeps the timeline monotonic: a reading older than the last one counts and is clamped.
    fn observe(&mut self, now_ns: u64) -> u64 {
        if now_ns < self.last_now_ns {
            self.stats.clock_regressions += 1;
        } else {
            self.last_now_ns = now_ns;
        }
        self.last_now_ns
    }

    fn heap_index(&self, token: TimerToken) -> Option<usize> {
        let slot = usize::from(token.slot);
        let pos = *self.pos.get(slot)?;
        (pos != FREE && self.slots[slot].generation == token.generation).then_some(usize::from(pos))
    }

    fn less(&self, a: usize, b: usize) -> bool {
        let (sa, sb) = (self.heap[a], self.heap[b]);
        (self.slots[usize::from(sa)].deadline_ns, sa) < (self.slots[usize::from(sb)].deadline_ns, sb)
    }

    fn swap(&mut self, a: usize, b: usize) {
        self.heap.swap(a, b);
        self.pos[usize::from(self.heap[a])] = a as u16;
        self.pos[usize::from(self.heap[b])] = b as u16;
    }

    fn sift_up(&mut self, mut i: usize) {
        while i > 0 {
            let parent = (i - 1) / 2;
            if !self.less(i, parent) {
                break;
            }
            self.swap(i, parent);
            i = parent;
        }
    }

    fn sift_down(&mut self, mut i: usize) {
        loop {
            let left = 2 * i + 1;
            if left >= self.len {
                break;
            }
            let right = left + 1;
            let child = if right < self.len && self.less(right, left) { right } else { left };
            if !self.less(child, i) {
                break;
            }
            self.swap(child, i);
            i = child;
        }
    }

    /// Restores heap order around entry `i` after its deadline changed.
    fn repair(&mut self, i: usize) {
        if i > 0 && self.less(i, (i - 1) / 2) {
            self.sift_up(i)
        } else {
            self.sift_down(i)
        }
    }

    /// Unlinks heap entry `i`, frees its slot and retires its tokens. Returns the slot and its
    /// contents as they were.
    fn remove_at(&mut self, i: usize) -> (u16, Slot) {
        let slot = self.heap[i];
        let entry = self.slots[usize::from(slot)];
        self.len -= 1;
        if i < self.len {
            self.heap[i] = self.heap[self.len];
            self.pos[usize::from(self.heap[i])] = i as u16;
            self.repair(i);
        }
        self.pos[usize::from(slot)] = FREE;
        self.slots[usize::from(slot)].generation = entry.generation.wrapping_add(1);
        self.free[self.free_len] = slot;
        self.free_len += 1;
        (slot, entry)
    }
}

impl<const N: usize> Default for TimerQueue<N> {
    fn default() -> Self {
        Self::new()
    }
}

const fn plan(now_ns: u64, earliest: Option<u64>, limits: HwTimerLimits) -> TimerProgram {
    let at_ns = match earliest {
        Some(at_ns) => at_ns,
        None => return TimerProgram::Idle,
    };
    let remaining = at_ns.saturating_sub(now_ns);
    if remaining == 0 {
        return TimerProgram::FireNow;
    }
    let range = if limits.max_ns > limits.min_ns { limits.max_ns } else { limits.min_ns };
    let range = if range == 0 { 1 } else { range };
    let interval_ns = if remaining < limits.min_ns {
        limits.min_ns
    } else if remaining < range {
        remaining
    } else {
        range
    };
    TimerProgram::OneShot { at_ns: now_ns + interval_ns, interval_ns }
}

/// The first release of a periodic timer strictly after `now_ns`, on the grid
/// `phase_ns + k * period_ns`: missed periods are skipped, never shifted. A zero period has no
/// next release (`u64::MAX`); a release past the end of the timeline saturates there.
pub const fn next_periodic(phase_ns: u64, period_ns: u64, now_ns: u64) -> u64 {
    if period_ns == 0 {
        return u64::MAX;
    }
    if now_ns < phase_ns {
        return phase_ns;
    }
    let periods = (now_ns - phase_ns) / period_ns + 1;
    let next = phase_ns as u128 + periods as u128 * period_ns as u128;
    if next > u64::MAX as u128 {
        u64::MAX
    } else {
        next as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::{cell::Cell, sync::atomic::AtomicBool};
    use std::{sync::Mutex, time::{Duration, Instant}, vec::Vec};

    #[test]
    fn the_core_that_queues_the_earliest_deadline_serves_it() {
        let t = TimerOwner::new();
        assert_eq!((t.deadline_ns(), t.deadline_for(0)), (u64::MAX, u64::MAX));
        // Core 3 takes the queue over and needs no interrupt anywhere.
        assert_eq!(t.inserted(100, 3, true), None);
        assert_eq!((t.deadline_for(3), t.deadline_for(0)), (100, u64::MAX));
        // A later deadline changes nothing, an earlier one moves the queue.
        assert_eq!(t.inserted(100, 1, true), None);
        assert_eq!(t.deadline_for(3), 100);
        assert_eq!(t.inserted(50, 1, true), None);
        assert_eq!((t.deadline_for(1), t.deadline_for(3)), (50, u64::MAX));
        // A core that may not serve hints the one owner, not every core.
        assert_eq!(t.inserted(40, 4, false), Some(1));
        assert_eq!((t.deadline_for(1), t.deadline_for(4)), (40, u64::MAX));
        // Expiry moves the owner's deadline on.
        t.removed(100);
        assert_eq!(t.deadline_for(1), 100);
    }

    #[test]
    fn a_leaving_owner_hands_the_queue_to_core_0() {
        let t = TimerOwner::new();
        assert_eq!(t.inserted(100, 4, true), None);
        assert_eq!(t.hand_over(2), None, "not the owner");
        assert_eq!(t.hand_over(4), Some(0));
        // A deadline queued before core 0 takes the hint is what it reads then.
        assert_eq!(t.inserted(70, 4, false), Some(0));
        assert_eq!((t.deadline_for(0), t.deadline_for(4)), (70, u64::MAX));
        assert_eq!(t.hand_over(0), None, "core 0 never leaves");
        t.removed(u64::MAX);
        assert_eq!(t.inserted(200, 5, true), None);
        t.removed(u64::MAX);
        assert_eq!(t.hand_over(5), None, "nothing to program");
        assert_eq!(t.inserted(300, 5, false), Some(0));
    }

    #[test]
    fn idle_cores_are_tickless_and_busy_cores_never_lose_the_retry() {
        const TICK: u64 = DEFAULT_TICK_NS;
        const OFF: u64 = u64::MAX;
        let at = |now, shared, load| next_compare_ns(now, TICK, shared, load);
        assert_eq!(at(1_000, OFF, CoreLoad::Idle { wake_ns: OFF }), OFF);
        assert_eq!(at(1_000, 90 * TICK, CoreLoad::Idle { wake_ns: OFF }), 90 * TICK);
        assert_eq!(at(1_000, 90 * TICK, CoreLoad::Idle { wake_ns: 5_000 }), 5_000);
        assert_eq!(at(1_000, OFF, CoreLoad::Busy { slice_end_ns: 3_000 }), 3_000);
        assert_eq!(at(1_000, 2_000, CoreLoad::Busy { slice_end_ns: 3_000 }), 2_000);
        // The slice ended inside the kernel: one tick on, whatever else is or is not due.
        for slice_end_ns in [0, 999, 1_000, OFF] {
            assert_eq!(at(1_000, OFF, CoreLoad::Busy { slice_end_ns }), 1_000 + TICK);
        }
        // A Hard-RT core has no tick, and takes no part in the shared queue.
        assert_eq!(at(1_000, 2_000, CoreLoad::Rt { watchdog_ns: 9_000, retry: false }), 9_000);
        assert_eq!(at(1_000, 2_000, CoreLoad::Rt { watchdog_ns: OFF, retry: false }), OFF);
        assert_eq!(at(1_000, OFF, CoreLoad::Rt { watchdog_ns: OFF, retry: true }), 1_000 + TICK);
    }

    /// A core whose timer is programmed every `pass_ns`, with the interrupt masked for the first half
    /// of each pass. `program` gives the next compare from the time, `serve` is the interrupt.
    /// Returns when each interrupt was served.
    fn served(pass_ns: u64, until_ns: u64, mut program: impl FnMut(u64) -> Option<u64>, mut serve: impl FnMut(u64)) -> Vec<u64> {
        let (mut compare, mut at, mut now) = (u64::MAX, Vec::new(), 1_000);
        while now < until_ns {
            // As `timer::program`: a one-shot is never shorter than this, and a new compare takes
            // the old one's interrupt back.
            if let Some(end) = program(now) { compare = end.max(now + MIN_ONESHOT_NS); }
            now += pass_ns / 2;
            if now >= compare {
                at.push(now);
                serve(now);
                if let Some(end) = program(now) { compare = end.max(now + MIN_ONESHOT_NS); }
            }
            now += pass_ns - pass_ns / 2;
        }
        at
    }

    #[test]
    fn the_boot_cores_tick_comes_however_often_it_wakes() {
        const TICK: u64 = DEFAULT_TICK_NS;
        const SECOND: u64 = 1_000_000_000;
        // An idle core, and one that starts a new slice each time.
        let idle = |_| CoreLoad::Idle { wake_ns: u64::MAX };
        let busy = |now| CoreLoad::Busy { slice_end_ns: now + TICK };
        for pass_ns in [2_000, 40_000, 100_000, 1_000_000, 3_900_000] {
            // Counted from each pass, the wake is always a tick away: no interrupt for a whole second.
            let sliding = |now: u64| Some(next_compare_ns(now, TICK, u64::MAX, CoreLoad::Idle { wake_ns: now + TICK }));
            assert_eq!(served(pass_ns, SECOND, sliding, |_| {}), [], "a pass every {pass_ns} ns");
            for load in [&idle as &dyn Fn(u64) -> CoreLoad, &busy] {
                let wake = HousekeepingWake::new();
                let at = served(pass_ns, SECOND, |now| wake.fold(now, TICK, next_compare_ns(now, TICK, u64::MAX, load(now))), |now| wake.serve(now, TICK));
                let late = 2 * pass_ns + MIN_ONESHOT_NS;
                assert!(at[0] <= 1_000 + TICK + late && SECOND - at.last().unwrap() <= TICK + late, "a pass every {pass_ns} ns");
                assert!(at.windows(2).all(|w| w[1] - w[0] >= TICK && w[1] - w[0] <= TICK + late), "a pass every {pass_ns} ns");
            }
        }
    }

    #[test]
    fn a_housekeeping_wake_only_moves_once_it_is_served() {
        let wake = HousekeepingWake::new();
        assert_eq!(wake.fold(100, 1_000, u64::MAX), Some(1_100));
        assert_eq!(wake.fold(900, 1_000, u64::MAX), Some(1_100));
        assert_eq!(wake.fold(900, 1_000, 950), Some(950), "something else comes first");
        wake.serve(950, 1_000);
        assert_eq!(wake.fold(950, 1_000, u64::MAX), Some(1_100), "that interrupt was not for this");
        assert_eq!(wake.fold(1_100, 1_000, u64::MAX), None, "its interrupt is on the way");
        wake.serve(1_150, 1_000);
        assert_eq!(wake.fold(1_150, 1_000, u64::MAX), Some(2_150));
    }

    #[test]
    fn a_wake_that_comes_due_while_the_timer_is_programmed_keeps_its_interrupt() {
        // As `sched_arm64::program_timer`: `began` is when the pass looked at its thread, `at` when it
        // programs the timer, whose compare it returns.
        let pass = |wake: &HousekeepingWake, compare: u64, began: u64, at: u64| {
            let all = next_compare_ns(began, 1_000_000, u64::MAX, CoreLoad::Idle { wake_ns: u64::MAX });
            wake.fold(at, 1_000_000, all).map_or(compare, |end| at + (end - at).max(MIN_ONESHOT_NS))
        };
        const DUE: u64 = 1_000_100;
        for (at, compare) in [(900_000, DUE), (DUE - MIN_ONESHOT_NS, DUE), (DUE, DUE), (DUE + 1, DUE), (DUE + 70_000, DUE)] {
            let wake = HousekeepingWake::new();
            let armed = pass(&wake, u64::MAX, 100, 100);
            assert_eq!(armed, DUE);
            assert_eq!(pass(&wake, armed, 900_000, at), compare, "{at}");
        }
        // Just ahead of it, the shortest one-shot ends a little later, and only once.
        let wake = HousekeepingWake::new();
        let armed = pass(&wake, pass(&wake, u64::MAX, 100, 100), DUE - 1, DUE - 1);
        assert_eq!(armed, DUE - 1 + MIN_ONESHOT_NS);
        assert!((DUE..armed).step_by(1_000).all(|at| pass(&wake, armed, at, at) == armed));
    }

    #[test]
    fn a_housekeeping_wake_never_turns_the_timer_off() {
        const END: u64 = u64::MAX;
        for now in [END - 1_001, END - 1_000, END - 999, END - 2] {
            let wake = HousekeepingWake::new();
            let due = (now + 1_000.min(END - 1 - now)).min(END - 1);
            assert_eq!(wake.fold(now, 1_000, END), Some(due), "{now}");
            wake.serve(due, 1_000);
            assert_eq!(wake.fold(due - 1, 1_000, END), Some(END - 1), "served at {due}");
        }
        let wake = HousekeepingWake::new();
        assert_eq!(wake.fold(1, END, END), Some(END - 1), "a period without an end");
        assert_eq!((wake.fold(END - 1, 1, END), wake.fold(END, 1, END)), (None, None));
    }

    #[test]
    fn an_expired_rt_watchdog_stays_expired() {
        let w = RtWatchdog::new();
        assert!(!w.kick(10, 0), "no budget, no watchdog");
        assert_eq!((w.deadline_ns(), w.due(u64::MAX - 1)), (u64::MAX, false));
        assert!(w.kick(10, 100));
        assert_eq!(w.deadline_ns(), 110);
        // A healthy thread moves the compare on before it fires.
        assert!(w.kick(100, 100));
        assert!(!w.poll(110) && !w.poll(199) && !w.expired());
        // Another core only looks. The thread's own core makes it stick.
        assert!(w.due(200) && !w.expired());
        assert!(w.poll(200) && w.expired());
        assert!(!w.kick(201, 100), "a late kick");
        assert!(w.poll(0) && w.due(0));
        w.disarm();
        assert!(!w.expired() && w.kick(300, u64::MAX) && !w.expired());
    }

    #[test]
    fn stray_interrupts_never_add_up_and_a_storm_does() {
        let s = SpuriousIrqs::new();
        // Hours without a served interrupt between them.
        assert!((0..10_000u64).all(|i| !s.note(i * SpuriousIrqs::WINDOW_NS / SpuriousIrqs::LIMIT)));
        let storm = 1 << 50;
        let n = (0..).position(|i| s.note(storm + i * 1_000)).unwrap() as u64 + 1;
        assert!((SpuriousIrqs::LIMIT..SpuriousIrqs::LIMIT + 2).contains(&n), "{n}");
        s.served();
        assert!((1..SpuriousIrqs::LIMIT).all(|_| !s.note(storm)));
        assert!(s.note(storm));
    }

    /// One core's interrupt and event state, as the architecture defines them: a wake interrupt
    /// pends while masked, taking it sets the event, `wfe` ends on either, and `wfi` on a pending
    /// interrupt alone, which it does not take.
    #[derive(Default)]
    struct Core {
        pending: AtomicBool,
        event: AtomicBool,
    }

    impl Core {
        fn take_irq(&self) {
            if self.pending.swap(false, Ordering::SeqCst) { self.event.store(true, Ordering::SeqCst); }
        }
        fn wfe_ends(&self) -> bool {
            self.take_irq();
            self.event.swap(false, Ordering::SeqCst)
        }
        fn wfi_ends(&self) -> bool { self.pending.load(Ordering::SeqCst) }
        fn ends(&self, idle: IdleWait) -> bool {
            match idle { IdleWait::Event => self.wfe_ends(), IdleWait::Interrupt => self.wfi_ends() }
        }
    }

    /// Every point of a pass at which a waker can take the lock, by itself.
    #[test]
    fn a_wake_at_any_step_of_an_idle_pass_ends_the_wait() {
        for (idle_wait, wake_at) in [IdleWait::Event, IdleWait::Interrupt].into_iter().flat_map(|w| (0..5).map(move |at| (w, at))) {
            let core = Core::default();
            let (work, idle) = (Cell::new(false), Cell::new(false));
            let step = |at| if at == wake_at {
                work.set(true);
                if idle.get() { core.pending.store(true, Ordering::SeqCst); }
            };
            let slept = Cell::new(false);
            // Between the look and the end of the wait: around the unmask, or before and during a masked wait.
            let ran = dispatch_pass(idle_wait, || { step(0); 0 }, || {
                step(1);
                // Under the lock: look, and tell wakers.
                if work.get() { return Some(()); }
                idle.set(true);
                step(2);
                None
            }, |_| {
                if idle_wait == IdleWait::Event { step(3); }
                core.take_irq();
                if idle_wait == IdleWait::Event { step(4); }
            }, || {
                if idle_wait == IdleWait::Interrupt { step(3); step(4); }
                slept.set(!core.ends(idle_wait));
            });
            assert!(!slept.get(), "{idle_wait:?}: the wake at step {wake_at} was lost");
            assert_eq!(ran.is_some(), wake_at < 2);
            assert!(!core.pending.load(Ordering::SeqCst), "{idle_wait:?}: the interrupt is taken before the next pass");
        }
    }

    /// The lock's release leaves an event behind, as the Cortex-A55 does.
    #[test]
    fn only_a_masked_wait_for_an_interrupt_sleeps_after_a_lock() {
        for (idle_wait, sleeps) in [(IdleWait::Event, 0), (IdleWait::Interrupt, 100)] {
            let core = Core::default();
            let (mut slept, masked) = (0, Cell::new(false));
            for pass in 0..110 {
                // Every eleventh pass a timer interrupt comes during the wait.
                let tick = pass % 11 == 10;
                let ran = dispatch_pass(idle_wait, || { masked.set(true); 0 }, || {
                    core.event.store(true, Ordering::SeqCst);
                    None::<()>
                }, |_| { masked.set(false); core.take_irq(); }, || {
                    assert_eq!(masked.get(), idle_wait == IdleWait::Interrupt);
                    if tick { core.pending.store(true, Ordering::SeqCst); }
                    let ended = core.ends(idle_wait);
                    assert!(ended || !tick, "pass {pass} missed its tick");
                    slept += usize::from(!ended);
                });
                assert!(ran.is_none() && !masked.get() && !core.pending.load(Ordering::SeqCst));
            }
            assert_eq!(slept, sleeps, "{idle_wait:?}");
        }
    }

    #[test]
    fn wakes_racing_a_wait_for_an_event_are_never_lost() { race(IdleWait::Event); }

    #[test]
    fn wakes_racing_a_masked_wait_are_never_lost() { race(IdleWait::Interrupt); }

    fn race(idle_wait: IdleWait) {
        const WAKES: u32 = 250_000;
        #[derive(Default)]
        struct Queue { work: u32, idle: bool }
        let (core, queue) = (Core::default(), Mutex::new(Queue::default()));
        // The waker leaves at most one wake outstanding, so a lost one stops both sides.
        let served = AtomicU64::new(0);
        // Set when the waiting side ends, also by a panic: the scope joins the waker before it reports one.
        struct Ended<'a>(&'a AtomicBool);
        impl Drop for Ended<'_> {
            fn drop(&mut self) { self.0.store(true, Ordering::SeqCst); }
        }
        let ended = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let _ended = Ended(&ended);
            scope.spawn(|| for i in 0..u64::from(WAKES) {
                let wake = {
                    let mut q = queue.lock().unwrap();
                    q.work += 1;
                    q.idle
                };
                if wake { core.pending.store(true, Ordering::SeqCst); }
                while served.load(Ordering::SeqCst) <= i {
                    if ended.load(Ordering::SeqCst) { return; }
                    std::thread::yield_now();
                }
            });
            while served.load(Ordering::SeqCst) < u64::from(WAKES) {
                dispatch_pass(idle_wait, || 0, || {
                    let mut q = queue.lock().unwrap();
                    q.idle = q.work == 0;
                    if q.idle { return None; }
                    q.work -= 1;
                    drop(q);
                    served.fetch_add(1, Ordering::SeqCst);
                    Some(())
                }, |_| core.take_irq(), || {
                    let start = Instant::now();
                    while !core.ends(idle_wait) {
                        assert!(start.elapsed() < Duration::from_secs(20), "a wake was lost");
                        std::thread::yield_now();
                    }
                });
            }
        });
        assert_eq!(queue.lock().unwrap().work, 0);
    }

    #[test]
    fn oneshot_deadline_bounds() {
        let now = 9_000_000;
        let interval = |deadline| next_timer_interval_ns(now, DEFAULT_TICK_NS, deadline);
        assert_eq!(interval(u64::MAX), DEFAULT_TICK_NS);
        assert_eq!(interval(now + DEFAULT_TICK_NS + 1), DEFAULT_TICK_NS);
        assert_eq!(interval(now + 150_000), 150_000);
        assert_eq!(interval(now + MIN_ONESHOT_NS - 1), MIN_ONESHOT_NS);
        assert_eq!(interval(now - 1), MIN_ONESHOT_NS);
    }

    #[test]
    fn lapic_rounds_up_and_saturates() {
        for (interval, count) in [(50_000, 78), (100_000, 156), (150_000, 234), (4_000_000, 6236)] {
            assert_eq!(lapic_oneshot_ticks(interval, 1559), count);
        }
        assert_eq!(lapic_oneshot_ticks(DEFAULT_TICK_NS, 0), 1);
        assert_eq!(lapic_oneshot_ticks(0, 1559), 1);
        assert_eq!(lapic_oneshot_ticks(u64::MAX, u64::MAX), u32::MAX);
    }

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 33
        }
    }

    #[test]
    fn queue_keeps_the_earliest_deadline_against_a_model() {
        let mut queue = TimerQueue::<16>::new();
        // (token, deadline, payload) for every armed timer, and every token since retired.
        let mut model: Vec<(TimerToken, u64, u64)> = Vec::new();
        let mut retired: Vec<TimerToken> = Vec::new();
        let mut rng = Lcg(0x5eed);
        let mut now = 0u64;
        let mut fulls = 0;
        for step in 0..600u64 {
            match rng.next() % 8 {
                0..=3 => {
                    let deadline = now + rng.next() % 1_000;
                    match queue.arm(deadline, step) {
                        Ok(token) => model.push((token, deadline, step)),
                        Err(TimerError::Full) => {
                            assert_eq!(model.len(), 16);
                            fulls += 1;
                        }
                    }
                }
                4 if !model.is_empty() => {
                    let (token, ..) = model.swap_remove(rng.next() as usize % model.len());
                    assert!(queue.cancel(token));
                    retired.push(token);
                }
                5 if !model.is_empty() => {
                    let i = rng.next() as usize % model.len();
                    let deadline = now + rng.next() % 1_000;
                    assert!(queue.rearm(model[i].0, deadline));
                    model[i].1 = deadline;
                }
                6 => {
                    now += rng.next() % 300;
                    let max = (rng.next() % 4) as usize;
                    let mut due: Vec<_> = model.iter().copied().filter(|&(_, d, _)| d <= now).collect();
                    due.sort_by_key(|&(token, deadline, _)| (deadline, token.slot));
                    due.truncate(max);
                    let mut got = Vec::new();
                    assert_eq!(queue.expire(now, max, |e| got.push(e)), due.len());
                    let expected: Vec<_> = due.iter()
                        .map(|&(token, deadline_ns, payload)| Expired { token, payload, deadline_ns, lateness_ns: now - deadline_ns })
                        .collect();
                    assert_eq!(got, expected, "earliest first, at most {max}");
                    model.retain(|m| !due.iter().any(|d| d.0 == m.0));
                    retired.extend(due.iter().map(|d| d.0));
                }
                _ => {
                    if let Some(&stale) = retired.last() {
                        assert!(!queue.cancel(stale) && !queue.rearm(stale, now));
                    }
                }
            }
            assert_eq!(queue.len(), model.len());
            assert_eq!(queue.next_deadline(), model.iter().map(|m| m.1).min(), "step {step}");
            assert_eq!(queue.overdue(now), model.iter().filter(|m| m.1 <= now).count());
            for &(token, deadline, _) in &model {
                assert_eq!(queue.deadline_of(token), Some(deadline));
            }
        }
        assert!(queue.stats().expired > 30 && retired.len() > 60, "the walk exercised expiry and cancellation");
        assert!(fulls > 0, "and filled the queue");
    }

    #[test]
    fn a_stale_token_never_touches_the_next_occupant() {
        let mut queue = TimerQueue::<2>::new();
        let first = queue.arm(500, 1).unwrap();
        assert!(queue.cancel(first));
        assert!(!queue.cancel(first), "cancelling twice is a no-op");
        let second = queue.arm(900, 2).unwrap();
        assert_eq!(second.slot(), first.slot(), "the slot is reused at once");
        assert_ne!(second.generation(), first.generation());
        assert!(!queue.cancel(first) && !queue.rearm(first, 10));
        assert_eq!((queue.deadline_of(first), queue.deadline_of(second)), (None, Some(900)));
        assert!(queue.rearm(second, 300));
        assert_eq!(queue.next_deadline(), Some(300));
        let mut fired = None;
        assert_eq!(queue.expire(300, 1, |e| fired = Some(e)), 1);
        let fired = fired.unwrap();
        assert_eq!((fired.token, fired.payload, fired.deadline_ns, fired.lateness_ns), (second, 2, 300, 0));
        assert!(!queue.cancel(second), "expiry retires the token");
        assert!(!queue.cancel(TimerToken { slot: 7, generation: 0 }), "a slot the queue does not have");
    }

    #[test]
    fn a_full_queue_refuses_and_expiry_is_bounded() {
        let mut queue = TimerQueue::<4>::new().with_late_threshold(100);
        let tokens = [400, 100, 300, 200].map(|d| queue.arm(d, d * 10).unwrap());
        assert_eq!(queue.arm(50, 0), Err(TimerError::Full));
        assert_eq!(queue.next_deadline(), Some(100));
        let mut got = Vec::new();
        assert_eq!(queue.expire(350, 2, |e| got.push((e.deadline_ns, e.payload, e.lateness_ns))), 2);
        assert_eq!(got, [(100, 1_000, 250), (200, 2_000, 150)]);
        assert_eq!(queue.overdue(350), 1, "300 is due and waits for the next bounded pass");
        assert_eq!(queue.stats(), TimerStats { expired: 2, max_lateness_ns: 250, late_over_threshold: 2, clock_regressions: 0, remote_hints: 0 });
        assert_eq!(queue.expire(350, 8, |e| got.push((e.deadline_ns, e.payload, e.lateness_ns))), 1);
        assert_eq!(got[2], (300, 3_000, 50));
        assert_eq!(queue.stats().late_over_threshold, 2, "50 ns late is within the threshold");
        assert_eq!(queue.overdue(350), 0);
        assert!(!queue.cancel(tokens[1]), "an expired token is stale");
        assert!(queue.cancel(tokens[0]));
        assert!(queue.is_empty() && queue.next_deadline().is_none());
        queue.arm(1, 1).unwrap();
        assert_eq!(queue.expire(1_000, 0, |_| panic!("max 0 does no work")), 0);
        assert_eq!(queue.overdue(1_000), 1);
    }

    #[test]
    fn a_clock_that_steps_back_is_clamped_and_counted() {
        let mut queue = TimerQueue::<4>::new();
        assert_eq!(queue.expire(1_000, 4, |_| panic!("nothing armed")), 0);
        queue.arm(800, 8).unwrap();
        let mut got = Vec::new();
        // The reading says 500, but the timeline already reached 1000.
        assert_eq!(queue.expire(500, 4, |e| got.push((e.payload, e.lateness_ns))), 1);
        assert_eq!(got, [(8, 200)]);
        assert_eq!(queue.stats().clock_regressions, 1);
        queue.arm(1_100, 11).unwrap();
        let limits = HwTimerLimits { min_ns: 50, max_ns: 1_000_000 };
        assert_eq!(queue.program(900, limits), TimerProgram::OneShot { at_ns: 1_100, interval_ns: 100 });
        assert_eq!(queue.stats().clock_regressions, 2);
        assert_eq!(queue.overdue(0), 0, "overdue reads the clamped timeline too");
    }

    #[test]
    fn programming_is_tickless_and_clamped_to_the_hardware() {
        const LIMITS: HwTimerLimits = HwTimerLimits { min_ns: MIN_ONESHOT_NS, max_ns: 1_000_000_000 };
        let mut queue = TimerQueue::<4>::new();
        let now = 9_000_000;
        // The tick helper keeps a periodic tick with nothing to wait for; the queue asks for nothing.
        assert_eq!(next_timer_interval_ns(now, DEFAULT_TICK_NS, u64::MAX), DEFAULT_TICK_NS);
        assert_eq!(queue.program(now, LIMITS), TimerProgram::Idle);
        let far = queue.arm(now + 5_000_000_000, 0).unwrap();
        assert_eq!(queue.program(now, LIMITS), TimerProgram::OneShot { at_ns: now + 1_000_000_000, interval_ns: 1_000_000_000 }, "beyond range: reprogram at the range");
        queue.arm(now + 150_000, 1).unwrap();
        assert_eq!(queue.program(now, LIMITS), TimerProgram::OneShot { at_ns: now + 150_000, interval_ns: 150_000 });
        let near = queue.arm(now + MIN_ONESHOT_NS - 1, 2).unwrap();
        assert_eq!(queue.program(now, LIMITS), TimerProgram::OneShot { at_ns: now + MIN_ONESHOT_NS, interval_ns: MIN_ONESHOT_NS },
            "nearer than the hardware can program: at its minimum, never spun out");
        assert!(queue.cancel(near));
        queue.arm(now - 1, 3).unwrap();
        assert_eq!(queue.program(now, LIMITS), TimerProgram::FireNow, "already due");
        assert_eq!(queue.expire(now, 8, |e| assert_eq!(e.payload, 3)), 1);
        assert_eq!(queue.program(now + 150_000, LIMITS), TimerProgram::FireNow);
        assert_eq!(queue.program(now + 149_990, LIMITS), TimerProgram::FireNow, "the clamped timeline already reached the deadline");
        assert_eq!(queue.expire(now + 150_000, 8, |_| ()), 1);
        assert!(queue.cancel(far));
        assert_eq!(queue.program(now + 150_000, LIMITS), TimerProgram::Idle, "idle again: the timer stops");
    }

    #[test]
    fn a_remote_hint_programs_the_owner_earlier() {
        const LIMITS: HwTimerLimits = HwTimerLimits { min_ns: 1_000, max_ns: 1_000_000_000 };
        let hint = DeadlineHint::new();
        let mut queue = TimerQueue::<4>::new();
        assert_eq!(queue.program_with_hint(0, LIMITS, &hint), TimerProgram::Idle);
        queue.arm(10_000_000, 0).unwrap();
        std::thread::scope(|s| {
            for deadline in [7_000_000, 3_000_000, 5_000_000, 9_000_000] {
                let hint = &hint;
                let _ = s.spawn(move || hint.hint_earlier(deadline));
            }
        });
        assert_eq!(hint.peek(), Some(3_000_000), "other CPUs keep the earliest");
        assert_eq!(queue.program_with_hint(0, LIMITS, &hint), TimerProgram::OneShot { at_ns: 3_000_000, interval_ns: 3_000_000 });
        assert_eq!(hint.peek(), None, "the hint is consumed once");
        assert_eq!(queue.program_with_hint(0, LIMITS, &hint), TimerProgram::OneShot { at_ns: 10_000_000, interval_ns: 10_000_000 });
        hint.hint_earlier(20_000_000);
        assert_eq!(queue.program_with_hint(1_000, LIMITS, &hint), TimerProgram::OneShot { at_ns: 10_000_000, interval_ns: 9_999_000 }, "a later hint never delays the queue");
        assert_eq!(queue.expire(10_000_000, 8, |_| ()), 1);
        hint.hint_earlier(12_000_000);
        assert_eq!(queue.program_with_hint(10_000_000, LIMITS, &hint), TimerProgram::OneShot { at_ns: 12_000_000, interval_ns: 2_000_000 }, "an empty queue still wakes for a hint");
        assert_eq!(queue.stats().remote_hints, 3);
        assert_eq!(hint.take(), None);
    }

    #[test]
    fn periodic_releases_keep_their_phase() {
        assert_eq!(next_periodic(1_000, 250, 0), 1_000);
        assert_eq!(next_periodic(1_000, 250, 999), 1_000);
        assert_eq!(next_periodic(1_000, 250, 1_000), 1_250);
        assert_eq!(next_periodic(1_000, 250, 1_249), 1_250);
        assert_eq!(next_periodic(1_000, 250, 1_000 + 7 * 250 + 3), 1_000 + 8 * 250, "missed periods are skipped");
        // However late each service runs, every release stays on the original grid.
        let mut release = 1_000;
        for late in [0, 40, 249, 1_000, 3] {
            let next = next_periodic(1_000, 250, release + late);
            assert!(next > release + late && (next - 1_000) % 250 == 0 && next - (release + late) <= 250);
            release = next;
        }
        assert_eq!(release, 3_250);
        assert_eq!(next_periodic(5, 0, 1), u64::MAX, "no period, no next release");
        assert_eq!(next_periodic(u64::MAX - 10, 100, u64::MAX - 5), u64::MAX, "saturates at the end of the timeline");
    }
}
