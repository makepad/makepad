//! Hidden classes: the property layout shared by objects built the same way.

use crate::atom::Atom;
use crate::value::ShapeId;
use std::collections::HashMap;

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
    /// Index into the object's `slots`; always the property's position in
    /// `props`.
    pub slot: u32,
}

/// A shape past this many properties stops sharing transitions.
pub const DICTIONARY_LIMIT: usize = 256;
/// Up to this many properties a lookup scans `props` instead of hashing.
const LINEAR_LIMIT: usize = 8;

/// Hidden class describing an object's property layout in insertion order.
/// A shared shape is immutable and its transitions form a tree, so objects
/// constructed identically share one `ShapeId`. A dictionary shape belongs to
/// exactly one object and is edited in place.
pub struct Shape {
    pub parent: Option<ShapeId>,
    pub props: Vec<ShapeProp>,
    /// Filled once `props.len()` passes the linear-scan limit.
    pub lookup: HashMap<Atom, usize>,
    pub transitions: HashMap<(Atom, u8), ShapeId>,
    pub is_dictionary: bool,
}

impl Shape {
    fn empty() -> Self {
        Shape {
            parent: None,
            props: Vec::new(),
            lookup: HashMap::new(),
            transitions: HashMap::new(),
            is_dictionary: false,
        }
    }

    #[inline]
    pub fn find(&self, atom: Atom) -> Option<usize> {
        if self.props.len() <= LINEAR_LIMIT {
            self.props.iter().position(|p| p.atom == atom)
        } else {
            self.lookup.get(&atom).copied()
        }
    }

    fn rebuild_lookup(&mut self) {
        self.lookup.clear();
        if self.props.len() > LINEAR_LIMIT {
            for (i, p) in self.props.iter().enumerate() {
                self.lookup.insert(p.atom, i);
            }
        }
    }

    fn push_prop(&mut self, atom: Atom, flags: PropFlags) {
        let i = self.props.len();
        self.props.push(ShapeProp { atom, flags, slot: i as u32 });
        if self.props.len() == LINEAR_LIMIT + 1 {
            self.rebuild_lookup();
        } else if self.props.len() > LINEAR_LIMIT {
            self.lookup.insert(atom, i);
        }
    }
}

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
        if let Some(&next) = shape.transitions.get(&(atom, flags.0)) {
            return next;
        }
        let mut child = Shape::empty();
        child.parent = Some(id);
        child.props = shape.props.clone();
        child.rebuild_lookup();
        child.push_prop(atom, flags);
        if child.props.len() > DICTIONARY_LIMIT {
            child.parent = None;
            child.is_dictionary = true;
            return self.insert(child);
        }
        let next = self.insert(child);
        self.get_mut(id).transitions.insert((atom, flags.0), next);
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
        copy.props = shape.props.clone();
        copy.rebuild_lookup();
        copy.is_dictionary = true;
        self.insert(copy)
    }

    /// Removes property `index` of a dictionary shape; later properties move
    /// down one slot, as the caller's `slots` vector does.
    pub fn dict_remove(&mut self, id: ShapeId, index: usize) {
        let shape = self.get_mut(id);
        debug_assert!(shape.is_dictionary);
        shape.props.remove(index);
        for (i, p) in shape.props.iter_mut().enumerate().skip(index) {
            p.slot = i as u32;
        }
        shape.rebuild_lookup();
    }

    pub fn dict_set_flags(&mut self, id: ShapeId, index: usize, flags: PropFlags) {
        let shape = self.get_mut(id);
        debug_assert!(shape.is_dictionary);
        shape.props[index].flags = flags;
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
            if !is_live(i) { continue; }
            let Some(shape) = slot else { continue };
            if shape.parent.is_some_and(|p| is_live(p.0 as usize)) {
                if let Some(last) = shape.props.last() { mark_atom(last.atom); }
            } else {
                for p in &shape.props { mark_atom(p.atom); }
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
                    shape.transitions.retain(|_, next| is_live(next.0 as usize));
                }
            }
        }
    }
}
