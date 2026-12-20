//! Collection pacing (DOD-10): when the next collection comes, how arenas
//! grow, and when a turn boundary is a good moment to collect.
//!
//! A flat `2 × live` trigger lets a heap with 24 MiB live allocate another
//! 24 MiB of transient garbage before it collects, and the object arena
//! doubles to hold it. The headroom here doubles small heaps, is a flat
//! 8 MiB from 8 to 32 MiB live and a quarter of the live bytes above that.
//! Arenas past 64 Ki slots grow by a quarter instead of doubling, so one
//! slot over a power of two costs a quarter more memory, not twice as much.
//!
//! While minor collections run (`gc_gen.rs`), a collection comes a
//! nursery after the last one, never past the trigger above: the heap peaks
//! where it would with full collections alone.
//!
//! Marking stays atomic: see `collect` in `gc.rs` for why an incremental
//! mark is not sound against this crate's embedders.

use crate::gc::GcHeap;

pub(crate) const MIN_GC_THRESHOLD: usize = 2 * 1024 * 1024;
/// The fixed headroom between the doubling and the quarter regimes.
const PACING_STEP: usize = 8 * 1024 * 1024;
/// Arenas at least this long grow by a quarter of their length.
const PACED_ARENA_LEN: usize = 1 << 16;
/// A turn boundary collects only after at least this much allocation.
const MIN_BOUNDARY_BYTES: usize = 1024 * 1024;

/// The `allocated_bytes` at which the collection after one that left
/// `live` bytes comes: `2 × live` up to 8 MiB, `live + 8 MiB` up to
/// 32 MiB, then `1.25 × live`. Continuous and increasing in `live`.
pub(crate) fn paced_threshold(live: usize) -> usize {
    let headroom = live.min((live / 4).max(PACING_STEP));
    live.saturating_add(headroom).max(MIN_GC_THRESHOLD)
}

/// Makes room for one more slot in a full arena: doubling while it is
/// small, a quarter of its length once it is large. Amortised O(1) either
/// way (geometric growth).
#[cold]
#[inline(never)]
pub(crate) fn grow_arena<T>(slots: &mut Vec<T>) {
    let len = slots.len();
    if len >= PACED_ARENA_LEN {
        slots.reserve_exact(len / 4);
    } else {
        slots.reserve(1);
    }
}

impl GcHeap {
    /// Bytes counted since the last collection (live and dead alike).
    pub fn allocated_since_gc(&self) -> usize {
        self.allocated_bytes.saturating_sub(self.live_after_gc)
    }

    /// At a boundary between host turns (no frame running), whether to
    /// collect now rather than at a safepoint inside the next turn: a
    /// collection is due, or half its headroom is spent. A yes makes the
    /// collection that follows a paced one, so it may be minor (`gc_gen.rs`).
    pub(crate) fn wants_boundary_collection(&self) -> bool {
        let headroom = self.next_gc_threshold.saturating_sub(self.live_after_gc);
        let due = self.gc_needed || self.allocated_since_gc() >= (headroom / 2).max(MIN_BOUNDARY_BYTES);
        self.marks.gen.boundary_due.set(due);
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paced_threshold_is_continuous_increasing_and_bounded() {
        const MIB: usize = 1024 * 1024;
        assert_eq!(paced_threshold(0), MIN_GC_THRESHOLD, "an empty heap waits for 2 MiB");
        assert_eq!(paced_threshold(4 * MIB), 8 * MIB, "small heaps double");
        assert_eq!(paced_threshold(8 * MIB), 16 * MIB, "8 MiB doubles");
        assert_eq!(paced_threshold(16 * MIB), 24 * MIB, "16 MiB gets 8 MiB headroom (1.5x)");
        assert_eq!(paced_threshold(24 * MIB), 32 * MIB, "24 MiB gets 8 MiB headroom, not 24");
        assert_eq!(paced_threshold(64 * MIB), 80 * MIB, "large heaps grow by a quarter");
        let mut last = 0;
        for live in (0..200 * MIB).step_by(MIB / 4) {
            let t = paced_threshold(live);
            assert!(t >= last, "monotonic at {live}");
            assert!(t > live && t <= live.max(MIB) * 2, "headroom in (0, live] at {live}");
            last = t;
        }
        let mut v: Vec<u64> = Vec::with_capacity(PACED_ARENA_LEN);
        v.resize(PACED_ARENA_LEN, 0);
        grow_arena(&mut v);
        assert_eq!(v.capacity(), PACED_ARENA_LEN + PACED_ARENA_LEN / 4, "large arenas grow by a quarter");
    }
}
