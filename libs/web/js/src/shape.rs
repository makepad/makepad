//! Hidden classes: the property layout shared by objects built the same way.

use crate::atom::Atom;
use crate::fast_hash::FastHashMap;
use crate::value::ShapeId;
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

/// A shape past this many properties stops sharing transitions.
pub const DICTIONARY_LIMIT: usize = 256;
/// Up to this many properties a lookup scans `props` instead of hashing.
const LINEAR_LIMIT: usize = 8;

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

/// Hidden class describing an object's property layout in insertion order.
/// A shared shape is immutable and its transitions form a tree, so objects
/// constructed identically share one `ShapeId`. A dictionary shape belongs to
/// exactly one object and is edited in place.
#[derive(Clone)]
pub struct Shape {
    pub parent: Option<ShapeId>,
    /// Shared via `Rc` (copy-on-write for dictionary shapes) so `VmTemplate`
    /// clones avoid hundreds of per-shape heap allocations.
    pub props: Rc<Vec<ShapeProp>>,
    /// Allocated only once `props.len()` passes `LINEAR_LIMIT`.
    pub lookup: Option<Rc<FastHashMap<Atom, u32>>>,
    pub transitions: ShapeTransitions,
    pub is_dictionary: bool,
    /// Lazy cache for `JSON.stringify` plain-object eligibility (0=unknown, 1=plain, 2=slow).
    pub(crate) json_fast: std::cell::Cell<u8>,
}

impl Shape {
    fn empty() -> Self {
        Shape {
            parent: None,
            props: Rc::new(Vec::new()),
            lookup: None,
            transitions: ShapeTransitions::Empty,
            is_dictionary: false,
            json_fast: std::cell::Cell::new(0),
        }
    }

    #[inline]
    pub fn find(&self, atom: Atom) -> Option<usize> {
        if let Some(map) = self.lookup.as_deref() {
            map.get(&atom).map(|&i| i as usize)
        } else {
            self.props.iter().position(|p| p.atom == atom)
        }
    }

    #[inline]
    pub fn prop_count(&self) -> usize {
        self.props.len()
    }

    fn rebuild_lookup(&mut self) {
        if self.props.len() > LINEAR_LIMIT {
            let mut map = FastHashMap::default();
            map.reserve(self.props.len());
            for (i, p) in self.props.iter().enumerate() {
                map.insert(p.atom, i as u32);
            }
            self.lookup = Some(Rc::new(map));
        } else {
            self.lookup = None;
        }
    }

    fn push_prop(&mut self, atom: Atom, flags: PropFlags) {
        let props = Rc::make_mut(&mut self.props);
        let i = props.len();
        props.push(ShapeProp { atom, flags, slot: i as u32 });
        if let Some(map_rc) = self.lookup.as_mut() {
            Rc::make_mut(map_rc).insert(atom, i as u32);
        } else if self.props.len() > LINEAR_LIMIT {
            self.rebuild_lookup();
        }
    }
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
        let mut child = Shape::empty();
        child.parent = Some(id);
        let mut child_props = (*shape.props).clone();
        let next_slot = child_props.len();
        child_props.push(ShapeProp { atom, flags, slot: next_slot as u32 });
        child.props = Rc::new(child_props);
        if let Some(map) = &shape.lookup {
            let mut child_map = (**map).clone();
            child_map.insert(atom, next_slot as u32);
            child.lookup = Some(Rc::new(child_map));
        } else if child.props.len() > LINEAR_LIMIT {
            child.rebuild_lookup();
        }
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
        let mut copy = Shape::empty();
        copy.props = Rc::new((*shape.props).clone());
        copy.lookup = shape.lookup.as_ref().map(|m| Rc::new((**m).clone()));
        copy.is_dictionary = true;
        copy.json_fast.set(2);
        self.insert(copy)
    }

    /// Removes property `index` of a dictionary shape; later properties move
    /// down one slot, as the caller's slot storage does.
    pub fn dict_remove(&mut self, id: ShapeId, index: usize) {
        let shape = self.get_mut(id);
        debug_assert!(shape.is_dictionary);
        let props = Rc::make_mut(&mut shape.props);
        props.remove(index);
        for (i, p) in props.iter_mut().enumerate().skip(index) {
            p.slot = i as u32;
        }
        shape.rebuild_lookup();
    }

    pub fn dict_set_flags(&mut self, id: ShapeId, index: usize, flags: PropFlags) {
        let shape = self.get_mut(id);
        debug_assert!(shape.is_dictionary);
        Rc::make_mut(&mut shape.props)[index].flags = flags;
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

    /// Frees every shape `is_live` rejects and drops the transitions that led
    /// to one.
    pub(crate) fn sweep(&mut self, is_live: &dyn Fn(usize) -> bool) {
        for i in 1..self.shapes.len() {
            if self.shapes[i].is_some() && !is_live(i) {
                self.shapes[i] = None;
                self.free.push(i as u32);
            }
        }
        for i in 0..self.shapes.len() {
            if let Some(shape) = self.shapes[i].as_mut() {
                if !shape.transitions.is_empty() {
                    shape.transitions.retain(|next| is_live(next.0 as usize));
                }
            }
        }
    }
}
