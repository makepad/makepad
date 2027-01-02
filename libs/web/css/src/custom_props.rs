#![forbid(unsafe_code)]
//! Resolved custom properties (`--name` to its substituted tokens) as a persistent layered map.
//!
//! Layers follow Stylo's chaining rule. A delta that changes nothing returns the parent's own
//! `Arc`. Over a parent whose own layer is small (at most `SMALL_MAX` entries) the child copies
//! that small layer, merges its changes in and keeps the parent's parent, so a deep tree of
//! components each overriding a variable or two stays one hop above a large `:root` map. Over a
//! large own layer the child chains a new layer, and a chain `MAX_CHAIN_DEPTH` deep flattens.
//!
//! Every own entry differs from what the layers below give: a value equal to the one below is
//! dropped, and a `None` entry is a tombstone that hides (makes guaranteed-invalid) a name a
//! layer below still holds. Lookups walk at most `MAX_CHAIN_DEPTH` parents.

use crate::tree_count::needs_element;
use crate::tokenizer::Token;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

type Value = Arc<Vec<Token>>;
/// Ranges of tokens that retain their source spelling through substitution.
/// A repeated variable shares the source bytes even for a long interior comment.
pub(crate) type Spelling = Arc<Vec<(std::ops::Range<usize>, Arc<str>)>>;
pub(crate) type Spellings = HashMap<Arc<str>, Spelling>;
/// One layer's entry for a name: its value, or `None` to hide the name of every layer below.
type Slot = Option<Value>;

/// The deepest parent chain kept; a layer over a large layer this deep flattens the chain.
const MAX_CHAIN_DEPTH: u8 = 4;
/// Own entries kept in a linear vector; a parent own layer this small is merged into, not chained.
const SMALL_MAX: usize = 8;

/// The same value: the same `Arc`, or equal tokens.
#[inline]
fn same(a: &Value, b: &Value) -> bool {
    Arc::ptr_eq(a, b) || **a == **b
}

#[derive(Clone, Default)]
enum CustomOwn {
    #[default]
    Empty,
    /// Up to `SMALL_MAX` entries (more only between merges): one allocation, scanned linearly.
    Small(Vec<(Arc<str>, Slot)>),
    /// Larger layers (a `:root` with hundreds of variables). The names are the page's, so the
    /// map keeps std's randomly seeded hasher against crafted collisions.
    Large(HashMap<Arc<str>, Slot>),
}

impl CustomOwn {
    #[inline]
    fn get(&self, name: &str) -> Option<&Slot> {
        match self {
            Self::Empty => None,
            Self::Small(v) => v.iter().find(|(k, _)| **k == *name).map(|(_, s)| s),
            Self::Large(m) => m.get(name),
        }
    }

    fn raw_len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Small(v) => v.len(),
            Self::Large(m) => m.len(),
        }
    }

    fn insert(&mut self, name: Arc<str>, slot: Slot) {
        match self {
            Self::Empty => *self = Self::Small(vec![(name, slot)]),
            Self::Small(v) => {
                if let Some(e) = v.iter_mut().find(|(k, _)| **k == *name) {
                    e.1 = slot;
                } else if v.len() < SMALL_MAX {
                    v.push((name, slot));
                } else {
                    let mut m = HashMap::with_capacity(v.len() * 2);
                    m.extend(v.drain(..));
                    m.insert(name, slot);
                    *self = Self::Large(m);
                }
            }
            Self::Large(m) => {
                m.insert(name, slot);
            }
        }
    }

    /// Makes `name` a tombstone, reusing its key when this layer already has one.
    fn hide(&mut self, name: &str) {
        let slot = match self {
            Self::Empty => None,
            Self::Small(v) => v.iter_mut().find(|(k, _)| **k == *name).map(|e| &mut e.1),
            Self::Large(m) => m.get_mut(name),
        };
        match slot {
            Some(s) => *s = None,
            None => self.insert(Arc::from(name), None),
        }
    }

    fn remove(&mut self, name: &str) {
        match self {
            Self::Empty => {}
            Self::Small(v) => {
                if let Some(i) = v.iter().position(|(k, _)| **k == *name) {
                    v.swap_remove(i);
                }
                if v.is_empty() {
                    *self = Self::Empty;
                }
            }
            Self::Large(m) => {
                m.remove(name);
            }
        }
    }

    /// A map left with `SMALL_MAX` entries or fewer goes back to the vector.
    fn compact(&mut self) {
        if let Self::Large(m) = self {
            if m.len() <= SMALL_MAX {
                *self = if m.is_empty() { Self::Empty } else { Self::Small(m.drain().collect()) };
            }
        }
    }

    fn iter(&self) -> OwnIter<'_> {
        match self {
            Self::Empty => OwnIter::Empty,
            Self::Small(v) => OwnIter::Small(v.iter()),
            Self::Large(m) => OwnIter::Large(m.iter()),
        }
    }

    /// Same entries, compared by key and value (`Arc` identity first, then tokens).
    fn raw_eq(&self, other: &Self) -> bool {
        self.raw_len() == other.raw_len()
            && self.iter().all(|(k, s)| other.get(k).is_some_and(|o| slot_eq(s, o)))
    }
}

fn slot_eq(a: &Slot, b: &Slot) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => same(a, b),
        _ => false,
    }
}

enum OwnIter<'a> {
    Empty,
    Small(std::slice::Iter<'a, (Arc<str>, Slot)>),
    Large(std::collections::hash_map::Iter<'a, Arc<str>, Slot>),
}

impl<'a> Iterator for OwnIter<'a> {
    type Item = (&'a Arc<str>, &'a Slot);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::Small(it) => it.next().map(|(k, s)| (k, s)),
            Self::Large(it) => it.next(),
        }
    }
}

/// Resolved custom properties (`--name` to its substituted tokens): this element's own changes
/// over an `Arc` of the map below.
#[derive(Clone, Default)]
pub struct CustomProperties {
    parent: Option<Arc<CustomProperties>>,
    own: CustomOwn,
    /// Only entries in this layer whose tokens cannot reproduce the source.
    spellings: Option<Box<Spellings>>,
    /// Parent hops below this layer (0 without a parent).
    depth: u8,
    /// Live (non-tombstoned) names, counted once each.
    len: usize,
    /// Live values holding `sibling-index()`, `sibling-count()`, `random()` or `random-item()`.
    sibling_fn_count: usize,
}

impl CustomProperties {
    pub fn new() -> Self {
        Self::default()
    }

    /// `parent` with the names of `delta` set (`Some`) or removed (`None`); a name given twice
    /// takes its last entry. Returns `parent` itself, allocating nothing, when no entry changes
    /// it (a value equal to the parent's, or the removal of an absent name).
    pub fn from_parent(parent: Arc<CustomProperties>, delta: Vec<(Arc<str>, Option<Arc<Vec<Token>>>)>) -> Arc<Self> {
        Self::from_spelled_parent(parent, delta, Spellings::new())
    }

    fn from_spelled_parent(parent: Arc<Self>, delta: Vec<(Arc<str>, Slot)>, mut text: Spellings) -> Arc<Self> {
        let unchanged = |(name, slot): &(Arc<str>, Slot)| match (slot, parent.get(name)) {
            (None, None) => true,
            (Some(v), Some(p)) => same(v, p) && parent.spelling(name) == text.get(name.as_ref()),
            _ => false,
        };
        if delta.iter().all(unchanged) {
            return parent;
        }
        let mut out = if parent.len == 0 {
            Self::default()
        } else if parent.own.raw_len() <= SMALL_MAX {
            // Merge into a copy of the parent's small layer, over the parent's parent.
            Self {
                parent: parent.parent.clone(),
                own: parent.own.clone(),
                spellings: parent.spellings.clone(),
                depth: parent.depth,
                len: parent.len,
                sibling_fn_count: parent.sibling_fn_count,
            }
        } else if parent.depth < MAX_CHAIN_DEPTH {
            Self {
                parent: Some(Arc::clone(&parent)),
                own: CustomOwn::Empty,
                spellings: None,
                depth: parent.depth + 1,
                len: parent.len,
                sibling_fn_count: parent.sibling_fn_count,
            }
        } else {
            Self::flattened(&parent)
        };
        for (name, slot) in delta {
            let spelling = text.remove(name.as_ref());
            out.set(name, slot, spelling);
        }
        out.into_shared()
    }

    /// `base` with `delta` applied, sharing `base` when the delta changes nothing. An unshared
    /// `base` (a layer built for this element) takes the delta in place instead of a new layer.
    pub(crate) fn with_delta(base: Arc<Self>, delta: Vec<(Arc<str>, Slot)>) -> Arc<Self> {
        Self::with_spellings(base, delta, Spellings::new())
    }

    pub(crate) fn with_spellings(mut base: Arc<Self>, delta: Vec<(Arc<str>, Slot)>, mut text: Spellings) -> Arc<Self> {
        if delta.is_empty() {
            return base;
        }
        if let Some(layer) = Arc::get_mut(&mut base) {
            for (name, slot) in delta {
                let spelling = text.remove(name.as_ref());
                layer.set(name, slot, spelling);
            }
            if layer.own.raw_len() == 0 {
                if let Some(below) = layer.parent.take() {
                    return below;
                }
            }
            layer.own.compact();
            return base;
        }
        Self::from_spelled_parent(base, delta, text)
    }

    /// The finished layer: the layer below itself when no own entry is left.
    fn into_shared(mut self) -> Arc<Self> {
        if self.own.raw_len() == 0 {
            if let Some(below) = self.parent {
                return below;
            }
        }
        self.own.compact();
        Arc::new(self)
    }

    /// One map holding every live entry of `parent`.
    fn flattened(parent: &Self) -> Self {
        let mut map: HashMap<Arc<str>, Slot> = HashMap::with_capacity(parent.len);
        map.extend(parent.iter().map(|(k, v)| (Arc::clone(k), Some(Arc::clone(v)))));
        let own = if map.is_empty() { CustomOwn::Empty } else { CustomOwn::Large(map) };
        let mut spellings = Spellings::new();
        let mut layer = Some(parent);
        while let Some(p) = layer {
            if let Some(text) = &p.spellings {
                for (key, value) in text.iter() {
                    if !decided_above(parent, p, key) { spellings.insert(key.clone(), value.clone()); }
                }
            }
            layer = p.parent.as_deref();
        }
        Self { parent: None, own, spellings: (!spellings.is_empty()).then(|| Box::new(spellings)),
            depth: 0, len: parent.len, sibling_fn_count: parent.sibling_fn_count }
    }

    pub(crate) fn has_spellings(&self) -> bool {
        self.spellings.is_some() || self.parent.as_ref().is_some_and(|p| p.has_spellings())
    }

    pub(crate) fn spelling(&self, name: &str) -> Option<&Spelling> {
        if self.own.get(name).is_some() { self.spellings.as_ref()?.get(name) }
        else { self.parent.as_ref()?.spelling(name) }
    }

    fn clear_spelling(&mut self, name: &str) {
        if let Some(text) = &mut self.spellings {
            text.remove(name);
            if text.is_empty() { self.spellings = None; }
        }
    }

    /// Sets (`Some`) or removes (`None`) `name` in this layer, keeping the own entries a pure
    /// difference from the layers below and the live and sibling-function counts exact.
    fn set(&mut self, name: Arc<str>, slot: Slot, spelling: Option<Spelling>) {
        self.clear_spelling(&name);
        let (was, was_sib) = match self.get(&name) {
            Some(v) => (true, self.sibling_fn_count != 0 && needs_element(v)),
            None => (false, false),
        };
        let (now, now_sib) = slot.as_ref().map_or((false, false), |v| (true, needs_element(v)));
        self.len = self.len + usize::from(now) - usize::from(was);
        self.sibling_fn_count = self.sibling_fn_count + usize::from(now_sib) - usize::from(was_sib);
        let below = self.parent.as_deref().and_then(|p| p.get(&name));
        let redundant = match (&slot, below) {
            (Some(v), Some(b)) => same(v, b) && spelling.as_ref() == self.parent.as_deref().and_then(|p| p.spelling(&name)),
            (None, None) => true,
            _ => false,
        };
        if redundant {
            self.own.remove(&name);
        } else {
            if let Some(text) = spelling {
                self.spellings.get_or_insert_with(Default::default).insert(Arc::clone(&name), text);
            }
            self.own.insert(name, slot);
        }
    }

    /// The value of `name`: the nearest layer naming it decides, a tombstone as absent.
    #[inline]
    pub fn get(&self, name: &str) -> Option<&Arc<Vec<Token>>> {
        if self.len == 0 {
            return None;
        }
        let mut layer = self;
        loop {
            if let Some(slot) = layer.own.get(name) {
                return slot.as_ref();
            }
            layer = layer.parent.as_deref()?;
        }
    }

    pub fn contains_key(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// Number of live names.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// True when a live value holds `sibling-index()`, `sibling-count()`, `random()` or
    /// `random-item()`: O(1), the count is kept as values are set.
    #[inline]
    pub fn has_sibling_fn_value(&self) -> bool {
        self.sibling_fn_count != 0
    }

    /// Sets `name` in this layer, returning its previous value (inherited or own).
    pub fn insert(&mut self, name: String, value: Arc<Vec<Token>>) -> Option<Arc<Vec<Token>>> {
        self.insert_arc(Arc::from(name), value)
    }

    /// `insert` with a shared name.
    pub(crate) fn insert_arc(&mut self, name: Arc<str>, value: Arc<Vec<Token>>) -> Option<Arc<Vec<Token>>> {
        let prev = self.get(&name).cloned();
        self.set(name, Some(value), None);
        prev
    }

    /// Removes `name`, returning its previous value; a name a layer below holds gets a
    /// tombstone. The layers below are never changed.
    pub fn remove(&mut self, name: &str) -> Option<Arc<Vec<Token>>> {
        let prev = self.get(name).cloned()?;
        self.clear_spelling(name);
        self.len -= 1;
        if self.sibling_fn_count != 0 && needs_element(&prev) {
            self.sibling_fn_count -= 1;
        }
        if self.parent.as_ref().is_some_and(|p| p.get(name).is_some()) {
            self.own.hide(name);
        } else {
            self.own.remove(name);
        }
        Some(prev)
    }

    /// Every live `(name, value)` once, in no particular order.
    pub fn iter(&self) -> Iter<'_> {
        Iter { top: self, layer: Some(self), inner: self.own.iter() }
    }

    pub fn keys(&self) -> impl Iterator<Item = &Arc<str>> + '_ {
        self.iter().map(|(k, _)| k).filter(|k| !k.starts_with(crate::mixin::PRIVATE))
    }

    pub fn values(&self) -> impl Iterator<Item = &Arc<Vec<Token>>> + '_ {
        self.iter().map(|(_, v)| v)
    }

    /// Same parents (by `Arc`, or equal in turn) and the same own entries.
    fn structural_eq(&self, other: &Self) -> bool {
        if !self.own.raw_eq(&other.own) || self.spellings != other.spellings {
            return false;
        }
        match (&self.parent, &other.parent) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || (a.len == b.len && a.structural_eq(b)),
            _ => false,
        }
    }
}

impl PartialEq for CustomProperties {
    fn eq(&self, other: &Self) -> bool {
        if std::ptr::eq(self, other) {
            return true;
        }
        if self.len != other.len {
            return false;
        }
        // Siblings over one parent with the same own entries: O(own), no walk of the parent.
        if self.structural_eq(other) {
            return true;
        }
        // A layer holds only differences from its parent, including
        // tombstones and source spellings. Over the same parent a different
        // layer therefore proves inequality without walking inherited names.
        match (&self.parent, &other.parent) {
            (None, None) => return false,
            (Some(a), Some(b)) if Arc::ptr_eq(a, b) => return false,
            _ => {}
        }
        // Equal counts, so every live entry of `self` found equal in `other` makes the sets equal.
        self.iter().all(|(k, v)| other.get(k).is_some_and(|o| same(v, o)) && self.spelling(k) == other.spelling(k))
    }
}

impl fmt::Debug for CustomProperties {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<K: Into<Arc<str>>> FromIterator<(K, Arc<Vec<Token>>)> for CustomProperties {
    fn from_iter<I: IntoIterator<Item = (K, Arc<Vec<Token>>)>>(iter: I) -> Self {
        let mut out = Self::new();
        for (k, v) in iter {
            out.insert_arc(k.into(), v);
        }
        out
    }
}

impl<'a> IntoIterator for &'a CustomProperties {
    type Item = (&'a Arc<str>, &'a Arc<Vec<Token>>);
    type IntoIter = Iter<'a>;

    fn into_iter(self) -> Iter<'a> {
        self.iter()
    }
}

/// Iterates the live entries of a [`CustomProperties`], nearest layer first, skipping names a
/// nearer layer already decided.
pub struct Iter<'a> {
    top: &'a CustomProperties,
    layer: Option<&'a CustomProperties>,
    inner: OwnIter<'a>,
}

impl<'a> Iterator for Iter<'a> {
    type Item = (&'a Arc<str>, &'a Arc<Vec<Token>>);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let layer = self.layer?;
            match self.inner.next() {
                Some((k, Some(v))) if !decided_above(self.top, layer, k) => return Some((k, v)),
                Some(_) => {}
                None => {
                    self.layer = layer.parent.as_deref();
                    self.inner = self.layer.map_or(OwnIter::Empty, |l| l.own.iter());
                }
            }
        }
    }
}

/// True when a layer from `top` down to (not including) `layer` names `k`.
fn decided_above(top: &CustomProperties, layer: &CustomProperties, k: &str) -> bool {
    let mut cur = top;
    while !std::ptr::eq(cur, layer) {
        if cur.own.get(k).is_some() {
            return true;
        }
        match cur.parent.as_deref() {
            Some(p) => cur = p,
            None => return false,
        }
    }
    false
}

#[cfg(test)]
impl CustomProperties {
    pub(crate) fn depth(&self) -> u8 {
        self.depth
    }

    pub(crate) fn parent_arc(&self) -> Option<&Arc<CustomProperties>> {
        self.parent.as_ref()
    }

    pub(crate) fn own_len(&self) -> usize {
        self.own.raw_len()
    }

    /// The sibling-function count recomputed from the live values.
    pub(crate) fn sibling_fn_recount(&self) -> usize {
        self.values().filter(|v| needs_element(v)).count()
    }

    pub(crate) fn sibling_fn_count(&self) -> usize {
        self.sibling_fn_count
    }
}
