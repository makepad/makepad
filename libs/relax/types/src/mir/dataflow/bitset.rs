//! Dense sets and row-major matrices: rustc_index/src/bit_set.rs:116,1397.
//! One dense representation; indices are concrete usize values rather than Idx parameters.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitSet {
    size: usize,
    words: Vec<u64>,
}

/// Immutable view of a bit set or one row of a row-major matrix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitRow<'a> {
    size: usize,
    words: &'a [u64],
}

impl<'a> BitRow<'a> {
    #[inline] pub fn domain_size(self) -> usize { self.size }
    #[inline] pub fn words(self) -> &'a [u64] { self.words }
    #[inline] pub fn contains(self, bit: usize) -> bool {
        assert!(bit < self.size);
        self.words[bit / 64] & (1 << (bit % 64)) != 0
    }
    #[inline] pub fn is_empty(self) -> bool { self.words.iter().all(|&word| word == 0) }
    #[inline] pub fn count(self) -> usize { self.words.iter().map(|word| word.count_ones() as usize).sum() }
    #[inline] pub fn iter(self) -> BitIter<'a> { BitIter::new(self.words) }
    #[inline] pub fn copy_into(self, dst: &mut BitSet) {
        assert_eq!(dst.size, self.size);
        dst.words.copy_from_slice(self.words);
    }
    #[inline] pub fn to_bitset(self) -> BitSet { BitSet { size: self.size, words: self.words.to_vec() } }
}

/// Exclusive view used to join directly into a matrix row.
#[derive(Debug)]
pub struct BitRowMut<'a> {
    size: usize,
    words: &'a mut [u64],
}

impl<'a> BitRowMut<'a> {
    #[inline] pub fn domain_size(&self) -> usize { self.size }
    #[inline] pub fn words(&self) -> &[u64] { self.words }
    /// Word-wise updates must leave unused bits in the last word zero.
    #[inline] pub fn words_mut(&mut self) -> &mut [u64] { self.words }

    #[inline] pub fn insert(&mut self, bit: usize) -> bool {
        assert!(bit < self.size);
        let word = &mut self.words[bit / 64];
        let old = *word;
        *word |= 1 << (bit % 64);
        old != *word
    }

    #[inline] pub fn remove(&mut self, bit: usize) -> bool {
        assert!(bit < self.size);
        let word = &mut self.words[bit / 64];
        let old = *word;
        *word &= !(1 << (bit % 64));
        old != *word
    }

    #[inline] pub fn union(&mut self, other: &BitSet) -> bool { self.combine(other, SetOp::Union) }
    #[inline] pub fn intersect(&mut self, other: &BitSet) -> bool { self.combine(other, SetOp::Intersect) }
    #[inline] pub fn subtract(&mut self, other: &BitSet) -> bool { self.combine(other, SetOp::Subtract) }

    #[inline(always)]
    fn combine(&mut self, other: &BitSet, op: SetOp) -> bool {
        assert_eq!(self.size, other.size);
        let mut changed = 0;
        for (dst, &src) in self.words.iter_mut().zip(&other.words) {
            let old = *dst;
            *dst = match op {
                SetOp::Union => old | src,
                SetOp::Intersect => old & src,
                SetOp::Subtract => old & !src,
            };
            changed |= old ^ *dst;
        }
        changed != 0
    }
}

impl BitSet {
    pub fn new_empty(size: usize) -> Self {
        Self { size, words: vec![0; size.div_ceil(64)] }
    }

    pub fn new_filled(size: usize) -> Self {
        let mut set = Self::new_empty(size);
        set.insert_all();
        set
    }

    pub fn domain_size(&self) -> usize { self.size }

    #[inline] pub fn as_row(&self) -> BitRow<'_> { BitRow { size: self.size, words: &self.words } }
    #[inline] pub fn words(&self) -> &[u64] { &self.words }
    fn as_row_mut(&mut self) -> BitRowMut<'_> { BitRowMut { size: self.size, words: &mut self.words } }

    pub fn contains(&self, bit: usize) -> bool { self.as_row().contains(bit) }
    pub fn insert(&mut self, bit: usize) -> bool { self.as_row_mut().insert(bit) }
    pub fn remove(&mut self, bit: usize) -> bool { self.as_row_mut().remove(bit) }

    /// rustc_index/src/bit_set.rs:260 (DenseBitSet::first_set_at_or_after).
    pub fn first_set_at_or_after(&self, bit: usize) -> Option<usize> {
        assert!(bit < self.size);
        let mut index = bit / 64;
        // Mask out all bits below `bit`.
        let mut word = self.words[index] & !((1 << (bit % 64)) - 1);
        loop {
            if word != 0 { return Some(64 * index + word.trailing_zeros() as usize); }
            index += 1;
            word = *self.words.get(index)?;
        }
    }

    pub fn clear(&mut self) { self.words.fill(0); }

    pub fn insert_all(&mut self) {
        self.words.fill(u64::MAX);
        if self.size % 64 != 0 {
            *self.words.last_mut().unwrap() &= (1 << (self.size % 64)) - 1;
        }
    }

    pub fn is_empty(&self) -> bool { self.as_row().is_empty() }
    pub fn count(&self) -> usize { self.as_row().count() }
    pub fn union(&mut self, other: &Self) -> bool { self.as_row_mut().union(other) }
    pub fn intersect(&mut self, other: &Self) -> bool { self.as_row_mut().intersect(other) }
    pub fn subtract(&mut self, other: &Self) -> bool { self.as_row_mut().subtract(other) }
    pub fn iter(&self) -> BitIter<'_> { self.as_row().iter() }

    /// Maximal inclusive runs of set bits, in point order.
    pub fn iter_runs(&self) -> BitRunIter<'_> { BitRunIter { set: self, next: 0 } }
}

pub struct BitRunIter<'a> {
    set: &'a BitSet,
    next: usize,
}

impl Iterator for BitRunIter<'_> {
    type Item = (usize, usize);

    fn next(&mut self) -> Option<Self::Item> {
        if self.next >= self.set.size { return None; }
        let lo = self.set.first_set_at_or_after(self.next)?;
        let mut end = lo;
        loop {
            let offset = end % 64;
            let shifted = self.set.words[end / 64] >> offset;
            let ones = (!shifted).trailing_zeros() as usize;
            end += ones;
            if ones < 64 - offset || end >= self.set.size { break; }
        }
        let hi = end - 1;
        debug_assert!(hi < self.set.size);
        self.next = end;
        Some((lo, hi))
    }
}

enum SetOp { Union, Intersect, Subtract }

pub struct BitIter<'a> {
    words: &'a [u64],
    index: usize,
    pending: u64,
}

impl<'a> BitIter<'a> {
    fn new(words: &'a [u64]) -> Self {
        Self { words, index: 0, pending: words.first().copied().unwrap_or(0) }
    }
}

impl Iterator for BitIter<'_> {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        if self.index >= self.words.len() { return None; }
        loop {
            if self.pending != 0 {
                let bit = self.pending.trailing_zeros() as usize;
                self.pending &= self.pending - 1;
                return Some(self.index * 64 + bit);
            }
            self.index += 1;
            if self.index >= self.words.len() { return None; }
            self.pending = self.words[self.index];
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitMatrix {
    rows: usize,
    columns: usize,
    words: Vec<u64>,
}

impl BitMatrix {
    pub fn new(rows: usize, columns: usize) -> Self {
        let len = rows.checked_mul(columns.div_ceil(64)).expect("bit matrix too large");
        Self { rows, columns, words: vec![0; len] }
    }

    /// Initialize all rows in a single allocation, including nonempty lattice bottoms.
    pub fn new_from_row(rows: usize, bottom: &BitSet) -> Self {
        if bottom.is_empty() { return Self::new(rows, bottom.size); }
        Self { rows, columns: bottom.size, words: bottom.words.repeat(rows) }
    }

    fn start(&self, row: usize) -> usize {
        assert!(row < self.rows);
        row * self.columns.div_ceil(64)
    }

    #[inline] pub fn row(&self, row: usize) -> BitRow<'_> {
        let start = self.start(row);
        BitRow { size: self.columns, words: &self.words[start..start + self.columns.div_ceil(64)] }
    }

    #[inline] pub fn row_mut(&mut self, row: usize) -> BitRowMut<'_> {
        let start = self.start(row);
        BitRowMut { size: self.columns, words: &mut self.words[start..start + self.columns.div_ceil(64)] }
    }

    #[inline] pub fn copy_row_from(&mut self, row: usize, src: &BitSet) {
        assert_eq!(self.columns, src.size);
        self.row_mut(row).words.copy_from_slice(src.words());
    }

    #[inline] pub fn copy_row_into(&self, row: usize, dst: &mut BitSet) { self.row(row).copy_into(dst); }
    #[inline] pub fn row_eq(&self, row: usize, other: &BitSet) -> bool { self.row(row) == other.as_row() }

    pub fn contains(&self, row: usize, column: usize) -> bool {
        self.row(row).contains(column)
    }

    pub fn insert(&mut self, row: usize, column: usize) -> bool {
        self.row_mut(row).insert(column)
    }

    pub fn union_rows(&mut self, read: usize, write: usize) -> bool {
        let src = self.start(read);
        let dst = self.start(write);
        let mut changed = 0;
        for i in 0..self.columns.div_ceil(64) {
            let old = self.words[dst + i];
            self.words[dst + i] |= self.words[src + i];
            changed |= old ^ self.words[dst + i];
        }
        changed != 0
    }

    pub fn union_row_with(&mut self, read: &BitSet, write: usize) -> bool {
        self.row_mut(write).union(read)
    }

    pub fn iter(&self, row: usize) -> BitIter<'_> {
        self.row(row).iter()
    }
}
