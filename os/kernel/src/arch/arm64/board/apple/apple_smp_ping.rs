//! Secondary boot state. Repeated fast IPI deliveries to a slot count once.
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU64, Ordering};

pub struct Replies(AtomicU64);

/// Keep the verdict at the deadline even if another FIQ arrives during recovery.
#[derive(Default)]
pub struct Ping {
    pub targets: u64,
    pub missing: u64,
    pub retries: u32,
}

impl Ping {
    pub fn complete(&self, expected_cpus: usize) -> bool {
        self.missing == 0 && self.targets.count_ones() as usize + 1 == expected_cpus
    }
}

impl Replies {
    pub const fn new() -> Self { Self(AtomicU64::new(0)) }

    pub fn acknowledge(&self, slot: usize) {
        self.0.fetch_or(1 << slot, Ordering::Release);
    }

    /// Retry at the same 5 ms spacing as secondary parking, within a single 50 ms window.
    pub fn probe(&self, targets: u64, hz: u64, mut counter: impl FnMut() -> u64, mut send: impl FnMut(u64)) -> Ping {
        if targets == 0 { return Ping::default(); }
        let limit = hz / 20;
        let interval = (hz / 200).max(1);
        let mut next_retry = interval;
        let mut retries = 0;
        send(targets);
        let start = counter();
        loop {
            let elapsed = counter().wrapping_sub(start);
            let missing = targets & !self.0.load(Ordering::Acquire);
            if missing == 0 || elapsed >= limit {
                return Ping { targets, missing, retries };
            }
            if elapsed >= next_retry {
                send(missing);
                retries += 1;
                next_retry = elapsed + interval;
            }
            core::hint::spin_loop();
        }
    }
}

/// EL2 runs without translation or a stack. Keep each fault on its own cache line.
/// The vector publishes the nonzero secondary slot last, after the syndrome and addresses.
#[repr(C, align(128))]
pub struct El2Trap {
    pub slot: AtomicU64,
    pub vector: AtomicU64,
    pub esr: AtomicU64,
    pub elr: AtomicU64,
    pub far: AtomicU64,
}

impl El2Trap {
    pub const fn new() -> Self {
        Self {
            slot: AtomicU64::new(0), vector: AtomicU64::new(0), esr: AtomicU64::new(0),
            elr: AtomicU64::new(0), far: AtomicU64::new(0),
        }
    }

    pub fn snapshot(&self) -> Option<TrapSnapshot> {
        let slot = self.slot.load(Ordering::Acquire);
        if slot == 0 { return None; }
        let esr = self.esr.load(Ordering::Relaxed);
        Some(TrapSnapshot {
            slot, vector: self.vector.load(Ordering::Relaxed), ec: (esr >> 26) & 63,
            esr, elr: self.elr.load(Ordering::Relaxed), far: self.far.load(Ordering::Relaxed),
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct TrapSnapshot {
    pub slot: u64,
    pub vector: u64,
    pub ec: u64,
    pub esr: u64,
    pub elr: u64,
    pub far: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StartupAction { MarkAndRestart, ClearMarker, Hold }

pub fn startup_action(ready: bool, marked: bool) -> StartupAction {
    match (ready, marked) {
        (false, false) => StartupAction::MarkAndRestart,
        (true, true) => StartupAction::ClearMarker,
        _ => StartupAction::Hold,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el2_trap_publishes_the_slot_last_and_decodes_the_exception_class() {
        let trap = El2Trap::new();
        assert_eq!(core::mem::size_of::<El2Trap>(), 128);
        assert_eq!(core::mem::align_of::<El2Trap>(), 128);
        trap.esr.store(0x9200_0047, Ordering::Relaxed);
        trap.elr.store(0x1004, Ordering::Relaxed);
        trap.far.store(0x8000, Ordering::Relaxed);
        trap.vector.store(8, Ordering::Relaxed);
        assert_eq!(trap.snapshot(), None);
        trap.slot.store(7, Ordering::Release);
        assert_eq!(trap.snapshot(), Some(TrapSnapshot {
            slot: 7, vector: 8, ec: 0x24, esr: 0x9200_0047, elr: 0x1004, far: 0x8000,
        }));
    }

    #[test]
    fn permission_abort_keeps_the_faulting_pc_and_address() {
        let trap = El2Trap::new();
        trap.vector.store(8, Ordering::Relaxed);
        trap.esr.store(0x9200_004c, Ordering::Relaxed);
        trap.elr.store(0xffff_ffff_801b_0ce0, Ordering::Relaxed);
        trap.far.store(0xffff_8100_03a6_4228, Ordering::Relaxed);
        assert_eq!(trap.snapshot(), None);
        trap.slot.store(1, Ordering::Release);
        assert_eq!(trap.snapshot(), Some(TrapSnapshot {
            slot: 1, vector: 8, ec: 0x24, esr: 0x9200_004c, elr: 0xffff_ffff_801b_0ce0,
            far: 0xffff_8100_03a6_4228,
        }));
    }

    #[test]
    fn all_nine_missing_stay_missing_after_the_last_retry() {
        let replies = Replies::new();
        let mut now = 0;
        let mut rounds = 0;
        let ping = replies.probe(0x3fe, 1000, || { now += 1; now }, |slots| {
            assert_eq!(slots, 0x3fe);
            rounds += 1;
        });
        assert_eq!((now, rounds, ping.retries, ping.missing), (51, 10, 9, 0x3fe));
        for slot in 1..10 { replies.acknowledge(slot); }
        assert!(!ping.complete(10));
    }

    #[test]
    fn only_a_successful_join_rearms_the_one_hardware_retry() {
        use StartupAction::*;
        assert_eq!(startup_action(false, false), MarkAndRestart);
        assert_eq!(startup_action(false, true), Hold);
        assert_eq!(startup_action(true, true), ClearMarker);
        assert_eq!(startup_action(true, false), Hold);
    }

    #[test]
    fn retries_only_unanswered_slots_across_counter_wrap() {
        let replies = Replies::new();
        let mut now = u64::MAX - 3;
        let mut sent = Vec::new();
        let ping = replies.probe(0b1110, 1000, || { now = now.wrapping_add(1); now }, |slots| {
            sent.push(slots);
            match sent.len() {
                1 => {} // First round lost.
                2 => {
                    replies.acknowledge(1);
                    replies.acknowledge(3);
                    replies.acknowledge(3);
                }
                _ => replies.acknowledge(2),
            }
        });
        assert_eq!(sent, [0b1110, 0b1110, 0b0100]);
        assert_eq!(ping.retries, 2);
        assert!(ping.complete(4));
        assert!(!ping.complete(5));
    }

    #[test]
    fn duplicate_and_late_replies_cannot_cover_a_missing_core() {
        let replies = Replies::new();
        let mut now = 0;
        let missing = 1u64 << 63;
        let ping = replies.probe(missing | 2, 1000, || { now += 1; now }, |_| replies.acknowledge(1));
        assert_eq!(now, 51);
        assert_eq!(ping.retries, 9);
        assert_eq!(ping.missing, missing);
        replies.acknowledge(63);
        assert!(!ping.complete(3));
    }
}
