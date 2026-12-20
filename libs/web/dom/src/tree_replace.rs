//! Atomic DOM tree replacement primitives per WHATWG DOM §4.2.3 & §4.4:
//! `replace_child`, `replace_all`, and `set_text_content`, each emitting a
//! single `childList` mutation record when replacing children.

use crate::events::{MutationKind, MutationRecord};
use crate::node::{DomError, Node, NodeData, NodeId};
use crate::tree::Dom;

/// A proposed child-list edit. Preflight uses the same rules as the mutation
/// so callers can reject invalid edits before running their own removal hooks.
#[derive(Clone, Copy, Debug)]
pub enum ChildChange {
    Insert { node: NodeId, before: Option<NodeId> },
    Move { node: NodeId, before: Option<NodeId> },
    Replace { node: NodeId, old: NodeId },
    ReplaceAll(Option<NodeId>),
}

impl ChildChange {
    pub fn node(self) -> Option<NodeId> {
        match self {
            Self::Insert { node, .. } | Self::Move { node, .. } | Self::Replace { node, .. } => Some(node),
            Self::ReplaceAll(node) => node,
        }
    }
}

impl Dom {
    /// WHATWG DOM §4.2.3 pre-insertion, replacement and pre-move validity.
    pub fn validate_child_change(&self, parent: NodeId, change: ChildChange) -> Result<(), DomError> {
        let container = self.node(parent).ok_or(DomError::InvalidNode)?;
        let child = change.node().map(|id| self.node(id).ok_or(DomError::InvalidNode)).transpose()?;
        if !(container.is_document() || container.is_element() || container.is_fragment_like()) {
            return Err(DomError::HierarchyRequest);
        }
        let (Some(node), Some(child)) = (change.node(), child) else { return Ok(()) };
        let (reference, removed) = match change {
            ChildChange::Insert { before, .. } => (before, None),
            ChildChange::Replace { old, .. } => (Some(old), Some(old)),
            ChildChange::ReplaceAll(_) => (None, None),
            ChildChange::Move { before, .. } => {
                if !matches!(child.data, NodeData::Element(_) | NodeData::Text(_) | NodeData::Comment(_))
                    || self.composed_root(node) != self.composed_root(parent)
                {
                    return Err(DomError::HierarchyRequest);
                }
                (before, Some(node))
            }
        };
        // This includes cycles through template content and shadow trees.
        if self.is_host_including_inclusive_ancestor(node, parent) {
            return Err(DomError::HierarchyRequest);
        }
        if let Some(id) = reference { self.ensure_child(parent, id)?; }
        if child.is_document() || !container.is_document() && matches!(child.data, NodeData::Doctype(_)) {
            return Err(DomError::HierarchyRequest);
        }
        if !container.is_document() { return Ok(()); }

        // A document can receive one element or one doctype, with the
        // doctype first. A fragment contributes its children, never itself.
        let inserting_element = match child.data {
            NodeData::Text(_) => return Err(DomError::HierarchyRequest),
            NodeData::Doctype(_) => false,
            NodeData::Element(_) => true,
            NodeData::Fragment { .. } | NodeData::ShadowRoot { .. } => {
                let mut has_element = false;
                for child in self.children(node) {
                    let child = self.node(child).ok_or(DomError::InvalidNode)?;
                    if child.is_text() || has_element && child.is_element() {
                        return Err(DomError::HierarchyRequest);
                    }
                    has_element |= child.is_element();
                }
                if !has_element { return Ok(()); }
                true
            }
            _ => return Ok(()),
        };
        if matches!(change, ChildChange::ReplaceAll(_)) { return Ok(()); }
        let mut before = true;
        for sibling in self.children(parent) {
            if Some(sibling) == reference { before = false; }
            if Some(sibling) == removed { continue; }
            match self.node(sibling).map(|n| &n.data) {
                Some(NodeData::Element(_)) if inserting_element || before => return Err(DomError::HierarchyRequest),
                Some(NodeData::Doctype(_)) if !inserting_element || !before => return Err(DomError::HierarchyRequest),
                _ => {}
            }
        }
        Ok(())
    }

    fn take_children(&mut self, parent: NodeId, transient: bool) -> Vec<NodeId> {
        let nodes: Vec<_> = self.children(parent).collect();
        for &node in &nodes {
            if transient { self.attach_transient_observers(node, parent); }
            self.unlink(node);
        }
        nodes
    }

    fn take_for_insertion(&mut self, node: NodeId, transient: bool) -> Vec<NodeId> {
        if !self.node(node).is_some_and(Node::is_fragment_like) {
            self.detach_inner(node, transient);
            return vec![node];
        }
        let observed = self.events.has_observers();
        let nodes = self.take_children(node, transient && observed);
        if observed && !nodes.is_empty() {
            self.queue_mutation(MutationRecord {
                removed_nodes: nodes.clone(),
                ..MutationRecord::new(MutationKind::ChildList, node)
            });
        }
        nodes
    }

    /// A replacement or fragment insertion produces one record on the parent.
    fn apply_child_list(&mut self, change: MutationRecord, text_candidate: bool) {
        for &node in &change.added_nodes {
            self.link(change.target, node, change.next_sibling);
        }
        self.bump_flags(crate::DomDirtyFlags::TREE);
        if text_candidate { self.note_replaced_text(change.target, &change.removed_nodes, &change.added_nodes); }
        if self.events.has_observers() && (!change.removed_nodes.is_empty() || !change.added_nodes.is_empty()) {
            self.queue_mutation(change);
        }
    }

    /// Replacing one nonblank text node by another preserves element
    /// selectors and :empty, including when a fragment carried the new text.
    fn note_replaced_text(&mut self, parent: NodeId, removed: &[NodeId], added: &[NodeId]) {
        let nonblank = |n| matches!(self.node(n).map(|n| &n.data), Some(NodeData::Text(s)) if !s.trim().is_empty());
        if matches!((removed, added), ([old], [new]) if nonblank(*old) && nonblank(*new)) {
            self.dirty_tree_parents.note_text_replacement(parent);
        }
    }

    /// Replaces `old_child` with `new_child` under `parent`, returning
    /// `old_child` (WHATWG DOM §4.2.3 "replace"). Emits a single `childList`
    /// mutation record on `parent` containing both `removed_nodes` and
    /// `added_nodes` (including self-replacement `replace_child(p, a, a)`).
    pub fn replace_child(
        &mut self,
        parent: NodeId,
        new_child: NodeId,
        old_child: NodeId,
    ) -> Result<NodeId, DomError> {
        self.replace_child_inner(parent, new_child, old_child, false)
    }

    /// Like [`Self::replace_child`], additionally attaching transient
    /// mutation observers to removed nodes per WHATWG DOM §4.3.2.
    pub fn replace_child_with_transient(
        &mut self,
        parent: NodeId,
        new_child: NodeId,
        old_child: NodeId,
    ) -> Result<NodeId, DomError> {
        self.replace_child_inner(parent, new_child, old_child, true)
    }

    fn replace_child_inner(
        &mut self,
        parent: NodeId,
        new_child: NodeId,
        old_child: NodeId,
        transient: bool,
    ) -> Result<NodeId, DomError> {
        self.validate_child_change(parent, ChildChange::Replace { node: new_child, old: old_child })?;
        let mut change = MutationRecord::new(MutationKind::ChildList, parent);
        change.next_sibling = self.next_sibling(old_child);
        if change.next_sibling == Some(new_child) { change.next_sibling = self.next_sibling(new_child); }
        change.previous_sibling = self.prev_sibling(old_child);
        // Adopt the new child before silently removing the old one. Self-replacement
        // has already detached it, and the previous sibling is the one before adoption.
        change.added_nodes = self.take_for_insertion(new_child, transient);
        let text_candidate = self.dirty_tree_parents.only_text_replaced(parent);
        if self.parent(old_child) == Some(parent) {
            if transient && self.events.has_observers() {
                self.attach_transient_observers(old_child, parent);
            }
            self.unlink(old_child);
            change.removed_nodes = vec![old_child];
        }
        self.apply_child_list(change, text_candidate);
        Ok(old_child)
    }

    /// Replaces all children of `parent` with `replacement` (or clears all
    /// children when `replacement` is `None`), emitting at most one atomic
    /// `childList` mutation record on `parent` (WHATWG DOM §4.2.3 "replace all").
    pub fn replace_all(&mut self, parent: NodeId, replacement: Option<NodeId>) -> Result<(), DomError> {
        self.replace_all_inner(parent, replacement, false)
    }

    /// Like [`Self::replace_all`], additionally attaching transient
    /// mutation observers to removed nodes per WHATWG DOM §4.3.2.
    pub fn replace_all_with_transient(
        &mut self,
        parent: NodeId,
        replacement: Option<NodeId>,
    ) -> Result<(), DomError> {
        self.replace_all_inner(parent, replacement, true)
    }

    fn replace_all_inner(
        &mut self,
        parent: NodeId,
        replacement: Option<NodeId>,
        transient: bool,
    ) -> Result<(), DomError> {
        self.validate_child_change(parent, ChildChange::ReplaceAll(replacement))?;
        let text_candidate = self.dirty_tree_parents.only_text_replaced(parent);
        let mut change = MutationRecord::new(MutationKind::ChildList, parent);
        change.removed_nodes = self.take_children(parent, transient && self.events.has_observers());
        if let Some(node) = replacement { change.added_nodes = self.take_for_insertion(node, transient); }
        self.apply_child_list(change, text_candidate);
        Ok(())
    }

    /// Inserts `child` (or unpacks a `DocumentFragment`/`ShadowRoot`) into
    /// `parent` before `reference`, attaching transient registered observers
    /// to any detached nodes per WHATWG DOM §4.3.2.
    pub fn insert_before_with_transient(
        &mut self,
        parent: NodeId,
        child: NodeId,
        reference: Option<NodeId>,
    ) -> Result<(), DomError> {
        self.insert_before_inner(parent, child, reference, true)
    }

    pub(super) fn insert_before_inner(
        &mut self, parent: NodeId, child: NodeId, mut reference: Option<NodeId>, transient: bool,
    ) -> Result<(), DomError> {
        self.validate_child_change(parent, ChildChange::Insert { node: child, before: reference })?;
        if reference == Some(child) { reference = self.next_sibling(child); }
        // The parser's ordinary single-node insert needs neither a list nor an observer record.
        if !self.events.has_observers() && !self.node(child).is_some_and(Node::is_fragment_like) {
            self.detach(child);
            self.link(parent, child, reference);
            self.bump_flags(crate::DomDirtyFlags::TREE);
            return Ok(());
        }
        let mut change = MutationRecord::new(MutationKind::ChildList, parent);
        change.added_nodes = self.take_for_insertion(child, transient);
        change.previous_sibling = self.previous_at(parent, reference);
        change.next_sibling = reference;
        self.apply_child_list(change, false);
        Ok(())
    }

    /// Atomically moves `node` into `parent` before `child` without detaching
    /// state such as shadow roots or form control state (WHATWG DOM `moveBefore`).
    pub fn move_before(
        &mut self,
        parent: NodeId,
        node: NodeId,
        child: Option<NodeId>,
    ) -> Result<(), DomError> {
        self.move_before_inner(parent, node, child, false)
    }

    /// Like [`Self::move_before`], additionally attaching transient registered
    /// observers on `node`'s old parent per WHATWG DOM §4.3.2.
    pub fn move_before_with_transient(
        &mut self,
        parent: NodeId,
        node: NodeId,
        child: Option<NodeId>,
    ) -> Result<(), DomError> {
        self.move_before_inner(parent, node, child, true)
    }

    fn move_before_inner(
        &mut self,
        parent: NodeId,
        node: NodeId,
        child: Option<NodeId>,
        transient: bool,
    ) -> Result<(), DomError> {
        self.validate_child_change(parent, ChildChange::Move { node, before: child })?;
        let reference = if child == Some(node) { self.next_sibling(node) } else { child };
        let removal = self.parent(node).and_then(|parent| self.unlink_for_removal(parent, node, transient));
        let previous = self.previous_at(parent, reference);
        self.link(parent, node, reference);
        self.bump_flags(crate::DomDirtyFlags::TREE);
        if let Some(record) = removal { self.queue_mutation(record); }
        if self.events.has_observers() {
            self.queue_mutation(MutationRecord {
                added_nodes: vec![node],
                previous_sibling: previous,
                next_sibling: reference,
                ..MutationRecord::new(MutationKind::ChildList, parent)
            });
        }
        Ok(())
    }

    fn previous_at(&self, parent: NodeId, before: Option<NodeId>) -> Option<NodeId> {
        match before {
            Some(id) => self.prev_sibling(id),
            None => self.last_child(parent),
        }
    }

    /// Sets `Node.textContent` per WHATWG DOM §4.4: replaces character data on
    /// text/comment nodes, and performs an atomic `replace_all` on element,
    /// fragment, and shadow-root nodes so observers receive a single `childList`
    /// mutation record.
    pub fn set_text_content(&mut self, node: NodeId, text: &str) {
        self.set_text_content_inner(node, text, false);
    }

    /// Like [`Self::set_text_content`], additionally attaching transient
    /// mutation observers to removed children per WHATWG DOM §4.3.2.
    pub fn set_text_content_with_transient(&mut self, node: NodeId, text: &str) {
        self.set_text_content_inner(node, text, true);
    }

    fn set_text_content_inner(&mut self, node: NodeId, text: &str, transient: bool) {
        let Some(kind) = self.node(node).map(|n| match &n.data {
            NodeData::Text(_) | NodeData::Comment(_) => 1u8,
            NodeData::Element(_) | NodeData::Fragment { .. } | NodeData::ShadowRoot { .. } => 2u8,
            NodeData::Document { .. } | NodeData::Doctype(_) => 0u8,
        }) else {
            return;
        };
        match kind {
            1 => self.set_character_data(node, text),
            2 => {
                let replacement = if text.is_empty() { None } else { Some(self.create_text(text)) };
                let _ = self.replace_all_inner(node, replacement, transient);
            }
            _ => {}
        }
    }
}
