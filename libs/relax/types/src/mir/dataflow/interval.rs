//! Sets of indices stored as sorted, non-adjacent inclusive intervals: rustc_index/src/interval.rs
//! (`IntervalSet`), the row type of rustc's `SparseIntervalMatrix` that NLL keeps region liveness in.
//! A region is live over a few runs of consecutive points, so a row costs O(runs), not O(points):
//! dense rows made the liveness of a fn with thousands of `else if` arms quadratic in memory.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntervalSet {
    /// (start, end), both inclusive; sorted, and the end of one + 1 < the start of the next
    map: Vec<(u32, u32)>,
    domain: usize,
}

impl IntervalSet {
    pub fn new(domain: usize) -> Self { Self { map: Vec::new(), domain } }

    pub fn new_filled(domain: usize) -> Self {
        let mut set = Self::new(domain);
        set.insert_all();
        set
    }

    pub fn domain_size(&self) -> usize { self.domain }

    pub fn clear(&mut self) { self.map.clear(); }

    /// The points, in order.
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.iter_intervals().flatten()
    }

    /// The intervals, in order, as half-open ranges.
    pub fn iter_intervals(&self) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
        self.map.iter().map(|&(start, end)| start as usize..end as usize + 1)
    }

    /// Returns true if the set grew.
    pub fn insert(&mut self, point: usize) -> bool { self.insert_range(point, point) }

    /// Inserts `start..=end`; returns true if the set grew.
    pub fn insert_range(&mut self, start: usize, end: usize) -> bool {
        if start > end || end >= self.domain { return false; }
        let (start, end) = (start as u32, end as u32);
        // the first range that starts non-adjacently after our end
        let next = self.map.partition_point(|r| r.0 as usize <= end as usize + 1);
        let result = if let Some(right) = next.checked_sub(1) {
            let (prev_start, prev_end) = self.map[right];
            if prev_end as usize + 1 >= start as usize {
                if start < prev_start {
                    // the first range that ends non-adjacently before our start (left <= right)
                    let left = self.map.partition_point(|l| l.1 as usize + 1 < start as usize);
                    let min = self.map[left].0.min(start);
                    let max = prev_end.max(end);
                    self.map[right] = (min, max);
                    if left != right { self.map.drain(left..right); }
                    true
                } else if end > prev_end {
                    self.map[right].1 = end;
                    true
                } else {
                    false
                }
            } else {
                self.map.insert(right + 1, (start, end));
                true
            }
        } else {
            self.map.insert(next, (start, end));
            true
        };
        debug_assert!(self.check_invariants(), "wrong intervals after insert {start}..={end}: {self:?}");
        result
    }

    pub fn contains(&self, needle: usize) -> bool {
        let needle = needle as u32;
        let Some(last) = self.map.partition_point(|r| r.0 <= needle).checked_sub(1) else { return false };
        needle <= self.map[last].1
    }

    /// Does `self` contain every point of `other`?
    pub fn superset(&self, other: &IntervalSet) -> bool {
        let mut sup = self.map.iter().peekable();
        'sub: for &(s, e) in &other.map {
            while let Some(&&(ss, se)) = sup.peek() {
                if se < s { sup.next(); continue; }
                if ss <= s && e <= se { continue 'sub; }
                return false;
            }
            return false;
        }
        true
    }

    pub fn is_empty(&self) -> bool { self.map.is_empty() }

    #[inline]
    pub fn is_full(&self) -> bool {
        self.domain == 0 || (self.map.len() == 1 && self.map[0] == (0, (self.domain - 1) as u32))
    }

    /// First point missing from the inclusive range. Non-adjacent runs leave
    /// a gap immediately after the run containing `lo`, if it ends before `hi`.
    pub fn first_absent_in(&self, lo: usize, hi: usize) -> Option<usize> {
        if lo > hi { return None; }
        assert!(hi < self.domain, "first_absent_in {lo}..={hi} out of domain {}", self.domain);
        let idx = self.map.partition_point(|r| r.0 as usize <= lo);
        let Some(prev) = idx.checked_sub(1) else { return Some(lo); };
        let end = self.map[prev].1 as usize;
        if end < lo { Some(lo) } else if end >= hi { None } else { Some(end + 1) }
    }

    pub fn insert_all(&mut self) {
        self.clear();
        if let Some(end) = self.domain.checked_sub(1) { self.map.push((0, end as u32)); }
    }

    /// Returns true if the set grew.
    pub fn union(&mut self, other: &IntervalSet) -> bool {
        assert_eq!(self.domain, other.domain);
        if other.is_empty() || self.is_full() { return false; }
        if other.is_full() { self.insert_all(); return true; }
        if self.is_empty() { self.map.clone_from(&other.map); return true; }
        if self.superset(other) { return false; }
        if self.map.len().min(other.map.len()) <= 4 {
            if self.map.len() < other.map.len() {
                let mine = std::mem::replace(&mut self.map, other.map.clone());
                for (s, e) in mine { self.insert_range(s as usize, e as usize); }
            } else {
                for &(s, e) in &other.map { self.insert_range(s as usize, e as usize); }
            }
            return true;
        }
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(self.map.len() + other.map.len());
        let (mut a, mut b) = (self.map.as_slice(), other.map.as_slice());
        while !a.is_empty() || !b.is_empty() {
            let source = if b.is_empty() || (!a.is_empty() && a[0].0 <= b[0].0) { &mut a } else { &mut b };
            let (&(s, e), tail) = source.split_first().unwrap();
            *source = tail;
            if let Some(last) = merged.last_mut() {
                if last.1 as usize + 1 >= s as usize {
                    last.1 = last.1.max(e);
                    continue;
                }
            }
            merged.push((s, e));
        }
        self.map = merged;
        debug_assert!(self.check_invariants());
        true
    }

    fn check_invariants(&self) -> bool {
        let mut prev: Option<u32> = None;
        for &(s, e) in &self.map {
            if s > e || e as usize >= self.domain { return false; }
            if let Some(p) = prev { if p as usize + 1 >= s as usize { return false; } }
            prev = Some(e);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::IntervalSet;
    use crate::mir::dataflow::BitSet;

    #[test]
    fn interval_set_first_absent_and_linear_union() {
        assert!(IntervalSet::new(0).is_full());
        assert_eq!(IntervalSet::new(0).first_absent_in(1, 0), None);
        for mask in 0..256_u32 {
            let mut set = IntervalSet::new(8);
            let mut bits = BitSet::new_empty(8);
            for p in 0..8 {
                if mask & (1 << p) != 0 { set.insert(p); bits.insert(p); }
            }
            assert_eq!(set.is_full(), bits.count() == 8);
            for lo in 0..=8 {
                for hi in 0..8 {
                    assert_eq!(set.first_absent_in(lo, hi), (lo..=hi).find(|&p| !bits.contains(p)));
                }
            }
        }

        for offset in 0..8 {
            let sets = [0, offset].map(|shift| {
                let mut set = IntervalSet::new(145);
                let mut bits = BitSet::new_empty(145);
                for p in 0..145 {
                    if (p + shift) % 8 < 3 { set.insert(p); bits.insert(p); }
                }
                assert!(set.map.len() > 10);
                (set, bits)
            });
            let [(mut a, mut expected), (b, other)] = sets;
            assert_eq!(a.union(&b), expected.union(&other));
            assert_eq!(a.iter().collect::<Vec<_>>(), expected.iter().collect::<Vec<_>>());
            assert!(!a.union(&b));
        }
        #[cfg(target_pointer_width = "64")]
        {
            let max = u32::MAX as usize;
            let mut set = IntervalSet::new(max + 1);
            set.insert_range(1, max);
            assert_eq!(set.first_absent_in(0, max), Some(0));
            assert_eq!(set.first_absent_in(max, max), None);
            assert!(!set.is_full());
            set.insert(0);
            assert!(set.is_full());
        }
    }

    #[test]
    fn insert_merge_contains() {
        let mut s = IntervalSet::new(100);
        assert!(s.insert(5));
        assert!(s.insert(7));
        assert!(!s.insert(5));
        assert!(s.insert(6));
        assert_eq!(s.iter_intervals().collect::<Vec<_>>(), vec![5..8]);
        assert!(s.insert_range(20, 30));
        assert!(s.insert_range(2, 21));
        assert_eq!(s.iter_intervals().collect::<Vec<_>>(), vec![2..31]);
        assert!(s.contains(2) && s.contains(30) && !s.contains(31) && !s.contains(1));
        assert!(!s.insert_range(3, 10));
    }

    #[test]
    fn union_and_superset() {
        let mut a = IntervalSet::new(50);
        a.insert_range(0, 3);
        a.insert_range(10, 12);
        let mut b = IntervalSet::new(50);
        b.insert(1);
        b.insert(11);
        assert!(a.superset(&b));
        assert!(!b.superset(&a));
        b.insert(20);
        b.insert(30);
        b.insert(40);
        assert!(!a.superset(&b));
        let mut c = b.clone();
        assert!(c.union(&a));
        assert!(c.superset(&a) && c.superset(&b));
        assert!(!c.union(&a));
        let mut d = a.clone();
        assert!(d.union(&b));
        assert_eq!(d, c);
        let mut e = IntervalSet::new(50);
        e.insert(1);
        let mut f = IntervalSet::new(50);
        f.insert(1);
        f.insert(3);
        f.insert(5);
        let mut g = e.clone();
        assert!(!f.clone().union(&e));
        assert!(g.union(&f));
    }
}
