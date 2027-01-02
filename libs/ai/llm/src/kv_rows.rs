//! Which attention cache rows still hold bytes from before the last reset.
//!
//! A mask does not make a stale row harmless: a `NaN` key scores `NaN`, and
//! `NaN + -inf` is still `NaN`, as is a zero weight times a non-finite value.
//! So a reset leaves the cache bytes alone and marks them stale here, and a
//! graph zeroes the stale rows of its key window before it runs. It then reads
//! exactly the bytes a fully zeroed cache would hold, whatever its kernels do
//! with masked keys, and each row is zeroed at most once per reset.

use std::ops::Range;

/// Disjoint, sorted, non-adjacent row ranges.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RowSet(Vec<Range<usize>>);

impl RowSet {
    fn insert(&mut self, rows: Range<usize>) {
        if rows.is_empty() {
            return;
        }
        let first = self.0.partition_point(|r| r.end < rows.start);
        let last = self.0.partition_point(|r| r.start <= rows.end);
        if first == last {
            self.0.insert(first, rows);
            return;
        }
        let start = rows.start.min(self.0[first].start);
        let end = rows.end.max(self.0[last - 1].end);
        self.0[first] = start..end;
        self.0.drain(first + 1..last);
    }

    fn remove(&mut self, rows: Range<usize>) {
        if rows.is_empty() {
            return;
        }
        let first = self.0.partition_point(|r| r.end <= rows.start);
        let last = self.0.partition_point(|r| r.start < rows.end);
        if first == last {
            return;
        }
        let head = self.0[first].start..rows.start;
        let tail = rows.end..self.0[last - 1].end;
        self.0.splice(first..last, [head, tail].into_iter().filter(|r| !r.is_empty()));
    }

    /// The non-empty parts of `rows` in the set.
    fn overlaps(&self, rows: Range<usize>) -> impl Iterator<Item = Range<usize>> + '_ {
        let empty = rows.is_empty();
        let first = self.0.partition_point(|r| r.end <= rows.start);
        self.0[first..]
            .iter()
            .take_while(move |r| !empty && r.start < rows.end)
            .map(move |r| r.start.max(rows.start)..r.end.min(rows.end))
    }
}

/// Whether every cache write row of a graph lies inside a `rows`-row cache.
pub(crate) fn writes_fit(writes: &[i32], rows: usize) -> bool {
    writes.iter().all(|&row| usize::try_from(row).is_ok_and(|row| row < rows))
}

/// The consecutive runs of a graph's cache write rows ([`writes_fit`]).
fn runs(rows: &[i32]) -> impl Iterator<Item = Range<usize>> + '_ {
    rows.chunk_by(|a, b| a.checked_add(1) == Some(*b))
        .filter_map(|run| {
            let start = usize::try_from(run[0]).ok()?;
            Some(start..start.checked_add(run.len())?)
        })
}

/// The rows of one network's attention caches (they are all written together).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct KvRows {
    /// Rows written since they were last zero.
    dirty: RowSet,
    /// The dirty rows no graph has written since the last reset.
    stale: RowSet,
}

impl KvRows {
    /// Everything written so far belongs to an earlier conversation.
    pub(crate) fn reset(&mut self) {
        self.stale.clone_from(&self.dirty);
    }

    /// The stale rows inside `rows`.
    pub(crate) fn stale_in(&self, rows: Range<usize>) -> impl Iterator<Item = Range<usize>> + '_ {
        self.stale.overlaps(rows)
    }

    /// Whether all of `rows` was written since the last reset and not zeroed.
    pub(crate) fn is_live(&self, rows: Range<usize>) -> bool {
        let covering = self.dirty.0.partition_point(|r| r.end < rows.end);
        self.dirty.0.get(covering).is_some_and(|r| r.start <= rows.start)
            && self.stale.overlaps(rows).next().is_none()
    }

    /// The rows to zero before a graph that writes `writes` reads `window`.
    pub(crate) fn stale_before_run(&self, window: Range<usize>, writes: &[i32]) -> Vec<Range<usize>> {
        let mut rows = RowSet(self.stale.overlaps(window).collect());
        if !rows.0.is_empty() {
            runs(writes).for_each(|run| rows.remove(run));
        }
        rows.0
    }

    pub(crate) fn zeroed(&mut self, rows: Range<usize>) {
        self.dirty.remove(rows.clone());
        self.stale.remove(rows);
    }

    /// `rows` are about to be written; a write that fails half way leaves them
    /// dirty, and stale if they were.
    pub(crate) fn begin_write(&mut self, rows: Range<usize>) {
        self.dirty.insert(rows);
    }

    pub(crate) fn end_write(&mut self, rows: Range<usize>) {
        self.stale.remove(rows);
    }

    pub(crate) fn begin_writes(&mut self, writes: &[i32]) {
        runs(writes).for_each(|run| self.begin_write(run));
    }

    pub(crate) fn end_writes(&mut self, writes: &[i32]) {
        runs(writes).for_each(|run| self.end_write(run));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_sets_match_a_bitmap() {
        const ROWS: usize = 48;
        let mut seed = 0x9E37_79B9u32;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as usize % n
        };
        let mut set = RowSet::default();
        let mut bits = [false; ROWS];
        for _ in 0..4000 {
            let start = next(ROWS);
            let rows = start..start + next(ROWS - start + 1);
            let insert = next(2) == 0;
            if insert { set.insert(rows.clone()) } else { set.remove(rows.clone()) }
            bits[rows].fill(insert);
            assert!(set.0.iter().all(|r| !r.is_empty()));
            assert!(set.0.windows(2).all(|w| w[0].end < w[1].start), "{set:?}");
            let from = next(ROWS);
            let window = from..from + next(ROWS - from + 1);
            let mut seen = [false; ROWS];
            for r in set.overlaps(window.clone()) {
                assert!(!r.is_empty(), "{window:?} of {set:?}");
                seen[r].fill(true);
            }
            for row in 0..ROWS {
                assert_eq!(seen[row], bits[row] && window.contains(&row), "row {row} of {set:?}");
            }
        }
    }

    #[test]
    fn an_empty_window_owes_nothing() {
        let mut rows = KvRows::default();
        rows.begin_write(0..10);
        rows.reset();
        for at in [0, 5, 10, 11] {
            assert_eq!(rows.stale.overlaps(at..at).count(), 0, "{at}");
            assert!(rows.stale_before_run(at..at, &[]).is_empty(), "{at}");
        }
    }

    #[test]
    fn only_rows_written_since_the_reset_are_live() {
        let mut rows = KvRows::default();
        assert!(!rows.is_live(0..1), "never written");
        rows.begin_write(0..20);
        rows.end_write(0..20);
        assert!(rows.is_live(0..20) && rows.is_live(3..7) && !rows.is_live(3..21));
        rows.reset();
        assert!(!rows.is_live(3..7), "stale");
        rows.zeroed(0..10);
        assert!(!rows.is_live(3..7), "zeroed");
        rows.begin_write(5..15);
        assert!(!rows.is_live(5..15), "half written");
        rows.end_write(5..15);
        assert!(rows.is_live(5..15) && !rows.is_live(4..15) && !rows.is_live(5..16));
    }

    #[test]
    fn write_rows_outside_the_cache_do_not_fit() {
        assert!(writes_fit(&[], 0) && writes_fit(&[0, 7, 3], 8));
        for bad in [-1, i32::MIN, 8, i32::MAX] {
            assert!(!writes_fit(&[0, bad], 8), "{bad}");
        }
        assert_eq!(runs(&[i32::MIN, 4, 5, i32::MAX]).collect::<Vec<_>>(),
            [4..6, i32::MAX as usize..i32::MAX as usize + 1]);
    }

    #[test]
    fn a_reset_owes_only_the_rows_a_window_can_read() {
        let mut rows = KvRows::default();
        rows.begin_writes(&(0..1000).collect::<Vec<_>>());
        rows.end_writes(&(0..1000).collect::<Vec<_>>());
        assert!(rows.stale_before_run(0..1024, &[]).is_empty(), "live rows are never zeroed");
        rows.reset();
        // Prefill overwrites its own rows: only the tail of the bucket is owed.
        let prefill: Vec<i32> = (0..100).collect();
        assert_eq!(rows.stale_before_run(0..256, &prefill), [100..256]);
        rows.zeroed(100..256);
        rows.begin_writes(&prefill);
        rows.end_writes(&prefill);
        assert!(rows.stale_before_run(0..256, &[100]).is_empty(), "a row is zeroed once");
        assert_eq!(rows.stale_before_run(0..512, &[256]), [257..512]);
        // Rows past 1000 were never written, so they are still zero.
        assert_eq!(rows.stale_before_run(768..1280, &[]), [768..1000]);
        // A failed write leaves its rows owed.
        rows.begin_writes(&[300]);
        assert_eq!(rows.stale_before_run(300..301, &[]), [300..301]);
        // Two lanes of one batch, neither of them at row zero.
        assert_eq!(rows.stale_before_run(256..1000, &[600, 601, 300]), [256..300, 301..600, 602..1000]);
    }

    #[test]
    fn a_decode_step_with_nothing_stale_does_not_allocate() {
        let mut rows = KvRows::default();
        rows.begin_writes(&[0]);
        rows.end_writes(&[0]);
        let allocations = crate::test_alloc::measured(|| {
            for row in 1..2000 {
                assert!(rows.stale_before_run(0..2048, &[row]).is_empty());
                rows.begin_writes(&[row]);
                rows.end_writes(&[row]);
            }
        });
        assert_eq!(allocations, 0);
    }
}
