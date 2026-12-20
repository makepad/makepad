//! Fixed storage for one CPU's diagnostic events, including nested IRQ and NMI writers.
//!
//! The ring's memory is its retained image: `#[repr(C)]` little-endian words that the next boot
//! reads as bytes through `flight_format::RingImage`, with each slot's sequence telling a
//! published record from a torn or overwritten one.
#![forbid(unsafe_code)]

use core::sync::atomic::{fence, AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlightEvent {
    pub tsc_ns: u64,
    pub tag: u64,
    pub arg0: u64,
    pub arg1: u64,
}

#[repr(C)]
struct Slot {
    // Even for a published reservation, odd while its payload is changing.
    sequence: AtomicU64,
    words: [AtomicU64; 4],
}

/// Bytes before the first slot in a ring image: `head`, then `lost`.
pub const RING_IMAGE_HEADER: usize = 16;
/// Bytes per slot in a ring image: the sequence, then the event's four words.
pub const RING_IMAGE_SLOT: usize = 40;

/// Each CPU owns a ring. A watchdog on any CPU can read it without stopping writers.
#[repr(C, align(64))]
pub struct FlightRing<const N: usize = 256> {
    head: AtomicU64,
    /// Records dropped because a nested writer collided with an interrupted one.
    lost: AtomicU64,
    slots: [Slot; N],
}

impl<const N: usize> FlightRing<N> {
    pub const fn new() -> Self {
        assert!(N > 0);
        Self {
            head: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            slots: [const { Slot {
                sequence: AtomicU64::new(0),
                words: [const { AtomicU64::new(0) }; 4],
            } }; N],
        }
    }

    /// One reservation and at most one claim. If a nested writer laps an interrupted
    /// writer, lose the colliding record instead of waiting or interleaving payloads.
    #[must_use]
    pub fn push(&self, event: FlightEvent) -> bool {
        let ticket = self.head.fetch_add(1, Ordering::Relaxed);
        let slot = &self.slots[(ticket % N as u64) as usize];
        let old = slot.sequence.load(Ordering::Acquire);
        let ready = ticket.wrapping_add(1) << 1;
        if old & 1 != 0 || self.head.load(Ordering::Relaxed).wrapping_sub(ticket) > N as u64
            || slot.sequence.compare_exchange(old, ready | 1, Ordering::Relaxed, Ordering::Relaxed).is_err()
        {
            self.lost.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        // If a reader sees even one replacement word, its acquire fence must
        // also see the preceding change to the sequence.
        fence(Ordering::Release);
        for (word, value) in slot.words.iter().zip([event.tsc_ns, event.tag, event.arg0, event.arg1]) {
            word.store(value, Ordering::Relaxed);
        }
        slot.sequence.store(ready, Ordering::Release);
        true
    }

    /// Copy the most recent window in reservation order. Skip missing, in-flight
    /// or overwritten entries. Only the returned prefix of `out` was written.
    pub fn snapshot(&self, out: &mut [FlightEvent]) -> usize {
        let end = self.head.load(Ordering::Acquire);
        let count = end.min(N.min(out.len()) as u64);
        let mut written = 0;
        for ticket in end - count..end {
            let slot = &self.slots[(ticket % N as u64) as usize];
            let ready = ticket.wrapping_add(1) << 1;
            if slot.sequence.load(Ordering::Acquire) != ready {
                continue;
            }
            let [tsc_ns, tag, arg0, arg1] = slot.words.each_ref().map(|word| word.load(Ordering::Relaxed));
            fence(Ordering::Acquire);
            if slot.sequence.load(Ordering::Relaxed) == ready {
                out[written] = FlightEvent { tsc_ns, tag, arg0, arg1 };
                written += 1;
            }
        }
        written
    }

    /// Records this ring has dropped on collisions since it was created.
    pub fn lost(&self) -> u64 {
        self.lost.load(Ordering::Relaxed)
    }

    /// Bytes of this ring's retained image, the same as its memory layout.
    pub const fn image_len() -> usize {
        RING_IMAGE_HEADER + N * RING_IMAGE_SLOT
    }

    /// Copies the ring word by word, as retained memory would hold it, without waiting for a
    /// writer: a slot in flight keeps its odd sequence and the reader skips it. `None` when
    /// `out` is shorter than [`Self::image_len`].
    pub fn write_image(&self, out: &mut [u8]) -> Option<usize> {
        let out = out.get_mut(..Self::image_len())?;
        let (header, slots) = out.split_at_mut(RING_IMAGE_HEADER);
        header[..8].copy_from_slice(&self.head.load(Ordering::Acquire).to_le_bytes());
        header[8..].copy_from_slice(&self.lost.load(Ordering::Relaxed).to_le_bytes());
        for (slot, bytes) in self.slots.iter().zip(slots.chunks_exact_mut(RING_IMAGE_SLOT)) {
            let sequence = slot.sequence.load(Ordering::Acquire);
            bytes[..8].copy_from_slice(&sequence.to_le_bytes());
            for (word, dst) in slot.words.iter().zip(bytes[8..].chunks_exact_mut(8)) {
                dst.copy_from_slice(&word.load(Ordering::Relaxed).to_le_bytes());
            }
            // A writer that claimed the slot meanwhile leaves its sequence changed: record
            // the slot as in flight rather than pair the old sequence with new words.
            fence(Ordering::Acquire);
            if slot.sequence.load(Ordering::Relaxed) != sequence {
                bytes[..8].copy_from_slice(&(sequence | 1).to_le_bytes());
            }
        }
        Some(Self::image_len())
    }
}

const _: () = {
    // On our little-endian targets the retained image is the memory layout itself.
    assert!(core::mem::size_of::<Slot>() == RING_IMAGE_SLOT);
    assert!(core::mem::offset_of!(FlightRing<4>, slots) == RING_IMAGE_HEADER);
};

impl<const N: usize> Default for FlightRing<N> {
    fn default() -> Self { Self::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: u64) -> FlightEvent {
        FlightEvent { tsc_ns: id, tag: !id, arg0: id * 3, arg1: id ^ 0x55aa }
    }

    #[test]
    fn snapshot_keeps_newest_in_order_and_skips_busy_slots() {
        let ring = FlightRing::<3>::new();
        let mut out = [FlightEvent::default(); 4];
        assert_eq!(ring.snapshot(&mut out), 0);
        for n in 1..=7 {
            assert!(ring.push(event(n)));
        }
        assert_eq!(ring.snapshot(&mut out), 3);
        assert_eq!(out[..3], [event(5), event(6), event(7)]);
        assert_eq!(ring.snapshot(&mut out[..2]), 2);
        assert_eq!(out[..2], [event(6), event(7)]);
        // Model an interrupted writer holding the slot the next IRQ needs.
        ring.slots[1].sequence.fetch_or(1, Ordering::Relaxed);
        assert_eq!(ring.lost(), 0);
        assert!(!ring.push(event(8)));
        assert_eq!(ring.lost(), 1, "the dropped record is counted");
        assert!(ring.push(event(9)));
        assert_eq!(ring.snapshot(&mut out), 2);
        assert_eq!(out[..2], [event(7), event(9)]);
    }

    #[test]
    fn concurrent_snapshots_never_mix_records() {
        let ring = FlightRing::<4>::new();
        std::thread::scope(|s| {
            s.spawn(|| {
                for n in 1..=10_000 {
                    assert!(ring.push(event(n)));
                }
            });
            let mut out = [FlightEvent::default(); 4];
            for _ in 0..1_000 {
                let n = ring.snapshot(&mut out);
                for e in &out[..n] {
                    assert_eq!(*e, event(e.tsc_ns));
                }
            }
        });
        let mut last = [FlightEvent::default()];
        assert_eq!(ring.snapshot(&mut last), 1);
        assert_eq!(last[0], event(10_000));
    }
}
