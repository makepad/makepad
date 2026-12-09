//! A sorted map whose every insert allocates fallibly, for state the guest
//! can grow (inode tables, directory overlays, open handles): a full host
//! answers `ENOMEM` instead of aborting. Entries live in sorted chunks of at
//! most [`CHUNK`] entries, so an insert moves at most one chunk and a lookup
//! is two binary searches. Removal never allocates, and keeps the capacity
//! of the map's only chunk, so room reserved for a key survives the removal
//! of another (a same-directory rename inserts its new name first anyway).
use alloc::vec::Vec;
use core::{borrow::Borrow, ops::Bound};

/// Entries per chunk before it splits.
const CHUNK: usize = 256;

/// A host allocation failed; the map is unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllocError;

/// Sorted by key; at most one chunk is empty, and only when it is the only one.
#[derive(Debug)]
pub struct FallibleMap<K, V> {
    chunks: Vec<Vec<(K, V)>>,
    len: usize,
    /// Tests: every allocation the map would make fails (room already
    /// reserved is still used), as on a host out of memory.
    #[cfg(test)]
    pub fail_alloc: bool,
}

impl<K, V> Default for FallibleMap<K, V> {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// Room for `n` more elements; `fail` refuses any that needs an allocation.
fn grow<T>(v: &mut Vec<T>, n: usize, fail: bool) -> Result<(), AllocError> {
    if fail && v.capacity() - v.len() < n {
        return Err(AllocError);
    }
    v.try_reserve(n).map_err(|_| AllocError)
}

impl<K, V> FallibleMap<K, V> {
    const EMPTY: Self = Self {
        chunks: Vec::new(),
        len: 0,
        #[cfg(test)]
        fail_alloc: false,
    };

    fn fail(&self) -> bool {
        #[cfg(test)]
        return self.fail_alloc;
        #[cfg(not(test))]
        false
    }
}

impl<K: Ord, V> FallibleMap<K, V> {
    pub const fn new() -> Self {
        Self::EMPTY
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn clear(&mut self) {
        self.chunks.clear();
        self.len = 0;
    }

    /// The chunk `key` belongs in: the first whose last key is not below it, else the last.
    fn target<Q: Ord + ?Sized>(&self, key: &Q) -> usize
    where
        K: Borrow<Q>,
    {
        let ci = self.chunks.partition_point(|c| c.last().is_some_and(|(k, _)| k.borrow() < key));
        ci.min(self.chunks.len().saturating_sub(1))
    }

    fn find<Q: Ord + ?Sized>(&self, key: &Q) -> Option<(usize, usize)>
    where
        K: Borrow<Q>,
    {
        let ci = self.target(key);
        let i = self.chunks.get(ci)?.binary_search_by(|(k, _)| k.borrow().cmp(key)).ok()?;
        Some((ci, i))
    }

    /// The position of the first key at or after `key` (strictly after when `strict`).
    fn lower_bound<Q: Ord + ?Sized>(&self, key: &Q, strict: bool) -> (usize, usize)
    where
        K: Borrow<Q>,
    {
        let before = |k: &K| if strict { k.borrow() <= key } else { k.borrow() < key };
        let ci = self.chunks.partition_point(|c| c.last().is_some_and(|(k, _)| before(k)));
        let i = self.chunks.get(ci).map_or(0, |c| c.partition_point(|(k, _)| before(k)));
        (ci, i)
    }

    pub fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let (ci, i) = self.find(key)?;
        Some(&self.chunks[ci][i].1)
    }

    pub fn get_mut<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        let (ci, i) = self.find(key)?;
        Some(&mut self.chunks[ci][i].1)
    }

    pub fn contains_key<Q: Ord + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.find(key).is_some()
    }

    /// Splits chunk `ci` in two halves.
    fn split(&mut self, ci: usize) -> Result<(), AllocError> {
        let fail = self.fail();
        grow(&mut self.chunks, 1, fail)?;
        let half = self.chunks[ci].len() / 2;
        let mut right = Vec::new();
        grow(&mut right, self.chunks[ci].len() - half, fail)?;
        right.extend(self.chunks[ci].drain(half..));
        self.chunks.insert(ci + 1, right);
        Ok(())
    }

    /// Makes room so that inserting each of `keys` afterwards allocates
    /// nothing (as long as nothing else changes the map in between).
    pub fn try_reserve_keys<Q: Ord + ?Sized>(&mut self, keys: &[&Q]) -> Result<(), AllocError>
    where
        K: Borrow<Q>,
    {
        let fail = self.fail();
        if self.chunks.is_empty() {
            grow(&mut self.chunks, 1, fail)?;
            let mut first = Vec::new();
            grow(&mut first, keys.len(), fail)?;
            self.chunks.push(first);
            return Ok(());
        }
        // Each split halves a full chunk, so this ends.
        'again: loop {
            for key in keys {
                let ci = self.target(*key);
                let new = keys.iter().filter(|k| !self.contains_key(**k) && self.target(**k) == ci).count();
                if self.chunks[ci].len() + new > CHUNK && self.chunks[ci].len() > 1 {
                    self.split(ci)?;
                    continue 'again;
                }
                grow(&mut self.chunks[ci], new, fail)?;
            }
            return Ok(());
        }
    }

    /// Inserts `value` at `key`; the old value when the key was present.
    pub fn insert(&mut self, key: K, value: V) -> Result<Option<V>, AllocError> {
        if self.chunks.is_empty() {
            self.try_reserve_keys::<K>(&[&key])?;
        }
        let mut ci = self.target(&key);
        let mut pos = match self.chunks[ci].binary_search_by(|(k, _)| k.cmp(&key)) {
            Ok(i) => return Ok(Some(core::mem::replace(&mut self.chunks[ci][i].1, value))),
            Err(i) => i,
        };
        if self.chunks[ci].len() >= CHUNK {
            self.split(ci)?;
            let left = self.chunks[ci].len();
            if pos > left {
                (ci, pos) = (ci + 1, pos - left);
            }
        }
        let fail = self.fail();
        grow(&mut self.chunks[ci], 1, fail)?;
        self.chunks[ci].insert(pos, (key, value));
        self.len += 1;
        Ok(None)
    }

    pub fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        let (ci, i) = self.find(key)?;
        let (_, value) = self.chunks[ci].remove(i);
        if self.chunks[ci].is_empty() && self.chunks.len() > 1 {
            self.chunks.remove(ci);
        }
        self.len -= 1;
        Some(value)
    }

    /// The value of the last entry.
    pub fn last_mut(&mut self) -> Option<&mut V> {
        self.chunks.last_mut()?.last_mut().map(|(_, v)| v)
    }

    /// Removes the last entry (never allocates).
    pub fn pop_last(&mut self) -> Option<(K, V)> {
        let last = self.chunks.last_mut()?.pop()?;
        if self.chunks.len() > 1 && self.chunks.last().is_some_and(Vec::is_empty) {
            self.chunks.pop();
        }
        self.len -= 1;
        Some(last)
    }

    /// Entries in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> + '_ {
        self.chunks.iter().flatten().map(|(k, v)| (k, v))
    }

    /// Entries from `lower` on, in key order.
    pub fn range_from<'a, Q: Ord + ?Sized>(&'a self, lower: Bound<&Q>) -> impl Iterator<Item = (&'a K, &'a V)> + 'a
    where
        K: Borrow<Q>,
    {
        let (ci, i) = match lower {
            Bound::Unbounded => (0, 0),
            Bound::Included(k) => self.lower_bound(k, false),
            Bound::Excluded(k) => self.lower_bound(k, true),
        };
        let chunks = self.chunks.get(ci..).unwrap_or(&[]);
        chunks.iter().enumerate().flat_map(move |(n, c)| &c[if n == 0 { i } else { 0 }..]).map(|(k, v)| (k, v))
    }
}
