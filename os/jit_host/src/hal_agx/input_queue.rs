// SPDX-License-Identifier: MIT OR Apache-2.0
//! Backpressure for evdev-style input that never loses a transition. The resident kernel's HID
//! queue and the HAL's injected-input queue share this file (`#[path]`), so it has no dependencies.
#![forbid(unsafe_code)]

use alloc::collections::VecDeque;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const SYN_REPORT: u16 = 0;
const KEY_REPEAT: i32 = 2;

/// One evdev record as the queue reads it.
pub trait InputRecord: Copy {
    /// `(event_type, code, value)`
    fn parts(&self) -> (u16, u16, i32);
    fn with_value(self, value: i32) -> Self;
}

/// A FIFO that starts coalescing once it holds `soft_cap` records. Pointer and wheel motion merge
/// into the newest record of the same axis behind the last key or button, redundant report
/// markers and autorepeats are left out, and presses, releases and every other record are always
/// kept, so the queue grows past `soft_cap` only with real transitions.
pub struct InputQueue<E> {
    pub(crate) events: VecDeque<E>,
    soft_cap: usize,
    coalesced: u64,
    dropped: u64,
}

impl<E: InputRecord> InputQueue<E> {
    pub const fn new(soft_cap: usize) -> Self {
        Self { events: VecDeque::new(), soft_cap, coalesced: 0, dropped: 0 }
    }

    pub fn pop_front(&mut self) -> Option<E> {
        self.events.pop_front()
    }

    /// Records folded into a queued one: `(motion and report markers, autorepeats left out)`.
    pub fn counters(&self) -> (u64, u64) {
        (self.coalesced, self.dropped)
    }

    pub fn push(&mut self, event: E) {
        if self.events.len() >= self.soft_cap {
            let (kind, code, value) = event.parts();
            match kind {
                EV_SYN if code == SYN_REPORT => {
                    if self.events.back().is_some_and(|e| matches!(e.parts(), (EV_SYN, SYN_REPORT, _))) {
                        self.coalesced += 1;
                        return;
                    }
                }
                // X, Y, wheel and horizontal wheel (both resolutions).
                EV_REL if matches!(code, 0 | 1 | 6 | 8 | 11 | 12) => {
                    if self.merge(kind, code, |old| old.saturating_add(value)) {
                        return;
                    }
                }
                // Absolute X and Y only: other axes (multitouch slots) carry state.
                EV_ABS if code <= 1 => {
                    if self.merge(kind, code, |_| value) {
                        return;
                    }
                }
                EV_KEY if value == KEY_REPEAT => {
                    let last_key = self.events.iter().rev().map(E::parts).find(|p| p.0 == EV_KEY);
                    if last_key == Some((EV_KEY, code, KEY_REPEAT)) {
                        self.dropped += 1;
                        return;
                    }
                }
                _ => {}
            }
        }
        self.events.push_back(event);
    }

    /// Motion never crosses a key or button: a click lands where the pointer was then.
    fn merge(&mut self, kind: u16, code: u16, value: impl FnOnce(i32) -> i32) -> bool {
        for old in self.events.iter_mut().rev() {
            let (old_kind, old_code, old_value) = old.parts();
            if old_kind == EV_KEY {
                break;
            }
            if (old_kind, old_code) == (kind, code) {
                *old = old.with_value(value(old_value));
                self.coalesced += 1;
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    impl InputRecord for (u16, u16, i32) {
        fn parts(&self) -> (u16, u16, i32) { *self }
        fn with_value(self, value: i32) -> Self { (self.0, self.1, value) }
    }

    const SYN: (u16, u16, i32) = (EV_SYN, SYN_REPORT, 0);

    #[test]
    fn transitions_survive_a_motion_burst_with_a_stalled_consumer() {
        let mut q = InputQueue::new(16);
        let transitions = [(EV_KEY, 30, 1), (EV_KEY, 0x110, 1), (EV_KEY, 30, 0), (EV_KEY, 0x110, 0)];
        let mut sent_x = 0;
        for key in transitions {
            for _ in 0..1200 {
                for event in [(EV_REL, 0, 3), (EV_REL, 1, -1), SYN] {
                    q.push(event);
                }
                sent_x += 3;
            }
            q.push(key);
            q.push(SYN);
        }
        // Each transition adds at most itself, one record per axis and two report markers.
        assert!(q.events.len() <= 16 + 5 * transitions.len(), "{}", q.events.len());
        assert!(q.counters().0 > 10_000);
        let out: Vec<_> = core::iter::from_fn(|| q.pop_front()).collect();
        let keys: Vec<_> = out.iter().copied().filter(|e| e.0 == EV_KEY).collect();
        assert_eq!(keys, transitions);
        assert_eq!(out.iter().filter(|e| e.0 == EV_REL && e.1 == 0).map(|e| e.2).sum::<i32>(), sent_x);
        // Every burst's motion is still ahead of the transition that followed it.
        let mut moved = 0;
        for event in out {
            match event {
                (EV_REL, 0, v) => moved += v,
                (EV_KEY, 30, 1) => assert_eq!(moved, 3600),
                (EV_KEY, 0x110, 1) => assert_eq!(moved, 7200),
                (EV_KEY, 30, 0) => assert_eq!(moved, 10800),
                _ => {}
            }
        }
    }

    #[test]
    fn a_full_queue_keeps_the_latest_position_and_folds_autorepeat() {
        let mut q = InputQueue::new(1);
        q.push((EV_KEY, 30, 1));
        for x in 0..1000 {
            q.push((EV_ABS, 0, x));
            q.push((EV_KEY, 30, KEY_REPEAT));
        }
        q.push((EV_KEY, 30, 0));
        let out: Vec<_> = core::iter::from_fn(|| q.pop_front()).collect();
        assert_eq!(out.first(), Some(&(EV_KEY, 30, 1)));
        assert_eq!(out.last(), Some(&(EV_KEY, 30, 0)));
        assert!(out.len() <= 6, "{out:?}");
        assert_eq!(out.iter().rev().find(|e| e.0 == EV_ABS), Some(&(EV_ABS, 0, 999)));
        assert!(q.counters().1 >= 998);
    }

    #[test]
    fn below_the_cap_nothing_is_touched() {
        let mut q = InputQueue::new(8);
        let events = [(EV_REL, 0, 1), SYN, SYN, (EV_REL, 0, 1)];
        events.into_iter().for_each(|e| q.push(e));
        assert_eq!(core::iter::from_fn(|| q.pop_front()).collect::<Vec<_>>(), events);
        assert_eq!(q.counters(), (0, 0));
    }
}
