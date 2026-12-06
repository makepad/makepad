//! Shadow trees, slots and the flat tree, plus the node algorithms that walk
//! them: cloning, document position and text normalization.
//!
//! A shadow root is a parentless node that names its host; the host names it
//! back in `ElementData::shadow_root`. `subtree_root` stops at a shadow root,
//! `composed_root` climbs on through hosts. Every walk here is a loop.

use std::collections::{HashSet, VecDeque};

use crate::node::{DomError, Namespace, NodeData, NodeId, ShadowMode};
use crate::tree::Dom;
use crate::tree_builder::MAX_TREE_DEPTH;

pub const DOCUMENT_POSITION_DISCONNECTED: u16 = 0x01;
pub const DOCUMENT_POSITION_PRECEDING: u16 = 0x02;
pub const DOCUMENT_POSITION_FOLLOWING: u16 = 0x04;
pub const DOCUMENT_POSITION_CONTAINS: u16 = 0x08;
pub const DOCUMENT_POSITION_CONTAINED_BY: u16 = 0x10;
pub const DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC: u16 = 0x20;

/// A valid custom element name: starts with an ASCII lowercase letter, holds
/// a hyphen and no ASCII uppercase, and is none of the reserved names.
fn is_valid_custom_element_name(tag: &str) -> bool {
    tag.starts_with(|c: char| c.is_ascii_lowercase())
        && tag.contains('-')
        && !tag.chars().any(|c| c.is_ascii_uppercase())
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
        let el = self.node(host).ok_or(DomError::InvalidNode)?.as_element().ok_or(DomError::HierarchyRequest)?;
        if !is_valid_shadow_host_tag(el.ns, &el.tag) || el.shadow_root.is_some() {
            return Err(DomError::HierarchyRequest);
        }
        let root = self.alloc(NodeData::ShadowRoot { host, mode, delegates_focus });
        if let Some(el) = self.element_mut(host) {
            el.shadow_root = Some(root);
        }
        self.generation += 1;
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
        self.get_attr(el, "name").unwrap_or("")
    }

    fn is_slot(&self, n: NodeId) -> bool {
        self.is_element(n, Namespace::Html, "slot")
    }

    fn is_slottable(&self, n: NodeId) -> bool {
        self.node(n).is_some_and(|n| n.is_element() || n.is_text())
    }

    /// The slot name a slottable asks for: its `slot` attribute, or empty.
    fn wanted_slot(&self, n: NodeId) -> &str {
        self.get_attr(n, "slot").unwrap_or("")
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

    /// The slot a host's child is assigned to: the first slot in the host's
    /// shadow tree whose name is the child's `slot` attribute.
    pub fn assigned_slot(&self, node: NodeId) -> Option<NodeId> {
        if !self.is_slottable(node) {
            return None;
        }
        let shadow = self.shadow_root(self.parent(node)?)?;
        let want = self.wanted_slot(node);
        self.descendants(shadow).find(|&n| self.is_slot(n) && self.slot_name(n) == want)
    }

    /// The host's children assigned to `slot`, in tree order.
    fn slottables(&self, slot: NodeId) -> Vec<NodeId> {
        let Some(host) = self.shadow_host(self.subtree_root(slot)) else {
            return Vec::new();
        };
        let slots = self.first_slots(self.subtree_root(slot));
        self.children(host)
            .filter(|&c| self.is_slottable(c))
            .filter(|&c| slots.iter().find(|&&(s, _)| s == self.wanted_slot(c)).map(|&(_, n)| n) == Some(slot))
            .collect()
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
    /// and, when `deep`, its descendants and template contents. Fails with
    /// `HierarchyRequest` for a shadow root, and when the arena would hold
    /// more than `max_nodes` nodes (nothing is left allocated then).
    pub fn clone_node(&mut self, root: NodeId, deep: bool, max_nodes: usize) -> Result<NodeId, DomError> {
        let node = self.node(root).ok_or(DomError::InvalidNode)?;
        if node.is_shadow_root() {
            return Err(DomError::HierarchyRequest);
        }
        let mut copy: Option<NodeId> = None;
        // Breadth-first: each parent's children are queued, and so appended, in order.
        let mut queue: VecDeque<(NodeId, Option<NodeId>)> = VecDeque::from([(root, None)]);
        while let Some((src, parent)) = queue.pop_front() {
            let template = self.element_data(src).and_then(|e| e.template_content);
            let need = if template.is_some() { 2 } else { 1 };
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
            if deep {
                queue.extend(self.children(src).map(|c| (c, Some(dst))));
                if let (Some(from), Some(to)) = (template, self.template_content(dst)) {
                    queue.extend(self.children(from).map(|c| (c, Some(to))));
                }
            }
        }
        self.generation += 1;
        Ok(copy.expect("the root is cloned first"))
    }

    /// `b`'s position relative to `a`, as `Node.compareDocumentPosition`
    /// answers it with `a` the receiver.
    pub fn compare_document_position(&self, a: NodeId, b: NodeId) -> u16 {
        if a == b {
            return 0;
        }
        if self.node(a).is_none() || self.node(b).is_none() || self.subtree_root(a) != self.subtree_root(b) {
            let order = if a < b { DOCUMENT_POSITION_FOLLOWING } else { DOCUMENT_POSITION_PRECEDING };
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
                    self.detach(first);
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
                    self.detach(n);
                }
            }
        }
    }

    /// Records whether a custom element's definition has run (`:defined`).
    pub fn set_custom_defined(&mut self, el: NodeId, defined: bool) {
        if let Some(data) = self.element_mut(el) {
            if data.custom_defined != defined {
                data.custom_defined = defined;
                self.generation += 1;
            }
        }
    }
}
