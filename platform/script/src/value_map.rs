#![cfg_attr(relax, relax(hot))]

use crate::value::{ScriptValue, NIL};

use std::{
    collections::TryReserveError,
    sync::OnceLock,
};

/// An object's fields, in insertion order: `ScriptValue` to `ScriptValue`.
///
/// One allocation holds the keys and then the values, so a lookup in a small map reads
/// eight keys per cache line and no value but its own. A map past `SPILL_AT` fields indexes
/// its live slots by key; deleting a field there leaves its slot to the next compaction.
#[derive(Clone, Debug, Default)]
pub struct ValueMap {
    /// `capacity()` keys, then as many values. A hole's key is `ScriptValue::MAP_HOLE`, which
    /// no script value equals, and its value is its run (`hole_run`).
    slots: Box<[ScriptValue]>,
    /// Slots in use, holes included.
    used: u32,
    holes: u32,
    spill: Option<Box<SpillIndex>>,
}

const SPILL_AT: usize = 16;
const MIN_CAPACITY: usize = 4;
const EMPTY: u32 = u32::MAX;
/// Slot positions stay below `EMPTY`.
const MAX_SLOTS: usize = EMPTY as usize;

#[derive(Default, Debug)]
struct SpillIndex {
    buckets: Vec<u32>,
    generation: u32,
    // A caller requesting live ranks (obj_iter_at) can walk them in linear time too.
    ranks: OnceLock<Vec<u32>>,
    cursors: Vec<Option<MapCursor>>,
}

impl Clone for SpillIndex {
    fn clone(&self) -> Self {
        Self {
            buckets: self.buckets.clone(),
            generation: self.generation,
            // Cursors belong to the original map.
            ..Self::default()
        }
    }
}

// JIT code reaches `Option<MapCursor>` in the spill index and the pair a walk answers.
relax_api::option_layouts! { MapCursor, (ScriptValue, ScriptValue) }

/// The physical boundary after the last yield and the live prefix it represented.
/// A delete leaves the boundary in place. On compaction the map translates it to
/// the count of *surviving* visited entries: deleting the current field can make
/// that count smaller than the number of yields. New fields append beyond it.
#[derive(Debug)]
struct MapCursor {
    thread: usize,
    frame: usize,
    position: usize,
    visited: usize,
    generation: u32,
}

impl MapCursor {
    fn next_position(&self, generation: u32) -> usize {
        if self.generation == generation { self.position } else { self.visited }
    }
}

#[cold]
fn try_reserve_overflow() -> TryReserveError {
    // Stable Rust has no public constructor. Capacity overflow needs no allocation.
    Vec::<u8>::new().try_reserve_exact(usize::MAX).unwrap_err()
}

impl SpillIndex {
    #[cold]
    fn try_box(index: Self) -> Result<Box<Self>, TryReserveError> {
        const { assert!(std::mem::size_of::<Self>() > 0); }
        // SAFETY: the global allocator supplies the nonzero Box<Self> layout. On
        // success we initialize it before transferring sole ownership to the Box.
        unsafe {
            let ptr = std::alloc::alloc(std::alloc::Layout::new::<Self>()).cast::<Self>();
            if ptr.is_null() { return Err(try_reserve_overflow()); }
            ptr.write(index);
            Ok(Box::from_raw(ptr))
        }
    }

    // A small map's first loop needs both a spill index and its first cursor slot.
    fn try_for_cursor() -> Option<Box<Self>> {
        let mut index = Self::default();
        index.cursors.try_reserve(1).ok()?;
        Self::try_box(index).ok()
    }

    fn try_bucket_count(len: usize) -> Result<usize, TryReserveError> {
        // Keep a quarter of the buckets empty for linear probing.
        len.checked_add(len.div_ceil(3))
            .and_then(usize::checked_next_power_of_two)
            .ok_or_else(try_reserve_overflow)
    }

    fn fits(&self, len: usize) -> bool {
        len <= self.buckets.len() - self.buckets.len() / 4
    }

    #[inline]
    fn start(&self, key: ScriptValue) -> usize {
        // Numeric keys in particular can differ only in their high bits.
        let bits = key.raw();
        let mixed = (bits ^ (bits >> 32)).wrapping_mul(0x9e3779b97f4a7c15);
        (mixed >> (64 - self.buckets.len().trailing_zeros())) as usize
    }

    /// The bucket of `key` and its position in `keys`, or the free bucket it would take and `EMPTY`.
    #[inline]
    fn find(&self, keys: &[ScriptValue], key: ScriptValue) -> (usize, u32) {
        let mask = self.buckets.len() - 1;
        let mut bucket = self.start(key);
        loop {
            let pos = self.buckets[bucket];
            if pos == EMPTY || keys[pos as usize] == key {
                return (bucket, pos);
            }
            bucket = (bucket + 1) & mask;
        }
    }

    fn insert_absent(&mut self, key: ScriptValue, pos: usize) {
        let mut bucket = self.start(key);
        while self.buckets[bucket] != EMPTY {
            bucket = (bucket + 1) & (self.buckets.len() - 1);
        }
        self.buckets[bucket] = pos as u32;
    }
}

/// A bucket table of `len` empty buckets, or the refusal of its allocation.
fn empty_buckets(len: usize) -> Result<Vec<u32>, TryReserveError> {
    let mut buckets = Vec::new();
    buckets.try_reserve_exact(len)?;
    buckets.resize(len, EMPTY);
    Ok(buckets)
}

/// The run of holes `start..end`, as the value of its first and its last slot: the first hole
/// of a run knows its end, the last knows its start. This lets a walk cross even a largely
/// deleted map in O(live entries).
#[inline]
fn hole_run(start: usize, end: usize) -> ScriptValue {
    ScriptValue::from_raw((start as u64) << 32 | end as u64)
}

#[inline]
fn run_start(run: ScriptValue) -> usize {
    (run.raw() >> 32) as usize
}

#[inline]
fn run_end(run: ScriptValue) -> usize {
    run.raw() as u32 as usize
}

/// Keys then values, `capacity` of each, starting with those of `keys` and `values`.
fn try_slots(capacity: usize, keys: &[ScriptValue], values: &[ScriptValue]) -> Result<Box<[ScriptValue]>, TryReserveError> {
    if capacity > MAX_SLOTS { return Err(try_reserve_overflow()); }
    let len = capacity.checked_mul(2).ok_or_else(try_reserve_overflow)?;
    let mut slots = Vec::new();
    slots.try_reserve_exact(len)?;
    slots.extend_from_slice(keys);
    slots.resize(capacity, NIL);
    slots.extend_from_slice(values);
    slots.resize(len, NIL);
    Ok(slots.into_boxed_slice())
}

/// The infallible paths' answer to a refused allocation, as `Vec::reserve` gives it.
#[cold]
#[inline(never)]
fn refused(entries: usize) -> ! {
    match std::alloc::Layout::array::<ScriptValue>(entries.saturating_mul(2)) {
        Ok(layout) => std::alloc::handle_alloc_error(layout),
        Err(_) => panic!("capacity overflow"),
    }
}

pub struct ValueMapIter<'a> {
    keys: &'a [ScriptValue],
    values: &'a [ScriptValue],
    pos: usize,
    live: usize,
}

impl<'a> Iterator for ValueMapIter<'a> {
    type Item = (&'a ScriptValue, &'a ScriptValue);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let pos = self.pos;
            let (key, value) = (self.keys.get(pos)?, self.values.get(pos)?);
            if *key != ScriptValue::MAP_HOLE {
                self.pos = pos + 1;
                self.live -= 1;
                return Some((key, value));
            }
            self.pos = run_end(*value).max(pos + 1);
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.live, Some(self.live))
    }
}

impl ValueMap {
    #[inline]
    fn capacity(&self) -> usize {
        self.slots.len() / 2
    }

    #[inline]
    fn slot_count(&self) -> usize {
        self.used as usize
    }

    #[inline]
    fn slot_keys(&self) -> &[ScriptValue] {
        &self.slots[..self.used as usize]
    }

    #[inline]
    fn slot_values(&self) -> &[ScriptValue] {
        let at = self.capacity();
        &self.slots[at..at + self.used as usize]
    }

    #[inline]
    fn value_at(&self, pos: usize) -> ScriptValue {
        self.slots[self.capacity() + pos]
    }

    #[inline]
    fn value_at_mut(&mut self, pos: usize) -> &mut ScriptValue {
        let at = self.capacity() + pos;
        &mut self.slots[at]
    }

    /// The index by key, which a spilled map has.
    #[inline]
    fn index(&self) -> Option<&SpillIndex> {
        self.spill.as_deref().filter(|index| !index.buckets.is_empty())
    }

    #[inline]
    fn position(&self, key: &ScriptValue) -> Option<usize> {
        if let Some(index) = self.index() {
            let (_, pos) = index.find(self.slot_keys(), *key);
            return (pos != EMPTY).then_some(pos as usize);
        }
        self.slot_keys().iter().position(|k| k == key)
    }

    #[inline]
    pub fn get(&self, key: &ScriptValue) -> Option<&ScriptValue> {
        let pos = self.position(key)?;
        Some(&self.slots[self.capacity() + pos])
    }

    #[inline]
    pub fn get_mut(&mut self, key: &ScriptValue) -> Option<&mut ScriptValue> {
        let pos = self.position(key)?;
        Some(self.value_at_mut(pos))
    }

    /// The first live slot from `pos` on.
    #[inline]
    fn live_at_or_after(&self, mut pos: usize) -> Option<usize> {
        let keys = self.slot_keys();
        while *keys.get(pos)? == ScriptValue::MAP_HOLE {
            // Inside a run the value may be from when the run was shorter; it still moves on.
            pos = run_end(self.value_at(pos)).max(pos + 1);
        }
        Some(pos)
    }

    /// The `rank`th live field.
    pub fn get_index(&self, rank: usize) -> Option<(ScriptValue, ScriptValue)> {
        let pos = match self.spill.as_ref().filter(|_| self.holes != 0) {
            Some(index) => match index.ranks.get() {
                Some(ranks) => *ranks.get(rank)? as usize,
                None => match self.live_ranks() {
                    Some(ranks) => *index.ranks.get_or_init(|| ranks).get(rank)? as usize,
                    // No room to keep the ranks: walk to this one.
                    None => self.nth_live(rank)?,
                },
            },
            None => rank,
        };
        Some((*self.slot_keys().get(pos)?, self.value_at(pos)))
    }

    /// The positions of the live entries, or None when there is no room for them.
    fn live_ranks(&self) -> Option<Vec<u32>> {
        let mut ranks = Vec::new();
        ranks.try_reserve_exact(self.len()).ok()?;
        let mut from = 0;
        while let Some(pos) = self.live_at_or_after(from) {
            ranks.push(pos as u32);
            from = pos + 1;
        }
        Some(ranks)
    }

    fn nth_live(&self, rank: usize) -> Option<usize> {
        let mut pos = self.live_at_or_after(0)?;
        for _ in 0..rank {
            pos = self.live_at_or_after(pos + 1)?;
        }
        Some(pos)
    }

    /// The frame holds the slot number. Reuse slots of loops unwound by a return or
    /// exception as well as those closed by the normal end/break opcode.
    pub(crate) fn open_cursor(&mut self, thread: usize, frame: usize, active: impl Fn(usize, usize, usize) -> bool) -> Option<usize> {
        let index = match &mut self.spill {
            Some(index) => index,
            None => self.spill.insert(SpillIndex::try_for_cursor()?),
        };
        let cursor = MapCursor { thread, frame, position: 0, visited: 0, generation: index.generation };
        if let Some((id, slot)) = index.cursors.iter_mut().enumerate().find(|(id, slot)| {
            slot.as_ref().is_none_or(|old| !active(old.thread, old.frame, *id))
        }) {
            *slot = Some(cursor);
            Some(id)
        } else {
            index.cursors.try_reserve(1).ok()?;
            index.cursors.push(Some(cursor));
            Some(index.cursors.len() - 1)
        }
    }

    pub(crate) fn close_cursor(&mut self, id: usize, thread: usize, frame: usize) {
        let Some(index) = &mut self.spill else { return };
        let Some(slot) = index.cursors.get_mut(id) else { return };
        if slot.as_ref().is_some_and(|cursor| cursor.thread == thread && cursor.frame == frame) {
            *slot = None;
            // A read-only loop over a small object only needs this allocation while it runs.
            if index.buckets.is_empty() && self.holes == 0 && index.cursors.iter().all(Option::is_none) {
                self.spill = None;
            }
        }
    }

    #[inline]
    pub(crate) fn cursor_next(&mut self, id: usize) -> Option<(ScriptValue, ScriptValue)> {
        let index = self.spill.as_mut()?;
        let cursor = index.cursors.get_mut(id)?.as_mut()?;
        let from = cursor.next_position(index.generation);
        cursor.position = from;
        cursor.generation = index.generation;
        let pos = self.live_at_or_after(from)?;
        let cursor = self.spill.as_mut()?.cursors[id].as_mut()?;
        cursor.position = pos + 1;
        cursor.visited += 1;
        Some((self.slots[pos], self.value_at(pos)))
    }

    #[inline]
    pub fn contains_key(&self, key: &ScriptValue) -> bool {
        self.position(key).is_some()
    }

    pub fn insert(&mut self, key: ScriptValue, value: ScriptValue) -> Option<ScriptValue> {
        if let Some(index) = self.index() {
            let (bucket, pos) = index.find(self.slot_keys(), key);
            if pos != EMPTY {
                return Some(std::mem::replace(self.value_at_mut(pos as usize), value));
            }
            let live = self.len();
            if self.holes as usize <= live && index.fits(live + 1) {
                self.push_slot(key, value, Some(bucket));
                return None;
            }
        } else if let Some(old) = self.get_mut(&key) {
            return Some(std::mem::replace(old, value));
        }
        self.insert_absent(key, value);
        None
    }

    /// Append a live slot. `bucket` is its free bucket when the caller has probed for it.
    #[inline]
    fn push_slot(&mut self, key: ScriptValue, value: ScriptValue, bucket: Option<usize>) {
        debug_assert!(key != ScriptValue::MAP_HOLE, "a hole's key is no script value");
        let pos = self.slot_count();
        if pos == self.capacity() && self.try_grow(1).is_err() { refused(pos + 1); }
        if let Some(index) = &mut self.spill {
            match bucket {
                Some(bucket) => index.buckets[bucket] = pos as u32,
                None if index.buckets.is_empty() => {}
                None => index.insert_absent(key, pos),
            }
            if let Some(ranks) = index.ranks.get_mut() { ranks.push(pos as u32); }
        }
        self.slots[pos] = key;
        *self.value_at_mut(pos) = value;
        self.used += 1;
    }

    /// Room for `additional` more slots, at least doubling.
    #[cold]
    #[inline(never)]
    fn try_grow(&mut self, additional: usize) -> Result<(), TryReserveError> {
        let want = self.slot_count().checked_add(additional).ok_or_else(try_reserve_overflow)?;
        let capacity = want.max((2 * self.capacity()).min(MAX_SLOTS)).max(MIN_CAPACITY);
        self.slots = try_slots(capacity, self.slot_keys(), self.slot_values())?;
        Ok(())
    }

    // Rebuild with the insertion's required capacity. Counting the surviving prefix at
    // every old boundary also remaps any number of active loops in O(slots + cursors).
    // Both allocations come first, so a refused one leaves the map as it was.
    #[cold]
    fn try_compact(&mut self, live: usize, want: usize) -> Result<(), TryReserveError> {
        debug_assert!(want > live);
        let (used, values_at) = (self.slot_count(), self.capacity());
        let index = self.spill.as_mut().unwrap();
        let mut prefix = if index.cursors.iter().all(Option::is_none) {
            None
        } else {
            let mut prefix = Vec::new();
            prefix.try_reserve_exact(used + 1)?;
            Some(prefix)
        };
        let buckets = if want <= SPILL_AT { 0 } else { SpillIndex::try_bucket_count(want)? };
        if buckets == index.buckets.len() {
            index.buckets.fill(EMPTY);
        } else {
            // A previously large table must not be cleared at its old size on every
            // subsequent compaction of a now-small map.
            index.buckets = empty_buckets(buckets)?;
        }
        let mut pos = 0;
        for from in 0..used {
            if let Some(prefix) = &mut prefix { prefix.push(pos); }
            let key = self.slots[from];
            if key == ScriptValue::MAP_HOLE { continue; }
            if !index.buckets.is_empty() { index.insert_absent(key, pos); }
            self.slots[pos] = key;
            self.slots[values_at + pos] = self.slots[values_at + from];
            pos += 1;
        }
        if let Some(mut prefix) = prefix {
            prefix.push(pos);
            for cursor in index.cursors.iter_mut().flatten() {
                cursor.visited = prefix[cursor.next_position(index.generation)];
                cursor.generation = index.generation;
            }
        }
        index.generation = index.generation.wrapping_add(1);
        index.ranks.take();
        self.used = pos as u32;
        self.holes = 0;
        Ok(())
    }

    /// Reserve a batch of insertions. With no intervening removes or index reads,
    /// those insertions allocate nothing. A refusal preserves the map's contents.
    pub fn try_reserve(&mut self, additional: usize) -> Result<(), TryReserveError> {
        if additional == 0 { return Ok(()); }
        let live = self.len();
        let want = live.checked_add(additional).ok_or_else(try_reserve_overflow)?;
        let slots = self.slots_for(additional);
        if slots > self.capacity() - self.slot_count() {
            self.try_grow(slots)?;
        }
        if self.holes as usize > live {
            self.try_compact(live, want)?;
        }
        if self.index_due(want) {
            self.try_rebuild_index(want)?;
        }
        if let Some(ranks) = self.spill.as_mut().and_then(|index| index.ranks.get_mut()) {
            ranks.try_reserve(additional)?;
        }
        Ok(())
    }

    /// Room for one more key: once this succeeds, the next `insert` or `insert_absent`
    /// allocates nothing. A due compaction runs here, and a refusal leaves the map as it
    /// was. In the common case this is a few compares.
    #[inline]
    pub fn try_reserve_insert(&mut self) -> Result<(), TryReserveError> {
        let live = self.len();
        if self.holes as usize > live {
            self.try_compact(live, live + 1)?;
        }
        if self.slot_count() == self.capacity() {
            self.try_grow(1)?;
        }
        if self.index_due(live + 1) {
            self.try_rebuild_index(live + 1)?;
        }
        if let Some(ranks) = self.spill.as_mut().and_then(|index| index.ranks.get_mut()) {
            if ranks.len() == ranks.capacity() {
                ranks.try_reserve(1)?;
            }
        }
        Ok(())
    }

    // If the next append will compact, its capacity can include the reclaimed slots.
    fn slots_for(&self, additional: usize) -> usize {
        let holes = self.holes as usize;
        if holes > self.len() { additional.saturating_sub(holes) } else { additional }
    }

    fn index_due(&self, want: usize) -> bool {
        want > SPILL_AT && !self.spill.as_ref().is_some_and(|index| index.fits(want))
    }

    #[cold]
    #[inline(never)]
    fn try_rebuild_index(&mut self, want: usize) -> Result<(), TryReserveError> {
        let buckets = empty_buckets(SpillIndex::try_bucket_count(want)?)?;
        let index = match &mut self.spill {
            Some(index) => {
                index.buckets = buckets;
                index
            }
            None => self.spill.insert(SpillIndex::try_box(SpillIndex { buckets, ..Default::default() })?),
        };
        for (pos, key) in self.slots[..self.used as usize].iter().enumerate() {
            if *key != ScriptValue::MAP_HOLE { index.insert_absent(*key, pos); }
        }
        Ok(())
    }

    /// Insert a key the caller just checked is absent.
    #[inline]
    pub fn insert_absent(&mut self, key: ScriptValue, value: ScriptValue) {
        let live = self.len();
        if self.holes as usize > live {
            // Appending would exceed the logical slot budget, even if the allocation has room.
            // A refused compaction keeps the holes: the map stays correct, a later insert retries.
            let _ = self.try_compact(live, live + 1);
        }
        if self.index_due(live + 1) && self.try_rebuild_index(live + 1).is_err() { refused(live + 1); }
        self.push_slot(key, value, None);
    }

    pub fn remove(&mut self, key: &ScriptValue) -> Option<ScriptValue> {
        let indexed = self.index().map(|index| index.find(self.slot_keys(), *key));
        let pos = match indexed {
            Some((_, EMPTY)) => return None,
            Some((_, pos)) => pos as usize,
            None => self.position(key)?,
        };
        let (used, values_at) = (self.slot_count(), self.capacity());
        let value = self.value_at(pos);
        let Some(index) = &mut self.spill else {
            self.slots.copy_within(pos + 1..used, pos);
            self.slots.copy_within(values_at + pos + 1..values_at + used, values_at + pos);
            self.used -= 1;
            return Some(value);
        };
        if let Some((mut hole, _)) = indexed {
            // Close the probe chain, moving only the neighbors that probed past the hole.
            let mask = index.buckets.len() - 1;
            let mut next = (hole + 1) & mask;
            while index.buckets[next] != EMPTY {
                let entry = index.buckets[next];
                let home = index.start(self.slots[entry as usize]);
                if (hole.wrapping_sub(home) & mask) < (next.wrapping_sub(home) & mask) {
                    index.buckets[hole] = entry;
                    hole = next;
                }
                next = (next + 1) & mask;
            }
            index.buckets[hole] = EMPTY;
        }
        index.ranks.take();

        // Join adjacent runs of holes. A walk jumps over the whole run, even after
        // many deletes with no intervening insert to trigger a compaction.
        let mut start = pos;
        let mut end = pos + 1;
        if pos > 0 && self.slots[pos - 1] == ScriptValue::MAP_HOLE {
            start = run_start(self.value_at(pos - 1));
        }
        if end < used && self.slots[end] == ScriptValue::MAP_HOLE {
            end = run_end(self.value_at(end));
        }
        self.slots[pos] = ScriptValue::MAP_HOLE;
        let run = hole_run(start, end);
        for at in [pos, start, end - 1] { *self.value_at_mut(at) = run; }
        self.holes += 1;
        Some(value)
    }

    pub fn retained_bytes(&self) -> usize {
        let slots = std::mem::size_of_val::<[ScriptValue]>(&self.slots);
        slots.saturating_add(self.spill.as_ref().map_or(0, |index| {
            let positions = index.buckets.capacity() + index.ranks.get().map_or(0, Vec::capacity);
            std::mem::size_of::<SpillIndex>() + positions * std::mem::size_of::<u32>()
                + index.cursors.capacity() * std::mem::size_of::<Option<MapCursor>>()
        }))
    }

    #[inline]
    pub fn len(&self) -> usize {
        (self.used - self.holes) as usize
    }

    #[cfg(test)]
    pub(crate) fn hole_count(&self) -> usize {
        self.holes as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn clear(&mut self) {
        self.used = 0;
        self.holes = 0;
        if let Some(index) = &mut self.spill {
            self.slots = Default::default();
            if index.cursors.iter().all(Option::is_none) {
                self.spill = None;
            } else {
                for cursor in index.cursors.iter_mut().flatten() {
                    cursor.visited = 0;
                    cursor.generation = index.generation;
                }
                index.generation = index.generation.wrapping_add(1);
                index.buckets = Vec::new();
                index.ranks.take();
            }
        }
    }

    #[inline]
    pub fn iter(&self) -> ValueMapIter<'_> {
        ValueMapIter { keys: self.slot_keys(), values: self.slot_values(), pos: 0, live: self.len() }
    }
}

impl<'a> IntoIterator for &'a ValueMap {
    type Item = (&'a ScriptValue, &'a ScriptValue);
    type IntoIter = ValueMapIter<'a>;
    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn num(n: u64) -> ScriptValue { ScriptValue::from_f64(n as f64) }

    #[test]
    fn a_bulk_reserve_compacts_and_remaps_active_cursors() {
        let mut map: ValueMap = ValueMap::default();
        for k in 0..64 { map.insert(num(k), num(k)); }
        let cursor = map.open_cursor(0, 0, |_, _, _| true).expect("open the cursor");
        for k in 0..50 {
            assert_eq!(map.cursor_next(cursor), Some((num(k), num(k))), "the cursor must visit the original prefix in order");
        }
        for k in 0..48 { map.remove(&num(k)); }
        map.try_reserve(32).expect("reserve the batch while the cursor is active");
        assert_eq!(map.hole_count(), 0, "bulk reserve must compact before insertion");
        let capacities = |map: &ValueMap| {
            (map.capacity(), map.spill.as_ref().unwrap().buckets.capacity())
        };
        let before = capacities(&map);
        for k in 1000..1032 { map.insert(num(k), num(k)); }
        assert_eq!(capacities(&map), before, "the reserved batch must preserve both capacities");
        for k in (50..64).chain(1000..1032) {
            assert_eq!(map.cursor_next(cursor), Some((num(k), num(k))), "the remapped cursor must resume in order at {k}");
        }
        assert!(map.cursor_next(cursor).is_none(), "the cursor must exhaust the old and new entries exactly once");
    }

    #[test]
    fn a_reserved_insert_compacts_first_and_then_grows_nothing() {
        let mut map: ValueMap = ValueMap::default();
        for k in 0..64 {
            map.insert(num(k), num(k));
        }
        for k in 0..48 {
            map.remove(&num(k));
        }
        assert!(map.hole_count() > map.len(), "more holes than keys: the next insert is due a compaction");
        map.try_reserve_insert().expect("room for one more key");
        assert_eq!(map.hole_count(), 0, "the due compaction ran in the reserve");
        let capacities = |map: &ValueMap| {
            (map.capacity(), map.spill.as_ref().map_or(0, |index| index.buckets.capacity()))
        };
        let before = capacities(&map);
        map.insert(num(1000), num(1));
        assert_eq!(capacities(&map), before, "the reserved insert grew neither the entries nor the index");
        assert_eq!(map.get(&num(1000)), Some(&num(1)), "the new key is found");
        assert!((48..64).all(|k| map.get(&num(k)) == Some(&num(k))), "the compaction kept every live key");
        assert!((0..48).all(|k| map.get(&num(k)).is_none()), "the removed keys stay removed");
    }

    /// Every lookup, walk and count of `map` against the fields it should hold, in order.
    fn check(map: &ValueMap, want: &[(ScriptValue, ScriptValue)]) {
        assert_eq!(map.len(), want.len());
        assert!(map.iter().map(|(k, v)| (*k, *v)).eq(want.iter().copied()), "walk order");
        assert_eq!(map.iter().size_hint(), (want.len(), Some(want.len())));
        for (rank, (key, value)) in want.iter().enumerate() {
            assert_eq!(map.get(key), Some(value));
            assert_eq!(map.get_index(rank), Some((*key, *value)));
        }
        assert_eq!(map.get_index(want.len()), None);
    }

    #[test]
    fn random_edits_match_an_ordered_list() {
        // Maps that stay small, that cross the spill, and small ones with a loop open (holes
        // without buckets).
        for (keys, looping) in [(8u64, false), (8, true), (17, false), (200, false), (200, true)] {
            let mut map = ValueMap::default();
            let mut want: Vec<(ScriptValue, ScriptValue)> = Vec::new();
            if looping { map.open_cursor(0, 0, |_, _, _| true).expect("open the cursor"); }
            let mut seed = 0x9e37_79b9u64 + keys;
            for step in 0..4000u64 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                // Deletes win for a while, then inserts, so runs of holes join and compact.
                let delete = (seed >> 32) % 8 < if step / 500 % 2 == 0 { 3 } else { 6 };
                let (key, value) = (num(seed % keys), num(step));
                let at = want.iter().position(|(k, _)| *k == key);
                if delete {
                    assert_eq!(map.remove(&key), at.map(|at| want.remove(at).1));
                } else {
                    let had = at.map(|at| std::mem::replace(&mut want[at].1, value));
                    if had.is_none() { want.push((key, value)); }
                    assert_eq!(map.insert(key, value), had);
                }
                assert!(map.hole_count() <= map.slot_count());
                if step % 16 == 0 { check(&map, &want); }
            }
            check(&map, &want);
            map.clear();
            check(&map, &[]);
            map.insert(num(1), NIL);
            check(&map, &[(num(1), NIL)]);
        }
    }

    #[test]
    fn a_small_map_is_one_allocation_of_its_fields() {
        let mut map = ValueMap::default();
        assert_eq!(map.retained_bytes(), 0);
        for k in 0..16 { map.insert(num(k), num(k)); }
        assert!(map.spill.is_none(), "sixteen fields need no index");
        assert_eq!(map.retained_bytes(), 16 * 2 * std::mem::size_of::<ScriptValue>());
        map.insert(num(16), num(16));
        assert_eq!(map.spill.as_ref().unwrap().buckets.len(), 32);
        assert!(std::mem::size_of::<ValueMap>() <= 32);
    }
}
