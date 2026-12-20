//! What the scheduler decides, as arithmetic on levels and core masks: no lock, no per-CPU
//! state and no dependency, so its tests run on any host.
//!
//! A thread has one of four levels. The lowest number normally runs first:
//! * a core switches to a more important thread the moment one is queued on it;
//! * threads of one level take turns, one tick each;
//! * `BACKGROUND` and `IDLE` threads run on at most half the cores and never on the boot core,
//!   so a thread that matters finds a core without waiting for one of them.

/// The user waits for it: the interface, input, the network.
pub const INTERACTIVE: u8 = 0;
pub const NORMAL: u8 = 1;
pub const BACKGROUND: u8 = 2;
/// Only when nothing else wants the core.
pub const IDLE: u8 = 3;
pub const LEVELS: usize = 4;
/// The level a core without a thread counts as: anything is more important.
pub const NOTHING: u8 = 4;

/// One tick per period for an overdue queue (at most 4 % of a core). Background
/// work can pass normal work. Interactive work only gives way on an explicit yield.
pub const AGING_NS: u64 = 100_000_000;

pub const fn is_background(level: u8) -> bool {
    level == BACKGROUND || level == IDLE
}

const fn bit(core: u32) -> u64 {
    1 << core
}

/// The cores of `mask`, lowest first.
pub fn cores(mask: u64) -> impl Iterator<Item = u32> {
    (0..u64::BITS).filter(move |&core| mask & bit(core) != 0)
}

// --- threads waiting on one core: 16 bits per level, saturated ---

pub fn pack_waiting(counts: [usize; LEVELS]) -> u64 {
    counts.iter().rev().fold(0, |word, &n| word << 16 | n.min(0xFFFF) as u64)
}

pub const fn waiting_at(word: u64, level: u8) -> u64 {
    word >> (16 * level as u32) & 0xFFFF
}

/// Threads that run before a newcomer of `level`.
pub fn waiting_up_to(word: u64, level: u8) -> u64 {
    (INTERACTIVE..=level).map(|l| waiting_at(word, l)).sum()
}

/// The most important level with a thread waiting, `NOTHING` when none waits.
pub fn first_waiting(word: u64) -> u8 {
    (INTERACTIVE..LEVELS as u8).find(|&l| waiting_at(word, l) != 0).unwrap_or(NOTHING)
}

/// The most important level with a thread waiting that is less important than `level`.
pub fn waiting_behind(word: u64, level: u8) -> Option<u8> {
    (level + 1..LEVELS as u8).find(|&l| waiting_at(word, l) != 0)
}

// --- which waiting thread runs next ---

/// Only a voluntary yield can pass another interactive thread. Two contenders
/// may both be yielding to let a preempted lock holder finish.
#[derive(Clone, Copy)]
pub enum Dispatch {
    Free,
    Preempt(u8),
    Yield,
}

impl Dispatch {
    /// Levels in dispatch order and whether choosing one consumes the aging credit.
    /// The oldest overdue queue goes first on a yield and after interactive work otherwise.
    pub fn picks(self, waited: [Option<u64>; LEVELS], since_aged_ns: u64) -> impl Iterator<Item = (u8, bool)> {
        let limit = if let Self::Preempt(level) = self { level } else { IDLE };
        let yielding = matches!(self, Self::Yield);
        let first = if yielding { NORMAL } else { BACKGROUND };
        let aged = if limit >= NORMAL && since_aged_ns >= AGING_NS {
            (first..=IDLE)
                .filter(|&l| waited[l as usize].is_some_and(|ns| ns >= AGING_NS))
                .max_by_key(|&l| waited[l as usize])
        } else {
            None
        };
        // A full background quota can exclude the oldest queue. On a
        // yield, an overdue normal holder can still use the same credit.
        let fallback = (yielding && aged.is_some_and(is_background) && waited[NORMAL as usize].is_some_and(|ns| ns >= AGING_NS))
            .then_some(NORMAL);
        let start = if yielding { [aged, fallback, Some(INTERACTIVE)] } else { [Some(INTERACTIVE), aged, None] };
        let promoted = move |l| Some(l) == aged || Some(l) == fallback;
        start.into_iter().flatten().chain((NORMAL..=limit).filter(move |&l| !promoted(l)))
            .map(move |l| (l, promoted(l)))
    }
}

// --- background threads: how many, and where ---

/// Cores that may run background threads at the same time.
pub const fn background_cap(os_cores: u64) -> u32 {
    let half = os_cores.count_ones() / 2;
    if half == 0 { 1 } else { half }
}

/// The cores background threads may use: every OS core but the boot core, which takes the
/// device interrupts; the boot core too when it is the only one left.
pub const fn background_cores(os_cores: u64) -> u64 {
    if os_cores & !1 != 0 { os_cores & !1 } else { os_cores }
}

/// `running` (the cores that run a background thread) with `core` added, if it may be.
/// Counts only OS cores so a core claimed by Hard-RT never consumes a background slot,
/// and sheds excess holders if `os_cores` shrinks.
pub const fn claim_background(running: u64, core: u32, os_cores: u64) -> Option<u64> {
    if background_cores(os_cores) & bit(core) == 0 {
        return None;
    }
    let active = (running & os_cores).count_ones();
    let cap = background_cap(os_cores);
    if running & bit(core) != 0 {
        if active > cap {
            return None;
        }
        return Some(running);
    }
    if active >= cap {
        return None;
    }
    Some(running | bit(core))
}

/// The cores a background thread may be queued on: while all the slots are taken, the cores
/// that hold them (it takes turns there), else any core it may use.
pub const fn background_targets(running: u64, os_cores: u64) -> u64 {
    let holders = running & os_cores;
    if holders != 0 && holders.count_ones() >= background_cap(os_cores) { holders } else { background_cores(os_cores) }
}

// --- where a thread that became ready goes ---

const fn narrow(mask: u64, want: u64) -> u64 {
    if mask & want != 0 { mask & want } else { mask }
}

/// The idle core a ready thread takes: one of the kind it prefers, if any is idle; of those the
/// one it last ran on (its cache is warm), else one whose SMT sibling is idle as well, and the
/// boot core last.
pub fn pick_idle(idle: u64, preferred: u64, last: u32, sibling_busy: impl Fn(u32) -> bool) -> Option<u32> {
    let idle = narrow(idle, preferred);
    if idle & bit(last) != 0 {
        return Some(last);
    }
    let idle = narrow(idle, !1);
    cores(idle).find(|&core| !sibling_busy(core)).or_else(|| cores(idle).next())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoreLoad {
    pub core: u32,
    /// The level of the thread on the core, or of one waiting there that goes before it.
    pub running: u8,
    /// Threads that go before the newcomer.
    pub waiting: u64,
}

/// The busy core a ready thread is queued on: the one whose thread matters least, then the
/// shortest queue, then the core it last ran on, and the boot core last.
pub fn pick_busy(loads: impl Iterator<Item = CoreLoad>, last: u32) -> Option<CoreLoad> {
    loads.min_by_key(|c| (core::cmp::Reverse(c.running), c.waiting, c.core != last, c.core == 0, c.core))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(waited: [Option<u64>; LEVELS], since_aged_ns: u64, limit: u8) -> Vec<u8> {
        Dispatch::Preempt(limit).picks(waited, since_aged_ns).map(|(level, _)| level).collect()
    }

    #[test]
    fn strict_order_and_limit() {
        let fresh = [Some(0); LEVELS];
        assert_eq!(order(fresh, u64::MAX, IDLE), [0, 1, 2, 3]);
        // The running thread is interrupted by its own level and better ones only.
        assert_eq!(order(fresh, u64::MAX, INTERACTIVE), [0]);
        assert_eq!(order(fresh, u64::MAX, NORMAL), [0, 1]);
        assert_eq!(order(fresh, u64::MAX, BACKGROUND), [0, 1, 2]);
    }

    #[test]
    fn preemption_aging_passes_normal_once_a_period_and_interactive_never() {
        let old = Some(AGING_NS);
        assert_eq!(order([Some(0), Some(0), old, Some(0)], AGING_NS, NORMAL), [0, 2, 1]);
        assert_eq!(order([Some(0), Some(0), old, Some(AGING_NS + 1)], AGING_NS, IDLE), [0, 3, 1, 2]);
        assert_eq!(order([Some(0), Some(0), old, old], AGING_NS - 1, NORMAL), [0, 1]);
        assert_eq!(order([None, None, old, old], u64::MAX, INTERACTIVE), [0]);
        assert_eq!(order([None, Some(0), Some(AGING_NS - 1), None], u64::MAX, NORMAL), [0, 1]);
        // However long normal work waited, its place does not change.
        assert_eq!(order([Some(0), Some(u64::MAX), Some(0), Some(0)], u64::MAX, IDLE), [0, 1, 2, 3]);
    }

    #[test]
    fn only_a_voluntary_yield_can_promote_a_waiter_past_interactive_work() {
        let old = [Some(0), Some(AGING_NS), Some(0), None];
        let order = |dispatch: Dispatch, waited, elapsed| dispatch.picks(waited, elapsed).collect::<Vec<_>>();
        let regular = vec![(INTERACTIVE, false), (NORMAL, false), (BACKGROUND, false), (IDLE, false)];
        assert_eq!(order(Dispatch::Free, old, AGING_NS), regular);
        assert_eq!(order(Dispatch::Yield, old, AGING_NS - 1), regular);
        assert_eq!(order(Dispatch::Yield, old, AGING_NS),
            [(NORMAL, true), (INTERACTIVE, false), (BACKGROUND, false), (IDLE, false)]);
        let older = [Some(0), Some(AGING_NS), Some(AGING_NS + 1), None];
        assert_eq!(order(Dispatch::Yield, older, AGING_NS),
            [(BACKGROUND, true), (NORMAL, true), (INTERACTIVE, false), (IDLE, false)]);
        assert_eq!(order(Dispatch::Preempt(INTERACTIVE), older, AGING_NS), [(INTERACTIVE, false)]);
    }

    #[test]
    fn background_quota_cannot_hide_a_waiting_normal_holder_on_yield() {
        for level in [BACKGROUND, IDLE] {
            let mut waited = [Some(0), Some(AGING_NS), None, None];
            waited[level as usize] = Some(AGING_NS + 1);
            let dispatch = |elapsed| Dispatch::Yield.picks(waited, elapsed).find(|&(l, _)| !is_background(l));
            assert_eq!(dispatch(AGING_NS), Some((NORMAL, true)));
            assert_eq!(dispatch(AGING_NS - 1), Some((INTERACTIVE, false)));
            waited[NORMAL as usize] = Some(AGING_NS - 1);
            assert_eq!(Dispatch::Yield.picks(waited, AGING_NS).find(|&(l, _)| !is_background(l)), Some((INTERACTIVE, false)));
        }
    }

    #[test]
    fn waiting_counts_pack_and_saturate() {
        let word = pack_waiting([1, 0, 3, 70_000]);
        assert_eq!([0, 1, 2, 3].map(|l| waiting_at(word, l)), [1, 0, 3, 0xFFFF]);
        assert_eq!(waiting_up_to(word, BACKGROUND), 4);
        assert_eq!([word, word >> 16 << 16, 0].map(first_waiting), [INTERACTIVE, BACKGROUND, NOTHING]);
        assert_eq!(waiting_behind(word, INTERACTIVE), Some(BACKGROUND));
        assert_eq!(waiting_behind(word, BACKGROUND), Some(IDLE));
        assert_eq!(waiting_behind(word, IDLE), None);
        assert_eq!(waiting_behind(word, NOTHING), None);
        assert_eq!(pack_waiting([0; LEVELS]), 0);
    }

    #[test]
    fn background_takes_half_the_cores_and_not_the_boot_core() {
        for n in 1..=64u32 {
            let os_cores = u64::MAX >> (64 - n);
            let mut running = 0;
            for core in 0..n {
                if let Some(now) = claim_background(running, core, os_cores) {
                    running = now;
                }
            }
            assert_eq!(running.count_ones(), (n / 2).max(1), "{n} cores");
            assert_eq!(running & 1 != 0, n == 1, "{n} cores");
            // A core that holds a slot keeps it; a full machine queues behind the holders.
            for core in cores(running) {
                assert_eq!(claim_background(running, core, os_cores), Some(running));
            }
            assert_eq!(background_targets(running, os_cores), running);
        }
        assert_eq!(background_targets(0b0010, 0b1111), 0b1110);
        // Hard-RT threads took all but the boot core.
        assert_eq!(claim_background(0, 0, 0b0001), Some(0b0001));
        // The only slot is held by a core that has left the OS cores: no holder to wait behind,
        // and a leaked Hard-RT bit never blocks an OS core from claiming a slot.
        assert_eq!(background_targets(0b0010, 0b0001), 0b0001);
        assert_eq!(claim_background(0b0010, 0, 0b0001), Some(0b0011));
        // Hard-RT shrinks an 8-core box to 5 OS cores (cap 2): 4 existing holders shed excess slots.
        assert_eq!(claim_background(0b0001_1110, 1, 0b0001_1111), None);
        assert_eq!(claim_background(0b0000_0110, 1, 0b0001_1111), Some(0b0000_0110));
    }

    #[test]
    fn idle_core_choice() {
        let alone = |_| false;
        assert_eq!(pick_idle(0, 0, 3, alone), None);
        assert_eq!(pick_idle(0b1010, 0, 3, alone), Some(3)); // the core it knows
        assert_eq!(pick_idle(0b0111, 0, 3, alone), Some(1)); // not the boot core
        assert_eq!(pick_idle(0b0001, 0, 3, alone), Some(0)); // unless it is all there is
        assert_eq!(pick_idle(0b1110, 0b0100, 3, alone), Some(2)); // the kind it prefers
        assert_eq!(pick_idle(0b1010, 0b0100, 3, alone), Some(3)); // none of that kind is idle
        assert_eq!(pick_idle(0b0110, 0, 3, |core| core == 1), Some(2)); // a whole core first
        assert_eq!(pick_idle(0b0110, 0, 3, |_| true), Some(1));
    }

    #[test]
    fn busy_core_choice() {
        let load = |core, running, waiting| CoreLoad { core, running, waiting };
        let pick = |loads: &[CoreLoad], last| pick_busy(loads.iter().copied(), last).map(|c| c.core);
        // The least important thread gives way, wherever the newcomer ran before.
        assert_eq!(pick(&[load(0, NORMAL, 0), load(1, INTERACTIVE, 0), load(2, BACKGROUND, 5)], 1), Some(2));
        // Nobody to interrupt: a core of its own level, never one behind a more important thread.
        assert_eq!(pick(&[load(1, INTERACTIVE, 0), load(2, NORMAL, 3), load(3, NORMAL, 1)], 1), Some(3));
        assert_eq!(pick(&[load(0, NORMAL, 0), load(1, NORMAL, 0), load(2, NORMAL, 0)], 2), Some(2));
        assert_eq!(pick(&[load(0, NORMAL, 0), load(1, NORMAL, 0)], 5), Some(1));
        assert_eq!(pick(&[], 0), None);
    }
}
