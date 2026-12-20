//! Elements the host asks for by what they are, kept as the mutations happen so that no caller
//! scans a tree for them: the ones with a wheel handler attribute, and the controls that the
//! parser gave each form.
//!
//! Invariant: every listed node is alive. [`Dom::free_subtree`] forgets the ones it frees, so
//! an arena slot never enters an index through a node that held it before.

#![forbid(unsafe_code)]

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::node::{AttrNamespace, ElementData, Namespace, NodeId};
use crate::shadow::is_valid_custom_element_name;
use crate::soa::{is_sparse, NodeIdHashBuilder};
use crate::tree::Dom;

#[derive(Debug, Default)]
pub(crate) struct NodeIndex {
    /// Connected or not, in the order of their ids.
    wheel_handlers: BTreeSet<NodeId>,
    /// Form -> the controls whose `FormControlState::owner` it is.
    form_controls: HashMap<NodeId, HashSet<NodeId, NodeIdHashBuilder>, NodeIdHashBuilder>,
    /// Only branches with undefined custom elements, including shadow trees.
    upgrade_counts: HashMap<NodeId, usize, NodeIdHashBuilder>,
    upgrade_generation: u64,
}

impl NodeIndex {
    pub(crate) fn shrink_if_sparse(&mut self) {
        if is_sparse(self.form_controls.capacity(), self.form_controls.len()) {
            self.form_controls.shrink_to_fit();
        }
        if is_sparse(self.upgrade_counts.capacity(), self.upgrade_counts.len()) {
            self.upgrade_counts.shrink_to_fit();
        }
    }
}

fn is_wheel_handler(ns: AttrNamespace, name: &str) -> bool {
    ns == AttrNamespace::None && matches!(name, "onwheel" | "onmousewheel")
}

fn has_wheel_handler(e: &ElementData) -> bool {
    e.attrs.iter().any(|a| is_wheel_handler(a.ns, &a.name))
}

impl Dom {
    /// A checkpoint need only revisit existing definitions when this changes.
    /// Attributes, text and subtrees without upgrade candidates leave it alone.
    pub fn custom_element_generation(&self) -> u64 {
        self.index.upgrade_generation
    }

    /// Undefined HTML custom elements in shadow-including tree order.
    /// Skip branches with no candidates, including inert template contents.
    pub fn custom_element_candidates(&self, root: NodeId) -> Vec<NodeId> {
        let counts = &self.index.upgrade_counts;
        let Some(&count) = counts.get(&root) else { return Vec::new() };
        let mut out = Vec::with_capacity(count);
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if self.element_data(node).is_some_and(|e| !e.custom_defined && e.ns == Namespace::Html
                && is_valid_custom_element_name(&e.tag)) {
                out.push(node);
                if out.len() == count { break; }
            }
            stack.extend(self.children_rev(node).filter(|id| counts.contains_key(id)));
            if let Some(shadow) = self.shadow_root(node).filter(|s| counts.contains_key(s)) {
                stack.push(shadow);
            }
        }
        out
    }

    pub(crate) fn move_upgrade_candidates(&mut self, parent: NodeId, child: NodeId, unlink: bool) {
        if let Some(&count) = self.index.upgrade_counts.get(&child) {
            self.update_upgrade_counts(parent, count, unlink);
        }
    }

    pub(crate) fn update_upgrade_counts(&mut self, mut node: NodeId, count: usize, remove: bool) {
        self.index.upgrade_generation += 1;
        loop {
            let total = self.index.upgrade_counts.entry(node).or_default();
            if remove {
                *total -= count;
                if *total == 0 { self.index.upgrade_counts.remove(&node); }
            } else {
                *total += count;
            }
            let Some(parent) = self.parent(node).or_else(|| self.shadow_host(node)) else { break };
            node = parent;
        }
    }

    /// The elements with an `onwheel` or `onmousewheel` attribute, in a document or not.
    /// Costs their count, whatever the size of the tree.
    pub fn wheel_handler_elements(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.index.wheel_handlers.iter().copied()
    }

    /// Brings the index up to date with attribute `name` of `el`, just set or removed.
    pub(crate) fn index_attr(&mut self, el: NodeId, ns: AttrNamespace, name: &str) {
        if is_wheel_handler(ns, name) {
            self.index_wheel_handler(el);
        }
    }

    /// [`Self::index_attr`] for an element whose attributes were all given at once.
    pub(crate) fn index_wheel_handler(&mut self, el: NodeId) {
        if self.element_data(el).is_some_and(has_wheel_handler) {
            self.index.wheel_handlers.insert(el);
        } else {
            self.index.wheel_handlers.remove(&el);
        }
    }

    /// Makes `form` the form owner the parser gave the control `el`. Like
    /// [`Self::form_state_mut`], it counts as a mutation; a no-op on a node with no form state.
    pub fn set_form_owner(&mut self, el: NodeId, form: Option<NodeId>) {
        let Some(state) = self.form_state_mut(el) else { return };
        let old = std::mem::replace(&mut state.owner, form);
        if let Some(old) = old {
            self.unindex_form_control(old, el);
        }
        if let Some(form) = form {
            self.index.form_controls.entry(form).or_default().insert(el);
        }
    }

    fn unindex_form_control(&mut self, form: NodeId, el: NodeId) {
        if let Some(controls) = self.index.form_controls.get_mut(&form) {
            controls.remove(&el);
            if controls.is_empty() {
                self.index.form_controls.remove(&form);
            }
        }
    }

    /// Forgets `node`, which is being freed. A form lets go of the controls that outlive it:
    /// their owner would name whatever node takes its slot next. Costs the controls it owned.
    pub(crate) fn forget_indexed_node(&mut self, node: NodeId) {
        self.index.upgrade_counts.remove(&node);
        self.index.wheel_handlers.remove(&node);
        for control in self.index.form_controls.remove(&node).into_iter().flatten() {
            // The form is already detached. Clearing the parser's link is arena bookkeeping.
            if let Some(state) = self.element_mut(control).and_then(|e| e.form.as_mut()) {
                state.owner = None;
            }
        }
        let owner = self.element_data(node).and_then(|e| e.form.as_ref()).and_then(|f| f.owner);
        if let Some(form) = owner {
            self.unindex_form_control(form, node);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Dom, HtmlParser, NodeId};

    fn by_id(dom: &Dom, doc: NodeId, id: &str) -> NodeId {
        dom.get_element_by_id(doc, id).expect(id)
    }

    fn wheel(dom: &Dom) -> Vec<NodeId> {
        dom.wheel_handler_elements().collect()
    }

    /// What a scan over every live node finds.
    fn scanned(dom: &Dom) -> Vec<NodeId> {
        (1..dom.slot_count()).filter_map(NodeId::from_index).filter(|&n| dom.node(n).is_some())
            .filter(|&n| dom.has_attr(n, "onwheel") || dom.has_attr(n, "onmousewheel")).collect()
    }

    #[test]
    fn wheel_handler_index_follows_attributes_clones_fragments_and_frees() {
        let (mut dom, doc) = HtmlParser::parse_document(
            "<div id=a onwheel=go()><b onmousewheel=go()></b></div><template><i onwheel=x></i></template><p id=p></p>");
        assert_eq!((wheel(&dom).len(), wheel(&dom)), (3, scanned(&dom)));
        let (a, p) = (by_id(&dom, doc, "a"), by_id(&dom, doc, "p"));
        dom.set_attr(a, "onmousewheel", "go()");
        dom.remove_attr(a, "onwheel");
        assert!(wheel(&dom).contains(&a), "its other handler is left");
        dom.remove_attr(a, "onmousewheel");
        assert!(!wheel(&dom).contains(&a));
        dom.set_attr(a, "onwheel", "go()");
        let copy = dom.clone_node(a, true, 100).unwrap();
        assert_eq!((wheel(&dom).len(), wheel(&dom)), (5, scanned(&dom)), "a deep copy brings two");
        dom.append_child(p, copy).unwrap();
        dom.detach(a);
        assert!(wheel(&dom).contains(&a), "a detached element may come back");
        dom.free_subtree(a);
        assert_eq!(wheel(&dom), scanned(&dom));
        // The freed slots serve other elements.
        for _ in 0..4 {
            dom.create_element(crate::Namespace::Html, "u");
        }
        assert_eq!((wheel(&dom).len(), wheel(&dom)), (3, scanned(&dom)));
    }

    #[test]
    fn freeing_a_detached_form_does_not_dirty_its_controls() {
        let (mut dom, doc) = HtmlParser::parse_document("<form id=f><input><input id=out></form>");
        let (form, out) = (by_id(&dom, doc, "f"), by_id(&dom, doc, "out"));
        dom.detach(out);
        dom.detach(form);
        dom.clear_all_dirty_bits();
        let generation = dom.generation();
        dom.free_subtree(form);
        assert_eq!(dom.generation(), generation);
        assert_eq!(dom.dirty_bits(out), 0);
        assert_eq!(dom.element_data(out).unwrap().form.as_ref().unwrap().owner, None);
    }

    #[test]
    fn a_freed_form_lets_go_of_its_controls_wherever_they_are() {
        // Foster parenting leaves the parser's form owner on controls outside the form.
        let (mut dom, doc) = HtmlParser::parse_document(
            "<table id=t><form id=f><tr><td><input id=in><input id=out></table></form><form id=g><input id=kept></form>");
        let [form, inside, out, kept, g] = ["f", "in", "out", "kept", "g"].map(|id| by_id(&dom, doc, id));
        let owner = |dom: &Dom, n| dom.element_data(n).and_then(|e| e.form.as_ref()).and_then(|f| f.owner);
        assert_eq!([inside, out, kept].map(|n| owner(&dom, n)), [Some(form), Some(form), Some(g)]);
        // One control leaves the document: a scan of it would miss the control.
        dom.detach(out);
        dom.free_subtree(form);
        assert_eq!([inside, out, kept].map(|n| owner(&dom, n)), [None, None, Some(g)]);
        let reused = dom.create_element(crate::Namespace::Html, "form");
        assert_eq!(reused, form, "the form's slot is taken again");
        assert_eq!(owner(&dom, inside), None);
        dom.free_subtree(kept);
        assert!(dom.index.form_controls.is_empty(), "{:?}", dom.index);
    }
}
