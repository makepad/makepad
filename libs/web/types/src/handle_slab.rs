//! Generational handles for objects a script holds: O(1) lookup without hashing, and a dense
//! array of the live values for scans.
//!
//! A handle packs a slot index and the slot's generation. Removing a value raises its slot's
//! generation, so a handle kept past the removal never names the slot's next value. A slot
//! whose generations are spent is retired. Handles are unique within one slab only: two slabs
//! give out equal handles, so ids of different kinds must not be compared with each other.

use std::ops::Index;

const INDEX_BITS: u32 = 24;
const GEN_BITS: u32 = 16;
const INDEX_MASK: u64 = (1 << INDEX_BITS) - 1;
const MAX_GEN: u32 = (1 << GEN_BITS) - 1;
/// Slot indices stay below this; the index itself is [`HandleSlab::INERT`]'s.
const MAX_SLOTS: u32 = INDEX_MASK as u32;
/// A slot that is free or retired: no handle currently names it.
const FREE: u32 = u32::MAX;
/// A slot with a reserved handle awaiting [`HandleSlab::insert`].
const RESERVED: u32 = u32::MAX - 1;

struct Slot {
    /// The generation of the slot's current handle, or of its next one while it is free.
    gen: u32,
    /// The value's place in `values`, [`RESERVED`], or [`FREE`].
    dense: u32,
}

/// Takes `&u64` keys as a map does.
pub struct HandleSlab<T> {
    slots: Vec<Slot>,
    free: Vec<u32>,
    values: Vec<T>,
    /// The slot index of each value.
    owners: Vec<u32>,
    /// The index of `slots[0]`: the slabs this one replaced used the indices below.
    base: u32,
}

impl<T> Default for HandleSlab<T> {
    fn default() -> Self {
        Self { slots: Vec::new(), free: Vec::new(), values: Vec::new(), owners: Vec::new(), base: 0 }
    }
}

impl<T> HandleSlab<T> {
    /// Handles are below `1 << HANDLE_BITS`.
    pub const HANDLE_BITS: u32 = INDEX_BITS + GEN_BITS;
    /// A nonzero handle that never names a value.
    pub const INERT: u64 = INDEX_MASK;

    /// An empty slab that shares no handle with this one or those before it.
    pub fn successor(&self) -> Self {
        Self { base: self.base + self.slots.len() as u32, ..Self::default() }
    }

    fn slot_of(&self, handle: u64) -> Option<usize> {
        let slot = ((handle & INDEX_MASK) as usize).checked_sub(self.base as usize)?;
        let held = self.slots.get(slot)?;
        (held.dense != FREE && u64::from(held.gen) == handle >> INDEX_BITS).then_some(slot)
    }

    #[inline]
    fn dense_of(&self, handle: u64) -> Option<usize> {
        let slot = ((handle & INDEX_MASK) as u32).wrapping_sub(self.base);
        let slot = self.slots.get(slot as usize)?;
        (u64::from(slot.gen) == handle >> INDEX_BITS).then_some(slot.dense as usize)
    }

    fn handle_at(&self, slot: u32) -> u64 {
        u64::from(self.slots[slot as usize].gen) << INDEX_BITS | u64::from(self.base + slot)
    }

    /// A handle for a value that is still being made: it names nothing until
    /// [`insert`](Self::insert), and [`remove`](Self::remove) gives it back.
    /// [`INERT`](Self::INERT) when every slot is taken.
    pub fn reserve(&mut self) -> u64 {
        let slot = match self.free.pop() {
            Some(slot) => {
                self.slots[slot as usize].dense = RESERVED;
                slot
            }
            None if self.slots.len() as u32 >= MAX_SLOTS - self.base => return Self::INERT,
            None => {
                self.slots.push(Slot { gen: 1, dense: RESERVED });
                self.slots.len() as u32 - 1
            }
        };
        self.handle_at(slot)
    }

    /// Gives a reserved handle its value, or replaces the value it has. Drops the value when
    /// the handle is stale or inert.
    pub fn insert(&mut self, handle: u64, value: T) {
        let Some(slot) = self.slot_of(handle) else { return };
        match self.slots[slot].dense {
            RESERVED => {
                self.slots[slot].dense = self.values.len() as u32;
                self.values.push(value);
                self.owners.push(slot as u32);
            }
            dense => self.values[dense as usize] = value,
        }
    }

    /// Takes the value out and ends the handle.
    pub fn remove(&mut self, handle: &u64) -> Option<T> {
        let slot = self.slot_of(*handle)?;
        let held = &mut self.slots[slot];
        let dense = std::mem::replace(&mut held.dense, FREE);
        held.gen += 1;
        if held.gen <= MAX_GEN { self.free.push(slot as u32); }
        if dense == RESERVED { return None }
        let value = self.values.swap_remove(dense as usize);
        self.owners.swap_remove(dense as usize);
        if let Some(&moved) = self.owners.get(dense as usize) {
            self.slots[moved as usize].dense = dense;
        }
        Some(value)
    }

    #[inline]
    pub fn get(&self, handle: &u64) -> Option<&T> {
        self.values.get(self.dense_of(*handle)?)
    }

    #[inline]
    pub fn get_mut(&mut self, handle: &u64) -> Option<&mut T> {
        let dense = self.dense_of(*handle)?;
        self.values.get_mut(dense)
    }

    pub fn contains_key(&self, handle: &u64) -> bool {
        self.get(handle).is_some()
    }

    /// Whether this slab gave out the handle and has ended it since.
    pub fn was_removed(&self, handle: &u64) -> bool {
        let gen = handle >> INDEX_BITS;
        ((handle & INDEX_MASK) as usize).checked_sub(self.base as usize)
            .and_then(|slot| self.slots.get(slot))
            .is_some_and(|slot| gen != 0 && gen < u64::from(slot.gen))
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// The live values, densely packed, in no particular order.
    pub fn values(&self) -> std::slice::Iter<'_, T> {
        self.values.iter()
    }

    pub fn values_mut(&mut self) -> std::slice::IterMut<'_, T> {
        self.values.iter_mut()
    }

    pub fn keys(&self) -> impl Iterator<Item = u64> + '_ {
        self.owners.iter().map(|&slot| self.handle_at(slot))
    }

    pub fn iter(&self) -> impl Iterator<Item = (u64, &T)> {
        self.keys().zip(&self.values)
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (u64, &mut T)> {
        let (slots, base) = (&self.slots, self.base);
        self.owners.iter()
            .map(move |&slot| u64::from(slots[slot as usize].gen) << INDEX_BITS | u64::from(base + slot))
            .zip(&mut self.values)
    }
}

impl<T> Index<&u64> for HandleSlab<T> {
    type Output = T;

    fn index(&self, handle: &u64) -> &T {
        self.get(handle).expect("handle names a live value")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add<T>(slab: &mut HandleSlab<T>, value: T) -> u64 {
        let handle = slab.reserve();
        slab.insert(handle, value);
        handle
    }

    #[test]
    fn a_reused_slot_rejects_its_old_handles() {
        let mut slab = HandleSlab::default();
        let a = add(&mut slab, 'a');
        assert!(a != 0 && !slab.was_removed(&a));
        assert_eq!(slab.remove(&a), Some('a'));
        let b = add(&mut slab, 'b');
        assert_eq!(a & INDEX_MASK, b & INDEX_MASK, "the slot is reused");
        assert_ne!(a, b);
        assert!(slab.get(&a).is_none() && slab.get_mut(&a).is_none() && slab.remove(&a).is_none());
        slab.insert(a, 'x');
        assert_eq!(slab[&b], 'b');
        assert!(slab.was_removed(&a) && !slab.was_removed(&b));
        for never in [0, HandleSlab::<char>::INERT, b + 1, b + (1 << INDEX_BITS), u64::MAX] {
            assert!(!slab.contains_key(&never) && !slab.was_removed(&never), "{never:#x}");
        }
    }

    #[test]
    fn a_reserved_handle_names_nothing_until_its_value_arrives() {
        let mut slab = HandleSlab::default();
        let a = slab.reserve();
        let b = add(&mut slab, 2);
        assert!(slab.get(&a).is_none() && slab.len() == 1);
        slab.insert(a, 1);
        assert_eq!((slab[&a], slab[&b]), (1, 2));
        slab.insert(a, 3);
        assert_eq!((slab[&a], slab.len()), (3, 2));
        let c = slab.reserve();
        assert_eq!(slab.remove(&c), None);
        assert_eq!(slab.reserve() & INDEX_MASK, c & INDEX_MASK, "an unused reservation is given back");
    }

    #[test]
    fn iteration_is_dense_and_follows_moved_values() {
        let mut slab = HandleSlab::default();
        let mut live: Vec<(u64, u32)> = (0..100).map(|n| (add(&mut slab, n), n)).collect();
        for i in (0..live.len()).rev().step_by(3) {
            let (handle, n) = live.remove(i);
            assert_eq!(slab.remove(&handle), Some(n));
        }
        live.extend((100..110).map(|n| (add(&mut slab, n), n)));
        for (_, n) in slab.iter_mut() { *n += 1000; }
        for (_, n) in &mut live { *n += 1000; }
        let mut seen: Vec<(u64, u32)> = slab.iter().map(|(h, &n)| (h, n)).collect();
        assert!(seen.iter().all(|(h, n)| slab.get(h) == Some(n)));
        seen.sort_unstable();
        live.sort_unstable();
        assert_eq!(seen, live);
        assert_eq!((slab.values().count(), slab.keys().count(), slab.len()), (live.len(), live.len(), live.len()));
    }

    #[test]
    fn a_spent_slot_retires_and_handles_stay_in_their_bits() {
        let mut slab = HandleSlab::default();
        let first = add(&mut slab, ());
        let mut last = first;
        for _ in 1..MAX_GEN {
            slab.remove(&last);
            last = add(&mut slab, ());
        }
        assert_eq!(last & INDEX_MASK, first & INDEX_MASK);
        assert_eq!(last >> HandleSlab::<()>::HANDLE_BITS, 0);
        slab.remove(&last);
        let fabricated_retired = (u64::from(MAX_GEN + 1) << INDEX_BITS) | (first & INDEX_MASK);
        slab.insert(fabricated_retired, ());
        assert!(slab.is_empty() && slab.remove(&fabricated_retired).is_none());
        let next = add(&mut slab, ());
        assert_ne!(next & INDEX_MASK, first & INDEX_MASK, "no generation is left to tell handles apart");
        assert!(slab.was_removed(&first) && slab.was_removed(&last) && slab.get(&last).is_none());
    }

    #[test]
    fn unissued_next_gen_handles_do_not_corrupt_free_list() {
        let mut slab = HandleSlab::default();
        let first = add(&mut slab, 1u32);
        assert_eq!(slab.remove(&first), Some(1));
        let unissued_next = first + (1 << INDEX_BITS);
        slab.insert(unissued_next, 99);
        assert!(slab.is_empty());
        assert_eq!(slab.remove(&unissued_next), None);
        // The free list must still yield this slot only once, at gen 2.
        let second = add(&mut slab, 2);
        let third = add(&mut slab, 3);
        assert_eq!(second, unissued_next);
        assert_ne!(second & INDEX_MASK, third & INDEX_MASK);
        assert_eq!((slab[&second], slab[&third]), (2, 3));
    }

    #[test]
    fn a_full_slab_gives_inert_handles_and_a_successor_shares_none() {
        let mut slab = HandleSlab::default();
        let a = add(&mut slab, 1);
        let mut next = slab.successor();
        assert!(!next.contains_key(&a) && !next.was_removed(&a));
        let b = add(&mut next, 2);
        assert_ne!(a, b);
        assert!(next.get(&a).is_none() && slab.get(&b).is_none());

        next.base = MAX_SLOTS - 1;
        assert_eq!(next.reserve(), HandleSlab::<i32>::INERT);
        let mut full = next.successor();
        assert_eq!(full.reserve(), HandleSlab::<i32>::INERT);
        full.insert(HandleSlab::<i32>::INERT, 3);
        assert!(full.is_empty() && full.remove(&HandleSlab::<i32>::INERT).is_none());
    }
}
