//! Attributes of the arena tree and the id index.
//!
//! Every attribute mutation records, before it happens, the element's
//! pre-mutation snapshot (when the element is attached; see
//! `snapshot.rs`), then marks the element's restyle dirty bits and the
//! dirty-tracking sets.

#![forbid(unsafe_code)]

use makepad_compact_str::CompactStr;

use crate::dirty::{attr_affects_layout_input, attr_flags};
use crate::events::{MutationKind, MutationRecord};
use crate::node::{Attr, AttrNamespace, NodeId};
use crate::soa::node_dirty::{DIRTY_ATTR, DIRTY_SELF};
use crate::tree::Dom;

impl Dom {
    pub fn get_attr(&self, el: NodeId, name: &str) -> Option<&str> {
        self.element_data(el)?.attr(name)
    }

    pub fn has_attr(&self, el: NodeId, name: &str) -> bool {
        self.get_attr(el, name).is_some()
    }

    /// After reflecting the empty content attribute, associate its explicitly
    /// assigned elements. Ordinary attribute writes discard this association.
    pub fn set_attr_targets(&mut self, el: NodeId, name: &'static str, targets: &[NodeId]) {
        let handles = targets.iter().filter_map(|&t| self.handle(t)).collect();
        self.attr_targets.entry(el).or_default().insert(name, handles);
    }

    fn clear_attr_targets(&mut self, el: NodeId, ns: AttrNamespace, name: &str) {
        if ns != AttrNamespace::None || self.attr_targets.is_empty() { return; }
        if let Some(attrs) = self.attr_targets.get_mut(&el) {
            attrs.remove(name);
            if attrs.is_empty() { self.attr_targets.remove(&el); }
        }
    }

    /// HTML associated elements. ID references are local to the same tree.
    /// Explicit references may also point outwards through shadow hosts.
    pub fn attr_targets(&self, el: NodeId, name: &str, raw: &str, list: bool) -> Vec<NodeId> {
        if let Some(targets) = self.attr_targets.get(&el).and_then(|a| a.get(name)) {
            return targets.iter().filter_map(|&handle| self.resolve(handle))
                .filter(|&t| self.is_shadow_including_ancestor(self.subtree_root(t), el)).collect();
        }
        let root = self.subtree_root(el);
        if list {
            raw.split_ascii_whitespace().filter_map(|id| self.get_element_by_id(root, id)).collect()
        } else {
            self.get_element_by_id(root, raw).into_iter().collect()
        }
    }

    /// Sets an attribute by its qualified name; a no-op on a non-element.
    pub fn set_attr(&mut self, el: NodeId, name: &str, value: &str) {
        self.set_attr_ns(el, AttrNamespace::None, name, value);
    }

    /// Sets an attribute with its namespace. An existing attribute of the
    /// same qualified name keeps its position and takes the value.
    pub fn set_attr_ns(&mut self, el: NodeId, ns: AttrNamespace, name: &str, value: &str) {
        self.put_attr(el, Attr { ns, name: name.into(), value: value.into() });
    }

    /// [`Self::set_attr_ns`] with texts that may already be shared.
    pub(crate) fn put_attr(&mut self, el: NodeId, attr: Attr) {
        let (ns, attr_name, value) = (attr.ns, attr.name.clone(), attr.value.clone());
        let name = attr_name.as_str();
        let observed = self.events.has_observers();
        let Some((flags, touches_layout)) = self
            .element_data(el)
            .map(|e| (attr_flags(e, ns, name), attr_affects_layout_input(e, ns, name)))
        else {
            return;
        };
        self.clear_attr_targets(el, ns, name);
        let attached = !self.is_detached_subtree(el);
        if attached {
            self.note_attr_snapshot(el, ns, name);
            self.journal_attr(el, ns, name);
        }
        let Some(data) = self.element_mut(el) else {
            return;
        };
        let old = match data.attrs.iter_mut().find(|a| a.ns == ns && a.name == name) {
            Some(old) => Some(std::mem::replace(&mut old.value, attr.value)),
            None => {
                data.attrs.push(attr);
                None
            }
        };
        if ns == AttrNamespace::None && name == "class" {
            data.classes = split_classes(&value);
        }
        if ns == AttrNamespace::None && name == "id" {
            if let Some(old) = &old {
                self.unindex_id(old, el);
            }
            if !value.is_empty() {
                self.id_index.entry(value).or_default().push(el);
            }
        }
        if old.is_none() {
            self.index_attr(el, ns, name);
        }
        self.mark_dirty(el, DIRTY_SELF | DIRTY_ATTR);
        self.bump_attr_known(el, flags, touches_layout, attached);
        self.note_slotting(el, ns, name);
        self.aspects_attr(el, ns, name);
        if observed {
            self.queue_mutation(MutationRecord {
                attribute_name: Some(attr_name),
                attribute_namespace: (ns != AttrNamespace::None).then_some(ns),
                old_value: old,
                ..MutationRecord::new(MutationKind::Attributes, el)
            });
        }
    }

    /// Removes the first attribute whose qualified name is `name`, in any
    /// namespace.
    pub fn remove_attr(&mut self, el: NodeId, name: &str) {
        let ns = self.element_data(el).and_then(|d| d.attrs.iter().find(|a| a.name == name)).map(|a| a.ns);
        if let Some(ns) = ns {
            self.remove_attr_ns(el, ns, name);
        }
    }

    /// Removes the attribute matching exact `(ns, name)` pair.
    pub fn remove_attr_ns(&mut self, el: NodeId, ns: AttrNamespace, name: &str) {
        let observed = self.events.has_observers();
        if self.element_data(el).and_then(|d| d.attr_ns(ns, name)).is_none() {
            return;
        }
        self.clear_attr_targets(el, ns, name);
        let attached = !self.is_detached_subtree(el);
        if attached {
            self.note_attr_snapshot(el, ns, name);
            self.journal_attr(el, ns, name);
        }
        let Some(data) = self.element_mut(el) else {
            return;
        };
        let Some(pos) = data.attrs.iter().position(|a| a.ns == ns && a.name == name) else {
            return;
        };
        let removed = data.attrs.remove(pos);
        if data.attrs.is_empty() {
            data.attrs = Vec::new();
        }
        let flags = attr_flags(data, ns, name);
        let touches_layout = attr_affects_layout_input(data, ns, name);
        let old = removed.value;
        if ns == AttrNamespace::None && name == "class" {
            data.classes = Vec::new();
        }
        if ns == AttrNamespace::None && name == "id" {
            self.unindex_id(&old, el);
        }
        self.index_attr(el, ns, name);
        self.mark_dirty(el, DIRTY_SELF | DIRTY_ATTR);
        self.bump_attr_known(el, flags, touches_layout, attached);
        self.note_slotting(el, ns, name);
        self.aspects_attr(el, ns, name);
        if observed {
            self.queue_mutation(MutationRecord {
                attribute_name: Some(name.into()),
                attribute_namespace: (ns != AttrNamespace::None).then_some(ns),
                old_value: Some(old),
                ..MutationRecord::new(MutationKind::Attributes, el)
            });
        }
    }

    pub(crate) fn unindex_id(&mut self, id: &str, el: NodeId) {
        if let Some(list) = self.id_index.get_mut(id) {
            if let Some(pos) = list.iter().position(|&n| n == el) {
                list.swap_remove(pos);
            }
            if list.is_empty() {
                self.id_index.remove(id);
            } else {
                // A once-large list of duplicates returns its memory as it empties.
                crate::soa::shrink_vec_if_sparse(list);
            }
        }
    }

    /// The first element in tree order under the root `doc` whose `id`
    /// attribute is `id`. The empty string names no element.
    pub fn get_element_by_id(&self, doc: NodeId, id: &str) -> Option<NodeId> {
        if id.is_empty() {
            return None;
        }
        let mut best: Option<NodeId> = None;
        for &el in self.id_index.get(id)? {
            if self.subtree_root(el) != doc {
                continue;
            }
            best = match best {
                Some(b) if self.precedes(b, el) => Some(b),
                _ => Some(el),
            };
        }
        best
    }
}

/// The classes of a `class` value: split on ASCII whitespace, without
/// duplicates; no allocation for a value without any.
fn split_classes(value: &str) -> Vec<CompactStr> {
    let mut out: Vec<CompactStr> = Vec::with_capacity(value.split_ascii_whitespace().count());
    for class in value.split_ascii_whitespace() {
        if !out.iter().any(|c| c == class) {
            out.push(class.into());
        }
    }
    out
}
