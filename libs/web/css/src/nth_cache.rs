#![forbid(unsafe_code)]
//! Sibling positions for `:nth-child()`, `:nth-last-child()`, `:nth-of-type()`,
//! `:nth-last-of-type()` and `:first-`/`:last-`/`:only-of-type`, cached per sibling list.
//!
//! Uncached, each test walks the element's siblings: O(n) per element, O(n²) to style a list of
//! n siblings. An element that reports `SelectorElement::nth_cache_keys` names its sibling list
//! and the DOM generation. The second test in a list that walks past `SHORT_WALK` siblings records
//! the whole list (O(n)), and every later test on any element of it is one hash lookup; a lone
//! long walk (one `compute_style` call) costs no table. `SLOTS` lists stay cached, the least
//! recently used one replaced, so a depth-first walk through nested lists keeps its ancestors'
//! lists. Short lists never build a table.
//!
//! A table is only used while its keys hold: the walk must meet every sibling under the same
//! parent key and generation, each element key once, and the element itself where its own
//! backward walk put it; a lookup checks the element's tag against the recorded one. A list that
//! fails these checks is remembered and walked from then on. A list seen under a new generation
//! drops its table, so no older generation answers again, even one that comes back.
//!
//! The cache is plain data reached through `&mut`, so a `StyleScratch` stays `Send + Sync`.

use crate::fast_hash::FastMap;
use crate::selector::SelectorElement;
use std::borrow::Cow;

/// Sibling lists kept per cache.
const SLOTS: usize = 16;
/// Siblings walked directly before a list is recorded.
const SHORT_WALK: u32 = 8;
/// Entries above which a table's memory is released when the cache is cleared.
const KEEP_CAPACITY: usize = 1024;

/// Which 1-based position a pseudo-class tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NthKind {
    /// Among all siblings, from the first.
    Child,
    /// Among all siblings, from the last.
    LastChild,
    /// Among the siblings with the element's local name, from the first.
    OfType,
    /// Among the siblings with the element's local name, from the last.
    LastOfType,
}

#[derive(Clone, Copy)]
struct Pos {
    child: u32,
    of_type: u32,
    ty: u32,
}

/// A key met on the walk back to the first sibling, before positions are known.
const SEEN: Pos = Pos { child: 0, of_type: 0, ty: 0 };

#[derive(Default)]
struct SiblingTable {
    live: bool,
    parent: u64,
    generation: u64,
    last_use: u64,
    children: u32,
    by_key: FastMap<u64, Pos>,
    /// ASCII-lowercased local name -> type ordinal.
    types: FastMap<String, u32>,
    type_counts: Vec<u32>,
}

/// `(parent key, generation)`: one sibling list in one DOM state.
type List = (u64, u64);

/// The cached sibling lists of one [`crate::StyleScratch`].
#[derive(Default)]
pub(crate) struct NthIndexCache {
    clock: u64,
    slots: Vec<SiblingTable>,
    /// Lists walked past `SHORT_WALK` once: the next long walk records them.
    pending: [Option<List>; SLOTS],
    next_pending: usize,
    /// Lists whose keys broke the contract: walked, never recorded again.
    failed: [Option<List>; SLOTS],
    next_failed: usize,
}

pub(crate) fn same_type<E: SelectorElement>(x: E, y: E) -> bool {
    x.local_name().eq_ignore_ascii_case(y.local_name()) && x.namespace_uri() == y.namespace_uri()
}

/// The key of `el`'s type in a table: its lowercase name, behind its namespace unless HTML.
fn type_key<E: SelectorElement>(el: &E) -> Cow<'_, str> {
    match el.namespace_uri() {
        Some("http://www.w3.org/1999/xhtml") => crate::values::lowercase(el.local_name()),
        ns => format!("{} {}", ns.unwrap_or_default(), crate::values::lowercase(el.local_name())).into(),
    }
}

/// 1-based position among the siblings `keep` accepts, counted from the start (`forward`) or
/// the end. O(siblings).
pub fn sibling_index<E: SelectorElement>(el: E, forward: bool, keep: impl Fn(E) -> bool) -> i32 {
    let step = |e: E| if forward { e.prev_element_sibling() } else { e.next_element_sibling() };
    let mut index = 1;
    let mut cur = step(el);
    while let Some(s) = cur {
        if keep(s) {
            index += 1;
        }
        cur = step(s);
    }
    index
}

/// `kind`'s position by walking, giving up (`None`) after `cap` siblings.
fn walk_position<E: SelectorElement>(el: E, kind: NthKind, cap: u32) -> Option<i32> {
    let forward = matches!(kind, NthKind::Child | NthKind::OfType);
    let typed = matches!(kind, NthKind::OfType | NthKind::LastOfType);
    let step = |e: E| if forward { e.prev_element_sibling() } else { e.next_element_sibling() };
    let (mut index, mut steps) = (1, 0);
    let mut cur = step(el);
    while let Some(s) = cur {
        steps += 1;
        if steps > cap {
            return None;
        }
        if !typed || same_type(s, el) {
            index += 1;
        }
        cur = step(s);
    }
    Some(index)
}

impl SiblingTable {
    /// Records `el`'s whole sibling list; false (and dead) when the keys are inconsistent.
    fn build<E: SelectorElement>(&mut self, el: E, key: u64, (parent, generation): List) -> bool {
        self.live = false;
        self.by_key.clear();
        self.types.clear();
        self.type_counts.clear();
        let in_list = |s: E| s.nth_cache_keys().filter(|&(_, p, g)| (p, g) == (parent, generation)).map(|(k, ..)| k);
        // Back to the first sibling. Each one must be in this list and met once: a sibling of
        // another list, or one met twice (a cycle back through `el` or any other), stops the walk.
        self.by_key.insert(key, SEEN);
        let (mut first, mut before) = (el, 0u32);
        while let Some(prev) = first.prev_element_sibling() {
            let Some(k) = in_list(prev) else { return false };
            if self.by_key.insert(k, SEEN).is_some() {
                return false;
            }
            first = prev;
            before += 1;
        }
        self.by_key.clear();
        let (mut cur, mut child) = (Some(first), 0u32);
        while let Some(s) = cur {
            let Some(k) = in_list(s) else { return false };
            child += 1;
            let name = type_key(&s);
            let ty = match self.types.get(name.as_ref()) {
                Some(&ty) => ty,
                None => {
                    let ty = self.type_counts.len() as u32;
                    self.types.insert(name.into_owned(), ty);
                    self.type_counts.push(0);
                    ty
                }
            };
            self.type_counts[ty as usize] += 1;
            if self.by_key.insert(k, Pos { child, of_type: self.type_counts[ty as usize], ty }).is_some() {
                return false;
            }
            cur = s.next_element_sibling();
        }
        // The element itself, where its own backward walk put it.
        if self.by_key.get(&key).map(|p| p.child) != Some(before + 1) {
            return false;
        }
        if self.by_key.capacity() > 4 * self.by_key.len().max(16) {
            self.by_key.shrink_to_fit();
            self.types.shrink_to_fit();
            self.type_counts.shrink_to_fit();
        }
        (self.live, self.parent, self.generation, self.children) = (true, parent, generation, child);
        true
    }

    /// `el`'s position, or `None` when the table does not hold it under its own tag.
    fn position<E: SelectorElement>(&self, el: E, key: u64, kind: NthKind) -> Option<i32> {
        let pos = self.by_key.get(&key)?;
        if self.types.get(type_key(&el).as_ref()) != Some(&pos.ty) {
            return None;
        }
        let index = match kind {
            NthKind::Child => pos.child,
            NthKind::LastChild => self.children + 1 - pos.child,
            NthKind::OfType => pos.of_type,
            NthKind::LastOfType => self.type_counts[pos.ty as usize] + 1 - pos.of_type,
        };
        Some(index as i32)
    }

    /// Empties the table, releasing its memory when it grew large.
    fn clear(&mut self) {
        if self.by_key.capacity() > KEEP_CAPACITY || self.types.capacity() > KEEP_CAPACITY {
            *self = Self::default();
            return;
        }
        self.live = false;
        self.by_key.clear();
        self.types.clear();
        self.type_counts.clear();
    }
}

impl NthIndexCache {
    /// `el`'s 1-based position for `kind`: from the cache when given and `el` has keys, else by
    /// walking its siblings. Without a cache `el`'s keys are never asked for.
    pub(crate) fn position<E: SelectorElement>(cache: Option<&mut Self>, el: E, kind: NthKind) -> i32 {
        if let Some(cache) = cache {
            if let Some(index) = el.nth_cache_keys().and_then(|keys| cache.lookup(el, keys, kind)) {
                return index;
            }
        }
        match kind {
            NthKind::Child | NthKind::LastChild => sibling_index(el, kind == NthKind::Child, |_| true),
            NthKind::OfType | NthKind::LastOfType => sibling_index(el, kind == NthKind::OfType, |s| same_type(s, el)),
        }
    }

    fn lookup<E: SelectorElement>(&mut self, el: E, (key, parent, generation): (u64, u64, u64), kind: NthKind) -> Option<i32> {
        self.clock += 1;
        let clock = self.clock;
        let list = (parent, generation);
        // At most one table per parent is live: the one for its latest generation.
        let (mut found, mut stale) = (None, None);
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if slot.live && slot.parent == parent {
                if slot.generation == generation {
                    found = Some(i);
                    break;
                }
                slot.live = false;
                stale = Some(i);
            }
        }
        if let Some(i) = found {
            let slot = &mut self.slots[i];
            slot.last_use = clock;
            let index = slot.position(el, key, kind);
            if index.is_none() {
                // An element its own list does not hold breaks the keys' contract.
                slot.live = false;
                self.fail(list);
            }
            return index;
        }
        for entry in self.pending.iter_mut().chain(&mut self.failed) {
            if entry.is_some_and(|(p, g)| p == parent && g != generation) {
                *entry = None;
            }
        }
        if let Some(index) = walk_position(el, kind, SHORT_WALK) {
            return Some(index);
        }
        if self.failed.contains(&Some(list)) {
            return None;
        }
        if !self.pending.contains(&Some(list)) {
            self.pending[self.next_pending] = Some(list);
            self.next_pending = (self.next_pending + 1) % SLOTS;
            return None;
        }
        // The list's old table if it had one, else a free slot, else the least recently used.
        let slot = match stale.or_else(|| self.slots.iter().position(|s| !s.live)) {
            Some(slot) => slot,
            None if self.slots.len() < SLOTS => {
                self.slots.push(SiblingTable::default());
                self.slots.len() - 1
            }
            None => (0..self.slots.len()).min_by_key(|&i| self.slots[i].last_use).unwrap_or(0),
        };
        let table = &mut self.slots[slot];
        table.last_use = clock;
        if !table.build(el, key, list) {
            self.fail(list);
            return None;
        }
        table.position(el, key, kind)
    }

    fn fail(&mut self, list: List) {
        self.failed[self.next_failed] = Some(list);
        self.next_failed = (self.next_failed + 1) % SLOTS;
    }

    /// Forgets every list: no element key or tag name stays behind, and the memory of small
    /// tables is kept for reuse.
    pub(crate) fn clear(&mut self) {
        self.pending = [None; SLOTS];
        self.failed = [None; SLOTS];
        self.slots.iter_mut().for_each(SiblingTable::clear);
    }

    #[cfg(test)]
    pub(crate) fn live_lists(&self) -> usize {
        self.slots.iter().filter(|s| s.live).count()
    }

    /// Element keys and tag names held, live or not.
    #[cfg(test)]
    pub(crate) fn held_entries(&self) -> usize {
        self.slots.iter().map(|s| s.by_key.len() + s.types.len() + s.type_counts.len()).sum()
    }
}
