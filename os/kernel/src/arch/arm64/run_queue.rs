//! CPU masks and scheduler queues. Ready threads and their nonempty CPU
//! set share the scheduler's guard.
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate alloc;
use alloc::collections::VecDeque;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// A lendable core stays reserved from admission through the switch back to
/// the permanent stack. Writers and dispatch hold SCHED. IRQs only observe.
pub(super) struct RtSlot(AtomicU64);

impl RtSlot {
    pub(super) const fn new() -> Self { Self(AtomicU64::new(0)) }

    pub(super) fn available(&self) -> bool { self.0.load(Ordering::Acquire) == 0 }

    pub(super) fn reserve(&self, id: u64, resched: &AtomicBool) {
        debug_assert!(id != 0 && self.available());
        self.0.store(id, Ordering::Release);
        // A running borrower must leave at the next safe point. A fresh
        // dispatch clears the request before starting the RT thread.
        resched.store(true, Ordering::Release);
    }

    pub(super) fn select(&self, borrow: impl FnOnce() -> Option<u64>) -> Option<u64> {
        match self.0.load(Ordering::Acquire) {
            0 => borrow(),
            id => Some(id),
        }
    }

    pub(super) fn finish(&self, id: u64) {
        debug_assert_eq!(self.0.load(Ordering::Relaxed), id);
        self.0.store(0, Ordering::Release);
    }
}

pub(super) struct RunQueues<const N: usize> {
    queues: [VecDeque<u64>; N],
    nonempty: u64,
}

impl<const N: usize> RunQueues<N> {
    pub(super) const fn new() -> Self {
        assert!(N <= u64::BITS as usize);
        Self { queues: [const { VecDeque::new() }; N], nonempty: 0 }
    }

    pub(super) fn push(&mut self, cpu: usize, id: u64) {
        self.queues[cpu].push_back(id);
        self.nonempty |= 1 << cpu;
    }

    pub(super) fn remove(&mut self, cpu: usize, pos: usize) -> Option<u64> {
        let queue = &mut self.queues[cpu];
        let id = queue.remove(pos)?;
        if queue.is_empty() { self.nonempty &= !(1 << cpu); }
        Some(id)
    }

    /// Moves `cpu`'s queue into `other`'s storage when that has more room. Returns the storage
    /// left over.
    pub(super) fn move_into(&mut self, cpu: usize, mut other: VecDeque<u64>) -> VecDeque<u64> {
        let queue = &mut self.queues[cpu];
        if other.capacity() > queue.capacity() {
            other.extend(queue.drain(..));
            core::mem::swap(queue, &mut other);
        }
        other
    }

    pub(super) fn is_empty(&self) -> bool { self.nonempty == 0 }

    /// Preserve CPU order for equal-priority steals.
    pub(super) fn ready_cpus(&self) -> impl Iterator<Item = usize> {
        cpu_indices(self.nonempty)
    }
}

/// Each published CPU exactly once in slot order, even with holes.
pub(super) fn cpu_indices(mut mask: u64) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        if mask == 0 { return None; }
        let cpu = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(cpu)
    })
}

impl<const N: usize> core::ops::Index<usize> for RunQueues<N> {
    type Output = VecDeque<u64>;
    fn index(&self, cpu: usize) -> &Self::Output { &self.queues[cpu] }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_cpus_include_sparse_and_last_slots() {
        for mask in [0, 1, 0x3f, 0x3ff, (1 << 63) | 0x45, u64::MAX] {
            assert!(cpu_indices(mask).eq((0..64).filter(|&c| mask & (1 << c) != 0)));
        }
    }

    #[test]
    fn a_claim_preempts_the_borrower_and_survives_dispatch() {
        let slot = RtSlot::new();
        let resched = AtomicBool::new(false);
        let mut run = RunQueues::<6>::new();
        run.push(4, 1);
        run.push(4, 2);
        assert_eq!(slot.select(|| run.remove(4, 0)), Some(1));
        slot.reserve(3, &resched);
        assert!(resched.swap(false, Ordering::Acquire));
        assert_eq!(slot.select(|| run.remove(4, 0)), Some(3));
        assert!(!slot.available());
        assert_eq!(run[4].front(), Some(&2));
        slot.finish(3);
        assert!(slot.available());
        assert_eq!(slot.select(|| run.remove(4, 0)), Some(2));
    }

    #[test]
    fn local_dispatch_and_steals_clear_only_the_last_ready_bit() {
        let mut run = RunQueues::<64>::new();
        assert!(run.is_empty());
        assert_eq!(run.ready_cpus().next(), None);
        for (cpu, id) in [(63, 1), (0, 2), (4, 3), (4, 4), (4, 5)] { run.push(cpu, id); }
        assert_eq!(run.remove(4, 1), Some(4));
        assert_eq!(run.remove(4, 2), None);
        assert!(run[4].iter().copied().eq([3, 5]));
        assert!(run.ready_cpus().eq([0, 4, 63]));
        // More room for a queue leaves its order and what is ready.
        assert_eq!(run.move_into(4, VecDeque::new()).capacity(), 0);
        assert!(run.move_into(4, VecDeque::with_capacity(64)).is_empty() && run[4].capacity() >= 64);
        assert!(run[4].iter().copied().eq([3, 5]) && run.ready_cpus().eq([0, 4, 63]));
        for cpu in [0, 4, 63, 4] {
            assert!(run.remove(cpu, 0).is_some());
            assert!(run.ready_cpus().eq((0..64).filter(|&c| !run[c].is_empty())));
        }
        assert!(run.is_empty());
    }
}
