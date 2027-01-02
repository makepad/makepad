//! Hot per-slot arrays beside the node arena (structure of arrays): each
//! slot's interned tag atom and its dirty bits, read without touching the
//! cold `Node`. Also the arena's shrinking after bulk frees.
//!
//! A slot's 16 dirty bits hold two independent sets: the low byte is the
//! restyle bits of [`node_dirty`], the high byte the change journal's
//! traversal bits of [`node_journal`]. Each set has its own writers and its
//! own clearing, so neither pass can erase the other's marks.
//!
//! Invariant: `tag_atoms.len() == dirty_bits.len() == nodes.len()`; slot 0
//! and every free slot hold `AtomId::NONE` and no dirty bits.

#![forbid(unsafe_code)]

use std::hash::{BuildHasherDefault, Hasher};

use crate::atom::{AtomId, DomAtomTable};
use crate::node::{Node, NodeData, NodeId};
use crate::tree::Dom;

/// Per-node restyle dirty bits ([`Dom::dirty_bits`]), Stylo's model: a node
/// with any bit set has [`DIRTY_DESCENDANTS`] on every shadow-including
/// ancestor, so a traversal from the document skips clean subtrees.
pub mod node_dirty {
    /// The node itself needs a restyle: one of its attributes or states
    /// changed, it was inserted, or (for a parent) its child list changed.
    pub const DIRTY_SELF: u8 = 1 << 0;
    /// A node below it (through shadow roots to their hosts) is dirty.
    pub const DIRTY_DESCENDANTS: u8 = 1 << 1;
    /// An attribute changed (or the form control state).
    pub const DIRTY_ATTR: u8 = 1 << 2;
    /// The node's character data changed; on an element, the data of one of
    /// its text children.
    pub const DIRTY_TEXT: u8 = 1 << 3;
    /// A dynamic pseudo-class state changed (`PseudoState`, `:defined`).
    pub const DIRTY_PSEUDO: u8 = 1 << 4;
}

/// The change journal's traversal bits ([`Dom::journal_bits`]), in the high
/// byte of a slot's dirty bits. A node with a change in its document's open
/// journal epoch has [`node_journal::OPEN_SELF`], and every shadow-including
/// ancestor [`node_journal::OPEN_DESCENDANTS`]; sealing an epoch turns its
/// marks into the `SEALED_*` pair, which accepting it clears. A pass over the
/// sealed epoch skips clean subtrees while later mutations mark the open pair.
pub mod node_journal {
    /// The node changed in the open epoch.
    pub const OPEN_SELF: u16 = 1 << 8;
    /// A node below it (through shadow roots to their hosts) changed in the open epoch.
    pub const OPEN_DESCENDANTS: u16 = 1 << 9;
    /// The node changed in the sealed epoch.
    pub const SEALED_SELF: u16 = 1 << 10;
    /// A node below it changed in the sealed epoch.
    pub const SEALED_DESCENDANTS: u16 = 1 << 11;
    pub(crate) const OPEN: u16 = OPEN_SELF | OPEN_DESCENDANTS;
    pub(crate) const SEALED: u16 = SEALED_SELF | SEALED_DESCENDANTS;
    /// Every journal bit.
    pub const MASK: u16 = 0xFF00;
}

use node_dirty::*;

/// The low byte of a slot's dirty bits: the restyle bits.
const RESTYLE_MASK: u16 = 0x00FF;

/// A container is sparse when it has room for more than four times what it
/// holds, past a floor below which shrinking is not worth a reallocation.
#[inline]
pub(crate) fn is_sparse(capacity: usize, len: usize) -> bool {
    capacity > len.saturating_mul(4).max(256)
}

#[inline]
pub(crate) fn shrink_vec_if_sparse<T>(v: &mut Vec<T>) {
    if is_sparse(v.capacity(), v.len()) {
        v.shrink_to_fit();
    }
}

/// An Fx-style hasher for `NodeId` keys: one multiply per `u32`, against the
/// default SipHash's dozens of rounds.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct NodeIdHasher(u64);

impl Hasher for NodeIdHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u32(u32::from(b));
        }
    }

    #[inline]
    fn write_u32(&mut self, n: u32) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(n)).wrapping_mul(0x51_7cc1_b727_220a_95);
    }

    #[inline]
    fn finish(&self) -> u64 {
        let n = (self.0 ^ (self.0 >> 32)).wrapping_mul(0x51_7cc1_b727_220a_95);
        n ^ (n >> 32)
    }
}

pub(crate) type NodeIdHashBuilder = BuildHasherDefault<NodeIdHasher>;

/// The hot per-slot arrays, indexed by `NodeId::index()`.
#[derive(Debug, Default)]
pub(crate) struct DomSoa {
    /// The interned tag of each element slot; `AtomId::NONE` elsewhere.
    pub(crate) tag_atoms: Vec<AtomId>,
    /// The [`node_dirty`] bits (low byte) and [`node_journal`] bits (high byte) of each slot.
    pub(crate) dirty_bits: Vec<u16>,
}

impl DomSoa {
    /// The arrays of an arena holding only slot 0.
    pub(crate) fn new() -> Self {
        Self { tag_atoms: vec![AtomId::NONE], dirty_bits: vec![0] }
    }

    pub(crate) fn try_reserve(&mut self, additional: usize) -> Result<(), std::collections::TryReserveError> {
        self.tag_atoms.try_reserve(additional)?;
        self.dirty_bits.try_reserve(additional)
    }

    /// A slot appended to the arena.
    #[inline]
    pub(crate) fn push(&mut self, tag: AtomId) {
        self.tag_atoms.push(tag);
        self.dirty_bits.push(0);
    }

    /// A free slot reused, or (with `AtomId::NONE`) a slot freed.
    #[inline]
    pub(crate) fn reset(&mut self, index: usize, tag: AtomId) {
        if let (Some(t), Some(d)) = (self.tag_atoms.get_mut(index), self.dirty_bits.get_mut(index)) {
            *t = tag;
            *d = 0;
        }
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        self.tag_atoms.truncate(len);
        self.dirty_bits.truncate(len);
    }

    pub(crate) fn shrink_if_sparse(&mut self) {
        shrink_vec_if_sparse(&mut self.tag_atoms);
        shrink_vec_if_sparse(&mut self.dirty_bits);
    }
}

impl Dom {
    /// The arena's atom table: the interned tag names (and whatever the
    /// caller interned).
    #[inline]
    pub fn atom_table(&self) -> &DomAtomTable {
        &self.atoms
    }

    /// Rebuilds the atom table from the live elements' tags, returning the
    /// names only freed nodes used: the freshly seeded table plus each live
    /// tag, with `soa.tag_atoms` re-pointed in the same pass. O(slots).
    ///
    /// Every [`AtomId`] obtained before (from [`Self::intern_atom`],
    /// [`Self::lookup_atom`] or [`Self::tag_atom`]) is invalid afterwards,
    /// except the seeded names'. Nothing else rebuilds the table: freeing and
    /// [`Self::shrink_arena_if_sparse`] keep every atom, so ids are stable
    /// between rebuilds and the owner calls this at a point where it holds
    /// no atoms (for example after a page's bulk teardown).
    pub fn rebuild_tag_atoms(&mut self) {
        let mut atoms = DomAtomTable::new();
        for (slot, tag) in self.nodes.iter().zip(self.soa.tag_atoms.iter_mut()) {
            *tag = match slot {
                Some(Node { data: NodeData::Element(e), .. }) => atoms.intern(&e.tag),
                _ => AtomId::NONE,
            };
        }
        self.atoms = atoms;
    }

    #[inline]
    pub fn intern_atom(&mut self, s: &str) -> AtomId {
        self.atoms.intern(s)
    }

    #[inline]
    pub fn lookup_atom(&self, s: &str) -> Option<AtomId> {
        self.atoms.lookup(s)
    }

    #[inline]
    pub fn resolve_atom(&self, id: AtomId) -> &str {
        self.atoms.resolve(id)
    }

    /// The interned local name of an element; `AtomId::NONE` for any other
    /// node and for ids that name no live node. O(1), no `Node` access.
    #[inline]
    pub fn tag_atom(&self, id: NodeId) -> AtomId {
        self.soa.tag_atoms.get(id.index()).copied().unwrap_or(AtomId::NONE)
    }

    /// The [`node_dirty`] bits of a node; 0 for ids that name no live node.
    #[inline]
    pub fn dirty_bits(&self, id: NodeId) -> u8 {
        (self.soa.dirty_bits.get(id.index()).copied().unwrap_or(0) & RESTYLE_MASK) as u8
    }

    /// The [`node_journal`] bits of a node; 0 for ids that name no live node.
    #[inline]
    pub fn journal_bits(&self, id: NodeId) -> u16 {
        self.soa.dirty_bits.get(id.index()).copied().unwrap_or(0) & node_journal::MASK
    }

    #[inline]
    pub fn has_dirty_descendants(&self, id: NodeId) -> bool {
        self.dirty_bits(id) & DIRTY_DESCENDANTS != 0
    }

    /// Clears one node's dirty bits. A restyle traversal clears a node after
    /// its subtree: clearing an ancestor first breaks the propagation
    /// invariant for later marks below it.
    pub fn clear_dirty_bits(&mut self, id: NodeId) {
        if let Some(bits) = self.soa.dirty_bits.get_mut(id.index()) {
            *bits &= !RESTYLE_MASK;
        }
    }

    /// Clears every node's [`node_dirty`] bits; the journal bits stay.
    pub fn clear_all_dirty_bits(&mut self) {
        self.soa.dirty_bits.iter_mut().for_each(|b| *b &= !RESTYLE_MASK);
    }

    /// The parent, or for a shadow root its host.
    #[inline]
    pub(crate) fn composed_parent(&self, id: NodeId) -> Option<NodeId> {
        let node = self.node(id)?;
        match (node.parent, &node.data) {
            (Some(parent), _) => Some(parent),
            (None, NodeData::ShadowRoot { host, .. }) => Some(*host),
            _ => None,
        }
    }

    /// Sets `bits` on a live node and [`DIRTY_DESCENDANTS`] up its
    /// shadow-including ancestors, stopping at the first that has it: O(1)
    /// amortized over a run of marks.
    pub(crate) fn mark_dirty(&mut self, id: NodeId, bits: u8) {
        if self.node(id).is_none() {
            return;
        }
        self.mark_up(id, u16::from(bits), u16::from(DIRTY_DESCENDANTS));
    }

    /// Sets `own` on a live node and `above` up its shadow-including
    /// ancestors, stopping at the first that has every bit of `above`.
    pub(crate) fn mark_up(&mut self, id: NodeId, own: u16, above: u16) {
        if let Some(b) = self.soa.dirty_bits.get_mut(id.index()) {
            *b |= own;
        }
        let mut at = self.composed_parent(id);
        while let Some(p) = at {
            let Some(b) = self.soa.dirty_bits.get_mut(p.index()) else { break };
            if *b & above == above {
                break;
            }
            *b |= above;
            at = self.composed_parent(p);
        }
    }

    /// Returns the memory of freed arena slots: truncates trailing free slots
    /// (slot 0 stays) from the arena and its per-slot arrays, drops them from
    /// the free list, and shrinks every per-slot array and node index whose
    /// capacity exceeds four times its length (past a 256 floor). Live nodes
    /// and their ids are untouched. O(1) when there is nothing to return,
    /// plus O(free list) after a truncation.
    pub fn shrink_arena_if_sparse(&mut self) {
        let old_len = self.nodes.len();
        while self.nodes.len() > 1 && matches!(self.nodes.last(), Some(None)) {
            self.nodes.pop();
        }
        let len = self.nodes.len();
        if len < old_len {
            // Generation history, including retired slots, outlives the cold arena.
            self.soa.truncate(len);
            self.in_doc.truncate(len);
            self.free.retain(|id| id.index() < len);
        }
        shrink_vec_if_sparse(&mut self.nodes);
        shrink_vec_if_sparse(&mut self.free);
        self.soa.shrink_if_sparse();
        self.in_doc.shrink_if_sparse();
        // The index maps drop a key the moment its list empties (`unindex_id`,
        // `forget_manual_slot_node`), and `unindex_id` shrinks a duplicate-id
        // list as it empties out; the prune is a guard run with the shrink.
        if is_sparse(self.id_index.capacity(), self.id_index.len()) {
            self.id_index.retain(|_, v| !v.is_empty());
            self.id_index.values_mut().for_each(shrink_vec_if_sparse);
            self.id_index.shrink_to_fit();
        }
        if is_sparse(self.named_slots.capacity(), self.named_slots.len()) {
            self.named_slots.shrink_to_fit();
        }
        if is_sparse(self.manual_slots.capacity(), self.manual_slots.len()) {
            self.manual_slots.retain(|_, v| !v.is_empty());
            self.manual_slots.shrink_to_fit();
        }
        if is_sparse(self.manual_slot_of.capacity(), self.manual_slot_of.len()) {
            self.manual_slot_of.shrink_to_fit();
        }
        self.index.shrink_if_sparse();
        self.aspects.shrink_if_sparse();
        self.element_snapshots.shrink_if_sparse();
    }

    /// Runs [`Self::shrink_arena_if_sparse`] after `free_subtree` released
    /// `freed` slots, when that was a bulk disposal or left the arena sparse.
    pub(crate) fn shrink_after_free(&mut self, freed: usize) {
        let len = self.nodes.len();
        let free = self.free.len();
        // No trigger on a bare free tail: with many interior holes, each
        // single-node tail free would rescan them all.
        if freed >= 64 || (len > 256 && free.saturating_mul(2) >= len) {
            self.shrink_arena_if_sparse();
        }
    }
}
