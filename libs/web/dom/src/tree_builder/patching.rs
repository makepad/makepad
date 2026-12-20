//! `<template for>` (HTML "prepare content patching"): the content of such a
//! template is parsed straight into the place its marker names, in place of
//! what the marker's range held.

use crate::markers::MarkerKind;
use crate::node::{Namespace, NodeData, NodeId};
use crate::tokenizer::Tag;
use crate::tree::Dom;

use super::tables::is_html;
use super::HtmlParser;

/// An open `<template for>` that found its marker. The template itself is not
/// in the tree; it only sits on the stack of open elements.
#[derive(Debug)]
pub(super) struct Patch {
    pub(super) template: NodeId,
    /// The marker's parent, which receives the content.
    pub(super) parent: NodeId,
    /// The `<?marker?>` or `<?start?>` found.
    pub(super) start: NodeId,
    /// The node the content goes before: the `<?marker?>` itself or the
    /// matching `<?end?>`. `None` appends.
    pub(super) end: Option<NodeId>,
}

impl HtmlParser {
    pub(super) fn is_patch_template(&self, node: NodeId) -> bool {
        self.patches.iter().any(|p| p.template == node)
    }

    /// Where content parsed into `parent` goes, when `parent` is an open
    /// `<template for>`: before its end node while that is still a child of
    /// the target, at the target's end otherwise.
    pub(super) fn patch_place(&self, d: &Dom, parent: NodeId) -> Option<(NodeId, Option<NodeId>)> {
        let Some(patch) = self.patches.iter().rev().find(|p| p.template == parent) else {
            let (_, target, before) = self.stream.filter(|s| s.0 == parent)?;
            return Some((target, before.filter(|&node| d.parent(node) == Some(target))));
        };
        let before = patch.end.filter(|&end| d.parent(end) == Some(patch.parent));
        Some((patch.parent, before))
    }

    /// At a `<template for>` start tag: when a marker of that name is in
    /// scope, removes the range it names and returns the detached template to
    /// push. `None` leaves the tag an ordinary template.
    pub(super) fn try_open_patch(&mut self, d: &mut Dom, tag: &Tag) -> Option<NodeId> {
        let name = tag.attr("for").filter(|name| !name.is_empty())?;
        let shadow_root_mode = tag.attr("shadowrootmode").is_some_and(|mode| {
            mode.eq_ignore_ascii_case("open") || mode.eq_ignore_ascii_case("closed")
        });
        if shadow_root_mode || d.markers.is_empty() {
            return None;
        }
        let (mut scope, _) = self.appropriate_place(d, None);
        // A template in the body also reaches the markers of the head.
        // A stream into the body reaches no further than the body.
        if is_html(d, scope, "body") && self.stream.is_none_or(|s| s.1 != scope) {
            if let Some(root) = d.parent(scope).filter(|&p| is_html(d, p, "html")) {
                scope = root;
            }
        }
        let start = d.find_marker(scope, name)?;
        let parent = d.parent(start)?;
        // Only HTML content can be patched: in SVG or MathML the same markup
        // would parse differently once serialized and read again.
        let foreign_context = self.open.first() == Some(&parent)
            && self.context.and_then(|c| d.element_data(c)).is_some_and(|e| e.ns != Namespace::Html);
        let foreign_parent = matches!(
            d.node(parent).map(|n| &n.data),
            Some(NodeData::Element(e)) if e.ns != Namespace::Html
        );
        if foreign_context || foreign_parent {
            return None;
        }
        let end = match d.marker_kind(start)? {
            MarkerKind::Marker => Some(start),
            MarkerKind::End => return None,
            MarkerKind::Start => {
                let mut doomed = Vec::new();
                let mut depth = 0usize;
                let mut next = d.next_sibling(start);
                while let Some(node) = next {
                    match d.marker_kind(node) {
                        Some(MarkerKind::Start) => depth += 1,
                        Some(MarkerKind::End) if depth == 0 => break,
                        Some(MarkerKind::End) => depth -= 1,
                        _ => {}
                    }
                    doomed.push(node);
                    next = d.next_sibling(node);
                }
                for node in doomed {
                    let _ = d.remove_child(parent, node);
                }
                next
            }
        };
        let template = d.create_element(Namespace::Html, "template");
        self.patches.push(Patch { template, parent, start, end });
        Some(template)
    }

    /// When `template` closes: removes its markers, wherever scripts have
    /// moved them, and drops the template.
    pub(super) fn finish_patch(&mut self, d: &mut Dom, template: NodeId) {
        let Some(at) = self.patches.iter().rposition(|p| p.template == template) else {
            return;
        };
        let patch = self.patches.remove(at);
        for node in [Some(patch.start), patch.end.filter(|&end| end != patch.start)].into_iter().flatten() {
            if let Some(parent) = d.parent(node) {
                let _ = d.remove_child(parent, node);
            }
        }
        d.free_subtree(template);
    }
}
