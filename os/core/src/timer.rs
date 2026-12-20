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

use core::sync::atomic::{AtomicU64, Ordering};

pub const MIN_ONESHOT_NS: u64 = 50_000;
pub const DEFAULT_TICK_NS: u64 = 4_000_000;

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
    use std::vec::Vec;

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
