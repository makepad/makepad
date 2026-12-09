//! Atomic DOM tree replacement primitives per WHATWG DOM §4.2.3 & §4.4:
//! `replace_child`, `replace_all`, and `set_text_content`, each emitting a
//! single `childList` mutation record when replacing children.

use crate::events::{MutationKind, MutationRecord};
use crate::node::{DomError, Node, NodeData, NodeId};
use crate::tree::Dom;

impl Dom {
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
        self.ensure_replace_valid(parent, new_child, Some(old_child))?;
        let mut reference = self.next_sibling(old_child);
        if reference == Some(new_child) {
            reference = self.next_sibling(new_child);
        }
        let previous = self.prev_sibling(old_child);
        let observed = self.events.has_observers();

        // WHATWG DOM §4.2.3 "replace": adopt/detach `new_child` (or unpack fragment)
        // BEFORE silently removing `old_child`, so internal/self replacement emits
        // exact spec records (including `previous_sibling` before removal).
        let added_nodes: Vec<NodeId> = if self.node(new_child).is_some_and(Node::is_fragment_like) {
            let nodes: Vec<NodeId> = self.children(new_child).collect();
            for &n in &nodes {
                if transient && observed {
                    self.attach_transient_observers(n, new_child);
                }
                self.unlink(n);
            }
            if observed && !nodes.is_empty() {
                self.queue_mutation(MutationRecord {
                    removed_nodes: nodes.clone(),
                    ..MutationRecord::new(MutationKind::ChildList, new_child)
                });
            }
            nodes
        } else {
            if self.parent(new_child).is_some() {
                if transient {
                    self.detach_with_transient(new_child);
                } else {
                    self.detach(new_child);
                }
            }
            vec![new_child]
        };

        let removed_nodes = if self.parent(old_child) == Some(parent) {
            if transient && observed {
                self.attach_transient_observers(old_child, parent);
            }
            self.unlink(old_child);
            vec![old_child]
        } else {
            Vec::new()
        };

        for &n in &added_nodes {
            self.link(parent, n, reference);
        }
        self.bump_flags(crate::DomDirtyFlags::TREE);
        if observed && (!removed_nodes.is_empty() || !added_nodes.is_empty()) {
            self.queue_mutation(MutationRecord {
                added_nodes,
                removed_nodes,
                previous_sibling: previous,
                next_sibling: reference,
                ..MutationRecord::new(MutationKind::ChildList, parent)
            });
        }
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
        match replacement {
            Some(node) => self.ensure_replace_valid(parent, node, None)?,
            None => {
                let parent_node = self.node(parent).ok_or(DomError::InvalidNode)?;
                match parent_node.data {
                    NodeData::Document { .. }
                    | NodeData::Fragment { .. }
                    | NodeData::Element(_)
                    | NodeData::ShadowRoot { .. } => {}
                    _ => return Err(DomError::HierarchyRequest),
                }
            }
        }
        let observed = self.events.has_observers();
        let removed_nodes: Vec<NodeId> = self.children(parent).collect();
        for &n in &removed_nodes {
            if transient && observed {
                self.attach_transient_observers(n, parent);
            }
            self.unlink(n);
        }

        let added_nodes: Vec<NodeId> = match replacement {
            None => Vec::new(),
            Some(node) if self.node(node).is_some_and(Node::is_fragment_like) => {
                let nodes: Vec<NodeId> = self.children(node).collect();
                for &n in &nodes {
                    if transient && observed {
                        self.attach_transient_observers(n, node);
                    }
                    self.unlink(n);
                }
                if observed && !nodes.is_empty() {
                    self.queue_mutation(MutationRecord {
                        removed_nodes: nodes.clone(),
                        ..MutationRecord::new(MutationKind::ChildList, node)
                    });
                }
                nodes
            }
            Some(node) => {
                if self.parent(node).is_some() {
                    if transient {
                        self.detach_with_transient(node);
                    } else {
                        self.detach(node);
                    }
                }
                vec![node]
            }
        };

        for &n in &added_nodes {
            self.link(parent, n, None);
        }
        self.bump_flags(crate::DomDirtyFlags::TREE);
        if observed && (!removed_nodes.is_empty() || !added_nodes.is_empty()) {
            self.queue_mutation(MutationRecord {
                added_nodes,
                removed_nodes,
                previous_sibling: None,
                next_sibling: None,
                ..MutationRecord::new(MutationKind::ChildList, parent)
            });
        }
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
        self.ensure_insert_valid(parent, child, reference)?;
        let mut reference = reference;
        if reference == Some(child) {
            reference = self.next_sibling(child);
        }
        let observed = self.events.has_observers();
        let moved: Vec<NodeId> = if self.node(child).is_some_and(Node::is_fragment_like) {
            let nodes: Vec<NodeId> = self.children(child).collect();
            for &n in &nodes {
                if observed {
                    self.attach_transient_observers(n, child);
                }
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
                self.detach_with_transient(child);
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
        self.bump_flags(crate::DomDirtyFlags::TREE);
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
        let parent_node = self.node(parent).ok_or(DomError::InvalidNode)?;
        let node_ref = self.node(node).ok_or(DomError::InvalidNode)?;
        let parent_is_doc = match parent_node.data {
            NodeData::Document { .. } => true,
            NodeData::Fragment { .. } | NodeData::Element(_) | NodeData::ShadowRoot { .. } => false,
            _ => return Err(DomError::HierarchyRequest),
        };
        // WHATWG DOM "ensure pre-move validity": only Element or CharacterData,
        // and `node` must share a shadow-including root with `parent`.
        match node_ref.data {
            NodeData::Element(_) | NodeData::Text(_) | NodeData::Comment(_) => {}
            _ => return Err(DomError::HierarchyRequest),
        }
        if self.composed_root(node) != self.composed_root(parent) {
            return Err(DomError::HierarchyRequest);
        }
        if self.is_host_including_inclusive_ancestor(node, parent) {
            return Err(DomError::HierarchyRequest);
        }
        if let Some(c) = child {
            if self.node(c).is_none() {
                return Err(DomError::InvalidNode);
            }
            if self.parent(c) != Some(parent) {
                return Err(DomError::NotFound);
            }
        }
        if parent_is_doc {
            match node_ref.data {
                NodeData::Text(_) => return Err(DomError::HierarchyRequest),
                NodeData::Element(_) => {
                    let other_el = self.children(parent).any(|c| c != node && self.element_data(c).is_some());
                    if other_el {
                        return Err(DomError::HierarchyRequest);
                    }
                    let mut cur = child;
                    while let Some(id) = cur {
                        if matches!(self.node(id).map(|n| &n.data), Some(NodeData::Doctype(_))) {
                            return Err(DomError::HierarchyRequest);
                        }
                        cur = self.next_sibling(id);
                    }
                }
                _ => {}
            }
        }
        let mut reference = child;
        if reference == Some(node) {
            reference = self.next_sibling(node);
        }
        let old_parent = self.parent(node);
        let old_prev = self.prev_sibling(node);
        let old_next = self.next_sibling(node);
        let observed = self.events.has_observers();

        if transient && observed {
            if let Some(op) = old_parent {
                self.attach_transient_observers(node, op);
            }
        }
        self.unlink(node);
        let new_prev = match reference {
            Some(r) => self.prev_sibling(r),
            None => self.last_child(parent),
        };
        self.link(parent, node, reference);
        self.bump_flags(crate::DomDirtyFlags::TREE);

        if observed {
            if let Some(op) = old_parent {
                self.queue_mutation(MutationRecord {
                    removed_nodes: vec![node],
                    previous_sibling: old_prev,
                    next_sibling: old_next,
                    ..MutationRecord::new(MutationKind::ChildList, op)
                });
            }
            self.queue_mutation(MutationRecord {
                added_nodes: vec![node],
                previous_sibling: new_prev,
                next_sibling: reference,
                ..MutationRecord::new(MutationKind::ChildList, parent)
            });
        }
        Ok(())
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

    /// Validates `replace_child` (`old_child = Some(c)`) or `replace_all`
    /// (`old_child = None`, treating all existing children of `parent` as removed).
    fn ensure_replace_valid(
        &self,
        parent: NodeId,
        new_child: NodeId,
        old_child: Option<NodeId>,
    ) -> Result<(), DomError> {
        let parent_node = self.node(parent).ok_or(DomError::InvalidNode)?;
        let child_node = self.node(new_child).ok_or(DomError::InvalidNode)?;
        let parent_is_doc = match parent_node.data {
            NodeData::Document { .. } => true,
            NodeData::Fragment { .. } | NodeData::Element(_) | NodeData::ShadowRoot { .. } => false,
            _ => return Err(DomError::HierarchyRequest),
        };
        if self.is_host_including_inclusive_ancestor(new_child, parent) {
            return Err(DomError::HierarchyRequest);
        }
        if let Some(old) = old_child {
            if self.node(old).is_none() {
                return Err(DomError::InvalidNode);
            }
            if self.parent(old) != Some(parent) {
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
        let (other_el, other_doctype, doctype_after, el_before) = match old_child {
            None => (false, false, false, false),
            Some(old) => {
                let other_el = self.children(parent).any(|c| c != old && is_el(c));
                let other_doctype = self.children(parent).any(|c| c != old && is_doctype(c));
                let mut doctype_after = false;
                let mut cur = self.next_sibling(old);
                while let Some(id) = cur {
                    if is_doctype(id) {
                        doctype_after = true;
                        break;
                    }
                    cur = self.next_sibling(id);
                }
                let mut el_before = false;
                let mut cur = self.prev_sibling(old);
                while let Some(id) = cur {
                    if is_el(id) {
                        el_before = true;
                        break;
                    }
                    cur = self.prev_sibling(id);
                }
                (other_el, other_doctype, doctype_after, el_before)
            }
        };
        match &child_node.data {
            NodeData::Fragment { .. } | NodeData::ShadowRoot { .. } => {
                let elements = self.children(new_child).filter(|&c| is_el(c)).count();
                let has_text = self.children(new_child).any(|c| self.node(c).is_some_and(Node::is_text));
                if has_text || elements > 1 || (elements == 1 && (other_el || doctype_after)) {
                    return Err(DomError::HierarchyRequest);
                }
            }
            NodeData::Element(_) if other_el || doctype_after => return Err(DomError::HierarchyRequest),
            NodeData::Doctype(_) if other_doctype || el_before => return Err(DomError::HierarchyRequest),
            _ => {}
        }
        Ok(())
    }
}
