//! Dirty-aspect tracking and the lazily rebuilt "in document" cache.
//!
//! Every mutation records, in O(1) (or O(inserted subtree) bounded by a
//! budget), which aspects of the document it can have changed, so the
//! runtime's reconciliation walks the tree only when a style sheet, a
//! `<head>` element, a picture, a frame or a shadow root may have changed.
//! The cache answers "does this node's host-including root equal the
//! document" in O(1) between tree mutations; one DFS rebuilds it after one.

use std::collections::HashMap;
use std::ops::{BitOr, BitOrAssign};

use crate::node::{AttrNamespace, ElementData, Namespace, NodeData, NodeId};
use crate::snapshot::ElementSnapshotStore;
use crate::soa::{shrink_vec_if_sparse, NodeIdHashBuilder};
use crate::tree::Dom;

/// What a run of DOM mutations may have changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DomDirtyFlags(pub u16);

impl DomDirtyFlags {
    pub const NONE: Self = Self(0);
    /// A node was inserted, removed or moved.
    pub const TREE: Self = Self(1 << 0);
    /// An attribute or element state changed.
    pub const ATTR: Self = Self(1 << 1);
    /// Character data changed.
    pub const TEXT: Self = Self(1 << 2);
    /// A `<style>` or `<link>` (or the text inside a `<style>`) changed.
    pub const STYLE_SHEET: Self = Self(1 << 3);
    /// A `<title>`, `<base>` or `<meta>` (or the text inside a `<title>`) changed.
    pub const META_HEAD: Self = Self(1 << 4);
    /// An `<img>`, `<picture>`, `<source>`, `<svg>`, `<video>`, `<audio>`,
    /// `<embed>`, `<object>` or `<canvas>` changed.
    pub const MEDIA_IMG: Self = Self(1 << 5);
    /// An `<iframe>`/`<frame>` or a shadow root (or a shadow host) changed.
    pub const FRAME_SHADOW: Self = Self(1 << 6);
    /// A table presentational attribute (`bgcolor`, `border`, `align`, ...) changed.
    pub const TABLE_HINT: Self = Self(1 << 7);
    /// An inline `style` attribute changed (its text feeds the page's CSS traits).
    pub const INLINE_STYLE: Self = Self(1 << 8);
    /// A presentational sizing/wrapping attribute (`width`/`height` on sized elements,
    /// `frameborder` on `<iframe>`, `wrap` on `<textarea>`, `type` on `<input>`) changed.
    pub const PRES_HINT: Self = Self(1 << 9);
    pub const ALL: Self = Self(0x03FF);
    /// The aspects only a walk over the whole document can bring up to date.
    pub const RECONCILE_WALK: Self =
        Self(Self::STYLE_SHEET.0 | Self::META_HEAD.0 | Self::MEDIA_IMG.0 | Self::FRAME_SHADOW.0);
    /// Every aspect a subtree can carry, for a subtree too big to classify.
    const SUBTREE_ASPECTS: Self =
        Self(Self::RECONCILE_WALK.0 | Self::TABLE_HINT.0 | Self::INLINE_STYLE.0 | Self::PRES_HINT.0);

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl BitOr for DomDirtyFlags {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for DomDirtyFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Nodes classified one by one when a subtree is linked or unlinked; a larger
/// subtree counts as carrying every aspect (one extra reconcile walk, never a
/// missed `<style>` or `<img>`).
const SUBTREE_SCAN_BUDGET: usize = 256;

/// The presentational attributes the runtime's table hints read.
const TABLE_HINT_ATTRS: [&str; 6] = ["bgcolor", "cellspacing", "cellpadding", "border", "align", "valign"];

/// The aspect an element's tag stands for.
fn tag_flags(e: &ElementData) -> DomDirtyFlags {
    match (e.ns, e.tag.as_str()) {
        (Namespace::Html, "style" | "link") => DomDirtyFlags::STYLE_SHEET,
        (Namespace::Html, "base" | "meta" | "title") => DomDirtyFlags::META_HEAD,
        (Namespace::Svg, "svg") => DomDirtyFlags::MEDIA_IMG,
        (Namespace::Html, "img" | "picture" | "source" | "video" | "audio" | "embed" | "object" | "canvas") => {
            DomDirtyFlags::MEDIA_IMG
        }
        (Namespace::Html, "iframe" | "frame") => DomDirtyFlags::FRAME_SHADOW,
        _ => DomDirtyFlags::NONE,
    }
}

/// Attributes no reconciliation reads off any element.
fn is_generic_attr(name: &str) -> bool {
    matches!(name, "class" | "id" | "style" | "tabindex" | "hidden" | "dir" | "lang" | "role")
        || name.starts_with("aria-")
        || name.starts_with("data-")
}

fn is_sized_hint_tag(e: &ElementData) -> bool {
    match e.ns {
        Namespace::Html => matches!(
            e.tag.as_str(),
            "img" | "video" | "iframe" | "embed" | "object" | "table" | "td" | "th" | "hr" | "input"
        ),
        Namespace::Svg => e.tag == "svg",
        Namespace::MathMl => false,
    }
}

fn is_pres_hint_attr(e: &ElementData, name: &str) -> bool {
    if e.is_html("iframe") && name == "frameborder" {
        return true;
    }
    if e.is_html("textarea") && name == "wrap" {
        return true;
    }
    if e.is_html("input") && name == "type" {
        return true;
    }
    is_sized_hint_tag(e) && matches!(name, "width" | "height")
}

/// True when mutating `(ns, name)` on `e` may directly alter the layout-input
/// representation (beyond its CSS computed style). Generic metadata/ARIA/event
/// attributes (`aria-*`, `data-*`, `class`, `id`, `style`, `role`, `title`,
/// `tabindex`, `js*`, etc.) and `disabled` on `<button>` never feed `build_input`
/// directly.
pub(crate) fn attr_affects_layout_input(e: &ElementData, ns: AttrNamespace, name: &str) -> bool {
    if ns != AttrNamespace::None {
        return true;
    }
    if is_generic_attr(name)
        || matches!(
            name,
            "title" | "autocomplete" | "autocapitalize" | "autocorrect" | "spellcheck" | "autofocus"
                | "jsaction" | "jsname" | "jscontroller" | "jsmodel" | "jsdata" | "jslog"
        )
    {
        return false;
    }
    if e.is_html("button") && name == "disabled" {
        return false;
    }
    true
}

/// The aspects one element carries into or out of the document.
fn element_flags(e: &ElementData) -> DomDirtyFlags {
    let mut flags = tag_flags(e);
    if e.shadow_root.is_some() {
        flags |= DomDirtyFlags::FRAME_SHADOW;
    }
    for attr in e.attrs.iter().filter(|a| a.ns == AttrNamespace::None) {
        if attr.name == "style" {
            flags |= DomDirtyFlags::INLINE_STYLE;
        } else if TABLE_HINT_ATTRS.contains(&attr.name.as_str()) {
            flags |= DomDirtyFlags::TABLE_HINT;
        }
        if is_pres_hint_attr(e, &attr.name) {
            flags |= DomDirtyFlags::PRES_HINT;
        }
    }
    flags
}

/// The aspects an attribute change on `e` touches.
pub(crate) fn attr_flags(e: &ElementData, ns: AttrNamespace, name: &str) -> DomDirtyFlags {
    let mut flags = DomDirtyFlags::ATTR;
    if ns == AttrNamespace::None {
        if name == "style" {
            flags |= DomDirtyFlags::INLINE_STYLE;
        } else if TABLE_HINT_ATTRS.contains(&name) {
            flags |= DomDirtyFlags::TABLE_HINT;
        }
        if is_pres_hint_attr(e, name) {
            flags |= DomDirtyFlags::PRES_HINT;
        }
    }
    if !is_generic_attr(name) {
        flags |= tag_flags(e);
    }
    flags
}

/// Which nodes are in the tree of one document, host-including: through
/// shadow roots to their hosts and template contents to their templates.
#[derive(Debug, Default)]
pub(crate) struct InDocCache {
    /// The document the marks were built for; `None` when stale.
    root: Option<NodeId>,
    marks: Vec<bool>,
}

impl InDocCache {
    #[inline]
    pub(crate) fn invalidate(&mut self) {
        self.root = None;
    }

    /// A freshly allocated slot holds a detached node.
    #[inline]
    pub(crate) fn forget_slot(&mut self, index: usize) {
        if let Some(mark) = self.marks.get_mut(index) {
            *mark = false;
        }
    }

    /// Drops the marks of slots the arena truncated (they read as `false`).
    pub(crate) fn truncate(&mut self, len: usize) {
        self.marks.truncate(len);
    }

    pub(crate) fn shrink_if_sparse(&mut self) {
        shrink_vec_if_sparse(&mut self.marks);
    }

    #[cfg(test)]
    pub(crate) fn marks_len(&self) -> usize {
        self.marks.len()
    }
}

/// The most elements whose attribute or state changes are listed one by one
/// between two [`Dom::take_dirty`] calls; past it the list overflows. Each
/// change is O(1) to record (a hash set, not a list scan). It matches the
/// runtime's incremental restyle budget (`MAX_PATCH_SUBTREE_NODES`): a longer
/// list would only be queued and then restyled in full. Element snapshots
/// have no such bound.
pub const MAX_DIRTY_ATTR_NODES: usize = 256;

/// The most parent elements whose structural/text edits are tracked between
/// two [`Dom::take_dirty`] calls; past it the list overflows.
pub const MAX_DIRTY_TREE_PARENTS: usize = 32;

/// The elements whose attributes or state alone changed since the last take,
/// or an overflow when there were too many or another kind of mutation came.
#[derive(Clone, Debug, Default)]
pub(crate) struct DirtyAttrSet {
    nodes: Vec<NodeId>,
    layout_input: Vec<NodeId>,
    /// Which list each recorded element is in: `IN_NODES | IN_LAYOUT_INPUT`.
    seen: HashMap<NodeId, u8, NodeIdHashBuilder>,
    overflow: bool,
    /// The overflow came from the bound alone: every element changed since the last take has
    /// its pre-change state in the element snapshots ([`Dom::dirty_attr_overflow_by_count`]).
    by_count: bool,
    /// True when snapshots were dropped or consumed while this set already held changes, so a
    /// subsequent count overflow cannot claim complete snapshot coverage.
    snapshot_cover_lost: bool,
}

const IN_NODES: u8 = 1;
const IN_LAYOUT_INPUT: u8 = 2;

impl DirtyAttrSet {
    /// An overflowed set: what a fresh document starts with.
    pub(crate) fn overflowed() -> Self {
        Self { overflow: true, ..Self::default() }
    }

    pub(crate) fn is_empty(&self) -> bool {
        !self.overflow && self.nodes.is_empty()
    }

    pub(crate) fn record(&mut self, node: NodeId, touches_layout_input: bool) {
        if self.overflow {
            return;
        }
        let seen = self.seen.entry(node).or_insert(0);
        let lists = *seen;
        if touches_layout_input && lists & IN_LAYOUT_INPUT == 0 {
            *seen |= IN_LAYOUT_INPUT;
            self.layout_input.push(node);
        }
        if lists & IN_NODES != 0 {
            return;
        }
        if self.nodes.len() >= MAX_DIRTY_ATTR_NODES {
            let cover_ok = !self.snapshot_cover_lost;
            self.mark_overflow();
            self.by_count = cover_ok;
        } else {
            *self.seen.entry(node).or_insert(0) |= IN_NODES;
            self.nodes.push(node);
        }
    }

    /// Past an overflow nothing is listed until the next take: the lists'
    /// memory goes now.
    pub(crate) fn mark_overflow(&mut self) {
        let lost = self.snapshot_cover_lost;
        *self = Self::overflowed();
        self.snapshot_cover_lost = lost;
    }

    /// An overflow by the bound alone turns into a full one: the element snapshots no
    /// longer hold every changed element's pre-change state.
    pub(crate) fn drop_snapshot_cover(&mut self) {
        self.by_count = false;
        if !self.is_empty() {
            self.snapshot_cover_lost = true;
        }
    }

    /// The listed elements (and subset whose layout-input attrs/state changed),
    /// or `(None, Vec::new())` after an overflow; clears the set.
    pub(crate) fn take(&mut self) -> (Option<Vec<NodeId>>, Vec<NodeId>) {
        self.by_count = false;
        self.snapshot_cover_lost = false;
        let overflow = std::mem::take(&mut self.overflow);
        let nodes = std::mem::take(&mut self.nodes);
        let layout_input = std::mem::take(&mut self.layout_input);
        self.seen = HashMap::default();
        if overflow {
            (None, Vec::new())
        } else {
            (Some(nodes), layout_input)
        }
    }
}

/// The aspects an attribute change may carry and still list its element alone.
const LOCAL_ATTR_FLAGS: u16 = DomDirtyFlags::ATTR.0
    | DomDirtyFlags::INLINE_STYLE.0
    | DomDirtyFlags::MEDIA_IMG.0
    | DomDirtyFlags::META_HEAD.0
    | DomDirtyFlags::PRES_HINT.0;

/// Parent elements whose child lists or direct text descendants changed since
/// the last `take_dirty`.
#[derive(Clone, Debug, Default)]
pub(crate) struct DirtyTreeSet {
    parents: Vec<NodeId>,
    overflow: bool,
}

impl DirtyTreeSet {
    pub(crate) fn overflowed() -> Self {
        Self { parents: Vec::new(), overflow: true }
    }

    pub(crate) fn record(&mut self, parent: NodeId) {
        if self.overflow || self.parents.contains(&parent) {
            return;
        }
        if self.parents.len() >= MAX_DIRTY_TREE_PARENTS {
            self.mark_overflow();
        } else {
            self.parents.push(parent);
        }
    }

    pub(crate) fn mark_overflow(&mut self) {
        self.parents.clear();
        self.overflow = true;
    }

    pub(crate) fn take(&mut self) -> Option<Vec<NodeId>> {
        let overflow = std::mem::take(&mut self.overflow);
        let parents = std::mem::take(&mut self.parents);
        (!overflow).then_some(parents)
    }
}

/// What the mutations since the last [`Dom::take_dirty`] changed: the aspects,
/// the attribute-changed elements when bounded, the subset of those whose
/// layout-input attributes/state were touched, and the bounded parent elements
/// whose children or text changed.
#[derive(Clone, Debug, Default)]
pub struct DomDirtyDelta {
    pub flags: DomDirtyFlags,
    pub attr_nodes: Option<Vec<NodeId>>,
    pub attr_layout_input: Vec<NodeId>,
    pub tree_parents: Option<Vec<NodeId>>,
}

/// Saved dirty-tracking state for internal operations (like `parse_fragment`)
/// that build and discard temporary detached scaffolding without mutating any
/// live document.
pub(crate) struct DirtySnapshot {
    generation: u64,
    dirty_flags: DomDirtyFlags,
    dirty_attr_nodes: DirtyAttrSet,
    dirty_tree_parents: DirtyTreeSet,
    element_snapshots: ElementSnapshotStore,
}

impl Dom {
    /// Moves the dirty state out (no copy); the operation runs on empty sets
    /// whose records [`Self::restore_dirty`] discards.
    pub(crate) fn snapshot_dirty(&mut self) -> DirtySnapshot {
        DirtySnapshot {
            generation: self.generation,
            dirty_flags: self.dirty_flags,
            dirty_attr_nodes: std::mem::take(&mut self.dirty_attr_nodes),
            dirty_tree_parents: std::mem::take(&mut self.dirty_tree_parents),
            element_snapshots: std::mem::take(&mut self.element_snapshots),
        }
    }

    pub(crate) fn restore_dirty(&mut self, snap: DirtySnapshot) {
        // Sound only for detached fragment parsing that never mutates live document/shadow nodes.
        self.generation = snap.generation;
        self.dirty_flags = snap.dirty_flags;
        self.dirty_attr_nodes = snap.dirty_attr_nodes;
        self.dirty_tree_parents = snap.dirty_tree_parents;
        self.element_snapshots = snap.element_snapshots;
    }

    /// The aspects changed since the last [`Self::take_dirty_flags`].
    pub fn dirty_flags(&self) -> DomDirtyFlags {
        self.dirty_flags
    }

    /// True when the changed-element list overflowed by its bound alone (read before
    /// [`Self::take_dirty`], which clears it): every element whose attributes or state
    /// changed since the last take is then in [`Self::element_snapshot_nodes`] with its
    /// pre-change state, so a restyle can recover the list from the snapshots. False when it
    /// did not overflow, or overflowed for a change no snapshot records (a tree, focus,
    /// definedness or non-local attribute change), or when snapshots were dropped since.
    pub fn dirty_attr_overflow_by_count(&self) -> bool {
        self.dirty_attr_nodes.overflow && self.dirty_attr_nodes.by_count
    }

    /// Whether mutating `(ns, name)` on `el` may feed the layout input directly (beyond its
    /// computed style), as the changed-element list records it: for a restyle that recovers
    /// an overflowed list from the snapshots. False for a node that is not an element.
    pub fn attr_affects_layout_input_on(&self, el: NodeId, ns: AttrNamespace, name: &str) -> bool {
        self.element_data(el).is_some_and(|e| attr_affects_layout_input(e, ns, name))
    }

    /// Returns and clears the aspects changed since the last call (and the
    /// changed-element list with them, so it never goes stale).
    pub fn take_dirty_flags(&mut self) -> DomDirtyFlags {
        self.take_dirty().flags
    }

    /// Returns and clears the aspects and the changed-element lists, and ends
    /// a dirty cycle of the element snapshots (see
    /// [`Self::take_element_snapshots`]).
    pub fn take_dirty(&mut self) -> DomDirtyDelta {
        self.take_dirty_with_snapshot_cover().0
    }

    /// Like [`Self::take_dirty`], also returning whether an overflowed attribute list
    /// retains complete snapshot coverage after ending the dirty cycle.
    pub fn take_dirty_with_snapshot_cover(&mut self) -> (DomDirtyDelta, bool) {
        let retired = self.element_snapshots.end_dirty_cycle();
        let by_count = self.dirty_attr_nodes.overflow && self.dirty_attr_nodes.by_count && !retired;
        let (attr_nodes, attr_layout_input) = self.dirty_attr_nodes.take();
        let delta = DomDirtyDelta {
            flags: std::mem::take(&mut self.dirty_flags),
            attr_nodes,
            attr_layout_input,
            tree_parents: self.dirty_tree_parents.take(),
        };
        (delta, by_count)
    }

    /// Counts one mutation and records what it touched. Without the element
    /// it touched, the changed-element lists overflow.
    #[inline]
    pub(crate) fn bump(&mut self, flags: DomDirtyFlags) {
        self.dirty_attr_nodes.mark_overflow();
        self.dirty_tree_parents.mark_overflow();
        self.bump_flags(flags);
    }

    /// True when `node`'s shadow-including root ([`Self::composed_root`]) is
    /// not a `Document`: a detached element or `DocumentFragment` subtree, a
    /// shadow tree of a detached host, or template contents (which stop the
    /// walk). None of them affects a rendered document until connected.
    #[inline]
    pub(crate) fn is_detached_subtree(&self, node: NodeId) -> bool {
        let root = self.composed_root(node);
        !matches!(self.node(root).map(|n| &n.data), Some(NodeData::Document { .. }))
    }

    /// Records a character-data edit on `parent` without overflowing the bounded
    /// tree-parent or attribute-node lists.
    #[inline]
    pub(crate) fn bump_text(&mut self, parent: Option<NodeId>, flags: DomDirtyFlags) {
        if let Some(p) = parent {
            if !self.is_detached_subtree(p) {
                if self.element_data(p).is_some() {
                    self.dirty_tree_parents.record(p);
                } else {
                    self.dirty_tree_parents.mark_overflow();
                }
            }
        }
        self.bump_flags(flags);
    }

    /// [`Self::bump`] for a change of `el`'s attributes or state: `el` joins the
    /// changed-element list unless the change touched more than local attributes.
    #[inline]
    pub(crate) fn bump_attr(&mut self, el: NodeId, flags: DomDirtyFlags) {
        self.bump_attr_layout(el, flags, true);
    }

    /// Like [`Self::bump_attr`], recording whether this mutation can affect
    /// layout-input building directly (beyond CSS computed style).
    #[inline]
    pub(crate) fn bump_attr_layout(&mut self, el: NodeId, flags: DomDirtyFlags, touches_layout_input: bool) {
        let attached = flags.0 & !LOCAL_ATTR_FLAGS == 0 && !self.is_detached_subtree(el);
        self.bump_attr_known(el, flags, touches_layout_input, attached);
    }

    /// [`Self::bump_attr_layout`] for a caller that already knows whether
    /// `el` is attached (see [`Self::is_detached_subtree`]).
    #[inline]
    pub(crate) fn bump_attr_known(&mut self, el: NodeId, flags: DomDirtyFlags, touches_layout_input: bool, attached: bool) {
        if flags.0 & !LOCAL_ATTR_FLAGS != 0 {
            self.dirty_attr_nodes.mark_overflow();
        } else if attached {
            self.dirty_attr_nodes.record(el, touches_layout_input);
        }
        self.bump_flags(flags);
    }

    #[inline]
    pub(crate) fn bump_flags(&mut self, flags: DomDirtyFlags) {
        self.generation += 1;
        self.dirty_flags |= flags;
        if flags.intersects(DomDirtyFlags::TREE | DomDirtyFlags::FRAME_SHADOW) {
            self.in_doc.invalidate();
        }
    }

    /// Records the link or unlink of `child` under `parent`: its subtree's
    /// aspects, and the `<style>`/`<title>` whose text it changes.
    pub(crate) fn note_tree_change(&mut self, parent: NodeId, child: NodeId) {
        let (mut flags, has_text) = self.subtree_flags(child);
        if has_text {
            flags |= self.text_container_flags(Some(parent));
        }
        self.dirty_flags |= flags | DomDirtyFlags::TREE;
        self.tree_generation += 1;
        if !self.is_detached_subtree(parent) {
            if self.element_data(parent).is_some() {
                self.dirty_tree_parents.record(parent);
            } else {
                self.dirty_tree_parents.mark_overflow();
            }
        }
        self.in_doc.invalidate();
    }

    /// The aspects of a character data change of `node`.
    pub(crate) fn text_change_flags(&self, node: NodeId) -> DomDirtyFlags {
        match self.node(node).map(|n| &n.data) {
            Some(NodeData::Text(_)) => DomDirtyFlags::TEXT | self.text_container_flags(self.parent(node)),
            _ => DomDirtyFlags::TEXT,
        }
    }

    /// HTML `<style>` and `<title>` read the text of all their descendants.
    fn text_container_flags(&self, mut at: Option<NodeId>) -> DomDirtyFlags {
        let mut flags = DomDirtyFlags::NONE;
        while let Some(id) = at {
            if let Some(e) = self.element_data(id) {
                if e.ns == Namespace::Html {
                    match e.tag.as_str() {
                        "style" => flags |= DomDirtyFlags::STYLE_SHEET,
                        "title" => flags |= DomDirtyFlags::META_HEAD,
                        _ => {}
                    }
                }
            }
            at = self.parent(id);
        }
        flags
    }

    /// The aspects of the elements in a subtree and whether it holds text.
    fn subtree_flags(&self, root: NodeId) -> (DomDirtyFlags, bool) {
        let (mut flags, mut has_text) = (DomDirtyFlags::NONE, false);
        let mut n = Some(root);
        let mut seen = 0usize;
        while let Some(id) = n {
            seen += 1;
            if seen > SUBTREE_SCAN_BUDGET {
                return (DomDirtyFlags::SUBTREE_ASPECTS, true);
            }
            match self.node(id).map(|n| &n.data) {
                Some(NodeData::Element(e)) => flags |= element_flags(e),
                Some(NodeData::Text(_)) => has_text = true,
                _ => {}
            }
            n = self.next_in_tree_order(root, id);
        }
        (flags, has_text)
    }

    /// The topmost node reached through parents, shadow hosts and template
    /// hosts: the document for every node in it, its shadow trees and its
    /// templates' contents.
    pub fn host_including_root(&self, mut n: NodeId) -> NodeId {
        loop {
            if let Some(parent) = self.parent(n) {
                n = parent;
                continue;
            }
            match self.node(n).map(|n| &n.data) {
                Some(NodeData::Fragment { host: Some(el) } | NodeData::ShadowRoot { host: el, .. }) => n = *el,
                _ => return n,
            }
        }
    }

    /// Builds the "in document" marks for `doc` unless they are current:
    /// one DFS over the document, its shadow trees and template contents.
    pub fn refresh_in_document_cache(&mut self, doc: NodeId) {
        if self.in_doc.root == Some(doc) {
            return;
        }
        let mut marks = std::mem::take(&mut self.in_doc.marks);
        marks.clear();
        marks.resize(self.slot_count(), false);
        let mut stack = vec![doc];
        while let Some(n) = stack.pop() {
            let Some(mark) = marks.get_mut(n.index()) else { continue };
            *mark = true;
            stack.extend(self.children(n));
            stack.extend(self.template_content(n));
            stack.extend(self.shadow_root(n));
        }
        self.in_doc = InDocCache { root: Some(doc), marks };
    }

    /// True when `node`'s host-including root is `doc` (see
    /// [`Self::host_including_root`]): O(1) after
    /// [`Self::refresh_in_document_cache`] for `doc`, a walk otherwise.
    pub fn is_in_document(&self, doc: NodeId, node: NodeId) -> bool {
        if self.in_doc.root == Some(doc) {
            return self.in_doc.marks.get(node.index()).copied().unwrap_or(false);
        }
        self.host_including_root(node) == doc
    }
}

#[cfg(test)]
mod tests {
    use super::DomDirtyFlags as F;
    use crate::node::{Namespace, ShadowMode};
    use crate::tree::Dom;
    use crate::HtmlParser;

    fn parsed(html: &str) -> (Dom, crate::NodeId) {
        let (mut dom, doc) = HtmlParser::parse_document(html);
        dom.take_dirty_flags();
        (dom, doc)
    }

    fn by_id(dom: &Dom, doc: crate::NodeId, id: &str) -> crate::NodeId {
        dom.get_element_by_id(doc, id).expect(id)
    }

    #[test]
    fn dom_dirty_flags_skip_reconcile_walk_on_class_and_text_mutations() {
        let (mut dom, doc) = parsed("<title>T</title><div id=a class=x><span id=s>one</span></div><table id=t></table>");
        let (a, s) = (by_id(&dom, doc, "a"), by_id(&dom, doc, "s"));
        dom.set_attr(a, "class", "x hot");
        assert_eq!(dom.take_dirty_flags(), F::ATTR, "class toggle is a plain attribute change");
        let text = dom.first_child(s).unwrap();
        dom.set_character_data(text, "two");
        assert_eq!(dom.take_dirty_flags(), F::TEXT, "text outside <style>/<title> needs no walk");
        dom.set_attr(a, "style", "width:10px");
        let f = dom.take_dirty_flags();
        assert!(f.contains(F::INLINE_STYLE) && !f.intersects(F::RECONCILE_WALK), "inline style: {f:?}");
        let leaf = dom.create_element(Namespace::Html, "b");
        dom.append_child(a, leaf).unwrap();
        assert_eq!(dom.take_dirty_flags(), F::TREE, "an empty <b> carries no aspect");
        dom.remove_child(a, leaf).unwrap();
        assert_eq!(dom.take_dirty_flags(), F::TREE);
        let t = by_id(&dom, doc, "t");
        dom.set_attr(t, "border", "1");
        let f = dom.take_dirty_flags();
        assert!(f.contains(F::TABLE_HINT) && !f.intersects(F::RECONCILE_WALK), "table border: {f:?}");
        assert_eq!(dom.dirty_flags(), F::NONE, "take clears the flags");
    }

    #[test]
    fn dom_dirty_flags_trigger_reconcile_on_style_title_img_iframe_mutations() {
        let (mut dom, doc) = parsed("<head><title>T</title><style id=st>p{}</style></head><body><div id=a></div><img id=i src=x.png></body>");
        let (a, st, img) = (by_id(&dom, doc, "a"), by_id(&dom, doc, "st"), by_id(&dom, doc, "i"));
        let st_text = dom.first_child(st).unwrap();
        dom.set_character_data(st_text, "p{color:red}");
        assert!(dom.take_dirty_flags().contains(F::STYLE_SHEET), "<style> text");
        let title = dom.descendants(doc).find(|&n| dom.is_element(n, Namespace::Html, "title")).unwrap();
        dom.set_text_content(title, "New");
        assert!(dom.take_dirty_flags().contains(F::META_HEAD), "<title> text");
        dom.set_attr(img, "src", "y.png");
        assert!(dom.take_dirty_flags().contains(F::MEDIA_IMG), "<img src>");
        dom.set_attr(img, "class", "lazy");
        assert!(!dom.take_dirty_flags().intersects(F::RECONCILE_WALK), "<img class> needs no walk");
        // A wrapper holding a <style>, an <img> and an <iframe>, inserted and removed in one piece.
        let wrapper = dom.create_element(Namespace::Html, "div");
        for tag in ["style", "img", "iframe"] {
            let el = dom.create_element(Namespace::Html, tag);
            dom.append_child(wrapper, el).unwrap();
        }
        dom.take_dirty_flags();
        dom.append_child(a, wrapper).unwrap();
        let f = dom.take_dirty_flags();
        assert!(f.contains(F::TREE | F::STYLE_SHEET | F::MEDIA_IMG | F::FRAME_SHADOW), "wrapper insert: {f:?}");
        dom.remove_child(a, wrapper).unwrap();
        let f = dom.take_dirty_flags();
        assert!(f.contains(F::TREE | F::STYLE_SHEET | F::MEDIA_IMG | F::FRAME_SHADOW), "wrapper removal: {f:?}");
        // Text inserted below an element nested in a <style>.
        let span = dom.create_element(Namespace::Html, "span");
        dom.append_child(st, span).unwrap();
        dom.take_dirty_flags();
        let t = dom.create_text("q{}");
        dom.append_child(span, t).unwrap();
        assert!(dom.take_dirty_flags().contains(F::STYLE_SHEET), "text nested in <style>");
        // A big subtree is classified conservatively.
        let big = dom.create_element(Namespace::Html, "div");
        for _ in 0..300 {
            let el = dom.create_element(Namespace::Html, "p");
            dom.append_child(big, el).unwrap();
        }
        dom.take_dirty_flags();
        dom.append_child(a, big).unwrap();
        assert!(dom.take_dirty_flags().contains(F::RECONCILE_WALK), "over-budget subtree");
        dom.attach_shadow(a, ShadowMode::Open, false).unwrap();
        assert!(dom.take_dirty_flags().contains(F::FRAME_SHADOW), "attach_shadow");
    }

    #[test]
    fn dirty_attr_set_tracks_and_overflows_cleanly() {
        use crate::{AttrNamespace, PseudoState};
        let (mut dom, doc) = HtmlParser::parse_document("<div id=a class=x><span id=s>one</span></div><p id=p>t</p>");
        let (a, s, p) = (by_id(&dom, doc, "a"), by_id(&dom, doc, "s"), by_id(&dom, doc, "p"));
        assert_eq!(dom.take_dirty().attr_nodes, None, "parsing overflows the list");
        let fresh = Dom::new_document().0.take_dirty();
        assert_eq!((fresh.flags, fresh.attr_nodes), (F::ALL, None), "a new document starts dirty and overflowed");
        dom.set_attr(a, "class", "y");
        dom.set_attr(a, "class", "z");
        dom.remove_attr(s, "id");
        dom.set_pseudo_state(p, PseudoState::HOVER, true);
        dom.set_attr_ns(p, AttrNamespace::None, "style", "color:red");
        let d = dom.take_dirty();
        assert_eq!(d.attr_nodes, Some(vec![a, s, p]), "deduplicated, in order of first change");
        assert_eq!(d.flags, F::ATTR | F::INLINE_STYLE);
        assert_eq!(dom.take_dirty().attr_nodes, Some(vec![]), "take clears the list");
        dom.set_attr(a, "class", "w");
        dom.set_text_content(p, "u");
        let td = dom.take_dirty();
        assert_eq!(td.attr_nodes, Some(vec![a]), "text change keeps bounded attr_nodes intact");
        assert_eq!(td.tree_parents, Some(vec![p]), "text change records dirty parent");
        dom.set_attr(a, "bgcolor", "red");
        assert_eq!(dom.take_dirty().attr_nodes, None, "a table-hint attribute is more than an attribute");
        dom.set_pseudo_state(a, PseudoState::FOCUS, true);
        assert_eq!(dom.take_dirty().attr_nodes, None, "focus reaches ancestors through :focus-within");
        let mut els = Vec::new();
        for i in 0..=super::MAX_DIRTY_ATTR_NODES {
            let el = dom.create_element(Namespace::Html, "i");
            dom.append_child(a, el).unwrap();
            els.push((el, i));
        }
        dom.take_dirty();
        for &(el, i) in &els[..super::MAX_DIRTY_ATTR_NODES] { dom.set_attr(el, "class", &i.to_string()); }
        assert_eq!(dom.take_dirty().attr_nodes.map(|n| n.len()), Some(super::MAX_DIRTY_ATTR_NODES), "a full list");
        for &(el, i) in &els { dom.set_attr(el, "class", &i.to_string()); }
        assert_eq!(dom.take_dirty().attr_nodes, None, "one past the bound overflows");
        dom.set_attr(a, "class", "v");
        let _ = dom.take_dirty_flags();
        assert_eq!(dom.take_dirty().attr_nodes, Some(vec![]), "take_dirty_flags drains the list too");
    }

    #[test]
    fn gc_in_document_cache_matches_arena_root_after_reparent_and_shadow_attach() {
        let (mut dom, doc) = parsed("<div id=a><span id=s>x</span></div><div id=b></div><template id=t><i>in</i></template>");
        let (a, s, b) = (by_id(&dom, doc, "a"), by_id(&dom, doc, "s"), by_id(&dom, doc, "b"));
        let detached = dom.create_element(Namespace::Html, "section");
        let inner = dom.create_text("detached");
        dom.append_child(detached, inner).unwrap();
        let check = |dom: &mut Dom, what: &str| {
            dom.refresh_in_document_cache(doc);
            for n in 1..dom.slot_count() {
                let Some(id) = crate::NodeId::from_index(n) else { continue };
                assert_eq!(dom.is_in_document(doc, id), dom.host_including_root(id) == doc, "{what}: node {n}");
            }
        };
        check(&mut dom, "parsed");
        let tpl = by_id(&dom, doc, "t");
        let content = dom.template_content(tpl).unwrap();
        assert!(dom.is_in_document(doc, dom.first_child(content).unwrap()), "template content follows its host");
        dom.append_child(b, s).unwrap();
        check(&mut dom, "reparented within the document");
        dom.append_child(detached, a).unwrap();
        check(&mut dom, "moved out to a detached tree");
        assert!(!dom.is_in_document(doc, a));
        let sr = dom.attach_shadow(b, ShadowMode::Open, false).unwrap();
        let in_shadow = dom.create_element(Namespace::Html, "p");
        dom.append_child(sr, in_shadow).unwrap();
        check(&mut dom, "shadow attach");
        assert!(dom.is_in_document(doc, in_shadow), "shadow tree of a connected host");
        dom.append_child(b, detached).unwrap();
        check(&mut dom, "detached tree reinserted");
        assert!(dom.is_in_document(doc, a));
        dom.free_subtree(detached);
        dom.refresh_in_document_cache(doc);
        let reused = dom.create_element(Namespace::Html, "em");
        assert!(!dom.is_in_document(doc, reused), "a reused slot starts detached");
        check(&mut dom, "after free and reuse");
    }
}
