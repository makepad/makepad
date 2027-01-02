//! Pre-mutation snapshots of elements, Stylo's `ElementSnapshot`: on the
//! first attribute or pseudo-state mutation of an element since the last
//! [`Dom::take_element_snapshots`], its `id`, classes and pseudo state are
//! recorded, and before each attribute's first mutation that attribute's old
//! value. A restyle then diffs old against new keys (only the classes that
//! changed) instead of restyling a whole subtree, with no cap on how many
//! elements a frame may touch.
//!
//! Only elements whose shadow-including root is a document are recorded: a
//! detached element (or one in a detached host's shadow tree or in template
//! contents) has no style to invalidate and is styled in full when inserted.
//! So the parser, which sets a new element's attributes before inserting it,
//! records nothing. Until a restyle takes snapshots, they live for at most
//! two dirty cycles (`ElementSnapshotStore::end_dirty_cycle`).

#![forbid(unsafe_code)]

use makepad_compact_str::CompactStr;
use std::collections::HashMap;

use crate::node::{AttrNamespace, ElementData, Node, NodeData, NodeId, PseudoState};
use crate::soa::{is_sparse, NodeIdHashBuilder};
use crate::tree::Dom;

/// The state of an element before its first mutation since the last
/// [`Dom::take_element_snapshots`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElementSnapshot {
    pub node: NodeId,
    /// The `id` attribute (no namespace) before the first mutation.
    pub id: Option<CompactStr>,
    /// The classes before the first mutation.
    pub classes: Vec<CompactStr>,
    /// The pseudo-class state before the first mutation.
    pub pseudo: PseudoState,
    /// Each mutated attribute in order of its first mutation, with its value
    /// before that: `Some(old)` when it was present, `None` when it was added.
    pub attrs: Vec<(AttrNamespace, CompactStr, Option<CompactStr>)>,
    /// True when the form control state (checkedness, value, ...) changed
    /// ([`Dom::form_state_mut`]): it is not recorded, so the element counts as
    /// changed in every way a selector can read.
    pub form_state: bool,
    /// True when the custom state set (`ElementInternals.states`) changed; only `:state()` reads it.
    pub custom_states: bool,
    /// True when the element was queued without an earlier baseline (so any snapshot
    /// created afterwards must not hide the earlier change).
    pub untracked: bool,
}

impl ElementSnapshot {
    fn capture(node: NodeId, data: &ElementData) -> Self {
        Self {
            node,
            id: data.id().map(CompactStr::from),
            classes: data.classes.clone(),
            pseudo: data.pseudo,
            attrs: Vec::new(),
            form_state: false,
            custom_states: false,
            untracked: false,
        }
    }

    /// The value `(ns, name)` had before its first mutation: `None` when it
    /// was not mutated, `Some(None)` when it was added.
    pub fn old_attr(&self, ns: AttrNamespace, name: &str) -> Option<Option<&str>> {
        self.attrs.iter().find(|(n, a, _)| *n == ns && a == name).map(|(_, _, v)| v.as_deref())
    }
}

/// One element's snapshot and the dirty cycle it was taken in.
#[derive(Debug)]
struct SnapshotEntry {
    epoch: u64,
    snap: ElementSnapshot,
}

/// The snapshots taken since the last take, in first-mutation order.
///
/// Until a restyle consumes snapshots ([`Dom::take_element_snapshots`]), the
/// store keeps only the current and previous dirty cycle: each
/// [`Dom::take_dirty`] drops the snapshots taken before the cycle it ends, so
/// a page that never restyles from snapshots holds at most two frames of them.
#[derive(Debug, Default)]
pub(crate) struct ElementSnapshotStore {
    /// Position of each element's snapshot in `entries`.
    index: HashMap<NodeId, usize, NodeIdHashBuilder>,
    /// `None` marks the snapshot of an element freed since.
    entries: Vec<Option<SnapshotEntry>>,
    /// The current dirty cycle; [`Self::end_dirty_cycle`] advances it.
    epoch: u64,
    /// True once a restyle has taken the snapshots: from then on it owns
    /// their lifetime and dirty cycles drop nothing.
    consumer_seen: bool,
}

impl ElementSnapshotStore {
    /// The element's snapshot, taken now (stamped with the current dirty
    /// cycle) if it has none.
    fn entry(&mut self, node: NodeId, data: &ElementData) -> &mut ElementSnapshot {
        let next = self.entries.len();
        let at = *self.index.entry(node).or_insert(next);
        if at == next {
            self.entries.push(None);
        }
        let epoch = self.epoch;
        let entry = self.entries[at].get_or_insert_with(|| SnapshotEntry { epoch, snap: ElementSnapshot::capture(node, data) });
        &mut entry.snap
    }

    /// Records `node` before a mutation of `(ns, name)`.
    pub(crate) fn note_attr(&mut self, node: NodeId, data: &ElementData, ns: AttrNamespace, name: &str) {
        let snap = self.entry(node, data);
        if snap.old_attr(ns, name).is_none() {
            snap.attrs.push((ns, name.into(), data.attr_ns(ns, name).map(CompactStr::from)));
        }
    }

    /// The elements with a snapshot, in first-mutation order.
    pub(crate) fn nodes(&self) -> Vec<NodeId> {
        self.entries.iter().flatten().map(|e| e.snap.node).collect()
    }

    /// Drops the snapshots taken before the current dirty cycle; true when there were any.
    /// O(snapshots held).
    pub(crate) fn retire_before_current(&mut self) -> bool {
        let (epoch, before) = (self.epoch, self.index.len());
        if self.entries.iter().flatten().all(|e| e.epoch >= epoch) {
            return false;
        }
        self.entries.retain(|e| e.as_ref().is_some_and(|e| e.epoch >= epoch));
        self.reindex();
        self.shrink_storage();
        self.index.len() < before
    }

    /// Drops the snapshot of a freed node.
    #[inline]
    pub(crate) fn forget(&mut self, node: NodeId) {
        if self.index.is_empty() {
            return;
        }
        if let Some(at) = self.index.remove(&node) {
            self.entries[at] = None;
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.index.len()
    }

    /// Entries including the tombstones of freed elements.
    #[cfg(test)]
    pub(crate) fn entry_slots(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn get(&self, node: NodeId) -> Option<&ElementSnapshot> {
        self.entries.get(*self.index.get(&node)?)?.as_ref().map(|e| &e.snap)
    }

    /// Every snapshot in first-mutation order; leaves the store empty.
    pub(crate) fn take(&mut self) -> Vec<ElementSnapshot> {
        let entries = std::mem::take(&mut self.entries);
        self.clear_index();
        entries.into_iter().flatten().map(|e| e.snap).collect()
    }

    /// Removes the snapshots `of` picks, in first-mutation order; the others keep their cycle.
    fn take_where(&mut self, mut of: impl FnMut(NodeId) -> bool) -> Vec<ElementSnapshot> {
        let (taken, kept): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.entries).into_iter().flatten().partition(|e| of(e.snap.node));
        self.entries = kept.into_iter().map(Some).collect();
        self.reindex();
        self.shrink_storage();
        taken.into_iter().map(|e| e.snap).collect()
    }

    /// Drops every snapshot, returning the storage.
    pub(crate) fn clear(&mut self) {
        self.entries = Vec::new();
        self.clear_index();
    }

    fn clear_index(&mut self) {
        if is_sparse(self.index.capacity(), 0) {
            self.index = HashMap::default();
        } else {
            self.index.clear();
        }
    }

    /// Ends a dirty cycle ([`Dom::take_dirty`]). Without a consumer, the
    /// snapshots taken before this cycle are dropped: nothing will read them,
    /// so neither the store nor an element's attribute history grows across
    /// frames. Returns true when any live snapshot was dropped.
    /// O(1) when empty, else O(snapshots held).
    pub(crate) fn end_dirty_cycle(&mut self) -> bool {
        let mut dropped = false;
        if !self.consumer_seen && !self.entries.is_empty() {
            let (epoch, before_live, before) = (self.epoch, self.index.len(), self.entries.len());
            self.entries.retain(|e| e.as_ref().is_some_and(|e| e.epoch >= epoch));
            if self.entries.is_empty() {
                self.clear();
                dropped = before_live > 0;
            } else if self.entries.len() < before {
                self.reindex();
                self.shrink_storage();
                dropped = self.index.len() < before_live;
            }
        }
        self.epoch += 1;
        dropped
    }

    /// Marks the store as consumed by a restyle; see [`Self::end_dirty_cycle`].
    pub(crate) fn mark_consumer_seen(&mut self) {
        self.consumer_seen = true;
    }

    /// Points `index` at the positions of the entries after a compaction.
    fn reindex(&mut self) {
        self.index.clear();
        for (at, e) in self.entries.iter().enumerate() {
            if let Some(e) = e {
                self.index.insert(e.snap.node, at);
            }
        }
    }

    fn shrink_storage(&mut self) {
        crate::soa::shrink_vec_if_sparse(&mut self.entries);
        if is_sparse(self.index.capacity(), self.index.len()) {
            self.index.shrink_to_fit();
        }
    }

    /// Compacts out the slots of freed elements once they outnumber the live
    /// snapshots, and shrinks storage that is mostly empty.
    pub(crate) fn shrink_if_sparse(&mut self) {
        let live = self.index.len();
        if self.entries.len() > live.saturating_mul(2).max(16) {
            self.entries.retain(Option::is_some);
            self.reindex();
        }
        self.shrink_storage();
    }
}

impl Dom {
    /// Every element snapshot taken since the last call, in order of each
    /// element's first mutation; clears the store and returns its memory.
    /// The first call makes the caller the snapshots' consumer: from then on
    /// [`Self::take_dirty`] leaves them alone, so a restyle may take the dirty
    /// delta and the snapshots separately. Before it, each `take_dirty` drops
    /// the snapshots of the cycle before (see `ElementSnapshotStore`).
    pub fn take_element_snapshots(&mut self) -> Vec<ElementSnapshot> {
        self.element_snapshots.mark_consumer_seen();
        self.dirty_attr_nodes.drop_snapshot_cover();
        self.element_snapshots.take()
    }

    /// [`Self::take_element_snapshots`] for a restyle of `doc` alone: the snapshots of elements
    /// now in another document stay, for that document's own restyle.
    /// O(snapshots held * depth).
    pub fn take_element_snapshots_of(&mut self, doc: NodeId) -> Vec<ElementSnapshot> {
        self.element_snapshots.mark_consumer_seen();
        self.dirty_attr_nodes.drop_snapshot_cover();
        let mut store = std::mem::take(&mut self.element_snapshots);
        let taken = store.take_where(|n| {
            let root = self.composed_root(n);
            root == doc || !matches!(self.node(root).map(|r| &r.data), Some(NodeData::Document { .. }))
        });
        self.element_snapshots = store;
        taken
    }

    /// Makes the caller the snapshots' consumer without taking them (see
    /// [`Self::take_element_snapshots`]): later dirty cycles keep the snapshots of
    /// elements a restyle has queued but not yet diffed.
    pub fn mark_element_snapshot_consumer(&mut self) {
        self.element_snapshots.mark_consumer_seen();
    }

    /// Drops every pending snapshot: the caller restyles the whole document, so no
    /// pre-mutation state is needed. Snapshots taken later start from the state it styles.
    pub fn clear_element_snapshots(&mut self) {
        self.dirty_attr_nodes.drop_snapshot_cover();
        self.element_snapshots.clear();
    }

    /// Drops the snapshots taken before the current dirty cycle (since the last
    /// [`Self::take_dirty`]): for a consumer that has restyled their elements in full since,
    /// without taking them. An element mutated again since kept its older snapshot, which is
    /// dropped too, so the current changed-element list no longer counts as recoverable from
    /// the snapshots ([`Self::dirty_attr_overflow_by_count`]). O(snapshots held).
    pub fn retire_stale_element_snapshots(&mut self) {
        if self.element_snapshots.retire_before_current() {
            self.dirty_attr_nodes.drop_snapshot_cover();
        }
    }

    /// The elements with a pending snapshot, in order of each one's first mutation.
    pub fn element_snapshot_nodes(&self) -> Vec<NodeId> {
        self.element_snapshots.nodes()
    }

    /// Drops every pending snapshot without becoming their consumer (a new
    /// document has no styles to invalidate).
    pub(crate) fn clear_element_snapshots_unobserved(&mut self) {
        self.dirty_attr_nodes.drop_snapshot_cover();
        self.element_snapshots.clear();
    }

    /// The pending snapshot of an element, if it was mutated since the last
    /// [`Self::take_element_snapshots`].
    pub fn element_snapshot(&self, id: NodeId) -> Option<&ElementSnapshot> {
        self.element_snapshots.get(id)
    }

    pub fn element_snapshot_count(&self) -> usize {
        self.element_snapshots.len()
    }

    /// Records `el` before a mutation of its `(ns, name)` attribute.
    pub(crate) fn note_attr_snapshot(&mut self, el: NodeId, ns: AttrNamespace, name: &str) {
        if let Some(Some(Node { data: NodeData::Element(data), .. })) = self.nodes.get(el.index()) {
            self.element_snapshots.note_attr(el, data, ns, name);
        }
    }

    /// Records `el` before a mutation of its pseudo-class state.
    pub(crate) fn note_state_snapshot(&mut self, el: NodeId) {
        if let Some(Some(Node { data: NodeData::Element(data), .. })) = self.nodes.get(el.index()) {
            self.element_snapshots.entry(el, data);
        }
    }

    /// Records `el` before a change of its form control state, which the snapshot marks.
    pub(crate) fn note_form_state_snapshot(&mut self, el: NodeId) {
        if let Some(Some(Node { data: NodeData::Element(data), .. })) = self.nodes.get(el.index()) {
            self.element_snapshots.entry(el, data).form_state = true;
        }
    }

    /// Records `el` before a change of its custom state set, which the snapshot marks.
    pub(crate) fn note_custom_states_snapshot(&mut self, el: NodeId) {
        if let Some(Some(Node { data: NodeData::Element(data), .. })) = self.nodes.get(el.index()) {
            self.element_snapshots.entry(el, data).custom_states = true;
        }
    }

    /// Marks `el`'s snapshot as untracked when `el` was queued without a baseline, so a
    /// subsequent mutation before the restyle cannot hide the earlier change.
    pub fn mark_element_snapshot_untracked(&mut self, el: NodeId) {
        if let Some(Some(Node { data: NodeData::Element(data), .. })) = self.nodes.get(el.index()) {
            self.element_snapshots.entry(el, data).untracked = true;
        }
    }
}
