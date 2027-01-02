//! Wait-free ways from one core to another, over atomic words. [`Mailbox`] keeps only the newest
//! value: each side owns one of three buffers and swaps it with the one in the middle, so neither
//! ever waits, and no value is torn. [`WordRing`] keeps every value in order until it is full.
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU32, AtomicU8, Ordering};

/// The middle buffer holds a value the subscriber has not taken.
const FRESH: u8 = 4;
const INDEX: u8 = 3;

pub struct Mailbox<const N: usize> {
    buffers: [[AtomicU32; N]; 3],
    /// The index of the middle buffer, and `FRESH`.
    middle: AtomicU8,
}

/// The only writer.
pub struct Publisher<'a, const N: usize> {
    shared: &'a Mailbox<N>,
    own: u8,
}

/// The only reader.
pub struct Subscriber<'a, const N: usize> {
    shared: &'a Mailbox<N>,
    own: u8,
}

impl<const N: usize> Mailbox<N> {
    pub const fn new() -> Self {
        Self { buffers: [const { [const { AtomicU32::new(0) }; N] }; 3], middle: AtomicU8::new(1) }
    }

    /// Its two ends, empty. The exclusive borrow makes them the only ones.
    pub fn split(&mut self) -> (Publisher<'_, N>, Subscriber<'_, N>) {
        *self.middle.get_mut() = 1;
        let shared = &*self;
        (Publisher { shared, own: 0 }, Subscriber { shared, own: 2 })
    }
}

impl<const N: usize> Default for Mailbox<N> {
    fn default() -> Self { Self::new() }
}

impl<const N: usize> Publisher<'_, N> {
    /// Replaces a value that was not taken yet.
    pub fn publish(&mut self, words: &[u32; N]) {
        for (cell, &word) in self.shared.buffers[usize::from(self.own)].iter().zip(words) { cell.store(word, Ordering::Relaxed); }
        self.own = self.shared.middle.swap(self.own | FRESH, Ordering::AcqRel) & INDEX;
    }
}

impl<const N: usize> Subscriber<'_, N> {
    /// The newest value, once.
    pub fn take(&mut self) -> Option<[u32; N]> {
        if self.shared.middle.load(Ordering::Relaxed) & FRESH == 0 { return None; }
        self.own = self.shared.middle.swap(self.own, Ordering::AcqRel) & INDEX;
        let buffer = &self.shared.buffers[usize::from(self.own)];
        Some(core::array::from_fn(|i| buffer[i].load(Ordering::Relaxed)))
    }
}

/// `N` values of `W` words between one writer and one reader. `N` is a power of two.
pub struct WordRing<const W: usize, const N: usize> {
    slots: [[AtomicU32; W]; N],
    /// Values ever written and ever read, wrapping.
    written: AtomicU32,
    read: AtomicU32,
}

/// The only writer.
pub struct RingWriter<'a, const W: usize, const N: usize>(&'a WordRing<W, N>);

/// The only reader.
pub struct RingReader<'a, const W: usize, const N: usize>(&'a WordRing<W, N>);

impl<const W: usize, const N: usize> WordRing<W, N> {
    pub const fn new() -> Self {
        const { assert!(N.is_power_of_two() && N <= 1 << 30) };
        Self { slots: [const { [const { AtomicU32::new(0) }; W] }; N], written: AtomicU32::new(0), read: AtomicU32::new(0) }
    }

    /// Its two ends, empty. The exclusive borrow makes them the only ones.
    pub fn split(&mut self) -> (RingWriter<'_, W, N>, RingReader<'_, W, N>) {
        *self.read.get_mut() = *self.written.get_mut();
        let shared = &*self;
        (RingWriter(shared), RingReader(shared))
    }
}

impl<const W: usize, const N: usize> Default for WordRing<W, N> {
    fn default() -> Self { Self::new() }
}

impl<const W: usize, const N: usize> RingWriter<'_, W, N> {
    /// False, with nothing written, if the reader is `N` values behind.
    pub fn push(&mut self, words: &[u32; W]) -> bool {
        let at = self.0.written.load(Ordering::Relaxed);
        if at.wrapping_sub(self.0.read.load(Ordering::Acquire)) as usize >= N { return false; }
        for (cell, &word) in self.0.slots[at as usize % N].iter().zip(words) { cell.store(word, Ordering::Relaxed); }
        self.0.written.store(at.wrapping_add(1), Ordering::Release);
        true
    }
}

impl<const W: usize, const N: usize> RingReader<'_, W, N> {
    /// The oldest value.
    pub fn pop(&mut self) -> Option<[u32; W]> {
        let at = self.0.read.load(Ordering::Relaxed);
        if at == self.0.written.load(Ordering::Acquire) { return None; }
        let slot = &self.0.slots[at as usize % N];
        let words = core::array::from_fn(|i| slot[i].load(Ordering::Relaxed));
        self.0.read.store(at.wrapping_add(1), Ordering::Release);
        Some(words)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_ring_refuses_and_keeps_the_order_across_threads() {
        let mut ring = WordRing::<2, 4>::new();
        let (mut tx, mut rx) = ring.split();
        assert!((0..4).all(|i| tx.push(&[i, !i])));
        assert!(!tx.push(&[4, !4]));
        assert_eq!(rx.pop(), Some([0, !0]));
        assert!(tx.push(&[4, !4]));
        std::thread::scope(|scope| {
            scope.spawn(move || (5..5_000).for_each(|i| while !tx.push(&[i, !i]) { std::thread::yield_now() }));
            for i in 1..5_000 {
                let got = loop { if let Some(got) = rx.pop() { break got } else { std::thread::yield_now() } };
                assert_eq!(got, [i, !i]);
            }
        });
        // New ends start empty.
        let (mut tx, _) = ring.split();
        tx.push(&[1, 1]);
        assert_eq!(ring.split().1.pop(), None);
    }
}
