//! A value one thread replaces while another uses it in place, neither blocked by a lock.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

/// A value one thread (the owner: a UI or command thread) replaces and another (the user: a
/// realtime thread) uses in place. The user never waits: a use that finds a replace under way,
/// or no value, is skipped. A replace waits only for the one use already admitted, then hands
/// the old value back, so it is dropped on the replacing thread and is never used again once
/// `replace` has returned. An owner that must not wait where it is begins the replace there and
/// finishes it elsewhere ([`Slot::begin_replace`]).
pub struct Slot<T> {
    busy: AtomicBool,
    /// the replaces begun and not finished: no use starts while there is one
    changing: AtomicUsize,
    /// the replaces begun so far
    turns: AtomicU64,
    held: UnsafeCell<Held<T>>,
}

struct Held<T> {
    value: Option<T>,
    /// the turn of the replace that set it
    turn: u64,
}

// SAFETY: `held` is reached only by the one thread holding `busy`.
unsafe impl<T: Send> Send for Slot<T> {}
unsafe impl<T: Send> Sync for Slot<T> {}

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Slot::new(None)
    }
}

impl<T> Slot<T> {
    pub const fn new(value: Option<T>) -> Slot<T> {
        Slot {
            busy: AtomicBool::new(false),
            changing: AtomicUsize::new(0),
            turns: AtomicU64::new(0),
            held: UnsafeCell::new(Held { value, turn: 0 }),
        }
    }

    /// Set (or clear) the value and get the old one back, once its last use is over.
    pub fn replace(&self, mut value: Option<T>) -> Option<T> {
        let turn = self.begin();
        self.end(turn, &mut value);
        value
    }

    /// Begins a [`Slot::replace`] and never waits: no use starts from here on, and the one that
    /// runs may still run until the replace is finished. Of several begun, the last one's value
    /// stays, whatever order they finish in.
    pub fn begin_replace(self: &Arc<Self>, value: Option<T>) -> Replacing<T> {
        Replacing { turn: self.begin(), slot: self.clone(), value, finished: false }
    }

    fn begin(&self) -> u64 {
        self.changing.fetch_add(1, Ordering::SeqCst);
        self.turns.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Swaps `value` in unless a use runs (false). A later replace that finished first keeps its
    /// own: the value of this one is then left with the caller.
    fn try_end(&self, turn: u64, value: &mut Option<T>) -> bool {
        if self.busy.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return false;
        }
        // SAFETY: `busy` is ours, so no use is reading the value
        let held = unsafe { &mut *self.held.get() };
        if turn > held.turn {
            held.turn = turn;
            std::mem::swap(&mut held.value, value);
        }
        self.busy.store(false, Ordering::SeqCst);
        self.changing.fetch_sub(1, Ordering::SeqCst);
        true
    }

    fn end(&self, turn: u64, value: &mut Option<T>) {
        let mut spins = 0u32;
        while !self.try_end(turn, value) {
            spins += 1;
            // (the use may need this core to end)
            if spins % 64 == 0 { std::thread::yield_now() } else { std::hint::spin_loop() }
        }
    }

    /// Use the value unless there is none or a replace is under way (`None` then). Never waits.
    #[inline]
    pub fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        if self.changing.load(Ordering::SeqCst) != 0
            || self.busy.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err()
        {
            return None;
        }
        struct Leave<'a>(&'a AtomicBool);
        impl Drop for Leave<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _leave = Leave(&self.busy);
        // SAFETY: `busy` is ours until `_leave` drops, so no replace writes the value
        unsafe { &mut *self.held.get() }.value.as_mut().map(f)
    }
}

/// A replace begun ([`Slot::begin_replace`]): the old value may be in use until it is finished.
/// Dropped unfinished, it finishes there, waiting for that use.
#[must_use = "the old value may be in use until the replace is finished"]
pub struct Replacing<T> {
    slot: Arc<Slot<T>>,
    turn: u64,
    /// the new value, then the old one
    value: Option<T>,
    finished: bool,
}

impl<T> Replacing<T> {
    /// Finishes unless the old value is in use; whether it is finished. Never waits.
    pub fn try_finish(&mut self) -> bool {
        self.finished = self.finished || self.slot.try_end(self.turn, &mut self.value);
        self.finished
    }

    /// Waits for the old value's last use and gets it back.
    pub fn finish(mut self) -> Option<T> {
        self.wait();
        self.value.take()
    }

    fn wait(&mut self) {
        if !self.finished {
            self.slot.end(self.turn, &mut self.value);
            self.finished = true;
        }
    }
}

impl<T> Drop for Replacing<T> {
    fn drop(&mut self) {
        self.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A user thread uses the slot as fast as it can while the value is replaced under it:
    /// once a replace returns the old value is never used again and comes back to the replacing
    /// thread, the new one is used, and a cleared slot uses nothing.
    #[test]
    fn a_replace_under_running_uses_retires_the_old_value_at_once() {
        let slot: Arc<Slot<Arc<AtomicU64>>> = Arc::new(Slot::default());
        let counters = [Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0))];
        let stop = Arc::new(AtomicBool::new(false));
        let user = {
            let (slot, stop) = (slot.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    slot.with(|counter| counter.fetch_add(1, Ordering::SeqCst));
                }
            })
        };
        let wait_for_uses = |counter: &AtomicU64| {
            let start = counter.load(Ordering::SeqCst);
            while counter.load(Ordering::SeqCst) < start + 100 {
                std::hint::spin_loop();
            }
        };
        assert!(slot.replace(Some(counters[0].clone())).is_none());
        wait_for_uses(&counters[0]);
        for round in 0..200 {
            let (old, new) = (round % 2, 1 - round % 2);
            let back = slot.replace(Some(counters[new].clone())).expect("the old value comes back");
            assert!(Arc::ptr_eq(&back, &counters[old]));
            let frozen = counters[old].load(Ordering::SeqCst);
            wait_for_uses(&counters[new]);
            assert_eq!(counters[old].load(Ordering::SeqCst), frozen, "round {round}: used after replace returned");
        }
        assert!(slot.replace(None).is_some());
        let frozen = [counters[0].load(Ordering::SeqCst), counters[1].load(Ordering::SeqCst)];
        assert_eq!(slot.with(|_| ()), None, "a cleared slot has nothing to use");
        stop.store(true, Ordering::SeqCst);
        user.join().unwrap();
        assert_eq!([counters[0].load(Ordering::SeqCst), counters[1].load(Ordering::SeqCst)], frozen);
        // Only the test holds the counters now: nothing kept a copy.
        assert_eq!(Arc::strong_count(&counters[0]) + Arc::strong_count(&counters[1]), 2);
    }

    /// A replace begun while the value is in use keeps new uses out and does not wait; the value
    /// begun last stays, though an earlier replace finishes after it.
    #[test]
    fn a_begun_replace_never_waits_and_the_last_one_stays() {
        let slot = Arc::new(Slot::new(Some(1)));
        let (first, last) = slot
            .with(|value| {
                let mut first = slot.begin_replace(Some(2));
                let last = slot.begin_replace(Some(3));
                assert!(!first.try_finish(), "finished under the old value's use");
                assert_eq!(*value, 1);
                (first, last)
            })
            .unwrap();
        assert_eq!(slot.with(|_| ()), None, "a use started under a begun replace");
        assert_eq!(last.finish(), Some(1));
        assert_eq!(slot.with(|_| ()), None);
        assert_eq!(first.finish(), Some(2), "the value that never was in comes back");
        assert_eq!(slot.with(|value| *value), Some(3));
        drop(slot.begin_replace(None));
        assert_eq!(slot.with(|value| *value), None);
    }
}
