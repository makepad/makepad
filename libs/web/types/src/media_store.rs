#![forbid(unsafe_code)]
//! Coded media frames in decode order, held so that the thread that appends and the threads
//! that play share one copy of every frame.

use std::sync::Arc;

/// The smallest gap that splits buffered ranges: about two frames of 29.97 fps video, so the
/// 95 ms hole sequence mode leaves between two tracks' heads still shows.
pub const ADJACENCY_FUDGE_MIN_NS: i64 = 70_000_000;

#[derive(Clone, Debug)]
pub struct CodedFrame {
    pub dts_ns: i64,
    pub pts_ns: i64,
    pub duration_ns: i64,
    pub discard_padding_ns: i64,
    pub is_keyframe: bool,
    pub config_gen: u32,
    pub bytes: Vec<u8>,
}

impl CodedFrame {
    #[inline]
    pub fn end_pts_ns(&self) -> i64 { self.pts_ns.saturating_add(self.duration_ns.max(1)) }
}

/// A persistent AVL sequence in decode order. A published root pins all of its
/// frames. Splitting at a GOP boundary copies only the path to that boundary.
///
/// `C` is what a frame's storage is charged to. It is held beside the frame and dropped with
/// it, when the last sequence that reaches the frame goes away; the sequence never reads it.
pub struct FrameIndex<C = ()>(Option<Arc<FrameNode<C>>>);

impl<C> Clone for FrameIndex<C> {
    fn clone(&self) -> Self { Self(self.0.clone()) }
}

impl<C> Default for FrameIndex<C> {
    fn default() -> Self { Self(None) }
}

enum Contents<C> {
    Leaf(CodedFrame, C),
    Branch(FrameIndex<C>, FrameIndex<C>),
}

struct FrameNode<C> {
    contents: Contents<C>,
    height: u32,
    count: usize,
    bytes: usize,
    last_dts: i64,
    last_config: u32,
    first_key: Option<usize>,
    last_key: Option<usize>,
    min_pts: i64,
    max_pts: i64,
    end: i64,
    // If true, every gap is at most the minimum adjacency tolerance.
    contiguous: bool,
}

impl<C> FrameIndex<C> {
    pub fn leaf(frame: CodedFrame, charge: C) -> Self {
        let key = frame.is_keyframe.then_some(0);
        Self(Some(Arc::new(FrameNode {
            height: 1, count: 1, bytes: frame.bytes.len(), last_dts: frame.dts_ns, last_config: frame.config_gen,
            first_key: key, last_key: key, min_pts: frame.pts_ns, max_pts: frame.pts_ns,
            end: frame.end_pts_ns(), contiguous: true, contents: Contents::Leaf(frame, charge),
        })))
    }

    /// The next `count` (at least one) of `frames`, which are in decode order; `charge` gives
    /// each frame what its storage is charged to.
    pub fn from_sorted<F: FnMut(&CodedFrame) -> C>(frames: &mut std::vec::IntoIter<CodedFrame>, charge: &mut F, count: usize) -> Self {
        if count == 1 {
            let frame = frames.next().unwrap();
            let bytes = charge(&frame);
            return Self::leaf(frame, bytes);
        }
        let left = Self::from_sorted(frames, charge, count / 2);
        let right = Self::from_sorted(frames, charge, count - count / 2);
        Self::branch(left, right)
    }

    pub fn len(&self) -> usize { self.0.as_ref().map_or(0, |n| n.count) }
    pub fn height(&self) -> u32 { self.0.as_ref().map_or(0, |n| n.height) }
    pub fn bytes(&self) -> usize { self.0.as_ref().map_or(0, |n| n.bytes) }
    pub fn is_empty(&self) -> bool { self.0.is_none() }
    /// The decode time of the last frame.
    pub fn last_dts(&self) -> Option<i64> { self.0.as_ref().map(|n| n.last_dts) }
    /// The latest presentation time of any frame.
    pub fn max_pts(&self) -> Option<i64> { self.0.as_ref().map(|n| n.max_pts) }

    /// Whether both are one published root, so that neither holds a copy of any frame.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        matches!((&self.0, &other.0), (Some(a), Some(b)) if Arc::ptr_eq(a, b))
    }

    /// Whether the halves of every branch differ by at most one level and add up to its
    /// frame and byte counts. Visits every frame.
    pub fn is_balanced(&self) -> bool {
        let Some(n) = &self.0 else { return true };
        let Contents::Branch(a, b) = &n.contents else { return true };
        a.height().abs_diff(b.height()) <= 1 && a.len() + b.len() == n.count && a.bytes() + b.bytes() == n.bytes
            && a.is_balanced() && b.is_balanced()
    }

    fn branch(left: Self, right: Self) -> Self {
        let Some(l) = &left.0 else { return right };
        let Some(r) = &right.0 else { return left };
        Self(Some(Arc::new(FrameNode {
            height: 1 + l.height.max(r.height), count: l.count + r.count, bytes: l.bytes + r.bytes,
            last_dts: r.last_dts, last_config: r.last_config,
            first_key: l.first_key.or_else(|| r.first_key.map(|i| l.count + i)),
            last_key: r.last_key.map(|i| l.count + i).or(l.last_key),
            min_pts: l.min_pts.min(r.min_pts), max_pts: l.max_pts.max(r.max_pts), end: l.end.max(r.end),
            contiguous: l.contiguous && r.contiguous &&
                l.min_pts.max(r.min_pts) <= l.end.min(r.end).saturating_add(ADJACENCY_FUDGE_MIN_NS),
            contents: Contents::Branch(left, right),
        })))
    }

    fn children(&self) -> (&Self, &Self) {
        let Contents::Branch(l, r) = &self.0.as_ref().unwrap().contents else { unreachable!() };
        (l, r)
    }

    /// Join two sequences, rotating on the taller spine.
    pub fn join(left: Self, right: Self) -> Self {
        if left.height() > right.height() + 1 {
            let (a, b) = left.children();
            let rest = Self::join(b.clone(), right);
            if rest.height() > a.height() + 1 {
                let (b, c) = rest.children();
                if b.height() > c.height() {
                    let (p, q) = b.children();
                    return Self::branch(Self::branch(a.clone(), p.clone()), Self::branch(q.clone(), c.clone()));
                }
                return Self::branch(Self::branch(a.clone(), b.clone()), c.clone());
            }
            return Self::branch(a.clone(), rest);
        }
        if right.height() > left.height() + 1 {
            let (b, c) = right.children();
            let rest = Self::join(left, b.clone());
            if rest.height() > c.height() + 1 {
                let (a, b) = rest.children();
                if b.height() > a.height() {
                    let (p, q) = b.children();
                    return Self::branch(Self::branch(a.clone(), p.clone()), Self::branch(q.clone(), c.clone()));
                }
                return Self::branch(a.clone(), Self::branch(b.clone(), c.clone()));
            }
            return Self::branch(rest, c.clone());
        }
        Self::branch(left, right)
    }

    pub fn split(&self, at: usize) -> (Self, Self) {
        if at == 0 { return (Self::default(), self.clone()); }
        if at >= self.len() { return (self.clone(), Self::default()); }
        let (l, r) = self.children();
        if at == l.len() { return (l.clone(), r.clone()); }
        if at < l.len() {
            let (a, b) = l.split(at);
            (a, Self::join(b, r.clone()))
        } else {
            let (a, b) = r.split(at - l.len());
            (Self::join(l.clone(), a), b)
        }
    }

    /// Number of leading frames covering the requested byte count.
    pub fn prefix_count(&self, bytes: usize) -> usize {
        if bytes == 0 { return 0; }
        let Some(n) = &self.0 else { return 0 };
        let Contents::Branch(l, r) = &n.contents else { return 1 };
        if l.bytes() >= bytes { l.prefix_count(bytes) } else { l.len() + r.prefix_count(bytes - l.bytes()) }
    }

    pub fn before(&self, deadline: i64) -> usize {
        let Some(n) = &self.0 else { return 0 };
        if n.end <= deadline { return n.count; }
        let Contents::Branch(l, r) = &n.contents else { return 0 };
        if l.0.as_ref().unwrap().end > deadline { l.before(deadline) } else { l.len() + r.before(deadline) }
    }

    pub fn suffix_from(&self, start: i64) -> usize {
        let Some(n) = &self.0 else { return 0 };
        if n.min_pts >= start { return 0; }
        let Contents::Branch(l, r) = &n.contents else { return 1 };
        if r.0.as_ref().unwrap().min_pts < start { l.len() + r.suffix_from(start) } else { l.suffix_from(start) }
    }

    pub fn preceding_key(&self, rank: usize) -> usize {
        let Some(n) = &self.0 else { return 0 };
        let Some(last) = n.last_key else { return 0 };
        if last <= rank { return last; }
        let (l, r) = self.children();
        if r.0.as_ref().unwrap().first_key.is_some_and(|k| l.len() + k <= rank) {
            l.len() + r.preceding_key(rank - l.len())
        } else {
            l.preceding_key(rank)
        }
    }

    fn lower_bound_by(&self, before: &impl Fn(&FrameNode<C>) -> bool) -> usize {
        let Some(n) = &self.0 else { return 0 };
        if before(n) { return n.count; }
        let Contents::Branch(l, r) = &n.contents else { return 0 };
        if before(l.0.as_ref().unwrap()) { l.len() + r.lower_bound_by(before) } else { l.lower_bound_by(before) }
    }

    /// The first frame at or after `dts` on a single decode timeline.
    pub fn lower_bound(&self, dts: i64) -> usize {
        self.lower_bound_by(&|n| n.last_dts < dts)
    }

    /// Insertion point after presentation overlaps have been removed. Different
    /// decoder configurations can have different reorder delays: their DTS
    /// ranges overlap even when their presentation ranges are disjoint.
    pub fn splice_rank(&self, frame: &CodedFrame) -> usize {
        self.lower_bound_by(&|n| if n.last_config == frame.config_gen {
            n.last_dts < frame.dts_ns
        } else {
            n.max_pts < frame.pts_ns
        })
    }

    pub fn first_overlap(&self, start: i64, end: i64, by_start: bool) -> Option<usize> {
        let n = self.0.as_ref()?;
        if n.min_pts >= end || (if by_start { n.max_pts < start } else { n.end <= start }) { return None; }
        match &n.contents {
            Contents::Leaf(..) => Some(0),
            Contents::Branch(l, r) => l.first_overlap(start, end, by_start)
                .or_else(|| r.first_overlap(start, end, by_start).map(|i| l.len() + i)),
        }
    }

    pub fn key_in(&self, start: i64, end: i64, last: bool) -> Option<usize> {
        let n = self.0.as_ref()?;
        if n.first_key.is_none() || n.min_pts >= end || n.max_pts < start { return None; }
        if n.min_pts >= start && n.max_pts < end { return if last { n.last_key } else { n.first_key }; }
        let (l, r) = self.children();
        let left = || l.key_in(start, end, last);
        let right = || r.key_in(start, end, last).map(|i| l.len() + i);
        if last { right().or_else(left) } else { left().or_else(right) }
    }

    pub fn next_key(&self, start: usize) -> usize {
        let Some(n) = &self.0 else { return 0 };
        if n.last_key.is_none_or(|k| k < start) { return n.count; }
        if let Some(key) = n.first_key.filter(|k| *k >= start) { return key; }
        let (l, r) = self.children();
        if l.0.as_ref().unwrap().last_key.is_some_and(|k| k >= start) { l.next_key(start) }
        else { l.len() + r.next_key(start.saturating_sub(l.len())) }
    }

    pub fn spans(&self, out: &mut Vec<(i64, i64, i64)>) {
        let Some(n) = &self.0 else { return };
        if n.contiguous {
            let mut last = self;
            while let Contents::Branch(l, r) = &last.0.as_ref().unwrap().contents {
                last = if l.0.as_ref().unwrap().max_pts > r.0.as_ref().unwrap().max_pts { l } else { r };
            }
            out.push((n.min_pts, n.end, last[0].duration_ns.max(1)));
        } else {
            let (l, r) = self.children();
            l.spans(out);
            r.spans(out);
        }
    }
}

impl<C> std::ops::Index<usize> for FrameIndex<C> {
    type Output = CodedFrame;
    fn index(&self, index: usize) -> &CodedFrame {
        match &self.0.as_ref().unwrap().contents {
            Contents::Leaf(frame, _charge) => { debug_assert_eq!(index, 0); frame }
            Contents::Branch(l, r) if index < l.len() => &l[index],
            Contents::Branch(l, r) => &r[index - l.len()],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SEC: i64 = 1_000_000_000;

    fn frame(at: i64) -> CodedFrame {
        CodedFrame {
            dts_ns: at * SEC, pts_ns: at * SEC, duration_ns: SEC, discard_padding_ns: 0, is_keyframe: at % 8 == 0,
            config_gen: 1, bytes: vec![0; 10],
        }
    }

    fn index<C>(frames: std::ops::Range<i64>, mut charge: impl FnMut(&CodedFrame) -> C) -> FrameIndex<C> {
        let frames: Vec<_> = frames.map(frame).collect();
        let count = frames.len();
        FrameIndex::from_sorted(&mut frames.into_iter(), &mut charge, count)
    }

    #[test]
    fn splits_and_joins_stay_balanced_and_answer_by_time_bytes_and_keyframe() {
        let whole = index(0..127, |_| ());
        assert_eq!((whole.len(), whole.bytes(), whole.last_dts(), whole.max_pts()), (127, 1270, Some(126 * SEC), Some(126 * SEC)));
        let mut rebuilt = whole.clone();
        for at in 1..127 {
            let (left, right) = rebuilt.split(at);
            assert_eq!((left.len(), right[0].dts_ns), (at, at as i64 * SEC));
            rebuilt = FrameIndex::join(left, right);
            assert!(rebuilt.is_balanced() && rebuilt.height() <= 2 * rebuilt.len().ilog2() + 1);
        }
        assert!((0..127).all(|i| std::ptr::eq(&rebuilt[i], &whole[i])), "every frame is still the one allocation");
        assert_eq!(rebuilt.lower_bound(40 * SEC), 40);
        assert_eq!(rebuilt.before(40 * SEC), 40, "frames that end by then");
        assert_eq!(rebuilt.suffix_from(40 * SEC), 40, "frames that start before then");
        assert_eq!(rebuilt.prefix_count(95), 10, "frames that cover that many bytes");
        assert_eq!((rebuilt.preceding_key(31), rebuilt.next_key(31), rebuilt.next_key(121)), (24, 32, 127));
        assert_eq!(rebuilt.first_overlap(40 * SEC + 1, 50 * SEC, false), Some(40));
        assert_eq!(rebuilt.first_overlap(40 * SEC + 1, 50 * SEC, true), Some(41), "by start time only");
        assert_eq!((rebuilt.key_in(10 * SEC, 30 * SEC, false), rebuilt.key_in(10 * SEC, 30 * SEC, true)), (Some(16), Some(24)));
        let mut spans = Vec::new();
        rebuilt.spans(&mut spans);
        assert_eq!(spans, [(0, 127 * SEC, SEC)]);
        // A hole wider than the adjacency tolerance splits the buffered ranges.
        let (head, rest) = rebuilt.split(50);
        let holed = FrameIndex::join(head, rest.split(1).1);
        spans.clear();
        holed.spans(&mut spans);
        let mut ranges: Vec<(i64, i64)> = Vec::new();
        for &(start, end, _) in &spans {
            match ranges.last_mut() {
                Some(last) if last.1 == start => last.1 = end,
                _ => ranges.push((start, end)),
            }
        }
        assert_eq!(ranges, [(0, 50 * SEC), (51 * SEC, 127 * SEC)]);
        assert!(FrameIndex::<()>::default().is_empty() && !whole.ptr_eq(&holed) && whole.ptr_eq(&whole.clone()));
    }

    #[test]
    fn a_frames_charge_is_released_with_the_last_sequence_that_reaches_it() {
        struct Charge<'a>(&'a AtomicUsize, usize);
        impl Drop for Charge<'_> {
            fn drop(&mut self) { self.0.fetch_sub(self.1, Ordering::Relaxed); }
        }
        let charged = AtomicUsize::new(0);
        let used = || charged.load(Ordering::Relaxed);
        let writer = index(0..64, |frame| {
            charged.fetch_add(frame.bytes.len(), Ordering::Relaxed);
            Charge(&charged, frame.bytes.len())
        });
        let reader = writer.clone();
        assert!(reader.ptr_eq(&writer));
        let evicted = writer.split(16).1;
        drop(writer);
        assert_eq!((evicted.len(), used()), (48, 640), "the reader's root still pins the evicted frames");
        drop(reader);
        assert_eq!(used(), 480);
        drop(evicted);
        assert_eq!(used(), 0);
    }
}
