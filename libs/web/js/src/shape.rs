//! Hidden classes: the property layout shared by objects built the same way.

use crate::atom::Atom;
use crate::fast_hash::FastHashMap;
use crate::value::ShapeId;
use std::cell::{Cell, OnceCell};
use std::rc::Rc;

/// Property descriptor attributes (ECMA-262 §6.1.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PropFlags(pub u8);

impl PropFlags {
    pub const WRITABLE: u8 = 1 << 0;
    pub const ENUMERABLE: u8 = 1 << 1;
    pub const CONFIGURABLE: u8 = 1 << 2;
    /// The slot holds an accessor pair instead of a value.
    pub const ACCESSOR: u8 = 1 << 3;
    /// Host initializer that replaces itself with a data property on first
    /// access. Descriptor queries must see the initialized property.
    pub const LAZY_DATA: u8 = 1 << 4;
    pub const DEFAULT: Self = Self(Self::WRITABLE | Self::ENUMERABLE | Self::CONFIGURABLE);
    /// Writable and configurable, not enumerable: built-in methods.
    pub const HIDDEN: Self = Self(Self::WRITABLE | Self::CONFIGURABLE);
    pub const NONE: Self = Self(0);

    #[inline]
    pub const fn writable(self) -> bool {
        self.0 & Self::WRITABLE != 0
    }
    #[inline]
    pub const fn enumerable(self) -> bool {
        self.0 & Self::ENUMERABLE != 0
    }
    #[inline]
    pub const fn configurable(self) -> bool {
        self.0 & Self::CONFIGURABLE != 0
    }
    #[inline]
    pub const fn accessor(self) -> bool {
        self.0 & Self::ACCESSOR != 0
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ShapeProp {
    pub atom: Atom,
    pub flags: PropFlags,
    /// Index into the object's slots; always the property's position in `props`.
    pub slot: u32,
}

/// A shape past this many properties stops sharing transitions. Dictionary
/// reads recheck their slot descriptors and writes skip transition caches.
pub const DICTIONARY_LIMIT: usize = 256;
const PREFIX_GROUP: u16 = 16;
/// Up to this many properties a lookup scans `props` instead of hashing.
const LINEAR_LIMIT: usize = 12;
/// Linear lookups a larger shape serves before it builds its hash map. A
/// shape an object only passes through while it gains properties (the
/// define path's one miss each) never builds one.
const LOOKUPS_BEFORE_MAP: u8 = 8;

/// Compact transition edge storage: avoids allocating a `HashMap` for the 95%+
/// of shapes with 0, 1, or 2 outgoing edges.
#[derive(Clone)]
pub enum ShapeTransitions {
    Empty,
    One(Atom, u8, ShapeId),
    Two([(Atom, u8, ShapeId); 2]),
    Many(Rc<FastHashMap<(Atom, u8), ShapeId>>),
}

impl ShapeTransitions {
    #[inline]
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    #[inline]
    pub fn get(&self, atom: Atom, flags: u8) -> Option<ShapeId> {
        match self {
            Self::Empty => None,
            Self::One(a, f, id) => (*a == atom && *f == flags).then_some(*id),
            Self::Two([(a0, f0, id0), (a1, f1, id1)]) => {
                if *a0 == atom && *f0 == flags {
                    Some(*id0)
                } else if *a1 == atom && *f1 == flags {
                    Some(*id1)
                } else {
                    None
                }
            }
            Self::Many(map) => map.get(&(atom, flags)).copied(),
        }
    }

    pub fn insert(&mut self, atom: Atom, flags: u8, next: ShapeId) {
        match self {
            Self::Empty => *self = Self::One(atom, flags, next),
            Self::One(a0, f0, id0) => {
                if *a0 == atom && *f0 == flags {
                    *id0 = next;
                } else {
                    *self = Self::Two([(*a0, *f0, *id0), (atom, flags, next)]);
                }
            }
            Self::Two(entries) => {
                for e in entries.iter_mut() {
                    if e.0 == atom && e.1 == flags {
                        e.2 = next;
                        return;
                    }
                }
                let mut map = FastHashMap::default();
                map.reserve(4);
                map.insert((entries[0].0, entries[0].1), entries[0].2);
                map.insert((entries[1].0, entries[1].1), entries[1].2);
                map.insert((atom, flags), next);
                *self = Self::Many(Rc::new(map));
            }
            Self::Many(map) => {
                Rc::make_mut(map).insert((atom, flags), next);
            }
        }
    }

    pub fn retain(&mut self, mut keep: impl FnMut(ShapeId) -> bool) {
        match self {
            Self::Empty => {}
            Self::One(_, _, next) => {
                if !keep(*next) {
                    *self = Self::Empty;
                }
            }
            Self::Two([a, b]) => match (keep(a.2), keep(b.2)) {
                (true, true) => {}
                (true, false) => *self = Self::One(a.0, a.1, a.2),
                (false, true) => *self = Self::One(b.0, b.1, b.2),
                (false, false) => *self = Self::Empty,
            },
            Self::Many(map) => {
                Rc::make_mut(map).retain(|_, next| keep(*next));
                if map.is_empty() {
                    *self = Self::Empty;
                }
            }
        }
    }
}

/// An immutable window in slot order. All live children keep their
/// ancestors live, so only the shortest window pays for the shared slice.
#[derive(Clone)]
pub struct SharedProps {
    list: Rc<[ShapeProp]>,
    len: u16,
    charged: bool,
}

/// Transition shapes and snapshots share immutable prefixes. Dictionaries
/// keep private, growable copy-on-write lists.
#[derive(Clone)]
pub enum ShapeProps {
    Shared(SharedProps),
    Dict(Rc<Vec<ShapeProp>>),
}

impl std::ops::Deref for ShapeProps {
    type Target = [ShapeProp];
    #[inline]
    fn deref(&self) -> &[ShapeProp] {
        match self {
            Self::Shared(props) => &props.list[..props.len as usize],
            Self::Dict(props) => props,
        }
    }
}

impl ShapeProps {
    fn shared(list: Rc<[ShapeProp]>) -> Self {
        debug_assert!(list.len() <= DICTIONARY_LIMIT + 1);
        Self::Shared(SharedProps { len: list.len() as u16, list, charged: true })
    }

    fn dict_mut(&mut self) -> &mut Vec<ShapeProp> {
        if matches!(self, Self::Shared(_)) {
            *self = Self::Dict(Rc::new(self.to_vec()));
        }
        match self {
            Self::Dict(props) => Rc::make_mut(props),
            Self::Shared(_) => unreachable!(),
        }
    }

    /// Heap bytes behind this list (its `Rc` box and elements).
    fn bytes(&self) -> usize {
        match self {
            Self::Shared(props) if props.charged => 2 * std::mem::size_of::<usize>() + std::mem::size_of_val(&*props.list),
            Self::Shared(_) => 0,
            Self::Dict(props) => {
                2 * std::mem::size_of::<usize>() + std::mem::size_of::<Vec<ShapeProp>>() + props.capacity() * std::mem::size_of::<ShapeProp>()
            }
        }
    }
}

/// Hidden class describing an object's property layout in insertion order.
/// A shared shape is immutable and its transitions form a tree, so objects
/// constructed identically share one `ShapeId`. A dictionary shape belongs to
/// exactly one object and is edited in place.
pub struct Shape {
    pub parent: Option<ShapeId>,
    pub props: ShapeProps,
    /// Rejects missing keys without touching the property list. A set bit
    /// still needs an exact lookup (colliding atoms and deleted keys).
    key_bits: u32,
    /// Built on demand once a shape past `LINEAR_LIMIT` properties has served
    /// `LOOKUPS_BEFORE_MAP` lookups; a clone starts without one.
    pub lookup: OnceCell<Box<FastHashMap<Atom, u32>>>,
    pub transitions: ShapeTransitions,
    pub is_dictionary: bool,
    /// Lazy cache for `JSON.stringify` plain-object eligibility (0=unknown, 1=plain, 2=slow).
    json_fast: Cell<u8>,
    /// Linear lookups served while `lookup` is unbuilt.
    lookups: Cell<u8>,
    /// The pristine snapshot is shared. Reads must leave both caches alone.
    frozen: bool,
}

impl Clone for Shape {
    /// Never copies a lookup map: the clone builds its own if it needs one.
    fn clone(&self) -> Self {
        Shape {
            parent: self.parent,
            props: self.props.clone(),
            key_bits: self.key_bits,
            lookup: OnceCell::new(),
            transitions: self.transitions.clone(),
            is_dictionary: self.is_dictionary,
            json_fast: self.json_fast.clone(),
            lookups: Cell::new(0),
            frozen: false,
        }
    }
}

impl Shape {
    fn empty() -> Self {
        Self::with_props(ShapeProps::shared(Rc::new([])), 0)
    }

    fn with_props(props: ShapeProps, key_bits: u32) -> Self {
        Shape {
            parent: None,
            props,
            key_bits,
            lookup: OnceCell::new(),
            transitions: ShapeTransitions::Empty,
            is_dictionary: false,
            json_fast: Cell::new(0),
            lookups: Cell::new(0),
            frozen: false,
        }
    }

    pub(crate) fn json_fast(&self) -> u8 {
        self.json_fast.get()
    }

    pub(crate) fn cache_json_fast(&self, tag: u8) {
        if !self.frozen { self.json_fast.set(tag); }
    }

    #[inline]
    pub fn find(&self, atom: Atom) -> Option<usize> {
        if self.key_bits & 1u32.wrapping_shl(atom.0) == 0 { return None; }
        // Array-like objects often create their indexed properties in order.
        if let Some(i) = atom.as_index() {
            if self.props.get(i as usize).is_some_and(|p| p.atom == atom) { return Some(i as usize); }
        }
        if self.props.len() > LINEAR_LIMIT {
            if let Some(map) = self.lookup.get() {
                return map.get(&atom).map(|&i| i as usize);
            }
            let pos = self.props.iter().position(|p| p.atom == atom);
            // Misses on a shape with outgoing transitions are typically object
            // construction steps (`o.k = v`); don't build lookup maps for them.
            if !self.frozen && (pos.is_some() || self.transitions.is_empty()) {
                let n = self.lookups.get();
                if n >= LOOKUPS_BEFORE_MAP {
                    let _ = self.lookup.get_or_init(|| build_lookup(&self.props));
                } else {
                    self.lookups.set(n + 1);
                }
            }
            return pos;
        }
        self.props.iter().position(|p| p.atom == atom)
    }

    /// Looks up `atom` using any already-built map without promoting a
    /// transition shape to build one (used by property-addition misses).
    #[inline]
    pub fn find_existing(&self, atom: Atom) -> Option<usize> {
        if self.key_bits & 1u32.wrapping_shl(atom.0) == 0 { return None; }
        if let Some(map) = self.lookup.get() {
            return map.get(&atom).map(|&i| i as usize);
        }
        self.props.iter().position(|p| p.atom == atom)
    }

    #[inline]
    pub fn prop_count(&self) -> usize {
        self.props.len()
    }

    /// Whether adding a property will leave the shared shape tree.
    pub(crate) fn becomes_dictionary(&self) -> bool {
        !self.is_dictionary && self.props.len() >= DICTIONARY_LIMIT
    }

    /// Appends a property to a dictionary shape, keeping a built map current.
    fn push_prop(&mut self, atom: Atom, flags: PropFlags) {
        self.key_bits |= 1u32.wrapping_shl(atom.0);
        let props = self.props.dict_mut();
        let i = props.len();
        props.push(ShapeProp { atom, flags, slot: i as u32 });
        if let Some(map) = self.lookup.get_mut() {
            map.insert(atom, i as u32);
        }
    }

    /// Bytes this shape holds beyond its table slot.
    fn bytes(&self) -> usize {
        let entry = std::mem::size_of::<(Atom, u32)>() + 1;
        let map = self.lookup.get().map_or(0, |m| std::mem::size_of::<FastHashMap<Atom, u32>>() + m.capacity() * entry);
        let edges = match &self.transitions {
            ShapeTransitions::Many(m) => {
                2 * std::mem::size_of::<usize>() + std::mem::size_of::<FastHashMap<(Atom, u8), ShapeId>>() + m.capacity() * (std::mem::size_of::<((Atom, u8), ShapeId)>() + 1)
            }
            _ => 0,
        };
        self.props.bytes() + map + edges
    }
}

#[cold]
#[inline(never)]
fn build_lookup(props: &[ShapeProp]) -> Box<FastHashMap<Atom, u32>> {
    let mut map = FastHashMap::default();
    map.reserve(props.len());
    for (i, p) in props.iter().enumerate() {
        map.insert(p.atom, i as u32);
    }
    Box::new(map)
}

pub struct ShapeTable {
    shapes: Rc<Vec<Option<Shape>>>,
    free: Vec<u32>,
}

impl Clone for ShapeTable {
    fn clone(&self) -> Self {
        Self { shapes: Rc::new((*self.shapes).clone()), free: self.free.clone() }
    }
}

impl Default for ShapeTable {
    fn default() -> Self {
        Self::new()
    }
}

impl ShapeTable {
    /// The empty shape every object starts from.
    pub const ROOT: ShapeId = ShapeId(0);

    pub fn new() -> Self {
        ShapeTable { shapes: Rc::new(vec![Some(Shape::empty())]), free: Vec::new() }
    }

    /// The snapshot owns one frozen copy. Instances share it until a change
    /// detaches the table, at which point Shape::clone enables local caches.
    pub(crate) fn snapshot(&self) -> Self {
        let mut copy = self.clone();
        for shape in Rc::make_mut(&mut copy.shapes).iter_mut().flatten() {
            shape.frozen = true;
        }
        copy
    }

    pub(crate) fn instantiate(&self) -> Self {
        debug_assert!(self.shapes.iter().flatten().all(|s| s.frozen));
        Self { shapes: self.shapes.clone(), free: self.free.clone() }
    }

    #[inline]
    pub fn get(&self, id: ShapeId) -> &Shape {
        self.shapes[id.0 as usize].as_ref().expect("live shape")
    }

    #[inline]
    fn get_mut(&mut self, id: ShapeId) -> &mut Shape {
        Rc::make_mut(&mut self.shapes)[id.0 as usize].as_mut().expect("live shape")
    }

    #[inline]
    pub fn is_dictionary(&self, id: ShapeId) -> bool {
        self.get(id).is_dictionary
    }

    #[inline]
    pub fn prop_count(&self, id: ShapeId) -> usize {
        self.get(id).props.len()
    }

    fn insert(&mut self, shape: Shape) -> ShapeId {
        let shapes = Rc::make_mut(&mut self.shapes);
        if let Some(i) = self.free.pop() {
            shapes[i as usize] = Some(shape);
            ShapeId(i)
        } else {
            shapes.push(Some(shape));
            ShapeId(shapes.len() as u32 - 1)
        }
    }

    /// The shape after adding `atom`; the new property's slot is the old
    /// property count. A dictionary shape is edited in place.
    pub fn add(&mut self, id: ShapeId, atom: Atom, flags: PropFlags) -> ShapeId {
        let shape = self.get(id);
        if shape.is_dictionary {
            self.get_mut(id).push_prop(atom, flags);
            return id;
        }
        if let Some(next) = shape.transitions.get(atom, flags.0) {
            return next;
        }
        // Exact fit, one allocation, and no lookup map: most transition
        // shapes are only passed through.
        let added = ShapeProp { atom, flags, slot: shape.props.len() as u32 };
        let props = ShapeProps::shared(shape.props.iter().copied().chain(std::iter::once(added)).collect());
        let mut child = Shape::with_props(props, shape.key_bits | 1u32.wrapping_shl(atom.0));
        child.parent = Some(id);
        if shape.becomes_dictionary() {
            child.parent = None;
            child.is_dictionary = true;
            return self.insert(child);
        }
        // Pack a completed run once. Short layouts need no extra work.
        if child.props.len() % PREFIX_GROUP as usize == 0 {
            self.share_prefixes(&mut child);
        }
        let next = self.insert(child);
        self.get_mut(id).transitions.insert(atom, flags.0, next);
        next
    }

    fn share_prefixes(&mut self, child: &mut Shape) {
        let ShapeProps::Shared(longest) = &mut child.props else { return };
        let mut cur = child.parent;
        let mut owner = None;
        while let Some(id) = cur {
            let shape = self.get_mut(id);
            let ShapeProps::Shared(shorter) = &mut shape.props else { break };
            // Stop at a prior run or a prefix shared with a sibling.
            if shorter.len % PREFIX_GROUP == 0 || shorter.list.len() != shorter.len as usize { break; }
            shorter.list = longest.list.clone();
            shorter.charged = false;
            owner = Some(id);
            cur = shape.parent;
        }
        if let Some(id) = owner {
            longest.charged = false;
            let ShapeProps::Shared(shortest) = &mut self.get_mut(id).props else { unreachable!() };
            shortest.charged = true;
        }
    }

    /// A private, editable copy of `id` (or `id` itself when it already is
    /// one).
    pub fn to_dictionary(&mut self, id: ShapeId) -> ShapeId {
        let shape = self.get(id);
        if shape.is_dictionary {
            return id;
        }
        let mut copy = Shape::with_props(ShapeProps::Dict(Rc::new(shape.props.to_vec())), shape.key_bits);
        copy.is_dictionary = true;
        copy.json_fast.set(2);
        self.insert(copy)
    }

    /// Removes property `index` of a dictionary shape; later properties move
    /// down one slot, as the caller's slot storage does.
    pub fn dict_remove(&mut self, id: ShapeId, index: usize) {
        let shape = self.get_mut(id);
        debug_assert!(shape.is_dictionary);
        let props = shape.props.dict_mut();
        props.remove(index);
        for (i, p) in props.iter_mut().enumerate().skip(index) {
            p.slot = i as u32;
        }
        shape.lookup = OnceCell::new();
        shape.lookups.set(0);
    }

    pub fn dict_set_flags(&mut self, id: ShapeId, index: usize, flags: PropFlags) {
        let shape = self.get_mut(id);
        debug_assert!(shape.is_dictionary);
        // Flags never move a property, so a built map stays valid.
        shape.props.dict_mut()[index].flags = flags;
    }

    /// Fast prediction for `JSON.parse`: if `id` has a single/pair outgoing
    /// `PropFlags::DEFAULT` transition whose key matches `key_str`, returns
    /// `(atom, next_shape)` without hashing or shape search.
    #[inline]
    pub(crate) fn match_default_transition(&self, id: ShapeId, key_str: &str, atoms: &crate::atom::AtomTable) -> Option<(Atom, ShapeId)> {
        let shape = self.get(id);
        if shape.is_dictionary {
            return None;
        }
        let def = PropFlags::DEFAULT.0;
        match &shape.transitions {
            ShapeTransitions::One(a, f, next) if *f == def && atoms.as_str(*a) == Some(key_str) => Some((*a, *next)),
            ShapeTransitions::Two([(a0, f0, n0), (a1, f1, n1)]) => {
                if *f0 == def && atoms.as_str(*a0) == Some(key_str) {
                    Some((*a0, *n0))
                } else if *f1 == def && atoms.as_str(*a1) == Some(key_str) {
                    Some((*a1, *n1))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    pub fn live_count(&self) -> usize {
        self.shapes.len() - self.free.len()
    }

    pub(crate) fn slot_count(&self) -> usize {
        self.shapes.len()
    }

    pub(crate) fn parent_of(&self, id: ShapeId) -> Option<ShapeId> {
        self.shapes[id.0 as usize].as_ref().and_then(|s| s.parent)
    }

    /// Marks the parent chain of every shape currently marked in `marks`
    /// (such as shapes rooted directly via `GcTracer::mark_shape`) so sweep
    /// never frees or recycles an ancestor ID still referenced by a live child.
    pub(crate) fn mark_ancestors(&self, marks: &mut crate::gc::BitSet) {
        let len = self.shapes.len();
        for w in 0..marks.words.len() {
            let mut word = marks.words[w];
            while word != 0 {
                let bit = word.trailing_zeros() as usize;
                word &= word - 1;
                let idx = w * 64 + bit;
                if idx >= len {
                    break;
                }
                let mut cur = self.parent_of(ShapeId(idx as u32));
                while let Some(p) = cur {
                    if !marks.set(p.0 as usize) {
                        break;
                    }
                    cur = self.parent_of(p);
                }
            }
        }
    }

    /// `mark_ancestors` for the marked shapes `seen` lacks, which it then has;
    /// calls `key` with every property key they hold. O(shapes / 64 + the new
    /// shapes and their keys).
    pub(crate) fn mark_new_keys(&self, marks: &mut crate::gc::BitSet, seen: &mut crate::gc::BitSet, mut key: impl FnMut(Atom)) {
        for w in 0..marks.words.len() {
            let mut word = marks.words[w] & !seen.words[w];
            while word != 0 {
                let mut cur = Some(ShapeId((w * 64) as u32 + word.trailing_zeros()));
                word &= word - 1;
                while let Some(id) = cur.filter(|id| seen.set(id.0 as usize)) {
                    marks.set(id.0 as usize);
                    cur = self.parent_of(id);
                    let Some(shape) = self.shapes.get(id.0 as usize).and_then(Option::as_ref) else { break };
                    // A child adds one key to its parent's.
                    let inherited = if cur.is_some() { shape.props.len().saturating_sub(1) } else { 0 };
                    shape.props[inherited..].iter().for_each(|p| key(p.atom));
                }
            }
        }
    }

    /// Heap bytes held by all live shapes (slots, property slices, edges, lookup maps).
    pub(crate) fn live_bytes(&self) -> usize {
        self.shapes
            .iter()
            .flatten()
            .map(|s| std::mem::size_of::<Option<Shape>>() + s.bytes())
            .sum()
    }

    pub(crate) fn for_each_live_atom(&self, is_live: impl Fn(usize) -> bool, mut mark_atom: impl FnMut(Atom)) {
        for (i, slot) in self.shapes.iter().enumerate() {
            if !is_live(i) {
                continue;
            }
            let Some(shape) = slot else { continue };
            if shape.parent.is_some_and(|p| is_live(p.0 as usize)) {
                if let Some(last) = shape.props.last() {
                    mark_atom(last.atom);
                }
            } else {
                for p in shape.props.iter() {
                    mark_atom(p.atom);
                }
            }
        }
    }

    /// Frees every shape `is_live` rejects, drops the transitions that led
    /// to one, pops trailing free slots and returns spare capacity once the
    /// table is mostly empty. Returns the bytes the live shapes hold, slots
    /// and lookup maps included.
    pub(crate) fn sweep(&mut self, is_live: &dyn Fn(usize) -> bool) -> usize {
        let shapes = Rc::make_mut(&mut self.shapes);
        for i in 1..shapes.len() {
            if shapes[i].is_some() && !is_live(i) {
                shapes[i] = None;
                self.free.push(i as u32);
            }
        }
        let mut live = 0;
        for shape in shapes.iter_mut().flatten() {
            if !shape.transitions.is_empty() {
                shape.transitions.retain(|next| is_live(next.0 as usize));
            }
            live += std::mem::size_of::<Option<Shape>>() + shape.bytes();
        }
        // The root stays; no live object, IC or transition names a dead slot.
        let mut len = shapes.len();
        while len > 1 && shapes[len - 1].is_none() {
            len -= 1;
        }
        if len < shapes.len() {
            shapes.truncate(len);
            self.free.retain(|&i| (i as usize) < len);
        }
        if shapes.capacity() >= 1024 && shapes.capacity() > len.saturating_mul(4) {
            shapes.shrink_to_fit();
            self.free.shrink_to_fit();
        }
        live
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_keys_skip_shape_lookup_but_collisions_still_check_slots() {
        let mut table = ShapeTable::new();
        let mut id = ShapeTable::ROOT;
        for i in 1..=16 { id = table.add(id, Atom(i), PropFlags::DEFAULT); }
        for _ in 0..16 { assert_eq!(table.get(id).find(Atom(31)), None); }
        assert_eq!(table.get(id).lookups.get(), 0);
        assert_eq!(table.get(id).find_existing(Atom(33)), None);
        let dict = table.to_dictionary(id);
        table.add(dict, Atom(33), PropFlags::DEFAULT);
        table.add(dict, Atom(31), PropFlags::DEFAULT);
        table.dict_remove(dict, 0);
        assert_eq!(table.get(dict).find(Atom(1)), None);
        assert_eq!(table.get(dict).find(Atom(33)), Some(15));
        assert_eq!(table.get(dict).find_existing(Atom(31)), Some(16));
    }

    #[test]
    fn snapshot_keeps_shape_caches_local_to_each_runtime() {
        let mut table = ShapeTable::new();
        let mut id = ShapeTable::ROOT;
        for i in 1..=32 { id = table.add(id, Atom(i), PropFlags::DEFAULT); }
        let template = table.snapshot();
        let mut a = template.instantiate();
        let b = template.instantiate();
        assert!(Rc::ptr_eq(&a.shapes, &b.shapes));
        for _ in 0..16 { assert_eq!(a.get(id).find(Atom(3)), Some(2)); }
        a.get(id).cache_json_fast(1);
        assert!(b.get(id).lookup.get().is_none());
        assert_eq!(b.get(id).json_fast(), 0);
        let child = a.add(id, Atom(33), PropFlags::DEFAULT);
        assert_ne!(a.slot_count(), b.slot_count());
        assert_eq!(a.get(child).find(Atom(33)), Some(32));
        assert!(b.get(id).transitions.is_empty());
        for _ in 0..16 { assert_eq!(a.get(id).find(Atom(3)), Some(2)); }
        a.get(id).cache_json_fast(1);
        assert!(a.get(id).lookup.get().is_some());
        assert_eq!(b.get(id).json_fast(), 0);
        assert!(b.get(id).lookup.get().is_none());
    }

    #[test]
    fn shared_prefixes_keep_their_own_keys_after_branching_and_sweep() {
        let mut table = ShapeTable::new();
        let mut ids = vec![ShapeTable::ROOT];
        for i in 1..=256 {
            let id = table.add(*ids.last().unwrap(), Atom(i), PropFlags::DEFAULT);
            ids.push(id);
        }
        let bytes = |t: &ShapeTable| t.shapes.iter().flatten().map(|s| s.props.bytes()).sum::<usize>();
        let slices = (16..=256).step_by(16).sum::<usize>() * std::mem::size_of::<ShapeProp>();
        assert_eq!(bytes(&table), slices + 17 * 2 * std::mem::size_of::<usize>());
        let clone = table.clone();
        let mut branch = ids[201];
        for i in 202..=208 {
            branch = table.add(branch, Atom(i + 1000), PropFlags::HIDDEN);
        }
        assert_eq!(table.get(ids[201]).props.len(), 201);
        assert!(table.get(ids[201]).find(Atom(202)).is_none());
        let surviving = table.sweep(&|i| i <= 201 || i > 256);
        assert_eq!(surviving, table.live_bytes());
        assert_eq!(table.get(branch).find(Atom(1205)), Some(204));
        assert_eq!(clone.get(ids[208]).find(Atom(205)), Some(204));
        let dict = table.to_dictionary(ids[201]);
        table.dict_remove(dict, 1);
        assert_eq!(table.get(branch).props[1].atom, Atom(2));
        assert_eq!(table.get(dict).props[1].atom, Atom(3));
    }
}
