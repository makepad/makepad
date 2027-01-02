//! Shadow trees, slots and the flat tree, plus the node algorithms that walk
//! them: cloning, document position and text normalization.
//!
//! A shadow root is a parentless node that names its host; the host names it
//! back in `ElementData::shadow_root`. `subtree_root` stops at a shadow root,
//! `composed_root` climbs on through hosts. Every walk here is a loop.

use makepad_compact_str::CompactStr;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::OnceLock;

use crate::node::{
    AttrNamespace, DomError, Namespace, NodeData, NodeId, ShadowMode, ShadowRootOptions, SlotAssignmentMode,
};
use crate::tree::Dom;
use crate::tree_builder::MAX_TREE_DEPTH;
use crate::soa::NodeIdHashBuilder;

#[derive(Debug, Default)]
pub(crate) struct SlotAssignments {
    first: OnceLock<HashMap<String, NodeId>>,
    by_slot: OnceLock<HashMap<NodeId, Vec<NodeId>, NodeIdHashBuilder>>,
}

pub const DOCUMENT_POSITION_DISCONNECTED: u16 = 0x01;
pub const DOCUMENT_POSITION_PRECEDING: u16 = 0x02;
pub const DOCUMENT_POSITION_FOLLOWING: u16 = 0x04;
pub const DOCUMENT_POSITION_CONTAINS: u16 = 0x08;
pub const DOCUMENT_POSITION_CONTAINED_BY: u16 = 0x10;
pub const DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC: u16 = 0x20;

pub(crate) use crate::name_validation::is_valid_custom_element_name;

/// The elements `attachShadow` accepts: custom elements and the DOM
/// standard's list of HTML elements.
pub fn is_valid_shadow_host_tag(ns: Namespace, tag: &str) -> bool {
    ns == Namespace::Html
        && (is_valid_custom_element_name(tag)
            || matches!(
                tag,
                "article"
                    | "aside"
                    | "blockquote"
                    | "body"
                    | "div"
                    | "footer"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "header"
                    | "main"
                    | "nav"
                    | "p"
                    | "section"
                    | "span"
            ))
}

impl Dom {
    /// Attaches a new shadow root to `host`. Fails with `HierarchyRequest`
    /// for a non-element, an element the DOM standard does not allow, or a
    /// host that already has one.
    pub fn attach_shadow(&mut self, host: NodeId, mode: ShadowMode, delegates_focus: bool) -> Result<NodeId, DomError> {
        self.attach_shadow_with_options(
            host,
            ShadowRootOptions {
                mode,
                delegates_focus,
                slot_assignment: SlotAssignmentMode::Named,
                clonable: false,
                serializable: false,
            },
        )
    }

    /// Attaches a new shadow root to `host` with full WHATWG DOM §4.8
    /// `ShadowRootInit` options (`slotAssignment`, `clonable`, `serializable`).
    pub fn attach_shadow_with_options(
        &mut self,
        host: NodeId,
        options: ShadowRootOptions,
    ) -> Result<NodeId, DomError> {
        let el = self.node(host).ok_or(DomError::InvalidNode)?.as_element().ok_or(DomError::HierarchyRequest)?;
        if !is_valid_shadow_host_tag(el.ns, &el.tag) || el.shadow_root.is_some() {
            return Err(DomError::HierarchyRequest);
        }
        let root = self.alloc(NodeData::ShadowRoot {
            host,
            mode: options.mode,
            delegates_focus: options.delegates_focus,
            slot_assignment: options.slot_assignment,
            clonable: options.clonable,
            serializable: options.serializable,
        });
        if let Some(el) = self.element_mut(host) {
            el.shadow_root = Some(root);
        }
        self.aspects_refresh(host);
        if options.slot_assignment == SlotAssignmentMode::Named {
            self.named_slots.entry(root).or_default();
        }
        self.mark_dirty(host, crate::DIRTY_SELF);
        self.journal_kind(host, crate::journal::ChangeKinds::SHADOW_ROOT | crate::journal::ChangeKinds::SLOTS_REDISTRIBUTED);
        // A detached host affects no document until it is inserted, which counts its shadow tree.
        if self.is_detached_subtree(host) {
            self.bump_flags(crate::DomDirtyFlags::NONE);
        } else {
            self.record_tree_parent(host);
            self.dirty_shadow_hosts.record(host);
            self.bump_flags(crate::DomDirtyFlags::SHADOW);
        }
        Ok(root)
    }

    /// The shadow root attached to an element, open or closed.
    pub fn shadow_root(&self, el: NodeId) -> Option<NodeId> {
        self.element_data(el)?.shadow_root
    }

    /// The host of a shadow root; `None` for any other node.
    pub fn shadow_host(&self, shadow: NodeId) -> Option<NodeId> {
        match self.node(shadow)?.data {
            NodeData::ShadowRoot { host, .. } => Some(host),
            _ => None,
        }
    }

    pub fn shadow_mode(&self, shadow: NodeId) -> Option<ShadowMode> {
        match self.node(shadow)?.data {
            NodeData::ShadowRoot { mode, .. } => Some(mode),
            _ => None,
        }
    }

    pub fn shadow_delegates_focus(&self, shadow: NodeId) -> bool {
        matches!(self.node(shadow).map(|n| &n.data), Some(NodeData::ShadowRoot { delegates_focus: true, .. }))
    }

    pub fn shadow_slot_assignment(&self, shadow: NodeId) -> Option<SlotAssignmentMode> {
        match self.node(shadow)?.data {
            NodeData::ShadowRoot { slot_assignment, .. } => Some(slot_assignment),
            _ => None,
        }
    }

    pub fn shadow_clonable(&self, shadow: NodeId) -> bool {
        matches!(self.node(shadow).map(|n| &n.data), Some(NodeData::ShadowRoot { clonable: true, .. }))
    }

    pub fn shadow_serializable(&self, shadow: NodeId) -> bool {
        matches!(self.node(shadow).map(|n| &n.data), Some(NodeData::ShadowRoot { serializable: true, .. }))
    }

    pub fn shadow_options(&self, shadow: NodeId) -> Option<ShadowRootOptions> {
        match self.node(shadow)?.data {
            NodeData::ShadowRoot { mode, delegates_focus, slot_assignment, clonable, serializable, .. } => {
                Some(ShadowRootOptions { mode, delegates_focus, slot_assignment, clonable, serializable })
            }
            _ => None,
        }
    }

    /// The shadow-including root: the root of the tree, then of the host's
    /// tree while that root is a shadow root.
    pub fn composed_root(&self, node: NodeId) -> NodeId {
        let mut root = self.subtree_root(node);
        while let Some(host) = self.shadow_host(root) {
            root = self.subtree_root(host);
        }
        root
    }

    /// True when `ancestor` is `node` or a shadow-including ancestor of it.
    pub fn is_shadow_including_ancestor(&self, ancestor: NodeId, node: NodeId) -> bool {
        let mut n = Some(node);
        while let Some(id) = n {
            if id == ancestor {
                return true;
            }
            n = self.parent(id).or_else(|| self.shadow_host(id));
        }
        false
    }

    /// True when `ancestor` is a host-including inclusive ancestor of `node`
    /// per WHATWG DOM §4.2.3 (climbing parents, `<template>` content hosts, and
    /// `ShadowRoot` hosts).
    pub fn is_host_including_inclusive_ancestor(&self, ancestor: NodeId, node: NodeId) -> bool {
        let mut n = Some(node);
        while let Some(id) = n {
            if id == ancestor {
                return true;
            }
            let Some(cur) = self.node(id) else {
                return false;
            };
            n = match (cur.parent, &cur.data) {
                (Some(p), _) => Some(p),
                (None, NodeData::Fragment { host }) => *host,
                (None, NodeData::ShadowRoot { host, .. }) => Some(*host),
                _ => None,
            };
        }
        false
    }

    /// The DOM standard's "retarget `a` against `b`": `a`, or the host of the
    /// shadow tree it is in, climbing until that tree contains `b`.
    pub fn retarget(&self, a: NodeId, b: NodeId) -> NodeId {
        let mut a = a;
        loop {
            let root = self.subtree_root(a);
            match self.shadow_host(root) {
                Some(host) if !self.is_shadow_including_ancestor(root, b) => a = host,
                _ => return a,
            }
        }
    }

    /// The `name` of a slot, empty when it has none.
    pub fn slot_name(&self, el: NodeId) -> &str {
        self.element_data(el).and_then(|e| e.attr_ns(AttrNamespace::None, "name")).unwrap_or("")
    }

    fn is_slot(&self, n: NodeId) -> bool {
        self.is_element(n, Namespace::Html, "slot")
    }

    fn is_slottable(&self, n: NodeId) -> bool {
        self.node(n).is_some_and(|n| n.is_element() || n.is_text())
    }

    /// The slot name a slottable asks for: its `slot` attribute, or empty.
    fn wanted_slot(&self, n: NodeId) -> &str {
        self.element_data(n).and_then(|e| e.attr_ns(AttrNamespace::None, "slot")).unwrap_or("")
    }

    /// Manually assigns `nodes` to `<slot>` per WHATWG DOM §4.2.2.3
    /// (`HTMLSlotElement.assign(...nodes)`). Replaces `slot`'s previous
    /// manually assigned set, detaching any node previously assigned to
    /// another slot and ignoring non-slottables and duplicates.
    pub fn assign_slot(&mut self, slot: NodeId, nodes: &[NodeId]) {
        if !self.is_slot(slot) {
            return;
        }
        self.journal_assignment(slot, nodes);
        // Every slottable that leaves or joins a slot, and every slot that
        // loses one, is marked dirty: its assigned nodes changed.
        if let Some(prev) = self.manual_slots.remove(&slot) {
            for n in prev {
                if self.manual_slot_of.get(&n) == Some(&slot) {
                    self.manual_slot_of.remove(&n);
                }
                self.mark_dirty(n, crate::DIRTY_SELF);
            }
        }
        let mut next = Vec::with_capacity(nodes.len());
        for &n in nodes {
            if !self.is_slottable(n) || self.manual_slot_of.get(&n) == Some(&slot) {
                continue;
            }
            if let Some(old_slot) = self.manual_slot_of.insert(n, slot) {
                if old_slot != slot {
                    if let Some(list) = self.manual_slots.get_mut(&old_slot) {
                        list.retain(|&x| x != n);
                        if list.is_empty() {
                            self.manual_slots.remove(&old_slot);
                        }
                    }
                    self.mark_dirty(old_slot, crate::DIRTY_SELF);
                    self.record_tree_parent(self.subtree_root(old_slot));
                }
            }
            self.mark_dirty(n, crate::DIRTY_SELF);
            next.push(n);
        }
        if !next.is_empty() {
            self.manual_slots.insert(slot, next);
        }
        self.mark_dirty(slot, crate::DIRTY_SELF);
        self.record_tree_parent(self.subtree_root(slot));
        self.bump_flags(crate::DomDirtyFlags::TREE);
    }

    /// Drops manual-slot bookkeeping for a node that is being freed.
    pub(crate) fn forget_manual_slot_node(&mut self, id: NodeId) {
        if let Some(assigned) = self.manual_slots.remove(&id) {
            for n in assigned {
                if self.manual_slot_of.get(&n) == Some(&id) {
                    self.manual_slot_of.remove(&n);
                }
            }
        }
        if let Some(slot) = self.manual_slot_of.remove(&id) {
            if let Some(list) = self.manual_slots.get_mut(&slot) {
                list.retain(|&x| x != id);
                if list.is_empty() {
                    self.manual_slots.remove(&slot);
                }
            }
        }
    }

    pub(crate) fn invalidate_light_children(&mut self, host: NodeId) {
        if let Some(root) = self.shadow_root(host) {
            if let Some(cache) = self.named_slots.get_mut(&root) { cache.by_slot.take(); }
        }
    }

    pub(crate) fn invalidate_slots(&mut self, root: NodeId) {
        if let Some(cache) = self.named_slots.get_mut(&root) { *cache = SlotAssignments::default(); }
    }

    /// Only shadow tree edits change the first slot of each name. Looking up
    /// an inserted child for slotchange never scans its siblings.
    fn first_slots(&self, shadow: NodeId) -> &HashMap<String, NodeId> {
        self.named_slots[&shadow].first.get_or_init(|| {
            let mut first = HashMap::new();
            for n in self.descendants(shadow) {
                if self.is_slot(n) {
                    first.entry(self.slot_name(n).to_owned()).or_insert(n);
                }
            }
            first
        })
    }

    fn named_assignments(&self, shadow: NodeId, host: NodeId) -> &HashMap<NodeId, Vec<NodeId>, NodeIdHashBuilder> {
        self.named_slots[&shadow].by_slot.get_or_init(|| {
            let first = self.first_slots(shadow);
            let mut assigned = HashMap::default();
            for child in self.children(host).filter(|&n| self.is_slottable(n)) {
                if let Some(&slot) = first.get(self.wanted_slot(child)) {
                    assigned.entry(slot).or_insert_with(Vec::new).push(child);
                }
            }
            assigned
        })
    }

    /// The slot a host's child is assigned to: in named mode, the first slot
    /// in the host's shadow tree whose name is the child's `slot` attribute;
    /// in manual mode, the child's manually assigned slot if it lives in the
    /// host's shadow tree.
    pub fn assigned_slot(&self, node: NodeId) -> Option<NodeId> {
        if !self.is_slottable(node) {
            return None;
        }
        let host = self.parent(node)?;
        let shadow = self.shadow_root(host)?;
        match self.shadow_slot_assignment(shadow)? {
            SlotAssignmentMode::Named => self.first_slots(shadow).get(self.wanted_slot(node)).copied(),
            SlotAssignmentMode::Manual => {
                let slot = *self.manual_slot_of.get(&node)?;
                (self.is_slot(slot) && self.subtree_root(slot) == shadow).then_some(slot)
            }
        }
    }

    /// Next ancestor through assigned slots, DOM parents and shadow hosts.
    /// Includes shadow roots and keeps unassigned children under their host.
    pub fn flat_tree_parent(&self, node: NodeId) -> Option<NodeId> {
        self.assigned_slot(node).or_else(|| self.parent(node)).or_else(|| self.shadow_host(node))
    }

    /// Only slots in a shadow tree have assignments. Named slots can borrow
    /// the cache directly. Manual lists must check which children still belong.
    fn slottables(&self, slot: NodeId) -> Option<Cow<'_, [NodeId]>> {
        if !self.is_slot(slot) { return None; }
        let shadow = self.subtree_root(slot);
        let host = self.shadow_host(shadow)?;
        Some(match self.shadow_slot_assignment(shadow)? {
            SlotAssignmentMode::Manual => Cow::Owned(self.manual_slots.get(&slot).into_iter().flatten().copied()
                .filter(|&c| self.is_slottable(c) && self.parent(c) == Some(host)).collect()),
            SlotAssignmentMode::Named => Cow::Borrowed(self.named_assignments(shadow, host)
                .get(&slot).map(Vec::as_slice).unwrap_or_default()),
        })
    }

    pub fn has_assigned_nodes(&self, slot: NodeId) -> bool {
        self.slottables(slot).is_some_and(|nodes| !nodes.is_empty())
    }

    /// The nodes assigned to a slot. With `flatten`, a slot with none gives
    /// its own slottable children (its fallback), and each slot among the
    /// result gives its flattened nodes in its place. Named slots share the
    /// tree's cached assignments. Nesting stops at `MAX_TREE_DEPTH`.
    pub fn assigned_nodes(&self, slot: NodeId, flatten: bool) -> Vec<NodeId> {
        if !flatten {
            return self.slottables(slot).map(Cow::into_owned).unwrap_or_default();
        }
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        let mut stack = vec![(slot, 0usize)];
        while let Some((n, depth)) = stack.pop() {
            let Some(items) = self.slottables(n).filter(|_| depth < MAX_TREE_DEPTH && visited.insert(n)) else {
                if n != slot { out.push(n); }
                continue;
            };
            let deeper = |c| (c, depth + 1);
            if items.is_empty() {
                stack.extend(self.children_rev(n).filter(|&c| self.is_slottable(c)).map(deeper));
            } else {
                stack.extend(items.iter().rev().copied().map(deeper));
            }
        }
        out
    }

    /// The children of a node in the flat tree: a host shows its shadow
    /// root's children, a slot in a shadow tree its assigned nodes (or its
    /// own children when none are assigned), any other node its children.
    pub fn flat_children(&self, node: NodeId) -> Vec<NodeId> {
        if let Some(shadow) = self.shadow_root(node) {
            return self.children(shadow).collect();
        }
        if let Some(assigned) = self.slottables(node).filter(|nodes| !nodes.is_empty()) {
            return assigned.into_owned();
        }
        self.children(node).collect()
    }

    /// A copy of one node without its children. A template gets an empty
    /// content fragment; the shadow root, custom state and form owner stay
    /// behind.
    fn clone_one(&mut self, src: NodeId) -> NodeId {
        let data = self.node(src).map(|n| n.data.clone());
        match data {
            Some(NodeData::Element(e)) => {
                let el = self.create_element(e.ns, &e.tag);
                let id = e.id().filter(|id| !id.is_empty()).map(CompactStr::from);
                if let Some(c) = self.element_mut(el) {
                    c.attrs = e.attrs;
                    c.classes = e.classes;
                    c.already_started = e.already_started;
                    if let (Some(form), Some(old)) = (c.form.as_mut(), e.form) {
                        *form = old;
                        form.owner = None;
                    }
                }
                if let Some(id) = id {
                    self.id_index.entry(id).or_default().push(el);
                }
                self.index_wheel_handler(el);
                self.aspects_refresh(el);
                el
            }
            Some(NodeData::Document { quirks_mode }) => {
                let doc = self.create_document();
                self.set_quirks_mode(doc, quirks_mode);
                doc
            }
            Some(NodeData::Fragment { .. }) => self.create_fragment(),
            Some(data) => {
                let marker = self.marker_kind(src);
                let copy = self.alloc(data);
                if let Some(kind) = marker {
                    self.set_marker_target(copy, kind.target());
                }
                copy
            }
            None => unreachable!("clone of a node checked live"),
        }
    }

    /// The DOM standard's "clone a node", without a recursion: copies `root`
    /// and, when `deep`, its descendants and template contents. Also clones
    /// `clonable: true` shadow roots (with their full subtrees, per WHATWG
    /// DOM §4.4 step 2.4). Fails with `HierarchyRequest` for a shadow root,
    /// and when the arena would hold more than `max_nodes` nodes (nothing is
    /// left allocated then).
    pub fn clone_node(&mut self, root: NodeId, deep: bool, max_nodes: usize) -> Result<NodeId, DomError> {
        let node = self.node(root).ok_or(DomError::InvalidNode)?;
        if node.is_shadow_root() {
            return Err(DomError::HierarchyRequest);
        }
        let mut copy: Option<NodeId> = None;
        // Breadth-first: `(src, dst_parent, clone_children)`.
        let mut queue: VecDeque<(NodeId, Option<NodeId>, bool)> = VecDeque::from([(root, None, deep)]);
        while let Some((src, parent, clone_children)) = queue.pop_front() {
            let template = self.element_data(src).and_then(|e| e.template_content);
            let clonable_sr = self
                .shadow_root(src)
                .and_then(|sr| self.shadow_options(sr).filter(|o| o.clonable).map(|opts| (sr, opts)));
            let need = 1 + usize::from(template.is_some()) + usize::from(clonable_sr.is_some());
            if self.try_reserve_nodes(need, Some(max_nodes)).is_err() {
                if let Some(c) = copy {
                    self.free_subtree(c);
                }
                return Err(DomError::HierarchyRequest);
            }
            let dst = self.clone_one(src);
            match parent {
                Some(p) => self.link(p, dst, None),
                None => copy = Some(dst),
            }
            if let Some((sr, opts)) = clonable_sr {
                if let Ok(dst_sr) = self.attach_shadow_with_options(dst, opts) {
                    queue.extend(self.children(sr).map(|c| (c, Some(dst_sr), true)));
                }
            }
            if clone_children {
                queue.extend(self.children(src).map(|c| (c, Some(dst), true)));
                if let (Some(from), Some(to)) = (template, self.template_content(dst)) {
                    queue.extend(self.children(from).map(|c| (c, Some(to), true)));
                }
            }
        }
        // The copy is in no document yet.
        self.bump_flags(crate::DomDirtyFlags::NONE);
        Ok(copy.expect("the root is cloned first"))
    }

    /// `b`'s position relative to `a`, as `Node.compareDocumentPosition`
    /// answers it with `a` the receiver.
    pub fn compare_document_position(&self, a: NodeId, b: NodeId) -> u16 {
        if a == b {
            return 0;
        }
        if self.node(a).is_none() || self.node(b).is_none() {
            let order = if a < b { DOCUMENT_POSITION_FOLLOWING } else { DOCUMENT_POSITION_PRECEDING };
            return DOCUMENT_POSITION_DISCONNECTED | DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC | order;
        }
        let (ra, rb) = (self.subtree_root(a), self.subtree_root(b));
        if ra != rb {
            // Order by root id so every node in tree A has a consistent
            // position relative to every node in disconnected tree B.
            let order = if ra < rb { DOCUMENT_POSITION_FOLLOWING } else { DOCUMENT_POSITION_PRECEDING };
            return DOCUMENT_POSITION_DISCONNECTED | DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC | order;
        }
        if self.contains(a, b) {
            DOCUMENT_POSITION_CONTAINED_BY | DOCUMENT_POSITION_FOLLOWING
        } else if self.contains(b, a) {
            DOCUMENT_POSITION_CONTAINS | DOCUMENT_POSITION_PRECEDING
        } else if self.precedes(b, a) {
            DOCUMENT_POSITION_PRECEDING
        } else {
            DOCUMENT_POSITION_FOLLOWING
        }
    }

    /// `Node.normalize`: below `root`, drops empty text nodes and merges each
    /// run of adjacent text nodes into its first. Template contents and
    /// shadow trees are other trees and stay as they are. Removed nodes are
    /// detached, not freed, so handles to them stay valid; every change
    /// queues its mutation record.
    pub fn normalize(&mut self, root: NodeId) {
        self.normalize_inner(root, false);
    }

    /// Like [`Self::normalize`], additionally attaching transient mutation
    /// observers to removed empty or merged text nodes per WHATWG DOM §4.3.2.
    pub fn normalize_with_transient(&mut self, root: NodeId) {
        self.normalize_inner(root, true);
    }

    fn normalize_inner(&mut self, root: NodeId, transient: bool) {
        if self.node(root).is_none() {
            return;
        }
        // Only text nodes leave, and they have no children: this list stays valid.
        let parents: Vec<NodeId> = std::iter::once(root)
            .chain(self.descendants(root))
            .filter(|&n| self.first_child(n).is_some())
            .collect();
        for parent in parents {
            let kids: Vec<NodeId> = self.children(parent).collect();
            let is_text = |dom: &Dom, n: NodeId| dom.node(n).is_some_and(|n| n.is_text());
            let mut i = 0;
            while i < kids.len() {
                let first = kids[i];
                i += 1;
                if !is_text(self, first) {
                    continue;
                }
                if self.character_data(first).is_some_and(str::is_empty) {
                    if transient {
                        self.detach_with_transient(first);
                    } else {
                        self.detach(first);
                    }
                    continue;
                }
                let mut data = String::new();
                let run_start = i;
                while i < kids.len() && is_text(self, kids[i]) {
                    data.push_str(self.character_data(kids[i]).unwrap_or(""));
                    i += 1;
                }
                if !data.is_empty() {
                    self.append_character_data(first, &data);
                }
                for &n in &kids[run_start..i] {
                    if transient {
                        self.detach_with_transient(n);
                    } else {
                        self.detach(n);
                    }
                }
            }
        }
    }

    /// Makes a custom element whose definition has run a form control.
    pub fn set_form_associated(&mut self, el: NodeId) {
        if let Some(data) = self.element_mut(el) {
            data.form_associated = true;
            self.note_definition_change(el);
        }
    }

    /// `el` matches other pseudo-classes as its definition ran: no snapshot tells which.
    fn note_definition_change(&mut self, el: NodeId) {
        self.mark_dirty(el, crate::DIRTY_SELF | crate::DIRTY_PSEUDO);
        self.journal_kind(el, crate::journal::ChangeKinds::DEFINED);
        if !self.is_detached_subtree(el) {
            self.mark_element_snapshot_untracked(el);
        }
        self.bump_attr(el, crate::DomDirtyFlags::ATTR);
    }

    /// Records whether a custom element's definition has run (`:defined`).
    pub fn set_custom_defined(&mut self, el: NodeId, defined: bool) {
        if let Some(data) = self.element_mut(el) {
            if data.custom_defined != defined {
                data.custom_defined = defined;
                data.form_associated = false;
                if data.ns == Namespace::Html && is_valid_custom_element_name(&data.tag) {
                    self.update_upgrade_counts(el, 1, defined);
                }
                self.note_definition_change(el);
            }
        }
    }

    /// Replaces the custom state set of `el` (`ElementInternals.states`), which `:state()` reads.
    /// A set that is unchanged costs nothing and restyles nothing.
    pub fn set_custom_states(&mut self, el: NodeId, states: Vec<String>) {
        if self.element_data(el).is_none() || self.custom_states.get(&el).map_or(states.is_empty(), |s| *s == states) {
            return;
        }
        let attached = !self.is_detached_subtree(el);
        if attached {
            self.note_custom_states_snapshot(el);
        }
        if states.is_empty() { self.custom_states.remove(&el); } else { self.custom_states.insert(el, states); }
        self.mark_dirty(el, crate::DIRTY_SELF | crate::DIRTY_PSEUDO);
        self.journal_kind(el, crate::journal::ChangeKinds::CUSTOM_STATES);
        self.bump_attr_known(el, crate::DomDirtyFlags::ATTR, false, attached);
    }

    /// Whether `el`'s custom state set holds `state`, compared case-sensitively.
    #[inline]
    pub fn has_custom_state(&self, el: NodeId, state: &str) -> bool {
        !self.custom_states.is_empty() && self.custom_states.get(&el).is_some_and(|s| s.iter().any(|n| n == state))
    }
}

#[test]
fn light_edits_keep_the_slot_name_index_and_only_drop_local_lists() {
    let (mut dom, _) = Dom::new_document();
    let mut setup = || {
        let host = dom.create_element(Namespace::Html, "div");
        let root = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
        let slot = dom.create_element(Namespace::Html, "slot");
        dom.append_child(root, slot).unwrap();
        assert!(dom.assigned_nodes(slot, false).is_empty());
        (host, root, slot)
    };
    let (host, root, slot) = setup();
    let (_, other, _) = setup();
    let child = dom.create_element(Namespace::Html, "span");
    dom.append_child(host, child).unwrap();
    assert!(dom.named_slots[&root].first.get().is_some());
    assert_eq!(dom.assigned_slot(child), Some(slot));
    assert!(dom.named_slots[&root].by_slot.get().is_none());
    assert_eq!(dom.assigned_nodes(slot, false), [child]);
    dom.set_attr(child, "class", "x");
    assert!(dom.named_slots[&root].by_slot.get().is_some());
    dom.set_attr(child, "slot", "new");
    assert!(dom.named_slots[&root].by_slot.get().is_none());
    dom.set_attr(slot, "name", "new");
    assert!(dom.named_slots[&root].first.get().is_none());
    assert!(dom.named_slots[&other].by_slot.get().is_some());
    assert_eq!(dom.assigned_nodes(slot, false), [child]);
}
