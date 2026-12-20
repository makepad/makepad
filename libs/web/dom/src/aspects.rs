//! The document aspects: ordered registries of the elements reconciliation
//! reads by kind (style sheets, `<base>`, `<title>`, frames, pictures and
//! shadow hosts), one set per scope, a document or a shadow root, each list
//! in tree order. They follow every link, unlink, attribute change, shadow
//! attachment and free as it happens, so a list never holds a removed or
//! adopted element and never misses an inserted one, with no rescans.
//!
//! Each node with members in its subtree carries their count, within its
//! own tree (a shadow tree counts up to its root, a template's content up to
//! its fragment), so linking or unlinking a subtree costs its depth plus its
//! members, whatever its size. A detached tree keeps its counts and joins a
//! scope's lists when it is inserted; a shadow root's lists live as long as
//! the root, connected or not ([`Dom::composed_root`] tells).
//!
//! Off until the owner calls [`Dom::enable_document_aspects`], which builds
//! the registries from the arena once.

#![forbid(unsafe_code)]

use std::collections::HashMap;

use crate::node::{AttrNamespace, ElementData, Namespace, Node, NodeData, NodeId};
use crate::soa::{is_sparse, NodeIdHashBuilder};
use crate::tree::Dom;

/// What a registry lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AspectKind {
    /// HTML and SVG `<style>`, HTML `<link>` whose `rel` has `stylesheet`.
    StyleSheet,
    /// HTML `<base>`.
    Base,
    /// HTML `<title>`.
    Title,
    /// `<iframe>` and `<frame>`.
    Frame,
    /// What paints an image or media resource: `<img>`, `<picture>`,
    /// `<source>`, `<video>`, `<audio>`, `<embed>`, `<object>`, `<canvas>`,
    /// `<input type=image>`, SVG `<svg>` and `<image>`.
    Picture,
    /// Elements with a shadow root.
    ShadowHost,
}

impl AspectKind {
    pub const ALL: [AspectKind; 6] =
        [Self::StyleSheet, Self::Base, Self::Title, Self::Frame, Self::Picture, Self::ShadowHost];

    #[inline]
    const fn bit(self) -> u8 {
        1 << self as u8
    }
}

const KINDS: usize = AspectKind::ALL.len();

/// The kinds `e` is listed as.
fn element_aspects(e: &ElementData) -> u8 {
    let has_token = |name: &str, token: &str| {
        e.attr(name).is_some_and(|v| v.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case(token)))
    };
    let kind = match (e.ns, e.tag.as_str()) {
        (Namespace::Html | Namespace::Svg, "style") => Some(AspectKind::StyleSheet),
        (Namespace::Html, "link") if has_token("rel", "stylesheet") => Some(AspectKind::StyleSheet),
        (Namespace::Html, "base") => Some(AspectKind::Base),
        (Namespace::Html, "title") => Some(AspectKind::Title),
        (Namespace::Html, "iframe" | "frame") => Some(AspectKind::Frame),
        (Namespace::Html, "img" | "picture" | "source" | "video" | "audio" | "embed" | "object" | "canvas")
        | (Namespace::Svg, "svg" | "image") => Some(AspectKind::Picture),
        (Namespace::Html, "input") if e.attr("type").is_some_and(|t| t.trim().eq_ignore_ascii_case("image")) => {
            Some(AspectKind::Picture)
        }
        _ => None,
    };
    let host = if e.shadow_root.is_some() { AspectKind::ShadowHost.bit() } else { 0 };
    kind.map_or(0, AspectKind::bit) | host
}

/// One scope's lists, in tree order, and their generations.
#[derive(Debug, Default)]
struct ScopeAspects {
    lists: [Vec<NodeId>; KINDS],
    generations: [u64; KINDS],
}

#[derive(Debug, Default)]
pub(crate) struct DocumentAspects {
    enabled: bool,
    /// Each listed element and its kinds, connected or not.
    members: HashMap<NodeId, u8, NodeIdHashBuilder>,
    /// The members in each node's subtree, itself included, within its tree.
    counts: HashMap<NodeId, u32, NodeIdHashBuilder>,
    /// By scope: a document or a shadow root.
    scopes: HashMap<NodeId, ScopeAspects, NodeIdHashBuilder>,
    /// Grows on every list change of any scope, so a generation is never reused.
    generation: u64,
}

impl DocumentAspects {
    pub(crate) fn shrink_if_sparse(&mut self) {
        if is_sparse(self.members.capacity(), self.members.len()) {
            self.members.shrink_to_fit();
        }
        if is_sparse(self.counts.capacity(), self.counts.len()) {
            self.counts.shrink_to_fit();
        }
    }

    fn bump(&mut self, scope: NodeId, kinds: u8) {
        if kinds == 0 {
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        let s = self.scopes.entry(scope).or_default();
        for k in AspectKind::ALL {
            if kinds & k.bit() != 0 {
                s.generations[k as usize] = generation;
            }
        }
    }
}

impl Dom {
    /// Starts keeping the registries, built from the arena as it is. O(nodes) once.
    pub fn enable_document_aspects(&mut self) {
        if self.aspects.enabled {
            return;
        }
        self.aspects.enabled = true;
        let mut roots = Vec::new();
        for i in 1..self.nodes.len() {
            let Some(Node { data: NodeData::Element(e), .. }) = self.nodes[i].as_ref() else { continue };
            let kinds = element_aspects(e);
            if kinds == 0 {
                continue;
            }
            let id = NodeId::from_index(i).expect("live slot index fits NodeId");
            self.aspects.members.insert(id, kinds);
            self.count_up(id, 1, false);
            roots.push(self.subtree_root(id));
        }
        roots.sort_unstable();
        roots.dedup();
        roots.retain(|&r| self.is_scope(r));
        for root in roots {
            let members = self.counted_members(root);
            self.insert_members(root, &members);
        }
    }

    #[inline]
    pub fn are_document_aspects_enabled(&self) -> bool {
        self.aspects.enabled
    }

    /// The elements of `kind` in `scope` (a document or a shadow root), in
    /// tree order; empty while the registries are off.
    pub fn aspects(&self, scope: NodeId, kind: AspectKind) -> &[NodeId] {
        self.aspects.scopes.get(&scope).map_or(&[], |s| &s.lists[kind as usize])
    }

    /// Grows whenever `scope`'s list of `kind` changes, or a listed element's
    /// attributes or text do; 0 for a list that never had a member.
    pub fn aspect_generation(&self, scope: NodeId, kind: AspectKind) -> u64 {
        self.aspects.scopes.get(&scope).map_or(0, |s| s.generations[kind as usize])
    }

    /// The first element of `kind` in `scope`: the `<title>` or `<base>` that counts.
    pub fn first_aspect(&self, scope: NodeId, kind: AspectKind) -> Option<NodeId> {
        self.aspects(scope, kind).first().copied()
    }

    // ----- upkeep -----

    fn is_scope(&self, node: NodeId) -> bool {
        self.node(node).is_some_and(|n| matches!(n.data, NodeData::Document { .. } | NodeData::ShadowRoot { .. }))
    }

    /// The scope whose lists hold the members under `node`, if its tree has one.
    fn scope_of(&self, node: NodeId) -> Option<NodeId> {
        Some(self.subtree_root(node)).filter(|&r| self.is_scope(r))
    }

    /// Adds or removes `count` members on `node` and its ancestors within its tree.
    fn count_up(&mut self, node: NodeId, count: u32, remove: bool) {
        let mut at = Some(node);
        while let Some(n) = at {
            let total = self.aspects.counts.entry(n).or_default();
            if remove {
                *total -= count;
                if *total == 0 {
                    self.aspects.counts.remove(&n);
                }
            } else {
                *total += count;
            }
            at = self.parent(n);
        }
    }

    /// The members under `root` in tree order, within its tree, skipping
    /// branches that hold none.
    fn counted_members(&self, root: NodeId) -> Vec<NodeId> {
        let counts = &self.aspects.counts;
        let Some(&count) = counts.get(&root) else { return Vec::new() };
        let mut out = Vec::with_capacity(count as usize);
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if self.aspects.members.contains_key(&node) {
                out.push(node);
                if out.len() == count as usize {
                    break;
                }
            }
            stack.extend(self.children_rev(node).filter(|id| counts.contains_key(id)));
        }
        out
    }

    /// Where `first` goes in a tree-ordered list of its tree.
    fn tree_position(&self, list: &[NodeId], first: NodeId) -> usize {
        list.partition_point(|&m| self.precedes(m, first))
    }

    /// Puts `members` (in tree order, contiguous in their tree) in `scope`'s lists.
    fn insert_members(&mut self, scope: NodeId, members: &[NodeId]) {
        let mut touched = 0u8;
        for kind in AspectKind::ALL {
            let mine: Vec<NodeId> =
                members.iter().copied().filter(|m| self.aspects.members.get(m).is_some_and(|k| k & kind.bit() != 0)).collect();
            let Some(&first) = mine.first() else { continue };
            let list = self.aspects.scopes.get(&scope).map(|s| &s.lists[kind as usize][..]).unwrap_or(&[]);
            let at = self.tree_position(list, first);
            let s = self.aspects.scopes.entry(scope).or_default();
            s.lists[kind as usize].splice(at..at, mine);
            touched |= kind.bit();
        }
        self.aspects.bump(scope, touched);
    }

    /// Takes `members` (in tree order, contiguous in their tree, still linked) out of `scope`'s lists.
    fn remove_members(&mut self, scope: NodeId, members: &[NodeId]) {
        let mut touched = 0u8;
        for kind in AspectKind::ALL {
            let mine: Vec<NodeId> =
                members.iter().copied().filter(|m| self.aspects.members.get(m).is_some_and(|k| k & kind.bit() != 0)).collect();
            let Some(&first) = mine.first() else { continue };
            let Some(s) = self.aspects.scopes.get(&scope) else { continue };
            let list = &s.lists[kind as usize];
            let at = self.tree_position(list, first);
            let contiguous = list.get(at..at + mine.len()) == Some(&mine[..]);
            let list = &mut self.aspects.scopes.get_mut(&scope).expect("scope listed").lists[kind as usize];
            if contiguous {
                list.drain(at..at + mine.len());
            } else {
                list.retain(|m| !mine.contains(m));
            }
            touched |= kind.bit();
        }
        self.aspects.bump(scope, touched);
    }

    /// Brings `el`'s kinds up to date with its tag, attributes and shadow root.
    pub(crate) fn aspects_refresh(&mut self, el: NodeId) {
        if !self.aspects.enabled {
            return;
        }
        let Some(new) = self.element_data(el).map(element_aspects) else { return };
        let old = self.aspects.members.get(&el).copied().unwrap_or(0);
        if old == new {
            return;
        }
        // Out of its old kinds' lists, into its new kinds'.
        let scope = self.scope_of(el);
        if let Some(scope) = scope.filter(|_| old != 0) {
            self.remove_members(scope, &[el]);
        }
        if new == 0 {
            self.aspects.members.remove(&el);
        } else {
            self.aspects.members.insert(el, new);
        }
        if (old == 0) != (new == 0) {
            self.count_up(el, 1, new == 0);
        }
        if let Some(scope) = scope.filter(|_| new != 0) {
            self.insert_members(scope, &[el]);
        }
    }

    /// After attribute `(ns, name)` of `el` was set or removed.
    pub(crate) fn aspects_attr(&mut self, el: NodeId, ns: AttrNamespace, name: &str) {
        if !self.aspects.enabled {
            return;
        }
        if ns == AttrNamespace::None && matches!(name, "rel" | "type") {
            self.aspects_refresh(el);
        }
        self.aspects_touch(el);
    }

    /// A listed element's attributes or text changed: its lists' readers look again.
    pub(crate) fn aspects_touch(&mut self, node: NodeId) {
        if !self.aspects.enabled {
            return;
        }
        let Some(&kinds) = self.aspects.members.get(&node) else { return };
        if let Some(scope) = self.scope_of(node) {
            self.aspects.bump(scope, kinds);
        }
    }

    /// After `child` was linked under `parent`.
    pub(crate) fn aspects_link(&mut self, parent: NodeId, child: NodeId) {
        if !self.aspects.enabled {
            return;
        }
        self.aspects_touch(parent);
        let Some(&count) = self.aspects.counts.get(&child) else { return };
        self.count_up(parent, count, false);
        if let Some(scope) = self.scope_of(parent) {
            let members = self.counted_members(child);
            self.insert_members(scope, &members);
        }
    }

    /// Before `child` is unlinked from `parent`.
    pub(crate) fn aspects_unlink(&mut self, parent: NodeId, child: NodeId) {
        if !self.aspects.enabled {
            return;
        }
        self.aspects_touch(parent);
        let Some(&count) = self.aspects.counts.get(&child) else { return };
        if let Some(scope) = self.scope_of(parent) {
            let members = self.counted_members(child);
            self.remove_members(scope, &members);
        }
        self.count_up(parent, count, true);
    }

    /// Forgets `node`, which is being freed after its subtree was unlinked.
    pub(crate) fn aspects_forget(&mut self, node: NodeId) {
        if !self.aspects.enabled {
            return;
        }
        self.aspects.members.remove(&node);
        self.aspects.counts.remove(&node);
        self.aspects.scopes.remove(&node);
    }
}


#[cfg(test)]
mod tests {
    use super::AspectKind as A;
    use crate::node::{Namespace, ShadowMode};
    use crate::{Dom, HtmlParser, NodeId};

    fn by_id(dom: &Dom, doc: NodeId, id: &str) -> NodeId {
        dom.get_element_by_id(doc, id).expect(id)
    }

    fn body(dom: &Dom, doc: NodeId) -> NodeId {
        let html = dom.document_element(doc).unwrap();
        dom.children(html).find(|&c| dom.is_element(c, Namespace::Html, "body")).unwrap()
    }

    /// The registry of `kind` in `scope`, as `id`s.
    fn ids(dom: &Dom, scope: NodeId, kind: A) -> Vec<String> {
        dom.aspects(scope, kind)
            .iter()
            .map(|&n| dom.element_data(n).and_then(|e| e.id()).unwrap_or("?").to_string())
            .collect()
    }

    const PAGE: &str = "<head><title id=t1>a</title><style id=s1>p{}</style><link id=l1 rel=stylesheet href=a.css>\
        <link id=l2 rel=icon href=i.png><base id=b1 href=/x/></head>\
        <body><img id=i1><div id=d><iframe id=f1></iframe><picture id=p1><source id=src1><img id=i2></picture></div>\
        <template><style id=inert></style></template><style id=s2></style><title id=t2>b</title></body>";

    #[test]
    fn registries_build_in_tree_order_and_skip_inert_and_non_matching() {
        let (mut dom, doc) = HtmlParser::parse_document(PAGE);
        assert!(dom.aspects(doc, A::StyleSheet).is_empty(), "off until enabled");
        dom.enable_document_aspects();
        assert_eq!(ids(&dom, doc, A::StyleSheet), ["s1", "l1", "s2"], "the icon link and template contents are not sheets");
        assert_eq!(ids(&dom, doc, A::Title), ["t1", "t2"]);
        assert_eq!(dom.first_aspect(doc, A::Base).and_then(|b| dom.get_attr(b, "href")), Some("/x/"));
        assert_eq!(ids(&dom, doc, A::Frame), ["f1"]);
        assert_eq!(ids(&dom, doc, A::Picture), ["i1", "p1", "src1", "i2"]);
        assert!(dom.aspects(doc, A::ShadowHost).is_empty());
    }

    #[test]
    fn connect_and_remove_keep_order_and_counts() {
        let (mut dom, doc) = HtmlParser::parse_document(PAGE);
        dom.enable_document_aspects();
        let d = by_id(&dom, doc, "d");
        let g0 = dom.aspect_generation(doc, A::StyleSheet);
        // A detached subtree joins the lists when it is connected, at its tree position.
        let wrap = dom.create_element(Namespace::Html, "section");
        let style = dom.create_element(Namespace::Html, "style");
        dom.set_attr(style, "id", "s3");
        let deep = dom.create_element(Namespace::Html, "div");
        dom.append_child(wrap, deep).unwrap();
        dom.append_child(deep, style).unwrap();
        assert_eq!(ids(&dom, doc, A::StyleSheet), ["s1", "l1", "s2"], "detached sheets are in no document");
        dom.insert_before(d, wrap, dom.first_child(d)).unwrap();
        assert_eq!(ids(&dom, doc, A::StyleSheet), ["s1", "l1", "s3", "s2"]);
        assert!(dom.aspect_generation(doc, A::StyleSheet) > g0);
        let frames = dom.aspect_generation(doc, A::Frame);
        // A subtree with no members costs no list change.
        let plain = dom.create_element(Namespace::Html, "span");
        dom.append_child(d, plain).unwrap();
        assert_eq!(dom.aspect_generation(doc, A::Frame), frames);
        // Removal takes every member of the subtree out, and freeing leaves nothing stale.
        dom.remove_child(dom.parent(d).unwrap(), d).unwrap();
        assert_eq!(ids(&dom, doc, A::StyleSheet), ["s1", "l1", "s2"]);
        assert_eq!(ids(&dom, doc, A::Picture), ["i1"]);
        assert!(dom.aspects(doc, A::Frame).is_empty());
        dom.free_subtree(d);
        let fresh = dom.create_element(Namespace::Html, "p");
        dom.append_child(body(&dom, doc), fresh).unwrap();
        assert_eq!(ids(&dom, doc, A::Picture), ["i1"], "a reused slot is not a member");
        // A sheet that stops being one leaves, and comes back at its place.
        let l1 = by_id(&dom, doc, "l1");
        dom.set_attr(l1, "rel", "preload");
        assert_eq!(ids(&dom, doc, A::StyleSheet), ["s1", "s2"]);
        dom.set_attr(l1, "rel", "alternate StyleSheet");
        assert_eq!(ids(&dom, doc, A::StyleSheet), ["s1", "l1", "s2"]);
        let g = dom.aspect_generation(doc, A::StyleSheet);
        dom.set_attr(l1, "href", "b.css");
        let s2 = by_id(&dom, doc, "s2");
        dom.set_text_content(s2, "a{}");
        assert!(dom.aspect_generation(doc, A::StyleSheet) > g, "a listed element's attributes and text count");
    }

    #[test]
    fn reorder_moves_members_to_their_new_place() {
        let (mut dom, doc) = HtmlParser::parse_document(PAGE);
        dom.enable_document_aspects();
        let (s1, s2, d) = (by_id(&dom, doc, "s1"), by_id(&dom, doc, "s2"), by_id(&dom, doc, "d"));
        dom.append_child(body(&dom, doc), s1).unwrap();
        assert_eq!(ids(&dom, doc, A::StyleSheet), ["l1", "s2", "s1"]);
        dom.insert_before(dom.parent(s2).unwrap(), s2, Some(d)).unwrap();
        assert_eq!(ids(&dom, doc, A::StyleSheet), ["l1", "s2", "s1"], "s2 moved before d, still after l1");
        let head = dom.parent(by_id(&dom, doc, "t1")).unwrap();
        dom.insert_before(head, s2, dom.first_child(head)).unwrap();
        assert_eq!(ids(&dom, doc, A::StyleSheet), ["s2", "l1", "s1"]);
        // Moving a whole branch moves its members as one run.
        let p1 = by_id(&dom, doc, "p1");
        dom.insert_before(dom.parent(by_id(&dom, doc, "i1")).unwrap(), p1, Some(by_id(&dom, doc, "i1"))).unwrap();
        assert_eq!(ids(&dom, doc, A::Picture), ["p1", "src1", "i2", "i1"]);
    }

    #[test]
    fn adoption_moves_members_between_documents() {
        let (mut dom, doc) = HtmlParser::parse_document(PAGE);
        dom.enable_document_aspects();
        let other = dom.create_document();
        let html = dom.create_element(Namespace::Html, "html");
        dom.append_child(other, html).unwrap();
        let d = by_id(&dom, doc, "d");
        let g = dom.aspect_generation(doc, A::Frame);
        dom.append_child(html, d).unwrap();
        assert!(dom.aspects(doc, A::Frame).is_empty() && dom.aspect_generation(doc, A::Frame) > g);
        assert_eq!(dom.aspects(other, A::Frame), [by_id(&dom, other, "f1")]);
        assert_eq!(ids(&dom, other, A::Picture), ["p1", "src1", "i2"]);
        assert_eq!(ids(&dom, doc, A::Picture), ["i1"]);
        // Freeing a document drops its registries.
        dom.free_subtree(other);
        assert!(dom.aspects(other, A::Picture).is_empty());
    }

    #[test]
    fn shadow_roots_are_scopes_of_their_own() {
        let (mut dom, doc) = HtmlParser::parse_document("<div id=host><style id=light></style></div><p id=late></p>");
        dom.enable_document_aspects();
        let host = by_id(&dom, doc, "host");
        let root = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
        assert_eq!(dom.aspects(doc, A::ShadowHost), [host]);
        let inner = dom.create_element(Namespace::Html, "style");
        let img = dom.create_element(Namespace::Html, "img");
        dom.append_child(root, inner).unwrap();
        dom.append_child(root, img).unwrap();
        assert_eq!(dom.aspects(root, A::StyleSheet), [inner], "a shadow tree's sheets are its own");
        assert_eq!(ids(&dom, doc, A::StyleSheet), ["light"], "the light child stays in the document's list");
        assert_eq!(dom.aspects(doc, A::Picture), [], "and the document's pictures stop at the boundary");
        // A nested host is listed in the shadow tree that holds it.
        let nested = dom.create_element(Namespace::Html, "span");
        dom.append_child(root, nested).unwrap();
        let nested_root = dom.attach_shadow(nested, ShadowMode::Closed, false).unwrap();
        assert_eq!(dom.aspects(root, A::ShadowHost), [nested]);
        assert!(dom.aspects(doc, A::ShadowHost) == [host]);
        // A disconnected host keeps its shadow tree's lists; reconnection lists the host again.
        dom.remove_child(dom.parent(host).unwrap(), host).unwrap();
        assert!(dom.aspects(doc, A::ShadowHost).is_empty());
        assert_eq!(dom.aspects(root, A::StyleSheet), [inner]);
        let late = by_id(&dom, doc, "late");
        dom.append_child(late, host).unwrap();
        assert_eq!(dom.aspects(doc, A::ShadowHost), [host]);
        // Freeing a shadow root drops its lists and the host's listing.
        dom.free_subtree(nested_root);
        assert!(dom.aspects(root, A::ShadowHost).is_empty() && dom.aspects(nested_root, A::ShadowHost).is_empty());
        dom.free_subtree(root);
        assert!(dom.aspects(doc, A::ShadowHost).is_empty() && dom.aspects(root, A::StyleSheet).is_empty());
        // A clone is listed once connected.
        let copy = dom.clone_node(by_id(&dom, doc, "light"), false, usize::MAX).unwrap();
        dom.append_child(late, copy).unwrap();
        assert_eq!(dom.aspects(doc, A::StyleSheet).len(), 2);
    }
}
