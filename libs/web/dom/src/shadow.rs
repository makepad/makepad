//! Shadow trees, slots and the flat tree, plus the node algorithms that walk
//! them: cloning, document position and text normalization.
//!
//! A shadow root is a parentless node that names its host; the host names it
//! back in `ElementData::shadow_root`. `subtree_root` stops at a shadow root,
//! `composed_root` climbs on through hosts. Every walk here is a loop.

use std::collections::{HashSet, VecDeque};

use crate::node::{
    AttrNamespace, DomError, Namespace, NodeData, NodeId, ShadowMode, ShadowRootOptions, SlotAssignmentMode,
};
use crate::tree::Dom;
use crate::tree_builder::MAX_TREE_DEPTH;

pub const DOCUMENT_POSITION_DISCONNECTED: u16 = 0x01;
pub const DOCUMENT_POSITION_PRECEDING: u16 = 0x02;
pub const DOCUMENT_POSITION_FOLLOWING: u16 = 0x04;
pub const DOCUMENT_POSITION_CONTAINS: u16 = 0x08;
pub const DOCUMENT_POSITION_CONTAINED_BY: u16 = 0x10;
pub const DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC: u16 = 0x20;

/// A PCENChar code point from WHATWG HTML §4.13.2.
fn is_pcen_char(c: char) -> bool {
    matches!(
        c as u32,
        0x2D
            | 0x2E
            | 0x30..=0x39
            | 0x5F
            | 0x61..=0x7A
            | 0xB7
            | 0xC0..=0xD6
            | 0xD8..=0xF6
            | 0xF8..=0x37D
            | 0x37F..=0x1FFF
            | 0x200C..=0x200D
            | 0x203F..=0x2040
            | 0x2070..=0x218F
            | 0x2C00..=0x2FEF
            | 0x3001..=0xD7FF
            | 0xF900..=0xFDCF
            | 0xFDF0..=0xFFFD
            | 0x10000..=0xEFFFF
    )
}

/// A valid custom element name: starts with an ASCII lowercase letter, holds
/// a hyphen, uses only PCENChar code points, and is none of the reserved names.
fn is_valid_custom_element_name(tag: &str) -> bool {
    tag.starts_with(|c: char| c.is_ascii_lowercase())
        && tag.contains('-')
        && tag.chars().skip(1).all(is_pcen_char)
        && !matches!(
            tag,
            "annotation-xml"
                | "color-profile"
                | "font-face"
                | "font-face-src"
                | "font-face-uri"
                | "font-face-format"
                | "font-face-name"
                | "missing-glyph"
        )
}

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
        self.mark_dirty(host, crate::DIRTY_SELF);
        self.bump(crate::DomDirtyFlags::FRAME_SHADOW);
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
            if !self.is_slottable(n) || next.contains(&n) {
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
                }
            }
            self.mark_dirty(n, crate::DIRTY_SELF);
            next.push(n);
        }
        if !next.is_empty() {
            self.manual_slots.insert(slot, next);
        }
        self.mark_dirty(slot, crate::DIRTY_SELF);
        self.bump(crate::DomDirtyFlags::ATTR);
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

    /// The first slot of each name in a shadow tree, in tree order.
    fn first_slots(&self, shadow: NodeId) -> Vec<(&str, NodeId)> {
        let mut slots: Vec<(&str, NodeId)> = Vec::new();
        for n in self.descendants(shadow) {
            if self.is_slot(n) {
                let name = self.slot_name(n);
                if !slots.iter().any(|&(s, _)| s == name) {
                    slots.push((name, n));
                }
            }
        }
        slots
    }

    /// The slot a host's child is assigned to: in named mode, the first slot
    /// in the host's shadow tree whose name is the child's `slot` attribute;
    /// in manual mode, the child's manually assigned slot if it lives in the
    /// host's shadow tree.
    pub fn assigned_slot(&self, node: NodeId) -> Option<NodeId> {
        if !self.is_slottable(node) {
            return None;
        }
        let shadow = self.shadow_root(self.parent(node)?)?;
        match self.shadow_slot_assignment(shadow)? {
            SlotAssignmentMode::Named => {
                let want = self.wanted_slot(node);
                self.descendants(shadow).find(|&n| self.is_slot(n) && self.slot_name(n) == want)
            }
            SlotAssignmentMode::Manual => {
                let slot = *self.manual_slot_of.get(&node)?;
                (self.is_slot(slot) && self.subtree_root(slot) == shadow).then_some(slot)
            }
        }
    }

    /// The host's children assigned to `slot`, in tree order (named mode) or
    /// manual-assignment order (manual mode).
    fn slottables(&self, slot: NodeId) -> Vec<NodeId> {
        let shadow = self.subtree_root(slot);
        let Some(host) = self.shadow_host(shadow) else {
            return Vec::new();
        };
        match self.shadow_slot_assignment(shadow) {
            Some(SlotAssignmentMode::Manual) => self
                .manual_slots
                .get(&slot)
                .map(|list| {
                    list.iter()
                        .copied()
                        .filter(|&c| self.is_slottable(c) && self.parent(c) == Some(host))
                        .collect()
                })
                .unwrap_or_default(),
            Some(SlotAssignmentMode::Named) => {
                let slots = self.first_slots(shadow);
                self.children(host)
                    .filter(|&c| self.is_slottable(c))
                    .filter(|&c| slots.iter().find(|&&(s, _)| s == self.wanted_slot(c)).map(|&(_, n)| n) == Some(slot))
                    .collect()
            }
            None => Vec::new(),
        }
    }

    /// The nodes assigned to a slot. With `flatten`, a slot with none gives
    /// its own slottable children (its fallback), and each slot among the
    /// result gives its flattened nodes in its place. Costs one pass over a
    /// shadow tree per slot expanded; nesting stops at `MAX_TREE_DEPTH`.
    pub fn assigned_nodes(&self, slot: NodeId, flatten: bool) -> Vec<NodeId> {
        if !flatten {
            return if self.is_slot(slot) { self.slottables(slot) } else { Vec::new() };
        }
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        let mut stack = vec![(slot, 0usize)];
        while let Some((n, depth)) = stack.pop() {
            let expand = self.is_slot(n)
                && self.shadow_host(self.subtree_root(n)).is_some()
                && depth < MAX_TREE_DEPTH
                && visited.insert(n);
            if !expand {
                if n != slot {
                    out.push(n);
                }
                continue;
            }
            let mut items = self.slottables(n);
            if items.is_empty() {
                items = self.children(n).filter(|&c| self.is_slottable(c)).collect();
            }
            stack.extend(items.into_iter().rev().map(|c| (c, depth + 1)));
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
        if self.is_slot(node) && self.shadow_host(self.subtree_root(node)).is_some() {
            let assigned = self.slottables(node);
            if !assigned.is_empty() {
                return assigned;
            }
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
                let id = e.id().filter(|id| !id.is_empty()).map(str::to_string);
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
                el
            }
            Some(NodeData::Document { quirks_mode }) => {
                let doc = self.create_document();
                self.set_quirks_mode(doc, quirks_mode);
                doc
            }
            Some(NodeData::Fragment { .. }) => self.create_fragment(),
            Some(data) => self.alloc(data),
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
            if self.node_count() + need > max_nodes {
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
        self.bump(crate::DomDirtyFlags::TREE);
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

    /// Records whether a custom element's definition has run (`:defined`).
    pub fn set_custom_defined(&mut self, el: NodeId, defined: bool) {
        if let Some(data) = self.element_mut(el) {
            if data.custom_defined != defined {
                data.custom_defined = defined;
                self.mark_dirty(el, crate::DIRTY_SELF | crate::DIRTY_PSEUDO);
                self.bump(crate::DomDirtyFlags::ATTR);
            }
        }
    }
}
