//! Space is indexed by start for coalescing and by size class for selection.
//! Only extra incoming edges are persisted. A shared node owns its children
//! exactly once, independently of how many roots point at that node.
//!
//! Deleting needs space too: new tree paths, and a commit writes both indexes
//! anew. Allocations that grow the volume therefore stop at `Space::reserve`,
//! and those that shrink it at what the next commit needs.
use crate::{btree::{Node, Rec, FANOUT}, format::*, Error, Mpfs, MpfsBlockDevice, Result};
use alloc::{collections::{BTreeMap, BTreeSet}, sync::Arc, vec, vec::Vec};

#[derive(Clone)]
pub(crate) struct Free {
    // start -> (length, position in bucket)
    spans: BTreeMap<u64, (u64, usize)>,
    // The starts of the ranges of each size class, `len.ilog2()`.
    buckets: [Vec<u64>; 64],
    mask: u64,
    pub count: u64,
}

impl Default for Free {
    fn default() -> Self {
        Self { spans: BTreeMap::new(), buckets: [const { Vec::new() }; 64], mask: 0, count: 0 }
    }
}

impl Free {
    #[cfg(test)]
    pub fn ranges(&self) -> usize { self.spans.len() }

    pub fn contains(&self, b: u64) -> bool {
        self.spans.range(..=b).next_back().is_some_and(|(&start, &(len, _))| b < start + len)
    }

    pub fn occupied(&self, total: u64) -> impl Iterator<Item = u64> + '_ {
        let mut pos = SLOTS;
        self.spans.iter().map(|(&start, &(len, _))| (start, len))
            .chain(core::iter::once((total, 0))).flat_map(move |(start, len)| {
                let range = pos..start;
                pos = start + len;
                range
            })
    }

    fn remove(&mut self, start: u64) {
        let (len, slot) = self.spans.remove(&start).unwrap();
        let class = len.ilog2();
        let bucket = &mut self.buckets[class as usize];
        bucket.swap_remove(slot);
        if slot < bucket.len() {
            self.spans.get_mut(&bucket[slot]).unwrap().1 = slot;
        }
        if bucket.is_empty() { self.mask &= !(1 << class) }
        self.count -= len;
    }

    pub fn insert(&mut self, mut start: u64, mut len: u64) -> Result<()> {
        let end = start.checked_add(len).ok_or(Error::Corrupt)?;
        ensure(start >= SLOTS && len > 0)?;
        if let Some((&left, &(n, _))) = self.spans.range(..=start).next_back() {
            ensure(left + n <= start)?;
            if left + n == start {
                self.remove(left);
                start = left;
                len += n;
            }
        }
        if let Some((&right, &(n, _))) = self.spans.range(start..).next() {
            ensure(end <= right)?;
            if end == right {
                self.remove(right);
                len += n;
            }
        }
        let class = len.ilog2();
        let bucket = &mut self.buckets[class as usize];
        self.spans.insert(start, (len, bucket.len()));
        bucket.push(start);
        self.mask |= 1 << class;
        self.count += len;
        Ok(())
    }

    // One bit scan for the first fitting class. If fragmented, return
    // the largest available class and let the writer continue the run.
    fn take(&mut self, want: u64) -> Result<(u64, u64)> {
        if self.mask == 0 { return Err(Error::NoSpace) }
        let fit = self.mask & (u64::MAX << want.next_power_of_two().ilog2());
        let class = if fit == 0 { self.mask.ilog2() } else { fit.trailing_zeros() };
        let start = *self.buckets[class as usize].last().unwrap();
        let len = self.spans[&start].0;
        let n = want.min(len);
        self.remove(start);
        if n < len { self.insert(start + n, len - n)? }
        Ok((start, n))
    }
}

#[derive(Default)]
pub(crate) struct Space {
    pub free: Free,
    pub refs: BTreeMap<u64, u32>,
    // Index pages are owned directly by the superblock.
    pub index: Vec<u64>,
    ref_index: Vec<u64>,
    refs_dirty: bool,
    /// Blocks only the committed trees use: free once the next commit is durable.
    pub deferred_free: Free,
    fresh: BTreeSet<u64>,
    added: BTreeSet<u64>,
    /// What the running operation leaves free.
    hold: u64,
}

/// Blocks for the tree paths of a few operations that free space.
const PATHS: u64 = 64;

impl Space {
    /// The most blocks the next commit can need: both indexes.
    fn commit_need(&self) -> u64 {
        let free = self.free.spans.len() + self.deferred_free.spans.len()
            + self.index.len() + self.ref_index.len();
        // Taking the index's own pages can split a range each.
        (pages(free + free / FANOUT + 8) + pages(self.refs.len())) as u64
    }

    /// Kept from anything that grows the volume: the next commit, the free index at its worst
    /// (every other block free takes 1/368 of the volume) and tree paths.
    pub fn reserve(&self, total: u64) -> u64 {
        self.commit_need() + total / 256 + PATHS.min(total / 16)
    }

    pub fn allocate(&mut self, n: u64) -> Result<(u64, u64)> {
        let room = self.free.count.saturating_sub(self.hold);
        if room == 0 { return Err(Error::NoSpace) }
        let (start, len) = self.free.take(n.min(room))?;
        self.added.extend(start..start + len);
        Ok((start, len))
    }

    /// Gives a block of the running operation back, if it is one.
    pub fn unstage(&mut self, b: u64) -> Result<bool> {
        if !self.added.remove(&b) { return Ok(false) }
        self.free.insert(b, 1)?;
        Ok(true)
    }

    fn count(&self, b: u64) -> u32 {
        if self.added.contains(&b) { 0 } else { self.refs.get(&b).copied().unwrap_or(1) }
    }
}

impl<D: MpfsBlockDevice> Mpfs<D> {
    pub(crate) fn load_space(&mut self) -> Result<()> {
        if self.space.is_some() { return Ok(()) }
        let mut space = Space::default();
        let mut seen = BTreeSet::new();
        for (id, root) in [(FREE, self.sb.alloc_tree_root), (REFS, self.sb.refcount_tree_root)] {
            let mut work = vec![root];
            let mut end = SLOTS;
            while let Some(b) = work.pop() {
                ensure(seen.insert(b))?;
                let node = self.node(id, b)?;
                if id == REFS { space.ref_index.push(b) } else { space.index.push(b) }
                if node.level() > 0 {
                    for row in node.recs().rev() { work.push(row.ptr()?) }
                    continue
                }
                for row in node.recs() {
                    let start = int(row.key, 0)?;
                    let len = if id == FREE { row.ptr()? } else { int32(row.value, 0)? as u64 };
                    ensure(start >= end && len > 0 && len <= self.sb.total_blocks.saturating_sub(start))?;
                    end = start + len;
                    if id == FREE {
                        space.free.insert(start, len)?;
                    } else {
                        let count = int32(row.value, 4)?;
                        ensure(count >= 2 && row.value.len() == 8)?;
                        for p in start..end { space.refs.insert(p, count); }
                    }
                }
            }
        }
        ensure(self.sb.total_blocks - self.sb.used_blocks == space.free.count)?;
        seen.insert(self.sb.fs_tree_root);
        seen.insert(self.sb.snap_tree_root);
        for (&start, &(len, _)) in &space.free.spans {
            ensure(seen.range(start..start + len).next().is_none()
                && space.refs.range(start..start + len).next().is_none())?;
        }
        self.space = Some(space);
        Ok(())
    }

    pub(crate) fn stage(&mut self, node: Arc<Node>) -> Result<u64> {
        let (block, _) = self.space.as_mut().unwrap().allocate(1)?;
        self.dirty.insert(block, node);
        Ok(block)
    }

    // Apply additions before removals so moving a subtree never visits its
    // contents. Collect the entire delta before publishing any ref changes.
    fn transition(&mut self, old: &Superblock) -> Result<BTreeMap<u64, u32>> {
        let mut counts = BTreeMap::new();
        for adding in [true, false] {
            let sb = if adding { &self.sb } else { old };
            let mut work = vec![(sb.fs_tree_root, FS), (sb.snap_tree_root, SNAPS)];
            while let Some((b, id)) = work.pop() {
                if b == 0 { continue }
                ensure((SLOTS..self.sb.total_blocks).contains(&b))?;
                let count = counts.entry(b).or_insert_with(|| self.space.as_ref().unwrap().count(b));
                if adding {
                    *count = count.checked_add(1).ok_or(Error::TooLarge)?;
                    if *count > 1 { continue }
                } else {
                    *count = count.checked_sub(1).ok_or(Error::Corrupt)?;
                    if *count != 0 { continue }
                }
                if id != 0 {
                    self.node(id, b)?.edges(&mut work)?;
                }
            }
        }
        Ok(counts)
    }

    fn publish(&mut self, counts: BTreeMap<u64, u32>) -> Result<()> {
        let mut retired = (0, 0);
        let space = self.space.as_mut().unwrap();
        for b in core::mem::take(&mut space.added) {
            if counts.contains_key(&b) {
                space.fresh.insert(b);
            } else {
                // Superseded intermediate path of a multi-key operation.
                self.dirty.remove(&b);
                space.free.insert(b, 1)?;
            }
        }
        for (b, count) in counts {
            if count > 1 {
                space.refs_dirty |= space.refs.insert(b, count) != Some(count);
            } else {
                space.refs_dirty |= space.refs.remove(&b).is_some();
            }
            if count == 0 {
                if space.fresh.remove(&b) {
                    self.dirty.remove(&b);
                    space.free.insert(b, 1)?;
                } else if retired.0 + retired.1 == b {
                    retired.1 += 1;
                } else {
                    if retired.1 > 0 { space.deferred_free.insert(retired.0, retired.1)? }
                    retired = (b, 1);
                }
            }
        }
        if retired.1 > 0 { space.deferred_free.insert(retired.0, retired.1)? }
        Ok(())
    }

    fn discard(&mut self, old: Superblock) -> Result<()> {
        self.sb = old;
        let space = self.space.as_mut().unwrap();
        for b in core::mem::take(&mut space.added) {
            self.dirty.remove(&b);
            space.free.insert(b, 1)?;
        }
        Ok(())
    }

    /// The free space in memory contradicts itself: nothing may be allocated from it any
    /// more. The disk still holds the last commit, which the next mount reads.
    fn distrust(&mut self) -> Error {
        self.poisoned = true;
        Error::NeedsRemount
    }

    pub(crate) fn atomic<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.operation(false, f)
    }

    /// Like `atomic`, for what frees space: it may use all but what a commit needs.
    pub(crate) fn freeing<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.operation(true, f)
    }

    pub(crate) fn operation<T>(&mut self, frees: bool, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.poisoned { return Err(Error::NeedsRemount) }
        self.load_space()?;
        if self.reclaim {
            self.reclaim = false;
            if let Err(e) = self.reap_each() {
                self.reclaim = true;
                return Err(e)
            }
        }
        let total = self.sb.total_blocks;
        let space = self.space.as_mut().unwrap();
        space.hold = if frees {
            // A volume filled before there was a reserve can still try.
            space.commit_need().min(space.free.count / 2)
        } else {
            space.reserve(total)
        };
        let old = self.sb.clone();
        match f(self).and_then(|v| Ok((v, self.transition(&old)?))) {
            Ok((v, counts)) => match self.publish(counts) {
                Ok(()) => Ok(v),
                Err(_) => Err(self.distrust()),
            },
            Err(e) => match self.discard(old) {
                Ok(()) => Err(e),
                Err(_) => Err(self.distrust()),
            },
        }
    }

    /// The future free tree includes retired blocks but its own pages
    /// must come from the old transaction's free space. Only publish the
    /// new in-memory index after the superblock's durability barrier.
    pub fn commit_txg(&mut self) -> Result<u64> {
        if self.poisoned { return Err(Error::NeedsRemount) }
        if self.reclaim { self.atomic(|_| Ok(()))? }
        self.load_space()?;
        // What is read here was checked before: only the free space in memory can be wrong.
        self.write_txg().map_err(|e| if e == Error::Corrupt { self.distrust() } else { e })
    }

    fn write_txg(&mut self) -> Result<u64> {
        let mut next = self.sb.clone();
        next.txg = next.txg.checked_add(1).ok_or(Error::TooLarge)?;
        let space = self.space.as_ref().unwrap();
        let mut safe = space.free.clone();
        let mut ref_index = Vec::new();
        if space.refs_dirty || space.ref_index.is_empty() {
            let refs = ref_rows(&space.refs);
            for _ in 0..pages(refs.len()) { ref_index.push(safe.take(1)?.0) }
            next.refcount_tree_root = pack(&mut self.dev, next.txg, REFS, refs, &ref_index)?;
        }
        let mut future = safe.clone();
        for (&start, &(len, _)) in &space.deferred_free.spans { future.insert(start, len)? }
        for &b in &space.index { future.insert(b, 1)? }
        if !ref_index.is_empty() {
            for &b in &space.ref_index { future.insert(b, 1)? }
        }
        let mut index = Vec::new();
        while index.len() < pages(future.spans.len()) {
            let b = safe.take(1)?.0;
            let (&start, &(len, _)) = future.spans.range(..=b).next_back().ok_or(Error::Corrupt)?;
            ensure(b < start + len)?;
            future.remove(start);
            if start < b { future.insert(start, b - start)? }
            if b + 1 < start + len { future.insert(b + 1, start + len - b - 1)? }
            index.push(b);
        }
        let free = future.spans.iter().map(|(&b, &(len, _))| link(b, len)).collect();
        next.used_blocks = next.total_blocks - future.count;
        for (&b, node) in &self.dirty {
            self.dev.write_block(b, &node.sealed(b, next.txg))?;
        }
        next.alloc_tree_root = pack(&mut self.dev, next.txg, FREE, free, &index)?;
        self.dev.flush()?;
        self.poisoned = true;
        self.dev.write_block(next.txg & 3, &next.encode())?;
        self.dev.flush()?;
        self.poisoned = false;
        self.sb = next;
        // Only the barrier above makes the new tree what the disk holds, and frees the
        // blocks of the old one for other contents.
        for (b, node) in core::mem::take(&mut self.dirty) { self.clean.insert(b, node) }
        let space = self.space.as_mut().unwrap();
        self.clean.retain(|b| !space.deferred_free.contains(b));
        space.free = future;
        space.index = index;
        if !ref_index.is_empty() { space.ref_index = ref_index }
        space.refs_dirty = false;
        space.fresh.clear();
        space.deferred_free = Free::default();
        Ok(self.sb.txg)
    }
}

/// A record of the space indexes: two numbers, as they are stored.
type Link = [[u8; 8]; 2];

fn link(key: u64, value: u64) -> Link { [key.to_le_bytes(), value.to_le_bytes()] }

fn ref_rows(counts: &BTreeMap<u64, u32>) -> Vec<Link> {
    let mut rows = Vec::new();
    let mut iter = counts.iter().peekable();
    while let Some((&start, &count)) = iter.next() {
        let mut len = 1u32;
        while len < u32::MAX && iter.peek().is_some_and(|&(&b, &n)| b == start + len as u64 && n == count) {
            iter.next();
            len += 1;
        }
        let value = u64::from(len) | u64::from(count) << 32;
        rows.push(link(start, value));
    }
    rows
}

fn pages(mut records: usize) -> usize {
    let mut total = 0;
    loop {
        records = records.max(1).div_ceil(FANOUT);
        total += records;
        if records == 1 { return total }
    }
}

fn pack(dev: &mut impl MpfsBlockDevice, txg: u64, id: u8, mut rows: Vec<Link>,
    blocks: &[u64]) -> Result<u64> {
    let mut next = blocks.iter();
    let mut level = 0;
    loop {
        let mut parents = Vec::new();
        // An allocation can consume the last record on a page. A unary
        // parent uses the already reserved block without leaking it.
        for chunk in rows.chunks(FANOUT).chain((rows.is_empty()).then_some(&[][..])) {
            let &b = next.next().ok_or(Error::Corrupt)?;
            let node = Node::new(id, level, chunk.iter().map(|[key, value]| Rec { key, value }))?;
            dev.write_block(b, &node.sealed(b, txg))?;
            parents.push([chunk.first().map_or([0; 8], |r| r[0]), b.to_le_bytes()]);
        }
        if next.len() == 0 {
            ensure(parents.len() == 1)?;
            return Ok(u64::from_le_bytes(parents[0][1]))
        }
        level += 1;
        if level > crate::btree::MAX_LEVEL { return Err(Error::TooLarge) }
        rows = parents;
    }
}
