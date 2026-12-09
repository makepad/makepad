//! The arena tree: node storage, tree mutations with the DOM standard's
//! validity rules, attributes and the id index.
//!
//! Every walk in this file is a loop over the intrusive links, so the depth
//! of a tree never reaches the call stack.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::atom::{AtomId, DomAtomTable};
use crate::dirty::{DirtyAttrSet, DirtyTreeSet, DomDirtyFlags, InDocCache};
use crate::events::{EventState, MutationKind, MutationRecord};
use crate::node::{
    is_form_associated, DoctypeData, DomError, ElementData, FormControlState, Namespace, Node, NodeData,
    NodeId, PseudoState, QuirksMode,
};
use crate::snapshot::ElementSnapshotStore;
use crate::soa::node_dirty::{DIRTY_ATTR, DIRTY_DESCENDANTS, DIRTY_PSEUDO, DIRTY_SELF, DIRTY_TEXT};
use crate::soa::DomSoa;

/// The next [`Dom::dom_id`]: every arena of the process gets its own.
static NEXT_DOM_ID: AtomicU64 = AtomicU64::new(1);

/// An arena of DOM nodes. One arena can hold several documents and any number
/// of detached subtrees.
#[derive(Debug)]
pub struct Dom {
    /// Slot 0 is never used, so a `NodeId` is never zero.
    pub(crate) nodes: Vec<Option<Node>>,
    pub(crate) free: Vec<NodeId>,
    /// Interned names; `soa.tag_atoms` holds each element's tag atom.
    pub(crate) atoms: DomAtomTable,
    /// Hot per-slot arrays, as long as `nodes`.
    pub(crate) soa: DomSoa,
    /// Pre-mutation snapshots of the elements mutated since the last take.
    pub(crate) element_snapshots: ElementSnapshotStore,
    /// Counts tree, attribute and character data mutations.
    pub(crate) generation: u64,
    /// This arena's process-wide identity ([`Self::dom_id`]).
    dom_id: u64,
    /// Counts links and unlinks only ([`Self::tree_generation`]).
    pub(crate) tree_generation: u64,
    /// What the mutations since the last `take_dirty_flags` may have changed.
    pub(crate) dirty_flags: DomDirtyFlags,
    /// The elements whose attributes or state alone changed since the last `take_dirty`.
    pub(crate) dirty_attr_nodes: DirtyAttrSet,
    /// Parent elements whose children or direct text changed since the last `take_dirty`.
    pub(crate) dirty_tree_parents: DirtyTreeSet,
    /// True once the host runtime maintains `PseudoState::FOCUS_WITHIN` along ancestor chains.
    focus_within_tracked: bool,
    /// Which slots are in one document's host-including tree, rebuilt lazily.
    pub(crate) in_doc: InDocCache,
    /// Elements by their `id` attribute, connected or not. A lookup keeps the
    /// ones under the asked root, so connecting and disconnecting a subtree
    /// costs the index nothing.
    pub(crate) id_index: HashMap<String, Vec<NodeId>>,
    /// Manual slot assignments (`slot` -> manually assigned slottables in order).
    pub(crate) manual_slots: HashMap<NodeId, Vec<NodeId>>,
    /// Reverse index for manual slot assignments (`slottable` -> `slot`).
    pub(crate) manual_slot_of: HashMap<NodeId, NodeId>,
    pub(crate) events: EventState,
}

impl Dom {
    /// A new arena holding one empty document.
    pub fn new_document() -> (Self, NodeId) {
        let mut dom = Dom {
            nodes: vec![None],
            free: Vec::new(),
            atoms: DomAtomTable::new(),
            soa: DomSoa::new(),
            element_snapshots: ElementSnapshotStore::default(),
            generation: 0,
            dom_id: NEXT_DOM_ID.fetch_add(1, Ordering::Relaxed),
            tree_generation: 0,
            dirty_flags: DomDirtyFlags::ALL,
            dirty_attr_nodes: DirtyAttrSet::overflowed(),
            dirty_tree_parents: DirtyTreeSet::overflowed(),
            focus_within_tracked: false,
            in_doc: InDocCache::default(),
            id_index: HashMap::new(),
            manual_slots: HashMap::new(),
            manual_slot_of: HashMap::new(),
            events: EventState::default(),
        };
        let doc = dom.create_document();
        (dom, doc)
    }

    pub(crate) fn alloc(&mut self, data: NodeData) -> NodeId {
        let tag = match &data {
            NodeData::Element(e) => self.atoms.intern(&e.tag),
            _ => AtomId::NONE,
        };
        let node = Node::new(data);
        if let Some(id) = self.free.pop() {
            self.in_doc.forget_slot(id.index());
            self.nodes[id.index()] = Some(node);
            self.soa.reset(id.index(), tag);
            return id;
        }
        let id = NodeId::from_index(self.nodes.len()).expect("DOM arena holds at most u32::MAX nodes");
        self.nodes.push(Some(node));
        self.soa.push(tag);
        id
    }

    /// A further document in the same arena.
    pub fn create_document(&mut self) -> NodeId {
        self.alloc(NodeData::Document { quirks_mode: QuirksMode::NoQuirks })
    }

    /// A detached element. An HTML `template` gets its content fragment.
    pub fn create_element(&mut self, ns: Namespace, tag: &str) -> NodeId {
        let html = ns == Namespace::Html;
        let el = self.alloc(NodeData::Element(ElementData {
            ns,
            tag: tag.to_string(),
            attrs: Vec::new(),
            classes: Vec::new(),
            pseudo: PseudoState::default(),
            form: (html && is_form_associated(tag)).then(FormControlState::default),
            template_content: None,
            parser_inserted: false,
            already_started: false,
            shadow_root: None,
            custom_defined: false,
        }));
        if html && tag == "template" {
            let content = self.alloc(NodeData::Fragment { host: Some(el) });
            if let Some(data) = self.element_mut(el) {
                data.template_content = Some(content);
            }
        }
        el
    }

    pub fn create_text(&mut self, data: &str) -> NodeId {
        self.alloc(NodeData::Text(data.to_string()))
    }

    pub fn create_comment(&mut self, data: &str) -> NodeId {
        self.alloc(NodeData::Comment(data.to_string()))
    }

    pub fn create_fragment(&mut self) -> NodeId {
        self.alloc(NodeData::Fragment { host: None })
    }

    pub fn create_doctype(&mut self, name: &str, public_id: &str, system_id: &str) -> NodeId {
        self.alloc(NodeData::Doctype(DoctypeData {
            name: name.to_string(),
            public_id: public_id.to_string(),
            system_id: system_id.to_string(),
        }))
    }

    // ----- read access -----

    /// The node behind an id, or `None` for an id that names no live node.
    #[inline]
    pub fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id.index()).and_then(Option::as_ref)
    }

    fn node_mut(&mut self, id: NodeId) -> Option<&mut Node> {
        self.nodes.get_mut(id.index()).and_then(Option::as_mut)
    }

    #[inline]
    pub fn parent(&self, id: NodeId) -> Option<NodeId> { self.node(id)?.parent }

    #[inline]
    pub fn first_child(&self, id: NodeId) -> Option<NodeId> { self.node(id)?.first_child }

    #[inline]
    pub fn last_child(&self, id: NodeId) -> Option<NodeId> { self.node(id)?.last_child }

    #[inline]
    pub fn prev_sibling(&self, id: NodeId) -> Option<NodeId> { self.node(id)?.prev_sibling }

    #[inline]
    pub fn next_sibling(&self, id: NodeId) -> Option<NodeId> { self.node(id)?.next_sibling }

    #[inline]
    pub fn element_data(&self, id: NodeId) -> Option<&ElementData> { self.node(id)?.as_element() }

    pub(crate) fn element_mut(&mut self, id: NodeId) -> Option<&mut ElementData> {
        match &mut self.node_mut(id)?.data {
            NodeData::Element(e) => Some(e),
            _ => None,
        }
    }

    /// True for an element of this namespace and local name.
    #[inline]
    pub fn is_element(&self, id: NodeId, ns: Namespace, tag: &str) -> bool {
        self.element_data(id).is_some_and(|e| e.ns == ns && e.tag == tag)
    }

    /// The data of a text or comment node.
    #[inline]
    pub fn character_data(&self, id: NodeId) -> Option<&str> { self.node(id)?.character_data() }

    /// The content fragment of an HTML `template` element.
    #[inline]
    pub fn template_content(&self, el: NodeId) -> Option<NodeId> { self.element_data(el)?.template_content }

    /// The children of a node, first to last.
    pub fn children(&self, id: NodeId) -> Children<'_> {
        Children { dom: self, next: self.first_child(id) }
    }

    /// The parent, its parent and so on, up to the root.
    pub fn ancestors(&self, id: NodeId) -> Ancestors<'_> {
        Ancestors { dom: self, next: self.parent(id) }
    }

    /// Every node below `root` in tree order, `root` itself left out.
    pub fn descendants(&self, root: NodeId) -> Descendants<'_> {
        Descendants { dom: self, root, next: self.first_child(root) }
    }

    /// The node after `node` in a preorder walk of the subtree under `root`.
    pub fn next_in_tree_order(&self, root: NodeId, node: NodeId) -> Option<NodeId> {
        if let Some(child) = self.first_child(node) {
            return Some(child);
        }
        let mut n = node;
        loop {
            if n == root {
                return None;
            }
            if let Some(sibling) = self.next_sibling(n) {
                return Some(sibling);
            }
            n = self.parent(n)?;
        }
    }

    /// True when `node` is `ancestor` or below it.
    pub fn contains(&self, ancestor: NodeId, node: NodeId) -> bool {
        let mut n = Some(node);
        while let Some(id) = n {
            if id == ancestor {
                return true;
            }
            n = self.parent(id);
        }
        false
    }

    /// The topmost ancestor of a node, or the node itself when it has no
    /// parent. A template's content fragment is the root of its own tree.
    #[inline]
    pub fn subtree_root(&self, node: NodeId) -> NodeId {
        let mut n = node;
        while let Some(parent) = self.parent(n) {
            n = parent;
        }
        n
    }

    /// True when `node` is in the tree whose root is `doc`, or in a shadow
    /// tree whose host is (shadow-including).
    pub fn is_connected(&self, doc: NodeId, node: NodeId) -> bool {
        self.node(node).is_some() && self.composed_root(node) == doc
    }

    /// A counter that grows on every tree, attribute or text mutation.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// This arena's identity, unique among the arenas of the process: with a [`NodeId`] it
    /// names one node across every document, shadow tree and arena.
    #[inline]
    pub fn dom_id(&self) -> u64 {
        self.dom_id
    }

    /// A counter that grows on every link and unlink of a node (insertion, removal, move,
    /// fragment insertion, `free_subtree`), and on nothing else: attribute, state and text
    /// edits leave it, and it never goes back (`restore_dirty` keeps it), so a value names one
    /// shape of every child list. Element tag names never change.
    #[inline]
    pub fn tree_generation(&self) -> u64 {
        self.tree_generation
    }

    /// The number of arena slots, live or free (slot 0 included).
    pub fn slot_count(&self) -> usize {
        self.nodes.len()
    }

    /// The number of live nodes in the arena.
    pub fn node_count(&self) -> usize {
        self.nodes.len() - 1 - self.free.len()
    }

    pub fn quirks_mode(&self, doc: NodeId) -> QuirksMode {
        match self.node(doc).map(|n| &n.data) {
            Some(NodeData::Document { quirks_mode }) => *quirks_mode,
            _ => QuirksMode::NoQuirks,
        }
    }

    pub fn set_quirks_mode(&mut self, doc: NodeId, mode: QuirksMode) {
        if let Some(NodeData::Document { quirks_mode }) = self.node_mut(doc).map(|n| &mut n.data) {
            *quirks_mode = mode;
        }
    }

    /// The document's root element.
    pub fn document_element(&self, doc: NodeId) -> Option<NodeId> {
        self.children(doc).find(|&c| self.element_data(c).is_some())
    }

    /// The concatenated data of the text nodes below an element or fragment;
    /// the own data of a text or comment node; empty for other nodes.
    pub fn text_content(&self, node: NodeId) -> String {
        let Some(n) = self.node(node) else {
            return String::new();
        };
        match &n.data {
            NodeData::Text(s) | NodeData::Comment(s) => s.clone(),
            NodeData::Element(_) | NodeData::Fragment { .. } | NodeData::ShadowRoot { .. } => {
                let mut out = String::new();
                for d in self.descendants(node) {
                    if let Some(NodeData::Text(s)) = self.node(d).map(|n| &n.data) {
                        out.push_str(s);
                    }
                }
                out
            }
            NodeData::Document { .. } | NodeData::Doctype(_) => String::new(),
        }
    }

    /// True when `a` comes before `b` in tree order. Both must share a root.
    pub fn precedes(&self, a: NodeId, b: NodeId) -> bool {
        if a == b {
            return false;
        }
        let path = |n: NodeId| {
            let mut p: Vec<NodeId> = std::iter::once(n).chain(self.ancestors(n)).collect();
            p.reverse();
            p
        };
        let (pa, pb) = (path(a), path(b));
        let common = pa.iter().zip(&pb).take_while(|(x, y)| x == y).count();
        if common == 0 {
            return false;
        }
        match (pa.get(common), pb.get(common)) {
            (None, _) => true,
            (_, None) => false,
            (Some(&ca), Some(&cb)) => {
                let mut n = self.next_sibling(ca);
                while let Some(id) = n {
                    if id == cb {
                        return true;
                    }
                    n = self.next_sibling(id);
                }
                false
            }
        }
    }

    // ----- tree mutation -----

    pub fn append_child(&mut self, parent: NodeId, child: NodeId) -> Result<(), DomError> {
        self.insert_before(parent, child, None)
    }

    /// Inserts `child` into `parent` before `reference`, or as the last child
    /// when `reference` is `None`. A child that has a parent moves; a
    /// document fragment gives up all its children in one step.
    pub fn insert_before(
        &mut self,
        parent: NodeId,
        child: NodeId,
        reference: Option<NodeId>,
    ) -> Result<(), DomError> {
        self.ensure_insert_valid(parent, child, reference)?;
        let mut reference = reference;
        if reference == Some(child) {
            reference = self.next_sibling(child);
        }
        let observed = self.events.has_observers();
        let moved: Vec<NodeId> = if self.node(child).is_some_and(Node::is_fragment_like) {
            let nodes: Vec<NodeId> = self.children(child).collect();
            for &n in &nodes {
                self.unlink(n);
            }
            if observed && !nodes.is_empty() {
                self.queue_mutation(MutationRecord {
                    removed_nodes: nodes.clone(),
                    ..MutationRecord::new(MutationKind::ChildList, child)
                });
            }
            nodes
        } else {
            if self.parent(child).is_some() {
                self.detach(child);
            }
            vec![child]
        };
        let previous = match reference {
            Some(r) => self.prev_sibling(r),
            None => self.last_child(parent),
        };
        for &n in &moved {
            self.link(parent, n, reference);
        }
        self.bump_flags(DomDirtyFlags::TREE);
        if observed && !moved.is_empty() {
            self.queue_mutation(MutationRecord {
                added_nodes: moved,
                previous_sibling: previous,
                next_sibling: reference,
                ..MutationRecord::new(MutationKind::ChildList, parent)
            });
        }
        Ok(())
    }

    pub fn remove_child(&mut self, parent: NodeId, child: NodeId) -> Result<(), DomError> {
        if self.node(parent).is_none() || self.node(child).is_none() {
            return Err(DomError::InvalidNode);
        }
        if self.parent(child) != Some(parent) {
            return Err(DomError::NotFound);
        }
        self.detach(child);
        Ok(())
    }

    /// Like [`Self::remove_child`], additionally attaching transient mutation
    /// observers to `child` per WHATWG DOM §4.3.2.
    pub fn remove_child_with_transient(&mut self, parent: NodeId, child: NodeId) -> Result<(), DomError> {
        if self.node(parent).is_none() || self.node(child).is_none() {
            return Err(DomError::InvalidNode);
        }
        if self.parent(child) != Some(parent) {
            return Err(DomError::NotFound);
        }
        self.detach_with_transient(child);
        Ok(())
    }

    /// Takes a node out of its parent, if it has one, and attaches transient
    /// mutation observers (WHATWG DOM §4.3.2). Callers must invoke
    /// [`Self::clear_transient_observers`] after delivering records.
    pub fn detach_with_transient(&mut self, child: NodeId) {
        let Some(parent) = self.parent(child) else {
            return;
        };
        let record = self.events.has_observers().then(|| {
            self.attach_transient_observers(child, parent);
            MutationRecord {
                removed_nodes: vec![child],
                previous_sibling: self.prev_sibling(child),
                next_sibling: self.next_sibling(child),
                ..MutationRecord::new(MutationKind::ChildList, parent)
            }
        });
        self.unlink(child);
        self.bump_flags(DomDirtyFlags::TREE);
        if let Some(record) = record {
            self.queue_mutation(record);
        }
    }

    /// Takes a node out of its parent, if it has one.
    pub fn detach(&mut self, child: NodeId) {
        let Some(parent) = self.parent(child) else {
            return;
        };
        let record = self.events.has_observers().then(|| MutationRecord {
            removed_nodes: vec![child],
            previous_sibling: self.prev_sibling(child),
            next_sibling: self.next_sibling(child),
            ..MutationRecord::new(MutationKind::ChildList, parent)
        });
        self.unlink(child);
        self.bump_flags(DomDirtyFlags::TREE);
        if let Some(record) = record {
            self.queue_mutation(record);
        }
    }

    /// The DOM standard's "ensure pre-insertion validity".
    pub(crate) fn ensure_insert_valid(
        &self,
        parent: NodeId,
        child: NodeId,
        reference: Option<NodeId>,
    ) -> Result<(), DomError> {
        let parent_node = self.node(parent).ok_or(DomError::InvalidNode)?;
        let child_node = self.node(child).ok_or(DomError::InvalidNode)?;
        let parent_is_doc = match parent_node.data {
            NodeData::Document { .. } => true,
            NodeData::Fragment { .. } | NodeData::Element(_) | NodeData::ShadowRoot { .. } => false,
            _ => return Err(DomError::HierarchyRequest),
        };
        // A node never goes under itself, its descendants, the content of a
        // template it contains, or the shadow tree of a host it contains.
        if self.is_host_including_inclusive_ancestor(child, parent) {
            return Err(DomError::HierarchyRequest);
        }
        if let Some(r) = reference {
            if self.node(r).is_none() {
                return Err(DomError::InvalidNode);
            }
            if self.parent(r) != Some(parent) {
                return Err(DomError::NotFound);
            }
        }
        match &child_node.data {
            NodeData::Document { .. } => return Err(DomError::HierarchyRequest),
            NodeData::Doctype(_) if !parent_is_doc => return Err(DomError::HierarchyRequest),
            NodeData::Text(_) if parent_is_doc => return Err(DomError::HierarchyRequest),
            _ => {}
        }
        if !parent_is_doc {
            return Ok(());
        }
        let is_el = |id: NodeId| self.element_data(id).is_some();
        let is_doctype =
            |id: NodeId| matches!(self.node(id).map(|n| &n.data), Some(NodeData::Doctype(_)));
        let doctype_from = |start: Option<NodeId>| {
            let mut n = start;
            while let Some(id) = n {
                if is_doctype(id) {
                    return true;
                }
                n = self.next_sibling(id);
            }
            false
        };
        let element_before = |end: NodeId| {
            let mut n = self.prev_sibling(end);
            while let Some(id) = n {
                if is_el(id) {
                    return true;
                }
                n = self.prev_sibling(id);
            }
            false
        };
        let parent_has_element = self.children(parent).any(is_el);
        let element_child_ok = || !parent_has_element && !doctype_from(reference);
        match &child_node.data {
            NodeData::Fragment { .. } | NodeData::ShadowRoot { .. } => {
                let elements = self.children(child).filter(|&c| is_el(c)).count();
                let has_text = self.children(child).any(|c| self.node(c).is_some_and(Node::is_text));
                if has_text || elements > 1 || (elements == 1 && !element_child_ok()) {
                    return Err(DomError::HierarchyRequest);
                }
            }
            NodeData::Element(_) => {
                if !element_child_ok() {
                    return Err(DomError::HierarchyRequest);
                }
            }
            NodeData::Doctype(_) => {
                let blocked = match reference {
                    Some(r) => element_before(r),
                    None => parent_has_element,
                };
                if blocked || self.children(parent).any(is_doctype) {
                    return Err(DomError::HierarchyRequest);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Sets the links of a parentless `child` under `parent`, before `before`.
    pub(crate) fn link(&mut self, parent: NodeId, child: NodeId, before: Option<NodeId>) {
        self.note_tree_change(parent, child);
        let prev = match before {
            Some(b) => self.prev_sibling(b),
            None => self.last_child(parent),
        };
        if let Some(c) = self.node_mut(child) {
            c.parent = Some(parent);
            c.prev_sibling = prev;
            c.next_sibling = before;
        }
        match prev {
            Some(p) => {
                if let Some(p) = self.node_mut(p) {
                    p.next_sibling = Some(child);
                }
            }
            None => {
                if let Some(p) = self.node_mut(parent) {
                    p.first_child = Some(child);
                }
            }
        }
        match before {
            Some(b) => {
                if let Some(b) = self.node_mut(b) {
                    b.prev_sibling = Some(child);
                }
            }
            None => {
                if let Some(p) = self.node_mut(parent) {
                    p.last_child = Some(child);
                }
            }
        }
        // The child's style is stale at its new place; the parent's child list changed.
        self.mark_dirty(child, DIRTY_SELF);
        self.mark_dirty(parent, DIRTY_SELF | DIRTY_DESCENDANTS);
    }

    /// Clears the links between a node and its parent and siblings.
    pub(crate) fn unlink(&mut self, child: NodeId) {
        let Some(node) = self.node_mut(child) else {
            return;
        };
        let (parent, prev, next) = (node.parent.take(), node.prev_sibling.take(), node.next_sibling.take());
        let Some(parent) = parent else {
            return;
        };
        self.note_tree_change(parent, child);
        match prev {
            Some(p) => {
                if let Some(p) = self.node_mut(p) {
                    p.next_sibling = next;
                }
            }
            None => {
                if let Some(p) = self.node_mut(parent) {
                    p.first_child = next;
                }
            }
        }
        match next {
            Some(n) => {
                if let Some(n) = self.node_mut(n) {
                    n.prev_sibling = prev;
                }
            }
            None => {
                if let Some(p) = self.node_mut(parent) {
                    p.last_child = prev;
                }
            }
        }
        self.mark_dirty(parent, DIRTY_SELF);
    }

    /// Detaches a node and releases it, everything below it, the content of
    /// the templates in it and the shadow trees of the hosts in it. Their ids
    /// are reused by later nodes, so the caller holds no id into the subtree
    /// afterwards. A freed shadow root leaves its host without one, and a
    /// freed template content fragment its `<template>` without content; the
    /// host is marked dirty either way.
    pub fn free_subtree(&mut self, node: NodeId) {
        if self.node(node).is_none() {
            return;
        }
        let had_shadow_host = self.shadow_host(node).is_some();
        self.detach(node);
        let mut pending = vec![node];
        let mut doomed = Vec::new();
        while let Some(root) = pending.pop() {
            let mut n = Some(root);
            while let Some(id) = n {
                doomed.push(id);
                if let Some(content) = self.template_content(id) {
                    pending.push(content);
                }
                if let Some(shadow) = self.shadow_root(id) {
                    pending.push(shadow);
                }
                n = self.next_in_tree_order(root, id);
            }
        }
        // The host of a freed shadow root or template content keeps no link to
        // the slot, which a later node may reuse.
        let template_host = match self.node(node).map(|n| &n.data) {
            Some(NodeData::Fragment { host: Some(host) }) => Some(*host),
            _ => None,
        };
        if let Some(host) = self.shadow_host(node) {
            if let Some(el) = self.element_mut(host) {
                el.shadow_root = None;
            }
            self.mark_dirty(host, DIRTY_SELF);
        } else if let Some(host) = template_host.filter(|&h| self.template_content(h) == Some(node)) {
            if let Some(el) = self.element_mut(host) {
                el.template_content = None;
            }
            self.mark_dirty(host, DIRTY_SELF);
        }
        let freed = doomed.len();
        for id in doomed {
            let old_id = self.element_data(id).and_then(|e| e.id()).map(str::to_string);
            if let Some(old_id) = old_id {
                self.unindex_id(&old_id, id);
            }
            self.forget_manual_slot_node(id);
            self.events.forget_node(id);
            self.element_snapshots.forget(id);
            if self.nodes.get_mut(id.index()).and_then(Option::take).is_some() {
                self.soa.reset(id.index(), AtomId::NONE);
                self.free.push(id);
            }
        }
        if had_shadow_host {
            self.bump(DomDirtyFlags::TREE | DomDirtyFlags::FRAME_SHADOW);
        } else {
            self.in_doc.invalidate();
        }
        self.shrink_after_free(freed);
    }

    // ----- character data -----

    /// Replaces the data of a text or comment node.
    pub fn set_character_data(&mut self, node: NodeId, data: &str) {
        self.edit_character_data(node, |s| {
            s.clear();
            s.push_str(data);
        });
    }

    /// Appends to the data of a text or comment node.
    pub fn append_character_data(&mut self, node: NodeId, data: &str) {
        self.edit_character_data(node, |s| s.push_str(data));
    }

    fn edit_character_data(&mut self, node: NodeId, edit: impl FnOnce(&mut String)) {
        let observed = self.events.has_observers();
        let flags = self.text_change_flags(node);
        let parent = self.parent(node);
        let is_text = matches!(self.node(node).map(|n| &n.data), Some(NodeData::Text(_)));
        let Some(NodeData::Text(s) | NodeData::Comment(s)) = self.node_mut(node).map(|n| &mut n.data) else {
            return;
        };
        let old = observed.then(|| s.clone());
        edit(s);
        self.mark_dirty(node, DIRTY_SELF | DIRTY_TEXT);
        if is_text {
            if let Some(p) = parent.filter(|&p| self.element_data(p).is_some()) {
                self.mark_dirty(p, DIRTY_TEXT);
            }
            self.bump_text(parent, flags);
        } else {
            self.bump(flags);
        }
        if observed {
            self.queue_mutation(MutationRecord {
                old_value: old,
                ..MutationRecord::new(MutationKind::CharacterData, node)
            });
        }
    }

    // ----- element state -----

    pub fn set_pseudo_state(&mut self, el: NodeId, state: PseudoState, on: bool) {
        let Some(mut pseudo) = self.element_data(el).map(|d| d.pseudo) else { return };
        pseudo.set(state, on);
        if self.element_data(el).is_some_and(|d| d.pseudo != pseudo) {
            if !self.is_detached_subtree(el) {
                self.note_state_snapshot(el);
            }
            if let Some(data) = self.element_mut(el) {
                data.pseudo = pseudo;
            }
            self.mark_dirty(el, DIRTY_SELF | DIRTY_PSEUDO);
            // `:focus-within` reaches the ancestors: no one-element entry for focus.
            let focus = state.0 & (PseudoState::FOCUS.0 | PseudoState::FOCUS_WITHIN.0) != 0;
            if focus { self.bump(DomDirtyFlags::ATTR) } else { self.bump_attr(el, DomDirtyFlags::ATTR) }
        }
    }

    /// Updates `el`'s interactive pseudo-state bits without bumping the DOM mutation
    /// generation or polluting `dirty_attr_nodes`. For runtime-managed interactive states
    /// (`HOVER`, `ACTIVE`, `FOCUS`, `FOCUS_WITHIN`) whose invalidation is driven directly.
    pub fn set_pseudo_state_direct(&mut self, el: NodeId, state: PseudoState, on: bool) -> bool {
        let Some(data) = self.element_mut(el) else { return false };
        let before = data.pseudo;
        data.pseudo.set(state, on);
        data.pseudo != before
    }

    /// Marks that the host runtime maintains `PseudoState::FOCUS_WITHIN` along ancestor chains,
    /// enabling O(1) `:focus-within` matching without subtree DFS walks.
    pub fn set_focus_within_tracked(&mut self, tracked: bool) {
        self.focus_within_tracked = tracked;
    }

    #[inline]
    pub fn is_focus_within_tracked(&self) -> bool {
        self.focus_within_tracked
    }

    /// The form control state of a form-associated element, for the runtime
    /// to edit. Counts as a mutation.
    pub fn form_state_mut(&mut self, el: NodeId) -> Option<&mut FormControlState> {
        let attached = self.element_data(el).is_some() && !self.is_detached_subtree(el);
        if attached {
            self.note_form_state_snapshot(el);
        }
        self.bump_attr_known(el, DomDirtyFlags::ATTR, true, attached);
        if self.element_data(el).is_some() {
            self.mark_dirty(el, DIRTY_SELF | DIRTY_ATTR);
        }
        self.element_mut(el)?.form.as_mut()
    }

    /// Sets the flags of a `script` element.
    pub fn set_script_flags(&mut self, el: NodeId, parser_inserted: bool, already_started: bool) {
        if let Some(data) = self.element_mut(el) {
            data.parser_inserted = parser_inserted;
            data.already_started = already_started;
        }
    }
}

/// Iterator over the children of a node.
pub struct Children<'a> {
    dom: &'a Dom,
    next: Option<NodeId>,
}

impl Iterator for Children<'_> {
    type Item = NodeId;
    fn next(&mut self) -> Option<NodeId> {
        let id = self.next?;
        self.next = self.dom.next_sibling(id);
        Some(id)
    }
}

/// Iterator over the ancestors of a node, nearest first.
pub struct Ancestors<'a> {
    dom: &'a Dom,
    next: Option<NodeId>,
}

impl Iterator for Ancestors<'_> {
    type Item = NodeId;
    fn next(&mut self) -> Option<NodeId> {
        let id = self.next?;
        self.next = self.dom.parent(id);
        Some(id)
    }
}

/// Iterator over the descendants of a node in tree order.
pub struct Descendants<'a> {
    dom: &'a Dom,
    root: NodeId,
    next: Option<NodeId>,
}

impl Iterator for Descendants<'_> {
    type Item = NodeId;
    fn next(&mut self) -> Option<NodeId> {
        let id = self.next?;
        self.next = self.dom.next_in_tree_order(self.root, id);
        Some(id)
    }
}
