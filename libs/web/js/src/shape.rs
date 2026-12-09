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

/// A shape past this many properties stops sharing transitions. Kept at
/// 256: a dictionary shape gets no inline caches (`vm/ic_ops.rs`), so a lower
/// limit would turn every prototype with more methods into an IC miss.
pub const DICTIONARY_LIMIT: usize = 256;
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
    Many(Box<FastHashMap<(Atom, u8), ShapeId>>),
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
                *self = Self::Many(Box::new(map));
            }
            Self::Many(map) => {
                map.insert((atom, flags), next);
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
                map.retain(|_, next| keep(*next));
                if map.is_empty() {
                    *self = Self::Empty;
                }
            }
        }
    }
}

/// A shape's properties in slot order: an exact-fit slice shared with
/// `VmTemplate` clones for a shape of the transition tree, a growable
/// copy-on-write list for a dictionary shape (edited in place).
#[derive(Clone)]
pub enum ShapeProps {
    Shared(Rc<[ShapeProp]>),
    Dict(Rc<Vec<ShapeProp>>),
}

impl std::ops::Deref for ShapeProps {
    type Target = [ShapeProp];
    #[inline]
    fn deref(&self) -> &[ShapeProp] {
        match self {
            Self::Shared(props) => props,
            Self::Dict(props) => props,
        }
    }
}

impl ShapeProps {
    fn dict_mut(&mut self) -> &mut Vec<ShapeProp> {
        if let Self::Shared(props) = self {
            *self = Self::Dict(Rc::new(props.to_vec()));
        }
        match self {
            Self::Dict(props) => Rc::make_mut(props),
            Self::Shared(_) => unreachable!(),
        }
    }

    /// Heap bytes behind this list (its `Rc` box and elements).
    fn bytes(&self) -> usize {
        match self {
            Self::Shared(props) => 2 * std::mem::size_of::<usize>() + std::mem::size_of_val(&**props),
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
    /// Built on demand once a shape past `LINEAR_LIMIT` properties has served
    /// `LOOKUPS_BEFORE_MAP` lookups; a clone starts without one.
    pub lookup: OnceCell<Box<FastHashMap<Atom, u32>>>,
    pub transitions: ShapeTransitions,
    pub is_dictionary: bool,
    /// Lazy cache for `JSON.stringify` plain-object eligibility (0=unknown, 1=plain, 2=slow).
    pub(crate) json_fast: Cell<u8>,
    /// Linear lookups served while `lookup` is unbuilt.
    lookups: Cell<u8>,
}

impl Clone for Shape {
    /// Never copies a lookup map: the clone builds its own if it needs one.
    fn clone(&self) -> Self {
        Shape {
            parent: self.parent,
            props: self.props.clone(),
            lookup: OnceCell::new(),
            transitions: self.transitions.clone(),
            is_dictionary: self.is_dictionary,
            json_fast: self.json_fast.clone(),
            lookups: Cell::new(0),
        }
    }
}

impl Shape {
    fn empty() -> Self {
        Self::with_props(ShapeProps::Shared(Rc::new([])))
    }

    fn with_props(props: ShapeProps) -> Self {
        Shape {
            parent: None,
            props,
            lookup: OnceCell::new(),
            transitions: ShapeTransitions::Empty,
            is_dictionary: false,
            json_fast: Cell::new(0),
            lookups: Cell::new(0),
        }
    }

    #[inline]
    pub fn find(&self, atom: Atom) -> Option<usize> {
        if self.props.len() > LINEAR_LIMIT {
            if let Some(map) = self.lookup.get() {
                return map.get(&atom).map(|&i| i as usize);
            }
            let pos = self.props.iter().position(|p| p.atom == atom);
            // Misses on a shape with outgoing transitions are typically object
            // construction steps (`o.k = v`); don't build lookup maps for them.
            if pos.is_some() || self.transitions.is_empty() {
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
        if let Some(map) = self.lookup.get() {
            return map.get(&atom).map(|&i| i as usize);
        }
        self.props.iter().position(|p| p.atom == atom)
    }

    #[inline]
    pub fn prop_count(&self) -> usize {
        self.props.len()
    }

    /// Appends a property to a dictionary shape, keeping a built map current.
    fn push_prop(&mut self, atom: Atom, flags: PropFlags) {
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
                std::mem::size_of::<FastHashMap<(Atom, u8), ShapeId>>() + m.capacity() * (std::mem::size_of::<((Atom, u8), ShapeId)>() + 1)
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

#[derive(Clone)]
pub struct ShapeTable {
    shapes: Vec<Option<Shape>>,
    free: Vec<u32>,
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
        ShapeTable { shapes: vec![Some(Shape::empty())], free: Vec::new() }
    }

    #[inline]
    pub fn get(&self, id: ShapeId) -> &Shape {
        self.shapes[id.0 as usize].as_ref().expect("live shape")
    }

    #[inline]
    fn get_mut(&mut self, id: ShapeId) -> &mut Shape {
        self.shapes[id.0 as usize].as_mut().expect("live shape")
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
        if let Some(i) = self.free.pop() {
            self.shapes[i as usize] = Some(shape);
            ShapeId(i)
        } else {
            self.shapes.push(Some(shape));
            ShapeId(self.shapes.len() as u32 - 1)
        }
    }

    /// The shape after adding `atom`; the new property's slot is the old
    /// property count. A dictionary shape is edited in place.
    pub fn add(&mut self, id: ShapeId, atom: Atom, flags: PropFlags) -> ShapeId {
        let shape = self.get_mut(id);
        if shape.is_dictionary {
            shape.push_prop(atom, flags);
            return id;
        }
        if let Some(next) = shape.transitions.get(atom, flags.0) {
            return next;
        }
        // Exact fit, one allocation, and no lookup map: most transition
        // shapes are only passed through.
        let added = ShapeProp { atom, flags, slot: shape.props.len() as u32 };
        let mut child = Shape::with_props(ShapeProps::Shared(shape.props.iter().copied().chain(std::iter::once(added)).collect()));
        child.parent = Some(id);
        if child.props.len() > DICTIONARY_LIMIT {
            child.parent = None;
            child.is_dictionary = true;
            return self.insert(child);
        }
        let next = self.insert(child);
        self.get_mut(id).transitions.insert(atom, flags.0, next);
        next
    }

    /// A private, editable copy of `id` (or `id` itself when it already is
    /// one).
    pub fn to_dictionary(&mut self, id: ShapeId) -> ShapeId {
        let shape = self.get(id);
        if shape.is_dictionary {
            return id;
        }
        let mut copy = Shape::with_props(ShapeProps::Dict(Rc::new(shape.props.to_vec())));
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
        for i in 1..self.shapes.len() {
            if self.shapes[i].is_some() && !is_live(i) {
                self.shapes[i] = None;
                self.free.push(i as u32);
            }
        }
        let mut live = 0;
        for shape in self.shapes.iter_mut().flatten() {
            if !shape.transitions.is_empty() {
                shape.transitions.retain(|next| is_live(next.0 as usize));
            }
            live += std::mem::size_of::<Option<Shape>>() + shape.bytes();
        }
        // The root stays; no live object, IC or transition names a dead slot.
        let mut len = self.shapes.len();
        while len > 1 && self.shapes[len - 1].is_none() {
            len -= 1;
        }
        if len < self.shapes.len() {
            self.shapes.truncate(len);
            self.free.retain(|&i| (i as usize) < len);
        }
        if self.shapes.capacity() >= 1024 && self.shapes.capacity() > len.saturating_mul(4) {
            self.shapes.shrink_to_fit();
            self.free.shrink_to_fit();
        }
        live
    }
}
