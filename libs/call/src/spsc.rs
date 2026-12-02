//! A bounded queue with one producer and one consumer.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

struct SpscRing<T: Copy + Send> {
    slots: Box<[UnsafeCell<MaybeUninit<T>>]>,
    write: AtomicUsize,
    read: AtomicUsize,
}

// SAFETY: each end has one owner and its operations require exclusive access. Publishing
// write hands an initialized slot to the reader. Publishing read hands that slot back to
// the writer. The acquire at each end orders the two accesses to the same UnsafeCell.
unsafe impl<T: Copy + Send> Sync for SpscRing<T> {}

pub struct SpscProducer<T: Copy + Send>(Arc<SpscRing<T>>);
pub struct SpscConsumer<T: Copy + Send>(Arc<SpscRing<T>>);

/// Allocates the slots once, rounding capacity up to a power of two (at least one).
pub fn spsc_ring<T: Copy + Send>(capacity: usize) -> (SpscProducer<T>, SpscConsumer<T>) {
    let capacity = capacity.checked_next_power_of_two().expect("ring capacity overflows usize");
    let ring = Arc::new(SpscRing {
        slots: (0..capacity).map(|_| UnsafeCell::new(MaybeUninit::uninit())).collect(),
        write: AtomicUsize::new(0),
        read: AtomicUsize::new(0),
    });
    (SpscProducer(ring.clone()), SpscConsumer(ring))
}

impl<T: Copy + Send> SpscProducer<T> {
    /// Returns the item intact if all slots are occupied.
    pub fn push(&mut self, item: T) -> Result<(), T> {
        let ring = &self.0;
        let write = ring.write.load(Ordering::Relaxed);
        let read = ring.read.load(Ordering::Acquire);
        if write.wrapping_sub(read) == ring.slots.len() { return Err(item); }
        let slot = &ring.slots[write & (ring.slots.len() - 1)];
        // SAFETY: only the producer can access this free slot until it publishes write.
        unsafe { (*slot.get()).write(item); }
        ring.write.store(write.wrapping_add(1), Ordering::Release);
        Ok(())
    }
}

impl<T: Copy + Send> SpscConsumer<T> {
    /// Copies one published item. An in-progress push never holds up the consumer.
    pub fn pop(&mut self) -> Option<T> {
        let ring = &self.0;
        let read = ring.read.load(Ordering::Relaxed);
        if read == ring.write.load(Ordering::Acquire) { return None; }
        let slot = &ring.slots[read & (ring.slots.len() - 1)];
        // SAFETY: write published this value, and the producer cannot reuse it until read advances.
        let item = unsafe { (*slot.get()).assume_init_read() };
        ring.read.store(read.wrapping_add(1), Ordering::Release);
        Some(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::{cue_speaker, CueShot, CUES, CUE_VOICES};
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::thread;

    thread_local! {
        static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    }

    struct Counting;

    #[global_allocator]
    static ALLOCATOR: Counting = Counting;

    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            ALLOCATIONS.with(|n| n.set(n.get().wrapping_add(1)));
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            ALLOCATIONS.with(|n| n.set(n.get().wrapping_add(1)));
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            ALLOCATIONS.with(|n| n.set(n.get().wrapping_add(1)));
            unsafe { System.realloc(ptr, layout, size) }
        }
    }

    fn item(n: u32) -> [u32; 4] {
        [n, !n, n.rotate_left(13), n.wrapping_mul(0x9e3779b9)]
    }

    fn maybe_yield(state: &mut u32) {
        *state ^= *state << 13;
        *state ^= *state >> 17;
        *state ^= *state << 5;
        if *state & 0x1ff == 0 { thread::yield_now(); }
    }

    #[test]
    fn spsc_publishes_in_order_under_two_thread_stress() {
        use std::sync::atomic::{AtomicBool, Ordering};

        const COUNT: u32 = 100_000;
        let (mut tx, mut rx) = spsc_ring(32);
        let done = AtomicBool::new(false);
        thread::scope(|scope| {
            let done = &done;
            scope.spawn(move || {
                let mut random = 0x12345678;
                for n in 0..COUNT {
                    let value = item(n);
                    while tx.push(value).is_err() { thread::yield_now(); }
                    maybe_yield(&mut random);
                }
                done.store(true, Ordering::Release);
            });
            let mut random = 0x87654321;
            let mut received = 0;
            let mut first_mismatch = None;
            loop {
                let finished = done.load(Ordering::Acquire);
                if let Some(value) = rx.pop() {
                    if first_mismatch.is_none() && value != item(received) {
                        first_mismatch = Some((received, value));
                    }
                    received += 1;
                    maybe_yield(&mut random);
                } else if finished {
                    break;
                } else {
                    thread::yield_now();
                }
            }
            assert_eq!(received, COUNT, "every published item arrives once");
            assert_eq!(first_mismatch, None, "first out-of-order or torn item");
        });
    }

    #[test]
    fn spsc_full_ring_returns_the_item() {
        let (mut tx, mut rx) = spsc_ring(3);
        assert_eq!(rx.pop(), None);
        for n in 0..4 { assert_eq!(tx.push(item(n)), Ok(()), "three slots round up to four"); }
        let retry = tx.push(item(4)).expect_err("the fifth item must be returned");
        assert_eq!(retry, item(4));
        assert_eq!(rx.pop(), Some(item(0)));
        assert_eq!(tx.push(retry), Ok(()));
        for n in 1..=4 { assert_eq!(rx.pop(), Some(item(n)), "FIFO across slot reuse"); }
        assert_eq!(rx.pop(), None);
    }

    #[test]
    fn spsc_pop_does_not_allocate() {
        let before = ALLOCATIONS.with(Cell::get);
        drop(std::hint::black_box(Box::new(123_u32)));
        assert!(ALLOCATIONS.with(Cell::get) > before, "the allocator observes this thread");

        let (mut tx, mut rx) = spsc_ring(1);
        let (mut speaker, mut trigger) = cue_speaker();
        let shot = CueShot { patch: CUES[2].1, gain: 1.0 };
        let mut data = [0.0; 480];
        let before = ALLOCATIONS.with(Cell::get);
        for n in 0..16 {
            assert_eq!(tx.push(item(n)), Ok(()));
            assert_eq!(rx.pop(), Some(item(n)));
        }
        for _ in 0..CUE_VOICES { trigger.play(shot).unwrap(); }
        speaker.add_planar(48_000.0, 480, 1, &mut data);
        trigger.play(shot).unwrap();
        speaker.add_planar(48_000.0, 480, 1, &mut data);
        let after = ALLOCATIONS.with(Cell::get);
        assert!(data.iter().any(|&sample| sample != 0.0), "the callback exercised sounding voices");
        assert_eq!(after, before, "ring operations and the sounding callback allocate nothing");
    }
}
