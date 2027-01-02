//! A fixed ring of PCM samples between one producer and one consumer, an interrupt handler and a
//! thread for example. No locks: each end owns its index and publishes it.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::dsp::average;

/// In a slot, above the 16 bits of the sample: samples are missing right before this one.
const GAP: u32 = 1 << 16;
/// In a flush, above the place where the consumer is to go on.
const FLUSH: u64 = 1 << 32;

/// `N` samples, a power of two. Fits in a `static`.
pub struct PcmRing<const N: usize> {
    slots: [AtomicU32; N],
    /// Samples ever written and ever read, wrapping.
    written: AtomicU32,
    read: AtomicU32,
    /// Samples that never got in, wrapping.
    lost: AtomicU32,
    /// The next sample written follows a gap. The producer's own.
    gap_next: AtomicBool,
    /// What the producer took back: [`FLUSH`] and the samples written by then, or 0.
    flush: AtomicU64,
    producer_taken: AtomicBool,
    consumer_taken: AtomicBool,
}

impl<const N: usize> Default for PcmRing<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> PcmRing<N> {
    pub const fn new() -> Self {
        const { assert!(N.is_power_of_two() && N <= 1 << 30) };
        Self {
            slots: [const { AtomicU32::new(0) }; N],
            written: AtomicU32::new(0),
            read: AtomicU32::new(0),
            lost: AtomicU32::new(0),
            gap_next: AtomicBool::new(false),
            flush: AtomicU64::new(0),
            producer_taken: AtomicBool::new(false),
            consumer_taken: AtomicBool::new(false),
        }
    }

    /// The writing end. There is one at a time: `None` while it is out.
    pub fn producer(&self) -> Option<Producer<'_, N>> {
        let taken = self.producer_taken.swap(true, Ordering::Acquire);
        (!taken).then(|| Producer { ring: self, written: self.written.load(Ordering::Relaxed) })
    }

    /// The reading end. There is one at a time: `None` while it is out.
    pub fn consumer(&self) -> Option<Consumer<'_, N>> {
        let taken = self.consumer_taken.swap(true, Ordering::Acquire);
        (!taken).then(|| Consumer { ring: self, read: self.read.load(Ordering::Relaxed), gap: false })
    }
}

pub struct Producer<'a, const N: usize> {
    ring: &'a PcmRing<N>,
    written: u32,
}

impl<const N: usize> Producer<'_, N> {
    pub fn len(&self) -> usize {
        self.written.wrapping_sub(self.ring.read.load(Ordering::Acquire)) as usize
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn free(&self) -> usize {
        N - self.len()
    }

    /// Writes what fits and returns how much that was. The rest is counted as lost: the consumer
    /// keeps the older samples.
    pub fn push(&mut self, samples: impl ExactSizeIterator<Item = i16>) -> usize {
        let count = samples.len();
        let fits = count.min(self.free());
        let mut mark = 0;
        if fits != 0 && self.ring.gap_next.load(Ordering::Relaxed) {
            self.ring.gap_next.store(false, Ordering::Relaxed);
            mark = GAP;
        }
        for sample in samples.take(fits) {
            self.ring.slots[self.written as usize % N].store(u32::from(sample as u16) | mark, Ordering::Relaxed);
            self.written = self.written.wrapping_add(1);
            mark = 0;
        }
        self.ring.written.store(self.written, Ordering::Release);
        if fits < count {
            self.note_lost((count - fits) as u32);
        }
        fits
    }

    /// [`Self::push`] for stereo frames, left first. The robot has one speaker, on the codec's left
    /// output, so the ring carries the average of both channels.
    pub fn push_stereo(&mut self, frames: &[[i16; 2]]) -> usize {
        self.push(frames.iter().map(|frame| average(*frame)))
    }

    /// Takes back what is queued now. Samples written after this are not affected, however late the
    /// consumer comes to it.
    pub fn flush(&mut self) {
        self.ring.flush.store(FLUSH | u64::from(self.written), Ordering::Release);
    }

    /// Tells the consumer that samples are missing here, however many are known to be. The next
    /// sample written carries the mark.
    pub fn note_lost(&mut self, samples: u32) {
        self.ring.gap_next.store(true, Ordering::Relaxed);
        self.ring.lost.fetch_add(samples, Ordering::Relaxed);
    }
}

impl<const N: usize> Drop for Producer<'_, N> {
    fn drop(&mut self) {
        self.ring.producer_taken.store(false, Ordering::Release);
    }
}

pub struct Consumer<'a, const N: usize> {
    ring: &'a PcmRing<N>,
    read: u32,
    gap: bool,
}

impl<const N: usize> Consumer<'_, N> {
    pub fn len(&self) -> usize {
        self.ring.written.load(Ordering::Acquire).wrapping_sub(self.read) as usize
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Samples lost on the way in, ever, also behind samples that still wait here. Wraps.
    pub fn lost(&self) -> u32 {
        self.ring.lost.load(Ordering::Relaxed)
    }

    /// Whether samples were missing before or among those read since the last call: lost on the way
    /// in, or skipped.
    pub fn take_gap(&mut self) -> bool {
        core::mem::take(&mut self.gap)
    }

    pub fn pop(&mut self) -> Option<i16> {
        if self.is_empty() {
            return None;
        }
        let sample = self.load(0);
        self.advance(1);
        Some(sample)
    }

    /// Hands the next `count` samples to `sink` in order, or none if there are fewer.
    pub fn read_exact(&mut self, count: usize, mut sink: impl FnMut(usize, i16)) -> bool {
        if self.len() < count {
            return false;
        }
        for i in 0..count {
            sink(i, self.load(i));
        }
        self.advance(count as u32);
        true
    }

    /// Drops the oldest samples until at most `keep` remain, and returns how many went: a reader that
    /// fell behind gets back to the present.
    pub fn skip_to_latest(&mut self, keep: usize) -> usize {
        let excess = self.len().saturating_sub(keep);
        self.advance(excess as u32);
        self.gap |= excess != 0;
        excess
    }

    /// Where the producer's last [`Producer::flush`] was, once.
    pub(crate) fn take_flush(&mut self) -> Option<u32> {
        // Nearly always there is none, and a load is cheaper than a swap.
        if self.ring.flush.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let flush = self.ring.flush.swap(0, Ordering::Acquire);
        (flush != 0).then_some(flush as u32)
    }

    /// The place behind all that is queued now.
    pub(crate) fn end(&self) -> u32 {
        self.ring.written.load(Ordering::Acquire)
    }

    /// The samples still queued ahead of `place`, 0 once it is behind.
    pub(crate) fn len_until(&self, place: u32) -> usize {
        (place.wrapping_sub(self.read) as i32).max(0) as usize
    }

    /// Drops what is queued ahead of `place`.
    pub(crate) fn skip_until(&mut self, place: u32) {
        let count = self.len_until(place);
        self.advance(count as u32);
        self.gap |= count != 0;
    }

    /// The sample `ahead` places on. Remembers its gap mark.
    fn load(&mut self, ahead: usize) -> i16 {
        let slot = self.ring.slots[self.read.wrapping_add(ahead as u32) as usize % N].load(Ordering::Relaxed);
        self.gap |= slot & GAP != 0;
        slot as u16 as i16
    }

    fn advance(&mut self, count: u32) {
        self.read = self.read.wrapping_add(count);
        self.ring.read.store(self.read, Ordering::Release);
    }
}

impl<const N: usize> Drop for Consumer<'_, N> {
    fn drop(&mut self) {
        self.ring.consumer_taken.store(false, Ordering::Release);
    }
}
