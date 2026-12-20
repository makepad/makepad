//! Patch markers: the `<?marker?>`, `<?start?>` and `<?end?>` processing
//! instructions a `<template for>` writes into (HTML §4.12.3). A marker is a
//! comment node with its target recorded here; named ones are indexed, so
//! finding one does not walk the document.

use std::collections::HashMap;

use crate::node::{NodeData, NodeId};
use crate::pseudo_attrs::parse_pseudo_attributes;
use crate::shadow::DOCUMENT_POSITION_FOLLOWING;
use crate::tree::Dom;

/// The target of a marker processing instruction. Targets are case-sensitive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkerKind {
    /// `<?marker?>`: a single insertion point.
    Marker,
    /// `<?start?>`: opens a range, up to its `<?end?>` or the parent's end.
    Start,
    /// `<?end?>`.
    End,
}

impl MarkerKind {
    pub fn from_target(target: &str) -> Option<Self> {
        match target {
            "marker" => Some(MarkerKind::Marker),
            "start" => Some(MarkerKind::Start),
            "end" => Some(MarkerKind::End),
            _ => None,
        }
    }

    pub fn target(self) -> &'static str {
        match self {
            MarkerKind::Marker => "marker",
            MarkerKind::Start => "start",
            MarkerKind::End => "end",
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Markers {
    /// Each marker node with its kind and the name it is indexed under.
    nodes: HashMap<NodeId, (MarkerKind, Option<String>)>,
    /// `marker` and `start` nodes by their `name` pseudo-attribute.
    named: HashMap<String, Vec<NodeId>>,
}

impl Markers {
    pub(crate) fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    fn unindex(&mut self, node: NodeId) -> Option<MarkerKind> {
        let (kind, name) = self.nodes.remove(&node)?;
        if let Some(name) = name {
            if let Some(list) = self.named.get_mut(&name) {
                list.retain(|&n| n != node);
                if list.is_empty() {
                    self.named.remove(&name);
                }
            }
        }
        Some(kind)
    }

    pub(crate) fn forget(&mut self, node: NodeId) {
        self.unindex(node);
    }
}

impl Dom {
    /// Records that the comment node `node` is a processing instruction with
    /// `target`. Only marker targets are kept; the node serializes as one.
    pub fn set_marker_target(&mut self, node: NodeId, target: &str) {
        self.markers.forget(node);
        if let Some(kind) = MarkerKind::from_target(target) {
            self.index_marker(node, kind);
        }
    }

    /// The kind of the marker `node`, if it is one.
    pub fn marker_kind(&self, node: NodeId) -> Option<MarkerKind> {
        self.markers.nodes.get(&node).map(|&(kind, _)| kind)
    }

    /// Re-reads a marker's name after its data changed.
    pub(crate) fn reindex_marker(&mut self, node: NodeId) {
        if let Some(kind) = self.markers.unindex(node) {
            self.index_marker(node, kind);
        }
    }

    fn index_marker(&mut self, node: NodeId, kind: MarkerKind) {
        let Some(NodeData::Comment(data)) = self.node(node).map(|n| &n.data) else {
            return;
        };
        let name = (kind != MarkerKind::End)
            .then(|| parse_pseudo_attributes(data).into_iter().find(|(name, _)| name == "name"))
            .flatten()
            .map(|(_, value)| value)
            .filter(|value| !value.is_empty());
        if let Some(name) = &name {
            self.markers.named.entry(name.clone()).or_default().push(node);
        }
        self.markers.nodes.insert(node, (kind, name));
    }

    /// The first `marker` or `start` named `name` below `scope`, in tree
    /// order. Cost: the markers of that name times the tree depth.
    pub(crate) fn find_marker(&self, scope: NodeId, name: &str) -> Option<NodeId> {
        let below = |node: &NodeId| {
            std::iter::successors(self.parent(*node), |&n| self.parent(n)).any(|n| n == scope)
        };
        self.markers
            .named
            .get(name)?
            .iter()
            .copied()
            .filter(below)
            .reduce(|first, other| {
                if self.compare_document_position(first, other) & DOCUMENT_POSITION_FOLLOWING != 0 {
                    first
                } else {
                    other
                }
            })
    }
}
