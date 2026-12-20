//! The per-document change journal: what every mutation of a connected node
//! changed since the last reconciliation epoch, coalesced per node so a hot
//! loop over one element never grows it, and unbounded in the number of
//! nodes so a large insertion never degrades into a whole-document restyle.
//!
//! One entry per touched node holds, per aspect, the state before the first
//! mutation of the epoch (attribute values with their namespace and raw
//! name, pseudo-class state, text emptiness, tree position with the shadow-
//! including ancestry, assigned slot). Sealing the epoch captures the final
//! state of each entry from the live tree, hands the batch to reconciliation
//! and opens the next epoch, so a mutation made while reconciliation runs
//! lands in the next epoch instead of being erased with the current one.
//! The batch stays sealed until [`Dom::accept_journal`] clears it, or
//! [`Dom::requeue_journal`] merges it back under the open epoch.
//!
//! Only nodes whose shadow-including root is a document are recorded: a
//! detached tree (parser scaffolding, template contents, a fragment being
//! built) has no style yet and is reconciled whole when it is inserted, as
//! the entry of its inserted root says. Recording is off until the owner calls
//! [`Dom::enable_change_journal`]; a document's first epoch is then always
//! full (no baseline to diff against), and the epochs after it are precise.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::ops::{BitOr, BitOrAssign};

use crate::node::{AttrNamespace, NodeData, NodeHandle, NodeId, PseudoState};
use crate::soa::node_journal::{OPEN, OPEN_DESCENDANTS, OPEN_SELF, SEALED, SEALED_DESCENDANTS, SEALED_SELF};
use crate::soa::NodeIdHashBuilder;
use crate::tree::Dom;

/// One reconciliation epoch of a document's journal. Ids grow across every
/// document of the arena and are never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JournalEpoch(pub u64);

/// What changed on one node during an epoch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChangeKinds(pub u16);

impl ChangeKinds {
    pub const NONE: Self = Self(0);
    /// Attributes (`id` and `class` among them): [`NodeChange::attrs`].
    pub const ATTR: Self = Self(1 << 0);
    /// Dynamic pseudo-class state: [`NodeChange::old_pseudo`], [`NodeChange::pseudo_toggled`].
    pub const PSEUDO: Self = Self(1 << 1);
    /// The data of a text node: [`NodeChange::old_text_empty`].
    pub const TEXT: Self = Self(1 << 2);
    /// The form control state (checkedness, value, ...), which is not recorded.
    pub const FORM_STATE: Self = Self(1 << 3);
    /// The custom state set (`:state()`).
    pub const CUSTOM_STATES: Self = Self(1 << 4);
    /// A custom element's definition ran or it became form-associated (`:defined`).
    pub const DEFINED: Self = Self(1 << 5);
    /// Linked, unlinked or moved: [`NodeChange::old_position`] and [`NodeChange::new_position`].
    pub const STRUCTURE: Self = Self(1 << 6);
    /// The child list changed.
    pub const CHILDREN: Self = Self(1 << 7);
    /// The slot a slottable is assigned to may have changed: [`NodeChange::old_slot`].
    pub const ASSIGNED_SLOT: Self = Self(1 << 8);
    /// The nodes assigned to this slot may have changed.
    pub const SLOT_ASSIGNMENT: Self = Self(1 << 9);
    /// The assignment of this host's children to the slots of its shadow tree
    /// may have changed: a slot came, went or was renamed, a child's `slot`
    /// changed, or the child list changed.
    pub const SLOTS_REDISTRIBUTED: Self = Self(1 << 10);
    /// The host got or lost its shadow root.
    pub const SHADOW_ROOT: Self = Self(1 << 11);
    /// The node was freed; its entry is a tombstone in [`JournalBatch::removed`].
    pub const FREED: Self = Self(1 << 12);

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl BitOr for ChangeKinds {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for ChangeKinds {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Where a connected node sat: its parent and its siblings of any kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreePosition {
    pub parent: NodeId,
    pub prev_sibling: Option<NodeId>,
    pub next_sibling: Option<NodeId>,
}

/// One attribute's change over an epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttrChange {
    pub ns: AttrNamespace,
    /// The qualified name as the element stores it (case kept in XML).
    pub name: Box<str>,
    /// The value before the epoch's first mutation; `None` when absent.
    pub old: Option<Box<str>>,
    /// The value when the epoch was sealed; `None` when absent, and always
    /// `None` while the epoch is open (the live element holds it).
    pub new: Option<Box<str>>,
}

impl AttrChange {
    /// True when a sealed change ended where it started.
    pub fn is_noop(&self) -> bool {
        self.old == self.new
    }
}

/// Everything one node's mutations changed during an epoch. The `old_*`
/// fields hold the state before the first mutation of each aspect; the
/// `new_*` fields the state when the epoch was sealed (unset while open).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeChange {
    /// The node, with the generation of its slot when it was recorded.
    pub handle: NodeHandle,
    pub kinds: ChangeKinds,
    /// The changed attributes in order of their first change.
    pub attrs: Vec<AttrChange>,
    pub old_pseudo: PseudoState,
    pub new_pseudo: PseudoState,
    /// Every pseudo-class bit that flipped at least once, even when it flipped back.
    pub pseudo_toggled: PseudoState,
    pub old_text_empty: bool,
    pub new_text_empty: bool,
    /// The position in the document before the first structural change;
    /// `None` when the node was not in it (a fresh insertion).
    pub old_position: Option<TreePosition>,
    /// The position when sealed; `None` when the node left the document.
    pub new_position: Option<TreePosition>,
    /// The shadow-including ancestors at `old_position`, nearest first, ending at the document.
    pub old_ancestry: Box<[NodeId]>,
    /// The shadow-including ancestors at `new_position`, nearest first.
    pub new_ancestry: Box<[NodeId]>,
    /// The slot the node was assigned to before the first change of its assignment.
    pub old_slot: Option<NodeId>,
    /// The slot it is assigned to when sealed.
    pub new_slot: Option<NodeId>,
}

impl NodeChange {
    fn new(handle: NodeHandle) -> Self {
        Self {
            handle,
            kinds: ChangeKinds::NONE,
            attrs: Vec::new(),
            old_pseudo: PseudoState::default(),
            new_pseudo: PseudoState::default(),
            pseudo_toggled: PseudoState::default(),
            old_text_empty: false,
            new_text_empty: false,
            old_position: None,
            new_position: None,
            old_ancestry: Box::default(),
            new_ancestry: Box::default(),
            old_slot: None,
            new_slot: None,
        }
    }

    #[inline]
    pub fn node(&self) -> NodeId {
        self.handle.id
    }

    /// The change of attribute `(ns, name)`, if it changed.
    pub fn attr(&self, ns: AttrNamespace, name: &str) -> Option<&AttrChange> {
        self.attrs.iter().find(|a| a.ns == ns && &*a.name == name)
    }

    fn plain_attr(&self, name: &str, new: bool) -> Option<Option<&str>> {
        self.attr(AttrNamespace::None, name).map(|a| if new { a.new.as_deref() } else { a.old.as_deref() })
    }

    /// The `id` before the epoch, when it changed.
    pub fn old_id(&self) -> Option<Option<&str>> {
        self.plain_attr("id", false)
    }

    /// The `id` when sealed, when it changed.
    pub fn new_id(&self) -> Option<Option<&str>> {
        self.plain_attr("id", true)
    }

    /// The classes before the epoch, when `class` changed.
    pub fn old_classes(&self) -> Option<impl Iterator<Item = &str>> {
        self.plain_attr("class", false).map(|v| v.unwrap_or("").split_ascii_whitespace())
    }

    /// The classes when sealed, when `class` changed.
    pub fn new_classes(&self) -> Option<impl Iterator<Item = &str>> {
        self.plain_attr("class", true).map(|v| v.unwrap_or("").split_ascii_whitespace())
    }

    /// The pseudo-class bits whose sealed value differs from the epoch's start.
    pub fn pseudo_changed(&self) -> PseudoState {
        PseudoState(self.old_pseudo.0 ^ self.new_pseudo.0)
    }

    /// Linked into the document this epoch, from outside it.
    pub fn inserted(&self) -> bool {
        self.kinds.contains(ChangeKinds::STRUCTURE) && self.old_position.is_none() && self.new_position.is_some()
    }

    /// Left the document this epoch.
    pub fn removed(&self) -> bool {
        self.kinds.contains(ChangeKinds::STRUCTURE) && self.old_position.is_some() && self.new_position.is_none()
    }

    /// Stayed in the document at another position.
    pub fn moved(&self) -> bool {
        self.kinds.contains(ChangeKinds::STRUCTURE)
            && self.old_position.is_some()
            && self.new_position.is_some()
            && self.old_position != self.new_position
    }

    /// Clears what sealing captured, for an entry that goes back into an open epoch.
    fn reopen(&mut self) {
        self.attrs.iter_mut().for_each(|a| a.new = None);
        self.new_pseudo = PseudoState::default();
        self.new_text_empty = false;
        self.new_position = None;
        self.new_ancestry = Box::default();
        self.new_slot = None;
    }

    /// Folds `newer` (the same node, a later epoch) in: the older first-old
    /// values win, the newer epoch adds what the older did not touch.
    fn absorb(&mut self, newer: NodeChange) {
        let older = self.kinds;
        self.kinds |= newer.kinds;
        for a in newer.attrs {
            if self.attr(a.ns, &a.name).is_none() {
                self.attrs.push(a);
            }
        }
        if !older.contains(ChangeKinds::PSEUDO) {
            self.old_pseudo = newer.old_pseudo;
        }
        self.pseudo_toggled.insert(newer.pseudo_toggled);
        if !older.contains(ChangeKinds::TEXT) {
            self.old_text_empty = newer.old_text_empty;
        }
        if !older.contains(ChangeKinds::STRUCTURE) {
            self.old_position = newer.old_position;
            self.old_ancestry = newer.old_ancestry;
        }
        if !older.contains(ChangeKinds::ASSIGNED_SLOT) {
            self.old_slot = newer.old_slot;
        }
        self.reopen();
    }
}

/// One epoch of a document's journal: open (recording) or sealed (handed to
/// reconciliation). A full batch stands for "everything changed" and lists
/// nothing; a document's first epoch is full.
#[derive(Clone, Debug)]
pub struct JournalBatch {
    epoch: JournalEpoch,
    doc: NodeId,
    full: bool,
    /// One entry per live touched node, in no particular order.
    changes: Vec<NodeChange>,
    index: HashMap<NodeId, u32, NodeIdHashBuilder>,
    /// Tombstones of freed nodes that were in the document before the epoch.
    removed: Vec<NodeChange>,
    /// The nodes whose journal bits sealing set, with their slot generations.
    marked: Vec<(NodeId, u32)>,
}

impl JournalBatch {
    fn new(epoch: JournalEpoch, doc: NodeId, full: bool) -> Self {
        Self {
            epoch,
            doc,
            full,
            changes: Vec::new(),
            index: HashMap::default(),
            removed: Vec::new(),
            marked: Vec::new(),
        }
    }

    #[inline]
    pub fn epoch(&self) -> JournalEpoch {
        self.epoch
    }

    /// The document whose journal this is.
    #[inline]
    pub fn document(&self) -> NodeId {
        self.doc
    }

    /// True when the epoch stands for a change of everything (no baseline).
    #[inline]
    pub fn is_full(&self) -> bool {
        self.full
    }

    /// The entries of live nodes. In a sealed batch a node may have been
    /// freed since; [`NodeChange::handle`] tells (see [`Dom::resolve`]).
    #[inline]
    pub fn changes(&self) -> &[NodeChange] {
        &self.changes
    }

    /// The tombstones of nodes freed during the epoch that were in the
    /// document before it, with their old positions and ancestry.
    #[inline]
    pub fn removed(&self) -> &[NodeChange] {
        &self.removed
    }

    pub fn get(&self, node: NodeId) -> Option<&NodeChange> {
        self.index.get(&node).map(|&i| &self.changes[i as usize])
    }

    /// Entries plus tombstones.
    #[inline]
    pub fn len(&self) -> usize {
        self.changes.len() + self.removed.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        !self.full && self.len() == 0
    }

    /// The entry of `node`, made if absent.
    fn entry(&mut self, handle: NodeHandle) -> &mut NodeChange {
        let next = self.changes.len() as u32;
        let at = *self.index.entry(handle.id).or_insert(next);
        if at == next {
            self.changes.push(NodeChange::new(handle));
        }
        &mut self.changes[at as usize]
    }

    /// Takes `node`'s entry out.
    fn take(&mut self, node: NodeId) -> Option<NodeChange> {
        let at = self.index.remove(&node)? as usize;
        let change = self.changes.swap_remove(at);
        if let Some(moved) = self.changes.get(at) {
            self.index.insert(moved.node(), at as u32);
        }
        Some(change)
    }

    /// Makes the batch stand for everything: its entries say nothing more.
    fn make_full(&mut self) {
        self.full = true;
        self.changes = Vec::new();
        self.index = HashMap::default();
        self.removed = Vec::new();
    }
}

/// A document's open epoch and the sealed one awaiting acceptance.
#[derive(Debug)]
struct DocJournal {
    open: JournalBatch,
    sealed: Option<JournalBatch>,
}

/// The journals of an arena's documents, made at a document's first seal.
#[derive(Debug, Default)]
pub(crate) struct Journals {
    enabled: bool,
    next_epoch: u64,
    /// By document; an arena rarely holds more than a few.
    docs: Vec<(NodeId, DocJournal)>,
}

impl Journals {
    /// The state of a disabled journal, for a scope that must record nothing.
    pub(crate) fn disabled() -> Self {
        Self::default()
    }

    fn epoch(&mut self) -> JournalEpoch {
        self.next_epoch += 1;
        JournalEpoch(self.next_epoch)
    }

    fn doc(&self, doc: NodeId) -> Option<&DocJournal> {
        self.docs.iter().find(|(d, _)| *d == doc).map(|(_, j)| j)
    }

    fn doc_mut(&mut self, doc: NodeId) -> Option<&mut DocJournal> {
        self.docs.iter_mut().find(|(d, _)| *d == doc).map(|(_, j)| j)
    }

    /// The open batch of `doc` when it records node by node.
    fn recording(&mut self, doc: NodeId) -> Option<&mut JournalBatch> {
        self.doc_mut(doc).map(|j| &mut j.open).filter(|b| !b.full)
    }

    fn is_recording(&self, doc: NodeId) -> bool {
        self.doc(doc).is_some_and(|j| !j.open.full)
    }
}

/// Text node emptiness, what `:empty` reads of it.
fn text_empty(data: &NodeData) -> bool {
    matches!(data, NodeData::Text(s) if s.is_empty())
}

impl Dom {
    // ----- the reconciliation handoff -----

    /// Starts recording: each document's first sealed epoch is full, the
    /// ones after it list their changes node by node.
    pub fn enable_change_journal(&mut self) {
        self.journal.enabled = true;
    }

    #[inline]
    pub fn is_change_journal_enabled(&self) -> bool {
        self.journal.enabled
    }

    /// The epoch `doc`'s journal records into, once it has one.
    pub fn journal_epoch(&self, doc: NodeId) -> Option<JournalEpoch> {
        self.journal.doc(doc).map(|j| j.open.epoch)
    }

    /// What `doc`'s open epoch holds so far. Its entries carry first-old
    /// values only; the live tree holds the new ones.
    pub fn open_journal(&self, doc: NodeId) -> Option<&JournalBatch> {
        self.journal.doc(doc).map(|j| &j.open)
    }

    /// The sealed epoch awaiting acceptance.
    pub fn sealed_journal(&self, doc: NodeId) -> Option<&JournalBatch> {
        self.journal.doc(doc)?.sealed.as_ref()
    }

    /// Seals `doc`'s open epoch for reconciliation and opens the next one:
    /// captures each entry's final state from the live tree and turns the
    /// epoch's journal bits into the sealed pair. A sealed epoch that was
    /// never accepted is merged back first, so nothing is lost. `None` while
    /// the journal is disabled. O(entries x depth).
    pub fn seal_journal(&mut self, doc: NodeId) -> Option<JournalEpoch> {
        if !self.journal.enabled || self.node(doc).is_none_or(|n| !n.is_document()) {
            return None;
        }
        if self.journal.doc(doc).is_none() {
            let epoch = self.journal.epoch();
            self.journal.docs.push((doc, DocJournal { open: JournalBatch::new(epoch, doc, true), sealed: None }));
        }
        if let Some(prev) = self.journal.doc(doc).and_then(|j| j.sealed.as_ref()).map(|b| b.epoch) {
            self.requeue_journal(doc, prev);
        }
        let next = self.journal.epoch();
        let journal = self.journal.doc_mut(doc)?;
        let mut batch = std::mem::replace(&mut journal.open, JournalBatch::new(next, doc, false));
        self.capture_finals(&mut batch);
        self.seal_marks(&mut batch);
        let epoch = batch.epoch;
        self.journal.doc_mut(doc)?.sealed = Some(batch);
        Some(epoch)
    }

    /// Reconciliation took `epoch` in: its batch and journal bits are cleared.
    /// False when `epoch` is not `doc`'s sealed epoch.
    pub fn accept_journal(&mut self, doc: NodeId, epoch: JournalEpoch) -> bool {
        let Some(journal) = self.journal.doc_mut(doc) else { return false };
        if journal.sealed.as_ref().is_none_or(|b| b.epoch != epoch) {
            return false;
        }
        let batch = journal.sealed.take().expect("checked sealed");
        for &(node, gen) in &batch.marked {
            if let Some(bits) = self.live_bits_mut(node, gen) {
                *bits &= !SEALED;
            }
        }
        true
    }

    /// Reconciliation of `epoch` did not complete: its batch goes back under
    /// the open epoch, its first-old values winning over the open epoch's.
    /// False when `epoch` is not `doc`'s sealed epoch.
    pub fn requeue_journal(&mut self, doc: NodeId, epoch: JournalEpoch) -> bool {
        let Some(journal) = self.journal.doc_mut(doc) else { return false };
        if journal.sealed.as_ref().is_none_or(|b| b.epoch != epoch) {
            return false;
        }
        let sealed = journal.sealed.take().expect("checked sealed");
        for &(node, gen) in &sealed.marked {
            if let Some(bits) = self.live_bits_mut(node, gen) {
                let had = *bits & SEALED;
                *bits = (*bits & !SEALED) | (had >> 2);
            }
        }
        let live: Vec<bool> = sealed.changes.iter().map(|c| self.resolve(c.handle).is_some()).collect();
        let Some(journal) = self.journal.doc_mut(doc) else { return false };
        if sealed.full || journal.open.full {
            let dropped = std::mem::take(&mut journal.open.changes);
            journal.open.make_full();
            self.unmark_open(&dropped);
            return true;
        }
        let open = &mut journal.open;
        let mut removed = sealed.removed;
        for (mut older, live) in sealed.changes.into_iter().zip(live) {
            if !live {
                if older.old_position.is_some() {
                    older.kinds |= ChangeKinds::FREED;
                    older.reopen();
                    removed.push(older);
                }
                continue;
            }
            match open.take(older.node()) {
                Some(newer) => older.absorb(newer),
                None => older.reopen(),
            }
            let next = open.changes.len() as u32;
            open.index.insert(older.node(), next);
            open.changes.push(older);
        }
        removed.append(&mut open.removed);
        open.removed = removed;
        true
    }

    /// Drops `doc`'s journal, open and sealed epochs both: for an owner that
    /// will never reconcile the document. Its next seal is full again.
    pub fn discard_journal(&mut self, doc: NodeId) {
        let Some(at) = self.journal.docs.iter().position(|(d, _)| *d == doc) else { return };
        let (_, journal) = self.journal.docs.swap_remove(at);
        self.unmark_open(&journal.open.changes);
        for (node, gen) in journal.sealed.into_iter().flat_map(|b| b.marked) {
            if let Some(bits) = self.live_bits_mut(node, gen) {
                *bits &= !SEALED;
            }
        }
    }

    fn live_bits_mut(&mut self, node: NodeId, gen: u32) -> Option<&mut u16> {
        (self.handle(node)?.gen == gen).then_some(())?;
        self.soa.dirty_bits.get_mut(node.index())
    }

    /// Fills in the final state of each entry from the live tree.
    fn capture_finals(&self, batch: &mut JournalBatch) {
        let doc = batch.doc;
        let mut slots = Vec::new();
        for c in &mut batch.changes {
            let node = c.node();
            let Some(n) = self.node(node) else { continue };
            if let NodeData::Element(e) = &n.data {
                for a in &mut c.attrs {
                    a.new = e.attr_ns(a.ns, &a.name).map(Box::from);
                }
                c.new_pseudo = e.pseudo;
            }
            c.new_text_empty = text_empty(&n.data);
            if c.kinds.contains(ChangeKinds::STRUCTURE) && self.composed_root(node) == doc {
                c.new_position = n.parent.map(|parent| TreePosition {
                    parent,
                    prev_sibling: n.prev_sibling,
                    next_sibling: n.next_sibling,
                });
                c.new_ancestry = self.composed_ancestry(node);
            }
            if c.kinds.contains(ChangeKinds::ASSIGNED_SLOT) {
                c.new_slot = self.assigned_slot(node);
                slots.extend(c.new_slot.filter(|&s| Some(s) != c.old_slot));
            }
        }
        // The slot that took a node over is as changed as the one it left.
        for slot in slots {
            if let Some(handle) = self.handle(slot) {
                batch.entry(handle).kinds |= ChangeKinds::SLOT_ASSIGNMENT;
            }
        }
    }

    /// Turns the epoch's open journal bits into the sealed pair, walking up
    /// from each entry still in `batch`'s document; records what it set.
    fn seal_marks(&mut self, batch: &mut JournalBatch) {
        let doc = batch.doc;
        // Ancestors already walked this seal, and whether they lead to `doc`.
        let mut walked: HashMap<NodeId, bool, NodeIdHashBuilder> = HashMap::default();
        let mut path = Vec::new();
        for c in &batch.changes {
            path.clear();
            let mut at = Some(c.node());
            let mut reached = None;
            while let Some(n) = at {
                if !path.is_empty() {
                    if let Some(&in_doc) = walked.get(&n) {
                        reached = Some(in_doc);
                        break;
                    }
                }
                path.push(n);
                at = self.composed_parent(n);
            }
            // A node that left the document is sealed through its old parent's entry.
            let in_doc = reached.unwrap_or(path.last() == Some(&doc));
            for (i, &n) in path.iter().enumerate() {
                if i > 0 {
                    walked.insert(n, in_doc);
                }
                let Some(gen) = self.handle(n).map(|h| h.gen) else { continue };
                let Some(bits) = self.soa.dirty_bits.get_mut(n.index()) else { continue };
                *bits &= !OPEN;
                if in_doc {
                    *bits |= if i == 0 { SEALED_SELF } else { SEALED_DESCENDANTS };
                    batch.marked.push((n, gen));
                }
            }
        }
        batch.marked.sort_unstable();
        batch.marked.dedup();
    }

    /// Clears the open journal bits that recording `changes` set.
    fn unmark_open(&mut self, changes: &[NodeChange]) {
        for c in changes {
            let mut at = Some(c.node());
            while let Some(n) = at {
                let Some(bits) = self.soa.dirty_bits.get_mut(n.index()) else { break };
                if *bits & OPEN == 0 && n != c.node() {
                    break;
                }
                *bits &= !OPEN;
                at = self.composed_parent(n);
            }
        }
    }

    /// The shadow-including ancestors of `node`, nearest first.
    fn composed_ancestry(&self, node: NodeId) -> Box<[NodeId]> {
        std::iter::successors(self.composed_parent(node), |&n| self.composed_parent(n)).collect()
    }

    // ----- recording -----

    /// The document whose journal records changes of `node` node by node.
    #[inline]
    fn journal_doc(&self, node: NodeId) -> Option<NodeId> {
        if !self.journal.enabled || self.journal.docs.is_empty() {
            return None;
        }
        let root = self.composed_root(node);
        self.journal.is_recording(root).then_some(root)
    }

    /// `node`'s open entry in `doc`'s journal, made on first touch, with the
    /// open journal bits set up its ancestors.
    fn journal_entry(&mut self, doc: NodeId, node: NodeId) -> Option<&mut NodeChange> {
        let handle = self.handle(node)?;
        self.mark_up(node, OPEN_SELF, OPEN_DESCENDANTS);
        Some(self.journal.recording(doc)?.entry(handle))
    }

    fn journal_peek(&self, doc: NodeId, node: NodeId) -> Option<&NodeChange> {
        self.journal.doc(doc)?.open.get(node)
    }

    /// Records a change of `kinds` on `node`, which needs no first-old value.
    pub(crate) fn journal_kind(&mut self, node: NodeId, kinds: ChangeKinds) {
        if let Some(doc) = self.journal_doc(node) {
            if let Some(e) = self.journal_entry(doc, node) {
                e.kinds |= kinds;
            }
        }
    }

    /// Records `el` before a mutation of its `(ns, name)` attribute.
    pub(crate) fn journal_attr(&mut self, el: NodeId, ns: AttrNamespace, name: &str) {
        let Some(doc) = self.journal_doc(el) else { return };
        let seen = self.journal_peek(doc, el).is_some_and(|e| e.attr(ns, name).is_some());
        let old = if seen { None } else { self.element_data(el).and_then(|e| e.attr_ns(ns, name)).map(Box::from) };
        if ns == AttrNamespace::None && name == "slot" {
            self.journal_slottable(doc, el);
        }
        if ns == AttrNamespace::None && name == "name" && self.is_element(el, crate::Namespace::Html, "slot") {
            self.journal_slot_tree(doc, el);
            self.journal_kind(el, ChangeKinds::SLOT_ASSIGNMENT);
        }
        let Some(e) = self.journal_entry(doc, el) else { return };
        e.kinds |= ChangeKinds::ATTR;
        if !seen {
            e.attrs.push(AttrChange { ns, name: name.into(), old, new: None });
        }
    }

    /// Records `el` before its pseudo-class state becomes `next`.
    pub(crate) fn journal_pseudo(&mut self, el: NodeId, next: PseudoState) {
        let Some(doc) = self.journal_doc(el) else { return };
        let Some(now) = self.element_data(el).map(|e| e.pseudo).filter(|&now| now != next) else { return };
        let Some(e) = self.journal_entry(doc, el) else { return };
        if !e.kinds.contains(ChangeKinds::PSEUDO) {
            e.kinds |= ChangeKinds::PSEUDO;
            e.old_pseudo = now;
        }
        e.pseudo_toggled.insert(PseudoState(now.0 ^ next.0));
    }

    /// Records a text node before its data changes.
    pub(crate) fn journal_text(&mut self, node: NodeId) {
        let Some(doc) = self.journal_doc(node) else { return };
        let Some(empty) = self.node(node).filter(|n| n.is_text()).map(|n| text_empty(&n.data)) else { return };
        let Some(e) = self.journal_entry(doc, node) else { return };
        if !e.kinds.contains(ChangeKinds::TEXT) {
            e.kinds |= ChangeKinds::TEXT;
            e.old_text_empty = empty;
        }
    }

    /// Records the slottable `node` before its assigned slot can change.
    pub(crate) fn journal_slottable(&mut self, doc: NodeId, node: NodeId) {
        if self.journal_peek(doc, node).is_some_and(|e| e.kinds.contains(ChangeKinds::ASSIGNED_SLOT)) {
            return;
        }
        let old = self.assigned_slot(node);
        let host = self.parent(node).filter(|&p| self.shadow_root(p).is_some());
        if let Some(e) = self.journal_entry(doc, node) {
            e.kinds |= ChangeKinds::ASSIGNED_SLOT;
            e.old_slot = old;
        }
        if let Some(slot) = old {
            self.journal_kind(slot, ChangeKinds::SLOT_ASSIGNMENT);
        }
        if let Some(host) = host {
            self.journal_kind(host, ChangeKinds::SLOTS_REDISTRIBUTED);
        }
    }

    /// Records `slot` and every slottable it loses or gains before its
    /// manual assignment becomes `nodes`.
    pub(crate) fn journal_assignment(&mut self, slot: NodeId, nodes: &[NodeId]) {
        let Some(doc) = self.journal_doc(slot) else { return };
        let prev = self.manual_slots.get(&slot).cloned().unwrap_or_default();
        for &n in prev.iter().chain(nodes) {
            if self.journal_doc(n) == Some(doc) && self.is_slottable_node(n) {
                self.journal_slottable(doc, n);
            }
        }
        self.journal_kind(slot, ChangeKinds::SLOT_ASSIGNMENT);
    }

    fn is_slottable_node(&self, n: NodeId) -> bool {
        self.node(n).is_some_and(|n| n.is_element() || n.is_text())
    }

    /// A subtree that may carry a `<slot>` in or out of a shadow tree.
    fn may_hold_slot(&self, n: NodeId) -> bool {
        self.node(n).is_some_and(|node| node.is_element() && (node.first_child.is_some() || self.is_element(n, crate::Namespace::Html, "slot")))
    }

    /// Records that the slots of the shadow tree holding `node` may distribute
    /// their host's children anew.
    fn journal_slot_tree(&mut self, doc: NodeId, node: NodeId) {
        if let Some(host) = self.shadow_host(self.subtree_root(node)) {
            if self.journal_doc(host) == Some(doc) {
                self.journal_kind(host, ChangeKinds::SLOTS_REDISTRIBUTED);
            }
        }
    }

    /// Records `child` before it is unlinked from `parent`, where it sits
    /// between `prev` and `next`.
    pub(crate) fn journal_unlink(&mut self, parent: NodeId, child: NodeId, prev: Option<NodeId>, next: Option<NodeId>) {
        let Some(doc) = self.journal_doc(parent) else { return };
        if !self.is_slottable_node(child) {
            return;
        }
        if self.shadow_root(parent).is_some() {
            self.journal_slottable(doc, child);
        }
        if self.may_hold_slot(child) {
            self.journal_slot_tree(doc, parent);
        }
        let fresh = !self.journal_peek(doc, child).is_some_and(|e| e.kinds.contains(ChangeKinds::STRUCTURE));
        let ancestry = if fresh {
            std::iter::once(parent).chain(std::iter::successors(self.composed_parent(parent), |&n| self.composed_parent(n))).collect()
        } else {
            Box::default()
        };
        if let Some(e) = self.journal_entry(doc, child) {
            if fresh {
                e.kinds |= ChangeKinds::STRUCTURE;
                e.old_position = Some(TreePosition { parent, prev_sibling: prev, next_sibling: next });
                e.old_ancestry = ancestry;
            }
        }
        self.journal_kind(parent, ChangeKinds::CHILDREN);
    }

    /// Records `child` after it was linked under `parent`.
    pub(crate) fn journal_link(&mut self, parent: NodeId, child: NodeId) {
        let Some(doc) = self.journal_doc(parent) else { return };
        if !self.is_slottable_node(child) {
            return;
        }
        if self.shadow_root(parent).is_some() && !self.journal_peek(doc, child).is_some_and(|e| e.kinds.contains(ChangeKinds::ASSIGNED_SLOT)) {
            // A node that was in no host before has no old slot.
            let host = parent;
            if let Some(e) = self.journal_entry(doc, child) {
                e.kinds |= ChangeKinds::ASSIGNED_SLOT;
                e.old_slot = None;
            }
            self.journal_kind(host, ChangeKinds::SLOTS_REDISTRIBUTED);
        }
        if self.may_hold_slot(child) {
            self.journal_slot_tree(doc, parent);
        }
        if let Some(e) = self.journal_entry(doc, child) {
            // Parentless before the link, so outside the document if this is its first move.
            e.kinds |= ChangeKinds::STRUCTURE;
        }
        self.journal_kind(parent, ChangeKinds::CHILDREN);
    }

    /// Drops the entries of a node being freed. One that was in its document
    /// before the epoch leaves a tombstone with its old position.
    pub(crate) fn journal_forget(&mut self, node: NodeId) {
        if self.journal.docs.is_empty() {
            return;
        }
        if let Some(at) = self.journal.docs.iter().position(|(d, _)| *d == node) {
            self.journal.docs.swap_remove(at);
            return;
        }
        for (_, journal) in &mut self.journal.docs {
            if let Some(mut change) = journal.open.take(node) {
                if change.old_position.is_some() {
                    change.kinds |= ChangeKinds::FREED;
                    journal.open.removed.push(change);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ChangeKinds as K;
    use crate::node::{AttrNamespace, Namespace, PseudoState, ShadowMode};
    use crate::soa::node_journal::*;
    use crate::{Dom, HtmlParser, NodeId};

    /// A parsed document with the journal on and its first (full) epoch taken in.
    fn journaled(html: &str) -> (Dom, NodeId) {
        let (mut dom, doc) = HtmlParser::parse_document(html);
        dom.enable_change_journal();
        let first = dom.seal_journal(doc).unwrap();
        assert!(dom.sealed_journal(doc).unwrap().is_full(), "the first epoch has no baseline");
        assert!(dom.accept_journal(doc, first));
        (dom, doc)
    }

    fn by_id(dom: &Dom, doc: NodeId, id: &str) -> NodeId {
        dom.get_element_by_id(doc, id).expect(id)
    }

    #[test]
    fn journal_is_off_until_enabled_and_starts_full() {
        let (mut dom, doc) = HtmlParser::parse_document("<div id=a></div>");
        let a = by_id(&dom, doc, "a");
        dom.set_attr(a, "class", "x");
        assert_eq!(dom.seal_journal(doc), None, "a disabled journal seals nothing");
        assert!(dom.open_journal(doc).is_none());
        dom.enable_change_journal();
        dom.set_attr(a, "class", "y");
        let epoch = dom.seal_journal(doc).unwrap();
        let batch = dom.sealed_journal(doc).unwrap();
        assert!(batch.is_full() && batch.changes().is_empty() && batch.epoch() == epoch);
    }

    #[test]
    fn repeated_mutation_of_one_node_stays_one_entry_with_first_old_and_final_new() {
        let (mut dom, doc) = journaled("<div id=a class=start title=t></div>");
        let a = by_id(&dom, doc, "a");
        for i in 0..10_000 {
            dom.set_attr(a, "class", &format!("c{i}"));
            dom.set_pseudo_state(a, PseudoState::HOVER, i % 2 == 0);
        }
        dom.set_attr_ns(a, AttrNamespace::XLink, "href", "#x");
        dom.remove_attr(a, "title");
        let open = dom.open_journal(doc).unwrap();
        let change = open.get(a).unwrap();
        assert_eq!((open.len(), change.attrs.len()), (1, 3), "coalesced: one entry, one record per attribute");
        assert!(change.attrs.capacity() <= 4, "no growth with the number of mutations");
        assert_eq!(change.old_classes().unwrap().collect::<Vec<_>>(), ["start"]);
        assert_eq!(change.attr(AttrNamespace::XLink, "href").unwrap().old, None);
        let epoch = dom.seal_journal(doc).unwrap();
        let change = dom.sealed_journal(doc).unwrap().get(a).unwrap();
        assert_eq!(change.new_classes().unwrap().collect::<Vec<_>>(), ["c9999"]);
        assert_eq!(change.attr(AttrNamespace::None, "title").map(|t| (t.old.as_deref(), t.new.as_deref())), Some((Some("t"), None)));
        assert_eq!(change.attr(AttrNamespace::XLink, "href").unwrap().new.as_deref(), Some("#x"));
        assert_eq!((change.old_pseudo, change.new_pseudo), (PseudoState::default(), PseudoState::default()));
        assert_eq!(change.pseudo_toggled, PseudoState::HOVER, "a transition that flipped back is still recorded");
        assert!(change.pseudo_changed() == PseudoState::default() && change.kinds.contains(K::ATTR | K::PSEUDO));
        assert!(dom.accept_journal(doc, epoch));
        assert!(dom.open_journal(doc).unwrap().is_empty() && dom.sealed_journal(doc).is_none());
        // A runtime-driven state set to what it already is records nothing.
        assert!(!dom.set_pseudo_state_direct(a, PseudoState::HOVER, false));
        assert!(dom.open_journal(doc).unwrap().is_empty());
        assert!(dom.set_pseudo_state_direct(a, PseudoState::FOCUS, true));
        assert_eq!(dom.open_journal(doc).unwrap().get(a).map(|c| c.pseudo_toggled), Some(PseudoState::FOCUS));
    }

    #[test]
    fn two_thousand_inserted_nodes_are_listed_one_by_one_and_never_go_full() {
        let (mut dom, doc) = journaled("<div id=contents></div>");
        let contents = by_id(&dom, doc, "contents");
        let mut inserted = Vec::new();
        for i in 0..2_000 {
            let comment = dom.create_element(Namespace::Html, "ytd-comment");
            dom.set_attr(comment, "class", &format!("c{i}"));
            let text = dom.create_text("hi");
            dom.append_child(comment, text).unwrap();
            dom.append_child(contents, comment).unwrap();
            inserted.push(comment);
        }
        let epoch = dom.seal_journal(doc).unwrap();
        let batch = dom.sealed_journal(doc).unwrap();
        assert!(!batch.is_full(), "no budget turns a large insertion into a whole-document rebuild");
        assert_eq!(batch.changes().len(), 2_001, "each inserted root plus their parent");
        assert!(batch.get(contents).unwrap().kinds.contains(K::CHILDREN));
        let last = batch.get(inserted[1_999]).unwrap();
        assert!(last.inserted() && last.attrs.is_empty(), "a fresh subtree carries no attribute history");
        assert_eq!(last.new_position.unwrap().prev_sibling, Some(inserted[1_998]));
        assert_eq!(*last.new_ancestry.first().unwrap(), contents);
        assert_eq!(*last.new_ancestry.last().unwrap(), doc);
        assert!(batch.get(dom.first_child(inserted[0]).unwrap()).is_none(), "descendants of an inserted root are fresh");
        assert!(dom.accept_journal(doc, epoch));
    }

    #[test]
    fn mutations_during_reconciliation_survive_into_the_next_epoch() {
        let (mut dom, doc) = journaled("<p id=a class=one>t</p><p id=b></p>");
        let (a, b) = (by_id(&dom, doc, "a"), by_id(&dom, doc, "b"));
        dom.set_attr(a, "class", "two");
        let sealed = dom.seal_journal(doc).unwrap();
        // Reconciliation runs; a script-visible mutation lands meanwhile.
        dom.set_attr(a, "class", "three");
        dom.set_attr(b, "hidden", "");
        assert_eq!(dom.journal_epoch(doc).map(|e| e > sealed), Some(true));
        let s = dom.sealed_journal(doc).unwrap().get(a).unwrap();
        assert_eq!((s.attrs[0].old.as_deref(), s.attrs[0].new.as_deref()), (Some("one"), Some("two")), "the sealed batch is immutable");
        assert!(dom.sealed_journal(doc).unwrap().get(b).is_none());
        assert!(!dom.accept_journal(doc, crate::JournalEpoch(sealed.0 + 1)), "only the sealed epoch is accepted");
        assert!(dom.accept_journal(doc, sealed));
        let open = dom.open_journal(doc).unwrap();
        assert_eq!(open.get(a).unwrap().attrs[0].old.as_deref(), Some("two"), "the next epoch starts where the sealed one ended");
        assert!(open.get(b).is_some());
        // A reconciliation that fails gives its epoch back, older first-old values first.
        let again = dom.seal_journal(doc).unwrap();
        dom.set_attr(a, "class", "four");
        dom.set_attr(a, "lang", "en");
        assert!(dom.requeue_journal(doc, again));
        let open = dom.open_journal(doc).unwrap();
        let entry = open.get(a).unwrap();
        assert_eq!(entry.attr(AttrNamespace::None, "class").unwrap().old.as_deref(), Some("two"));
        assert_eq!(entry.attr(AttrNamespace::None, "lang").unwrap().old, None);
        assert_eq!(open.len(), 2);
        // Sealing again with an epoch outstanding loses nothing either.
        let first = dom.seal_journal(doc).unwrap();
        dom.set_attr(b, "class", "late");
        let second = dom.seal_journal(doc).unwrap();
        assert!(second > first && !dom.accept_journal(doc, first) && dom.accept_journal(doc, second));
        assert!(dom.open_journal(doc).unwrap().is_empty());
    }

    #[test]
    fn moves_keep_old_and_new_ancestry_and_freed_nodes_leave_tombstones() {
        let (mut dom, doc) = journaled("<div id=x><span id=s>t</span><i id=i></i></div><div id=y><b id=t></b></div>");
        let [x, s, i, y, t] = ["x", "s", "i", "y", "t"].map(|id| by_id(&dom, doc, id));
        dom.append_child(t, s).unwrap();
        dom.append_child(y, s).unwrap();
        dom.detach(i);
        dom.free_subtree(i);
        let reused = dom.create_element(Namespace::Html, "em");
        dom.append_child(x, reused).unwrap();
        let epoch = dom.seal_journal(doc).unwrap();
        let batch = dom.sealed_journal(doc).unwrap();
        let moved = batch.get(s).unwrap();
        assert!(moved.moved());
        assert_eq!(moved.old_position.unwrap().parent, x, "the first old position, not the intermediate one");
        assert_eq!(moved.old_position.unwrap().next_sibling, Some(i));
        assert_eq!(&*moved.old_ancestry, &[x, dom.parent(x).unwrap(), dom.parent(dom.parent(x).unwrap()).unwrap(), doc]);
        assert_eq!(moved.new_ancestry[0], y);
        assert!(batch.get(x).unwrap().kinds.contains(K::CHILDREN) && batch.get(t).unwrap().kinds.contains(K::CHILDREN));
        let tomb = batch.removed().iter().find(|c| c.node() == i).unwrap();
        assert!(tomb.kinds.contains(K::FREED | K::STRUCTURE) && tomb.old_position.unwrap().parent == x);
        if reused == i {
            assert_ne!(batch.get(reused).unwrap().handle, tomb.handle, "a reused slot is another node");
        }
        assert!(batch.get(reused).unwrap().inserted());
        assert!(dom.accept_journal(doc, epoch));
    }

    #[test]
    fn inert_parsing_and_detached_trees_record_nothing() {
        let (mut dom, doc) = journaled("<div id=a></div>");
        let a = by_id(&dom, doc, "a");
        let fragment = HtmlParser::parse_fragment(&mut dom, "div", Namespace::Html, "<p class=x>one</p><p>two</p>");
        let card = dom.create_element(Namespace::Html, "section");
        dom.set_attr(card, "class", "card");
        let inner = dom.create_element(Namespace::Html, "b");
        dom.append_child(card, inner).unwrap();
        dom.set_pseudo_state(inner, PseudoState::HOVER, true);
        assert!(dom.open_journal(doc).unwrap().is_empty(), "scaffolding and detached work are not the document's");
        dom.append_child(a, fragment).unwrap();
        dom.append_child(a, card).unwrap();
        let open = dom.open_journal(doc).unwrap();
        assert_eq!(open.len(), 4, "the two fragment children, the card and their parent");
        assert!(open.get(card).unwrap().attrs.is_empty() && open.get(inner).is_none());
    }

    #[test]
    fn slot_redistribution_text_and_shadow_changes_are_recorded() {
        let (mut dom, doc) = journaled("<div id=h><b id=c slot=one>x</b></div>");
        let (h, c) = (by_id(&dom, doc, "h"), by_id(&dom, doc, "c"));
        let root = dom.attach_shadow(h, ShadowMode::Open, false).unwrap();
        let (one, two) = (dom.create_element(Namespace::Html, "slot"), dom.create_element(Namespace::Html, "slot"));
        dom.set_attr(one, "name", "one");
        dom.set_attr(two, "name", "two");
        dom.append_child(root, one).unwrap();
        dom.append_child(root, two).unwrap();
        let epoch = dom.seal_journal(doc).unwrap();
        assert!(dom.sealed_journal(doc).unwrap().get(h).unwrap().kinds.contains(K::SHADOW_ROOT | K::SLOTS_REDISTRIBUTED));
        dom.accept_journal(doc, epoch);
        dom.set_attr(c, "slot", "two");
        let text = dom.first_child(c).unwrap();
        dom.set_character_data(text, "");
        let epoch = dom.seal_journal(doc).unwrap();
        let batch = dom.sealed_journal(doc).unwrap();
        let moved = batch.get(c).unwrap();
        assert_eq!((moved.old_slot, moved.new_slot), (Some(one), Some(two)), "redistribution between slots");
        assert!(batch.get(one).unwrap().kinds.contains(K::SLOT_ASSIGNMENT));
        assert!(batch.get(two).unwrap().kinds.contains(K::SLOT_ASSIGNMENT), "the slot that took it over");
        assert!(batch.get(h).unwrap().kinds.contains(K::SLOTS_REDISTRIBUTED));
        let t = batch.get(text).unwrap();
        assert!(t.kinds.contains(K::TEXT) && !t.old_text_empty && t.new_text_empty);
        dom.accept_journal(doc, epoch);
        dom.assign_slot(two, &[]);
        dom.set_attr(two, "name", "renamed");
        let batch = dom.open_journal(doc).unwrap();
        assert!(batch.get(two).unwrap().kinds.contains(K::SLOT_ASSIGNMENT | K::ATTR));
    }

    #[test]
    fn journal_bits_mark_open_then_sealed_epochs_apart_from_restyle_bits() {
        let (mut dom, doc) = journaled("<div id=a><p id=p><span id=s></span></p></div><div id=b></div>");
        let [a, p, s, b] = ["a", "p", "s", "b"].map(|id| by_id(&dom, doc, id));
        dom.clear_all_dirty_bits();
        dom.set_attr(s, "class", "x");
        assert_eq!(dom.journal_bits(s), OPEN_SELF);
        assert!(dom.journal_bits(p) & OPEN_DESCENDANTS != 0 && dom.journal_bits(a) & OPEN_DESCENDANTS != 0);
        assert_eq!(dom.journal_bits(b), 0);
        dom.clear_all_dirty_bits();
        assert_eq!(dom.journal_bits(s), OPEN_SELF, "a restyle clearing its bits leaves the journal's");
        assert_eq!(dom.dirty_bits(s), 0);
        let epoch = dom.seal_journal(doc).unwrap();
        assert_eq!(dom.journal_bits(s), SEALED_SELF);
        assert_eq!(dom.journal_bits(a), SEALED_DESCENDANTS);
        assert_eq!(dom.journal_bits(doc), SEALED_DESCENDANTS);
        dom.set_attr(b, "class", "y");
        assert_eq!(dom.journal_bits(b), OPEN_SELF);
        assert_eq!(dom.journal_bits(doc), SEALED_DESCENDANTS | OPEN_DESCENDANTS, "both epochs mark the root");
        assert!(dom.accept_journal(doc, epoch));
        assert_eq!((dom.journal_bits(s), dom.journal_bits(a)), (0, 0));
        assert_eq!(dom.journal_bits(doc), OPEN_DESCENDANTS);
        assert_eq!(dom.dirty_bits(b) & crate::DIRTY_SELF, crate::DIRTY_SELF, "restyle bits are marked as before");
    }
}
