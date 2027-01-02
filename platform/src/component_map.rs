use {
    crate::cx::Cx,
    foldhash::fast::FixedState,
    std::{
        collections::{HashMap, HashSet},
        hash::Hash,
        iter::Zip,
        ops::{Index, IndexMut},
        slice,
    },
};

/// A std `HashMap` using foldhash's fixed-seed hasher, a lot faster than SipHash for small keys
/// like `LiveId`s and uids. It isn't DoS-resistant, so don't key it by untrusted input.
pub type FastHashMap<K, V> = HashMap<K, V, FixedState>;
pub type FastHashSet<K> = HashSet<K, FixedState>;

/// Up to this many entries, a scan over the keys finds one faster than a hash does.
const SCAN_MAX: usize = 8;

/// The children of a container by id, with a mark on those touched since the last retain.
///
/// The entries sit in dense parallel arrays, so a walk over all of them reads contiguous
/// memory, and a small map allocates no hash table. The order is insertion order until a
/// removal, which moves the last entry into the gap.
#[derive(Debug, Clone)]
pub struct ComponentMap<K, V> {
    keys: Vec<K>,
    values: Vec<V>,
    /// The `epoch` in which each entry was last touched, 0 for never.
    seen: Vec<u32>,
    /// Never 0. An entry is visible when its `seen` equals this.
    epoch: u32,
    /// The slot of every key, or empty while the map hasn't outgrown `SCAN_MAX` since it was
    /// last empty.
    index: FastHashMap<K, u32>,
}

impl<K, V> Default for ComponentMap<K, V> {
    fn default() -> Self {
        Self {
            keys: Vec::new(),
            values: Vec::new(),
            seen: Vec::new(),
            epoch: 1,
            index: FastHashMap::default(),
        }
    }
}

impl<K, V> ComponentMap<K, V> {
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The keys in slot order; `as_slice` on the iterator gives them as one slice.
    pub fn keys(&self) -> slice::Iter<'_, K> {
        self.keys.iter()
    }

    /// The values in slot order; `as_slice` on the iterator gives them as one slice.
    pub fn values(&self) -> slice::Iter<'_, V> {
        self.values.iter()
    }

    pub fn values_mut(&mut self) -> slice::IterMut<'_, V> {
        self.values.iter_mut()
    }

    pub fn iter(&self) -> Zip<slice::Iter<'_, K>, slice::Iter<'_, V>> {
        self.keys.iter().zip(self.values.iter())
    }

    pub fn iter_mut(&mut self) -> Zip<slice::Iter<'_, K>, slice::IterMut<'_, V>> {
        self.keys.iter().zip(self.values.iter_mut())
    }

    /// The entry in a slot, `0..len()`. A removal can change which entry a slot holds.
    pub fn get_by_index(&self, slot: usize) -> Option<(&K, &V)> {
        Some((self.keys.get(slot)?, &self.values[slot]))
    }

    pub fn get_by_index_mut(&mut self, slot: usize) -> Option<(&K, &mut V)> {
        Some((self.keys.get(slot)?, &mut self.values[slot]))
    }

    pub fn clear(&mut self) {
        self.keys.clear();
        self.values.clear();
        self.seen.clear();
        self.index.clear();
    }
}

impl<K: Eq + Hash + Copy, V> ComponentMap<K, V> {
    fn slot(&self, key: &K) -> Option<usize> {
        if self.keys.len() <= SCAN_MAX {
            self.keys.iter().position(|k| k == key)
        } else {
            self.index.get(key).map(|&slot| slot as usize)
        }
    }

    /// Appends an entry whose key isn't in the map yet.
    fn push(&mut self, key: K, value: V, seen: u32) -> usize {
        let slot = self.keys.len();
        self.keys.push(key);
        self.values.push(value);
        self.seen.push(seen);
        if !self.index.is_empty() {
            self.index.insert(key, slot as u32);
        } else if slot == SCAN_MAX {
            self.index.extend(self.keys.iter().enumerate().map(|(slot, &key)| (key, slot as u32)));
        }
        slot
    }

    fn swap_remove(&mut self, slot: usize) -> V {
        let key = self.keys.swap_remove(slot);
        self.seen.swap_remove(slot);
        if !self.index.is_empty() {
            self.index.remove(&key);
            if let Some(&moved) = self.keys.get(slot) {
                self.index.insert(moved, slot as u32);
            }
        }
        self.values.swap_remove(slot)
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.slot(key).is_some()
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        self.slot(key).map(|slot| &self.values[slot])
    }

    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.slot(key).map(|slot| &mut self.values[slot])
    }

    /// Sets the value of `key` and returns the one it had. This doesn't count as touching it.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        if let Some(slot) = self.slot(&key) {
            return Some(std::mem::replace(&mut self.values[slot], value));
        }
        self.push(key, value, 0);
        None
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        self.slot(key).map(|slot| self.swap_remove(slot))
    }

    pub fn retain<CB>(&mut self, mut cb: CB)
    where
        CB: FnMut(&K, &mut V) -> bool,
    {
        let mut slot = 0;
        while slot < self.keys.len() {
            if cb(&self.keys[slot], &mut self.values[slot]) {
                slot += 1;
            } else {
                self.swap_remove(slot);
            }
        }
    }

    pub fn retain_visible(&mut self) {
        self.retire_unseen(|_, _| false, drop);
    }

    /// Whether `key` was touched (drawn) since the last retain: what the
    /// next `retain_visible*` keeps.
    pub fn is_visible(&self, key: &K) -> bool {
        self.slot(key).is_some_and(|slot| self.seen[slot] == self.epoch)
    }

    /// Like `retain_visible`, handing each value it drops to `cb`.
    pub fn retain_visible_with<CB>(&mut self, cb: CB)
    where
        CB: FnMut(V),
    {
        self.retire_unseen(|_, _| false, cb);
    }

    pub fn retain_visible_and<CB>(&mut self, cb: CB)
    where
        CB: Fn(&K, &V) -> bool,
    {
        self.retire_unseen(cb, drop);
    }

    /// Removes the entries that weren't touched and that `keep` doesn't want, and starts a
    /// new epoch.
    fn retire_unseen(&mut self, keep: impl Fn(&K, &V) -> bool, mut retired: impl FnMut(V)) {
        let mut slot = 0;
        while slot < self.keys.len() {
            if self.seen[slot] == self.epoch || keep(&self.keys[slot], &self.values[slot]) {
                slot += 1;
            } else {
                retired(self.swap_remove(slot));
            }
        }
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            // An old stamp could match again after the wrap.
            self.seen.fill(0);
            self.epoch = 1;
        }
    }

    pub fn get_or_insert<'a, CB>(&'a mut self, cx: &mut Cx, key: K, cb: CB) -> &'a mut V
    where
        CB: FnOnce(&mut Cx) -> V,
    {
        self.entry(key).or_insert_with(|| cb(cx))
    }

    /// The entry of `key`, which counts as touching it.
    pub fn entry(&mut self, key: K) -> ComponentEntry<'_, K, V> {
        match self.slot(&key) {
            Some(slot) => {
                self.seen[slot] = self.epoch;
                ComponentEntry::Occupied(OccupiedComponent { map: self, slot })
            }
            None => ComponentEntry::Vacant(VacantComponent { map: self, key }),
        }
    }
}

/// What [`ComponentMap::entry`] found, like the std map's `Entry`.
pub enum ComponentEntry<'a, K, V> {
    Occupied(OccupiedComponent<'a, K, V>),
    Vacant(VacantComponent<'a, K, V>),
}

pub struct OccupiedComponent<'a, K, V> {
    map: &'a mut ComponentMap<K, V>,
    slot: usize,
}

pub struct VacantComponent<'a, K, V> {
    map: &'a mut ComponentMap<K, V>,
    key: K,
}

impl<'a, K: Eq + Hash + Copy, V> ComponentEntry<'a, K, V> {
    pub fn or_insert(self, value: V) -> &'a mut V {
        self.or_insert_with(|| value)
    }

    pub fn or_insert_with(self, value: impl FnOnce() -> V) -> &'a mut V {
        match self {
            Self::Occupied(entry) => entry.into_mut(),
            Self::Vacant(entry) => entry.insert(value()),
        }
    }
}

impl<'a, K, V> OccupiedComponent<'a, K, V> {
    pub fn get(&self) -> &V {
        &self.map.values[self.slot]
    }

    pub fn into_mut(self) -> &'a mut V {
        &mut self.map.values[self.slot]
    }

    pub fn insert(&mut self, value: V) -> V {
        std::mem::replace(&mut self.map.values[self.slot], value)
    }
}

impl<'a, K: Eq + Hash + Copy, V> VacantComponent<'a, K, V> {
    pub fn insert(self, value: V) -> &'a mut V {
        let slot = self.map.push(self.key, value, self.map.epoch);
        &mut self.map.values[slot]
    }
}

impl<'a, K, V> IntoIterator for &'a ComponentMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = Zip<slice::Iter<'a, K>, slice::Iter<'a, V>>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, K, V> IntoIterator for &'a mut ComponentMap<K, V> {
    type Item = (&'a K, &'a mut V);
    type IntoIter = Zip<slice::Iter<'a, K>, slice::IterMut<'a, V>>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl<K: Eq + Hash + Copy, V> Index<K> for ComponentMap<K, V> {
    type Output = V;
    fn index(&self, index: K) -> &Self::Output {
        self.get(&index).unwrap()
    }
}

impl<K: Eq + Hash + Copy, V> IndexMut<K> for ComponentMap<K, V> {
    fn index_mut(&mut self, index: K) -> &mut Self::Output {
        self.get_mut(&index).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The arrays run in parallel, and the index holds every key's slot or nothing.
    fn check(map: &ComponentMap<u64, String>, expected: &[u64]) {
        let mut keys: Vec<u64> = map.keys().copied().collect();
        keys.sort_unstable();
        assert_eq!(keys, expected);
        assert_eq!((map.values.len(), map.seen.len()), (keys.len(), keys.len()));
        assert!(map.index.is_empty() || map.index.len() == keys.len());
        assert!(map.len() <= SCAN_MAX || !map.index.is_empty());
        for (slot, (key, value)) in map.iter().enumerate() {
            assert_eq!(*value, key.to_string());
            assert_eq!(map.get(key), Some(value));
            assert!(map.index.is_empty() || map.index[key] == slot as u32);
        }
    }

    fn filled(count: u64) -> ComponentMap<u64, String> {
        let mut map = ComponentMap::default();
        for key in 0..count {
            assert_eq!(map.insert(key, key.to_string()), None);
        }
        map
    }

    #[test]
    fn small_maps_scan_and_larger_ones_keep_their_index_in_step() {
        let mut map = filled(8);
        check(&map, &[0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(map.index.capacity(), 0, "a small map allocated a hash table");
        assert_eq!(map.insert(3, "3".into()), Some("3".into()));

        map.insert(8, "8".into());
        assert_eq!(map.index.len(), 9);
        check(&map, &[0, 1, 2, 3, 4, 5, 6, 7, 8]);

        // Removing from the middle moves the last entry, also across the scan limit and back.
        assert_eq!(map.remove(&2), Some("2".into()));
        assert_eq!(map.remove(&2), None);
        assert_eq!(map.remove(&8), Some("8".into()));
        check(&map, &[0, 1, 3, 4, 5, 6, 7]);
        for key in 20..25 {
            map.insert(key, key.to_string());
        }
        check(&map, &[0, 1, 3, 4, 5, 6, 7, 20, 21, 22, 23, 24]);
        map.retain(|key, _| key % 2 == 0);
        check(&map, &[0, 4, 6, 20, 22, 24]);
        assert!(!map.contains_key(&1) && map.get_mut(&22).is_some());
        assert_eq!(map[20], "20");

        map.clear();
        check(&map, &[]);
        map.insert(1, "1".into());
        check(&map, &[1]);
        assert!(map.index.is_empty());
        assert_eq!(map.get_by_index_mut(0), Some((&1, &mut "1".to_string())));
        assert_eq!(map.get_by_index(1), None);
    }

    #[test]
    fn retaining_keeps_only_what_was_touched_since_the_last_time() {
        for count in [6, 40] {
            let mut map = filled(count);
            assert!(!map.is_visible(&0), "a plain insert touched the entry");
            for key in (0..count).step_by(3) {
                map.entry(key).or_insert_with(|| unreachable!());
            }
            map.entry(100).or_insert("100".into());
            assert!(map.is_visible(&3) && map.is_visible(&100) && !map.is_visible(&1));
            let mut dropped = Vec::new();
            map.retain_visible_with(|value| dropped.push(value.parse::<u64>().unwrap()));
            dropped.sort_unstable();
            assert_eq!(dropped, (0..count).filter(|key| key % 3 != 0).collect::<Vec<_>>());
            let kept: Vec<u64> = (0..count).step_by(3).chain([100]).collect();
            check(&map, &kept);

            // The marks are per round.
            assert!(!map.is_visible(&3));
            map.entry(3).or_insert_with(|| unreachable!());
            map.retain_visible_and(|key, _| *key == 100);
            check(&map, &[3, 100]);
            map.retain_visible();
            check(&map, &[]);
        }
    }

    #[test]
    fn entries_replace_in_place_and_get_or_insert_makes_a_value_once() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut map: ComponentMap<u64, String> = ComponentMap::default();
        map.get_or_insert(&mut cx, 7, |_| "a".into()).push('b');
        assert_eq!(map.get_or_insert(&mut cx, 7, |_| unreachable!()), "ab");
        let ComponentEntry::Occupied(mut entry) = map.entry(7) else { panic!("7 is there") };
        assert_eq!(entry.insert("7".into()), "ab");
        assert_eq!(entry.get(), "7");
        check(&map, &[7]);
    }

    #[test]
    fn a_stamp_from_before_the_epoch_wrapped_is_not_visible() {
        let mut map = filled(12);
        // Touched in epoch 1, and kept until the epochs come round to 1 again.
        map.entry(5).or_insert_with(|| unreachable!());
        map.epoch = u32::MAX;
        map.entry(6).or_insert_with(|| unreachable!());
        map.retain_visible_and(|key, _| *key == 5);
        assert_eq!(map.epoch, 1);
        assert!(!map.is_visible(&5) && !map.is_visible(&6));
        map.entry(6).or_insert_with(|| unreachable!());
        map.retain_visible();
        check(&map, &[6]);
    }
}
