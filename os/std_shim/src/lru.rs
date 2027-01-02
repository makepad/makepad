//! Recency order over the slots of a table, in constant time and without allocating on a touch.

use alloc::vec::Vec;

/// No slot.
pub(crate) const NONE: u32 = u32::MAX;

struct Entry<T> {
    /// `None` for a slot on the free list, which runs through `older`.
    value: Option<T>,
    newer: u32,
    older: u32,
}

/// Values in slots with stable numbers, linked from the newest to the oldest. The numbers are
/// dense, so a caller can keep more about each slot in an array of its own.
pub(crate) struct Lru<T> {
    entries: Vec<Entry<T>>,
    newest: u32,
    oldest: u32,
    free: u32,
    len: usize,
}

impl<T> Default for Lru<T> {
    fn default() -> Self { Self { entries: Vec::new(), newest: NONE, oldest: NONE, free: NONE, len: 0 } }
}

impl<T> Lru<T> {
    pub fn len(&self) -> usize { self.len }

    pub fn oldest(&self) -> Option<(u32, &T)> {
        Some((self.oldest, self.entries.get(self.oldest as usize)?.value.as_ref()?))
    }

    /// Puts `value` in a free slot, as the newest.
    pub fn insert(&mut self, value: T) -> u32 {
        let entry = Entry { value: Some(value), newer: NONE, older: NONE };
        let slot = if self.free == NONE {
            let slot = u32::try_from(self.entries.len()).ok().filter(|&slot| slot != NONE).expect("too many slots");
            self.entries.push(entry);
            slot
        } else {
            let slot = self.free;
            self.free = core::mem::replace(&mut self.entries[slot as usize], entry).older;
            slot
        };
        self.len += 1;
        self.link(slot);
        slot
    }

    /// Makes an occupied slot the newest.
    pub fn touch(&mut self, slot: u32) {
        if self.newest == slot
            || self.entries.get(slot as usize).is_none_or(|e| e.value.is_none())
        {
            return;
        }
        self.unlink(slot);
        self.link(slot);
    }

    pub fn remove(&mut self, slot: u32) -> Option<T> {
        let value = self.entries.get_mut(slot as usize)?.value.take()?;
        self.unlink(slot);
        self.entries[slot as usize].older = self.free;
        self.free = slot;
        self.len -= 1;
        Some(value)
    }

    fn link(&mut self, slot: u32) {
        let older = core::mem::replace(&mut self.newest, slot);
        let entry = &mut self.entries[slot as usize];
        (entry.newer, entry.older) = (NONE, older);
        match self.entries.get_mut(older as usize) {
            Some(next) => next.newer = slot,
            None => self.oldest = slot,
        }
    }

    fn unlink(&mut self, slot: u32) {
        let Entry { newer, older, .. } = self.entries[slot as usize];
        match self.entries.get_mut(newer as usize) {
            Some(entry) => entry.older = older,
            None => self.newest = older,
        }
        match self.entries.get_mut(older as usize) {
            Some(entry) => entry.newer = newer,
            None => self.oldest = newer,
        }
    }
}

#[cfg(all(test, feature = "self-tests"))]
mod tests {
    use super::*;

    #[test]
    fn slots_leave_in_order_of_last_use_and_are_reused() {
        let mut lru = Lru::default();
        assert!(lru.oldest().is_none());
        // The model: values from the oldest to the newest.
        let mut model: Vec<(u32, u32)> = Vec::new();
        let mut random = 1u32;
        for step in 0..20_000 {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let pick = (random >> 8) as usize % model.len().max(1);
            match random >> 30 {
                _ if model.is_empty() => model.push((lru.insert(step), step)),
                0 if model.len() < 50 => model.push((lru.insert(step), step)),
                1 => {
                    let (slot, value) = model.remove(pick);
                    assert_eq!(lru.remove(slot), Some(value));
                    assert_eq!(lru.remove(slot), None, "a free slot is not freed twice");
                }
                _ => {
                    let used = model.remove(pick);
                    lru.touch(used.0);
                    model.push(used);
                }
            }
            assert_eq!(lru.len(), model.len());
            assert_eq!(lru.oldest().map(|(slot, &value)| (slot, value)), model.first().copied());
        }
        assert!(lru.entries.len() <= 50, "free slots are used first");
        for (slot, value) in model {
            assert_eq!(lru.oldest(), Some((slot, &value)));
            lru.remove(slot);
        }
        assert!(lru.oldest().is_none() && lru.newest == NONE);
    }
}
