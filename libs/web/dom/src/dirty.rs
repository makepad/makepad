//! Dirty-aspect tracking and the lazily rebuilt "in document" cache.
//!
//! Every mutation records, in O(1) (or O(inserted subtree) bounded by a
//! budget), which aspects of the document it can have changed, so the
//! runtime's reconciliation walks the tree only when a style sheet, a
//! `<head>` element, a picture, a frame or a shadow root may have changed.
//! The cache answers "does this node's host-including root equal the
//! document" in O(1) between tree mutations; one DFS rebuilds it after one.

use std::collections::{HashMap, HashSet};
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
    /// A `<style>` or `<link>` (or the text inside a `<style>`) changed, outside shadow trees.
    pub const STYLE_SHEET: Self = Self(1 << 3);
    /// A `<title>`, `<base>` or `<meta>` (or the text inside a `<title>`) changed.
    pub const META_HEAD: Self = Self(1 << 4);
    /// An `<img>`, `<picture>`, `<source>`, `<svg>`, SVG `<image>`, `<video>`, `<audio>`,
    /// `<embed>`, `<object>` or `<canvas>` changed ([`DomDirtyDelta::pictures`] says which).
    pub const MEDIA_IMG: Self = Self(1 << 5);
    /// An `<iframe>`/`<frame>` changed.
    pub const FRAME: Self = Self(1 << 6);
    /// A table presentational attribute (`bgcolor`, `border`, `align`, ...) changed.
    pub const TABLE_HINT: Self = Self(1 << 7);
    /// An inline `style` attribute changed (its text feeds the page's CSS traits).
    pub const INLINE_STYLE: Self = Self(1 << 8);
    /// A presentational sizing/wrapping attribute (`width`/`height` on sized elements,
    /// `frameborder` on `<iframe>`, `wrap` on `<textarea>`, `type` on `<input>`) changed.
    pub const PRES_HINT: Self = Self(1 << 9);
    /// A shadow tree came or went with its host, or a `<style>` or `<link>` in one changed
    /// ([`DomDirtyDelta::shadow_hosts`] says which).
    pub const SHADOW: Self = Self(1 << 10);
    /// A `<slot>` came or went.
    const SLOT: Self = Self(1 << 11);
    pub const ALL: Self = Self(0x0FFF);
    /// The aspects only a walk over the whole document can bring up to date.
    pub const RECONCILE_WALK: Self =
        Self(Self::STYLE_SHEET.0 | Self::META_HEAD.0 | Self::MEDIA_IMG.0 | Self::FRAME.0 | Self::SHADOW.0);
    /// Every aspect a subtree can carry, for a subtree too big to classify.
    const SUBTREE_ASPECTS: Self =
        Self(Self::RECONCILE_WALK.0 | Self::TABLE_HINT.0 | Self::INLINE_STYLE.0 | Self::PRES_HINT.0 | Self::SLOT.0);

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

/// Small links and unlinks are always classified in full. Larger branches
/// share a scan budget across the dirty cycle.
const SMALL_SUBTREE: usize = 256;

/// The presentational attributes the runtime's table hints read.
const TABLE_HINT_ATTRS: [&str; 8] = ["bgcolor", "cellspacing", "cellpadding", "border", "frame", "rules", "align", "valign"];

/// The aspect an element's tag stands for.
fn tag_flags(e: &ElementData) -> DomDirtyFlags {
    match (e.ns, e.tag.as_str()) {
        (Namespace::Html, "style" | "link") => DomDirtyFlags::STYLE_SHEET,
        (Namespace::Html, "base" | "meta" | "title") => DomDirtyFlags::META_HEAD,
        (Namespace::Svg, "svg" | "image") => DomDirtyFlags::MEDIA_IMG,
        (Namespace::Html, "img" | "picture" | "source" | "video" | "audio" | "embed" | "object" | "canvas") => {
            DomDirtyFlags::MEDIA_IMG
        }
        (Namespace::Html, "input") if e.attr("type").is_some_and(|t| t.trim().eq_ignore_ascii_case("image")) => {
            DomDirtyFlags::MEDIA_IMG
        }
        (Namespace::Html, "iframe" | "frame") => DomDirtyFlags::FRAME,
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
            "img" | "video" | "iframe" | "embed" | "object" | "table" | "col" | "colgroup" | "td" | "th" | "hr" | "input"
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
/// directly. An image's sources reach it through the picture they select.
/// Image and video dimensions are presentational hints. The cascade decides
/// whether they affect the box, independently of the picture's natural size.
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
    // The host these put children elsewhere in is listed instead (`note_slotting`).
    if name == "slot" || (e.is_html("slot") && name == "name") {
        return false;
    }
    if (e.is_html("button") && name == "disabled")
        || (e.is_html("img") && matches!(name, "src" | "srcset" | "sizes" | "width" | "height"))
        || (e.is_html("video") && name != "poster")
    {
        return false;
    }
    true
}

/// The aspects one element carries into or out of the document.
fn element_flags(e: &ElementData) -> DomDirtyFlags {
    let mut flags = tag_flags(e);
    if e.shadow_root.is_some() {
        flags |= DomDirtyFlags::SHADOW;
    }
    if e.is_html("slot") {
        flags |= DomDirtyFlags::SLOT;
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
        if e.is_html("input") && name == "type" { flags |= DomDirtyFlags::MEDIA_IMG; }
    }
    flags
}

/// Template contents are reachable through their host, but their composed
/// root and owner document are separate from the host's document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DocumentMark { Detached, Connected, Template }

/// Which nodes are in the tree of one document, host-including: through
/// shadow roots to their hosts and template contents to their templates.
#[derive(Debug, Default)]
pub(crate) struct InDocCache {
    /// The document the marks were built for; `None` when stale.
    root: Option<NodeId>,
    marks: Vec<DocumentMark>,
}

impl InDocCache {
    #[inline]
    pub(crate) fn connected(&self, doc: NodeId, node: NodeId) -> Option<bool> {
        (self.root == Some(doc)).then(|| self.marks.get(node.index()) == Some(&DocumentMark::Connected))
    }

    #[inline]
    pub(crate) fn invalidate(&mut self) {
        self.root = None;
    }

    /// A freshly allocated slot holds a detached node.
    #[inline]
    pub(crate) fn forget_slot(&mut self, index: usize) {
        if let Some(mark) = self.marks.get_mut(index) {
            *mark = DocumentMark::Detached;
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
/// change is O(1) to record. Element snapshots have no such bound.
pub const MAX_DIRTY_ATTR_NODES: usize = 256;

/// Maximum number of disjoint roots returned by [`Dom::take_dirty`] for
/// structural and text edits. A dirty ancestor covers its entire subtree.
pub const MAX_DIRTY_TREE_PARENTS: usize = 512;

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
            *seen |= IN_NODES;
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

/// The elements behind one aspect that changed since the last `take_dirty`, in the order of
/// the changes.
#[derive(Clone, Debug, Default)]
pub(crate) struct DirtyElements {
    nodes: Vec<NodeId>,
    seen: HashSet<NodeId, NodeIdHashBuilder>,
    overflow: bool,
}

impl DirtyElements {
    pub(crate) fn overflowed() -> Self {
        Self { overflow: true, ..Self::default() }
    }

    pub(crate) fn record(&mut self, node: NodeId) {
        if !self.overflow && self.seen.insert(node) {
            self.nodes.push(node);
        }
    }

    fn mark_overflow(&mut self) {
        *self = Self::overflowed();
    }

    /// The listed elements, or `None` after an overflow; clears the list.
    fn take(&mut self) -> Option<Vec<NodeId>> {
        let Self { nodes, overflow, .. } = std::mem::take(self);
        (!overflow).then_some(nodes)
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
    parents: HashSet<NodeId, NodeIdHashBuilder>,
    text_replacements: HashSet<NodeId, NodeIdHashBuilder>,
    /// Nodes visited in large branches since the last take, including repeated moves.
    large_scan: usize,
    overflow: bool,
}

impl DirtyTreeSet {
    pub(crate) fn overflowed() -> Self {
        Self { overflow: true, ..Default::default() }
    }

    pub(crate) fn only_text_replaced(&self, parent: NodeId) -> bool {
        !self.overflow && (!self.parents.contains(&parent) || self.text_replacements.contains(&parent))
    }

    pub(crate) fn note_text_replacement(&mut self, parent: NodeId) {
        if self.parents.contains(&parent) { self.text_replacements.insert(parent); }
    }

    pub(crate) fn record(&mut self, parent: NodeId) {
        if !self.overflow && !self.parents.insert(parent) {
            self.text_replacements.remove(&parent);
        }
    }

    pub(crate) fn mark_overflow(&mut self) {
        *self = Self::overflowed();
    }

    /// Coalesce once against the final topology. An ancestor may have
    /// changed last, or a child may have moved during the batch.
    fn into_roots(mut self, dom: &Dom, limit: Option<usize>) -> (Option<Vec<NodeId>>, Vec<NodeId>) {
        if self.overflow {
            return (None, Vec::new());
        }
        let mut roots = Vec::new();
        // In a wide batch, visit shared ancestor paths once. Whether a path
        // reaches a changed parent depends only on the final topology.
        let wide = self.parents.len() > MAX_DIRTY_TREE_PARENTS;
        let mut covered = HashMap::<NodeId, bool, NodeIdHashBuilder>::default();
        let mut path = Vec::new();
        for &parent in &self.parents {
            if self.parents.len() > 1 {
                let mut nested = false;
                for ancestor in dom.ancestors(parent) {
                    if self.parents.contains(&ancestor) {
                        // A direct text edit cannot stand in for changes below it.
                        self.text_replacements.remove(&ancestor);
                        nested = true;
                        break;
                    }
                    if wide {
                        if let Some(&known) = covered.get(&ancestor) {
                            nested = known;
                            break;
                        }
                        path.push(ancestor);
                    }
                }
                for n in path.drain(..) { covered.insert(n, nested); }
                if nested { continue; }
            }
            if limit == Some(roots.len()) {
                return (None, Vec::new());
            }
            roots.push(parent);
        }
        let text = roots.iter().copied().filter(|n| self.text_replacements.contains(n)).collect();
        (Some(roots), text)
    }
}

/// What the mutations since the last [`Dom::take_dirty`] changed: the aspects,
/// the attribute-changed elements when bounded, the subset of those whose
/// layout-input attributes/state were touched, and the outermost parent
/// elements whose children or text changed.
#[derive(Clone, Debug, Default)]
pub struct DomDirtyDelta {
    pub flags: DomDirtyFlags,
    pub attr_nodes: Option<Vec<NodeId>>,
    pub attr_layout_input: Vec<NodeId>,
    pub tree_parents: Option<Vec<NodeId>>,
    /// Subsequence of tree_parents whose only child-list changes replaced
    /// non-blank text with non-blank text, preserving element topology.
    pub text_replacements: Vec<NodeId>,
    /// The elements behind [`DomDirtyFlags::MEDIA_IMG`], in the order they changed: linked,
    /// unlinked or given another attribute. A `<picture>` is listed as well when one of these
    /// came to it or left it. A listed node may be detached or freed by now. `None` when they
    /// are not known one by one.
    pub pictures: Option<Vec<NodeId>>,
    /// The elements behind [`DomDirtyFlags::INLINE_STYLE`]: linked or unlinked with a `style`
    /// attribute, or given another one. Like `pictures` otherwise.
    pub inline_styles: Option<Vec<NodeId>>,
    /// The hosts of the shadow trees behind [`DomDirtyFlags::SHADOW`], without those inside
    /// another such tree. Like `pictures` otherwise.
    pub shadow_hosts: Option<Vec<NodeId>>,
    /// True when a subtree with shadow hosts was unlinked from a live document since the last take.
    pub shadow_detached: bool,
}

/// The elements of a subtree that [`DomDirtyDelta`] lists, in tree order.
#[derive(Default)]
struct SubtreeElements {
    pictures: Vec<NodeId>,
    inline_styles: Vec<NodeId>,
    shadow_hosts: Vec<NodeId>,
}

/// Saved dirty-tracking state for internal operations (like `parse_fragment`)
/// that build and discard temporary detached scaffolding without mutating any
/// live document.
pub(crate) struct DirtySnapshot {
    generation: u64,
    dirty_flags: DomDirtyFlags,
    dirty_attr_nodes: DirtyAttrSet,
    dirty_tree_parents: DirtyTreeSet,
    dirty_pictures: DirtyElements,
    dirty_inline_styles: DirtyElements,
    dirty_shadow_hosts: DirtyElements,
    shadow_detached: bool,
    element_snapshots: ElementSnapshotStore,
    journal: crate::journal::Journals,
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
            dirty_pictures: std::mem::take(&mut self.dirty_pictures),
            dirty_inline_styles: std::mem::take(&mut self.dirty_inline_styles),
            dirty_shadow_hosts: std::mem::take(&mut self.dirty_shadow_hosts),
            shadow_detached: std::mem::take(&mut self.shadow_detached),
            element_snapshots: std::mem::take(&mut self.element_snapshots),
            journal: std::mem::replace(&mut self.journal, crate::journal::Journals::disabled()),
        }
    }

    pub(crate) fn restore_dirty(&mut self, snap: DirtySnapshot) {
        // Sound only for detached fragment parsing that never mutates live document/shadow nodes.
        self.generation = snap.generation;
        self.dirty_flags = snap.dirty_flags;
        self.dirty_attr_nodes = snap.dirty_attr_nodes;
        self.dirty_tree_parents = snap.dirty_tree_parents;
        self.dirty_pictures = snap.dirty_pictures;
        self.dirty_inline_styles = snap.dirty_inline_styles;
        self.dirty_shadow_hosts = snap.dirty_shadow_hosts;
        self.shadow_detached = snap.shadow_detached;
        self.element_snapshots = snap.element_snapshots;
        self.journal = snap.journal;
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
        self.drain_dirty(Some(MAX_DIRTY_TREE_PARENTS))
    }

    /// Takes all disjoint roots for an incremental restyle. A count-only attribute
    /// overflow uses the pending snapshots, including any queued in earlier cycles.
    /// The caller diffs them for layout inputs too, since the bounded
    /// [`DomDirtyDelta::attr_layout_input`] list was discarded on overflow.
    pub fn take_dirty_for_restyle(&mut self) -> DomDirtyDelta {
        let (mut delta, covered) = self.drain_dirty(None);
        if covered {
            delta.attr_nodes = Some(self.element_snapshot_nodes());
        }
        delta
    }

    fn drain_dirty(&mut self, root_limit: Option<usize>) -> (DomDirtyDelta, bool) {
        let retired = self.element_snapshots.end_dirty_cycle();
        let by_count = self.dirty_attr_nodes.overflow && self.dirty_attr_nodes.by_count && !retired;
        let (attr_nodes, attr_layout_input) = self.dirty_attr_nodes.take();
        let (tree_parents, text_replacements) = std::mem::take(&mut self.dirty_tree_parents).into_roots(self, root_limit);
        let delta = DomDirtyDelta {
            flags: std::mem::take(&mut self.dirty_flags),
            attr_nodes,
            attr_layout_input,
            tree_parents,
            text_replacements,
            pictures: self.dirty_pictures.take(),
            inline_styles: self.dirty_inline_styles.take(),
            shadow_hosts: self.dirty_shadow_hosts.take(),
            shadow_detached: std::mem::take(&mut self.shadow_detached),
        };
        (delta, by_count)
    }

    /// Counts one mutation and records what it touched. Without the element
    /// it touched, the changed-element lists overflow.
    #[inline]
    pub(crate) fn bump(&mut self, flags: DomDirtyFlags) {
        self.dirty_attr_nodes.mark_overflow();
        self.dirty_tree_parents.mark_overflow();
        if flags.contains(DomDirtyFlags::MEDIA_IMG) {
            self.dirty_pictures.mark_overflow();
        }
        if flags.contains(DomDirtyFlags::INLINE_STYLE) {
            self.dirty_inline_styles.mark_overflow();
        }
        if flags.contains(DomDirtyFlags::SHADOW) {
            self.dirty_shadow_hosts.mark_overflow();
        }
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
        let flags = if let Some(p) = parent.filter(|&p| !self.is_detached_subtree(p)) {
            self.list_tree_parent(p);
            self.note_sheets(p, flags)
        } else {
            DomDirtyFlags::TEXT
        };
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
        let attached = !self.is_detached_subtree(el);
        self.bump_attr_known(el, flags, touches_layout_input, attached);
    }

    /// [`Self::bump_attr_layout`] for a caller that already knows whether
    /// `el` is attached (see [`Self::is_detached_subtree`]).
    #[inline]
    pub(crate) fn bump_attr_known(&mut self, el: NodeId, flags: DomDirtyFlags, touches_layout_input: bool, attached: bool) {
        // A detached branch contributes its sheets, hints and media when linked.
        if !attached {
            self.bump_flags(DomDirtyFlags::ATTR);
            return;
        }
        let flags = self.note_sheets(el, flags);
        if flags.0 & !LOCAL_ATTR_FLAGS != 0 {
            self.dirty_attr_nodes.mark_overflow();
        } else {
            self.dirty_attr_nodes.record(el, touches_layout_input);
        }
        if flags.contains(DomDirtyFlags::MEDIA_IMG) {
            self.dirty_pictures.record(el);
        }
        if flags.contains(DomDirtyFlags::INLINE_STYLE) {
            self.dirty_inline_styles.record(el);
        }
        self.bump_flags(flags);
    }

    #[inline]
    pub(crate) fn bump_flags(&mut self, flags: DomDirtyFlags) {
        self.generation += 1;
        self.dirty_flags |= flags;
        if flags.intersects(DomDirtyFlags::TREE | DomDirtyFlags::FRAME | DomDirtyFlags::SHADOW) {
            self.in_doc.invalidate();
        }
    }

    /// Records the link or unlink of `child` under `parent`: its subtree's
    /// aspects, and the `<style>`/`<title>` whose text it changes.
    pub(crate) fn note_tree_change(&mut self, parent: NodeId, child: NodeId, unlink: bool) {
        self.dirty_flags |= DomDirtyFlags::TREE;
        self.tree_generation += 1;
        self.in_doc.invalidate();
        self.move_upgrade_candidates(parent, child, unlink);
        // A host can itself be inside another shadow tree. Both lists
        // count even when the host is detached from the document.
        if !self.named_slots.is_empty() {
            self.invalidate_light_children(parent);
            self.invalidate_slots(self.subtree_root(parent));
        }
        // What a tree in no document holds counts when the tree is inserted.
        if self.is_detached_subtree(parent) {
            return;
        }
        let (mut flags, has_text, elements) = self.subtree_flags(child);
        if flags.contains(DomDirtyFlags::SHADOW) {
            if unlink {
                self.shadow_detached = true;
            } else if self.shadow_detached {
                // A reconnected host can keep its style engine. The light-tree
                // scan did not see hints edited inside it while detached.
                flags |= DomDirtyFlags::PRES_HINT | DomDirtyFlags::TABLE_HINT;
            }
        }
        if has_text {
            flags |= self.text_container_flags(Some(parent));
        }
        let flags = self.note_sheets(parent, flags);
        self.dirty_flags |= flags;
        match elements {
            Some(SubtreeElements { pictures, inline_styles, shadow_hosts }) => {
                // What a `<picture>` holds decides what its other children show.
                let picture = (!pictures.is_empty() && self.is_element(parent, Namespace::Html, "picture")).then_some(parent);
                pictures.into_iter().chain(picture).for_each(|n| self.dirty_pictures.record(n));
                inline_styles.into_iter().for_each(|n| self.dirty_inline_styles.record(n));
                shadow_hosts.into_iter().for_each(|n| self.dirty_shadow_hosts.record(n));
            }
            None => {
                self.dirty_pictures.mark_overflow();
                self.dirty_inline_styles.mark_overflow();
                self.dirty_shadow_hosts.mark_overflow();
            }
        }
        // A slot coming or going can give another slot of its tree the same nodes.
        let root = flags.contains(DomDirtyFlags::SLOT).then(|| self.subtree_root(parent));
        self.list_tree_parent(root.filter(|&r| self.shadow_host(r).is_some()).unwrap_or(parent));
    }

    /// Lists `parent`, whose children or text changed, unless it is in no document: the host
    /// where it is a shadow root, as its children render in the host.
    pub(crate) fn record_tree_parent(&mut self, parent: NodeId) {
        if !self.is_detached_subtree(parent) {
            self.list_tree_parent(parent);
        }
    }

    /// Lists the host whose children another `slot` of its child `el`, or another `name` of the
    /// slot `el` in its shadow tree, puts elsewhere.
    pub(crate) fn note_slotting(&mut self, el: NodeId, ns: AttrNamespace, name: &str) {
        let host = match name {
            _ if ns != AttrNamespace::None => None,
            "slot" => self.parent(el).filter(|&p| self.shadow_root(p).is_some()),
            "name" if self.is_element(el, Namespace::Html, "slot") => self.shadow_host(self.subtree_root(el)),
            _ => None,
        };
        if let Some(host) = host {
            if name == "slot" {
                self.invalidate_light_children(host);
            } else if let Some(shadow) = self.shadow_root(host) {
                self.invalidate_slots(shadow);
            }
            self.record_tree_parent(host);
        }
    }

    /// [`Self::record_tree_parent`] for a caller that knows `parent` is in a document.
    fn list_tree_parent(&mut self, parent: NodeId) {
        let parent = self.shadow_host(parent).unwrap_or(parent);
        if self.element_data(parent).is_some() {
            self.dirty_tree_parents.record(parent);
        } else {
            self.dirty_tree_parents.mark_overflow();
        }
    }

    /// The aspects of a character data change of `node`.
    pub(crate) fn text_change_flags(&self, node: NodeId) -> DomDirtyFlags {
        match self.node(node).map(|n| &n.data) {
            Some(NodeData::Text(_)) => DomDirtyFlags::TEXT | self.text_container_flags(self.parent(node)),
            _ => DomDirtyFlags::TEXT,
        }
    }

    /// The aspects of a change at `node`, where another sheet of a shadow tree is a change of
    /// that tree.
    fn note_sheets(&mut self, node: NodeId, flags: DomDirtyFlags) -> DomDirtyFlags {
        if !flags.contains(DomDirtyFlags::STYLE_SHEET) {
            return flags;
        }
        let Some(host) = self.shadow_host(self.subtree_root(node)) else { return flags };
        self.dirty_shadow_hosts.record(host);
        DomDirtyFlags(flags.0 & !DomDirtyFlags::STYLE_SHEET.0) | DomDirtyFlags::SHADOW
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

    /// The aspects of the elements in a subtree, whether it holds text, and the elements that a
    /// delta lists (`None` for a subtree too big to classify).
    fn subtree_flags(&mut self, root: NodeId) -> (DomDirtyFlags, bool, Option<SubtreeElements>) {
        let (mut flags, mut has_text, mut elements) = (DomDirtyFlags::NONE, false, SubtreeElements::default());
        // Allow a large insertion into a larger document to stay local. Once
        // half the arena has been scanned, leave further large branches to
        // the reconciliation walk, even if the same branch moves repeatedly.
        let budget = if self.dirty_tree_parents.overflow {
            SMALL_SUBTREE
        } else {
            SMALL_SUBTREE.max((self.node_count() / 2).saturating_sub(self.dirty_tree_parents.large_scan))
        };
        let mut n = Some(root);
        let mut seen = 0usize;
        while let Some(id) = n {
            seen += 1;
            if seen > budget {
                self.dirty_tree_parents.large_scan = self.node_count() / 2;
                return (DomDirtyFlags::SUBTREE_ASPECTS, true, None);
            }
            match self.node(id).map(|n| &n.data) {
                Some(NodeData::Element(e)) => {
                    let own = element_flags(e);
                    if own.contains(DomDirtyFlags::MEDIA_IMG) {
                        elements.pictures.push(id);
                    }
                    if own.contains(DomDirtyFlags::INLINE_STYLE) {
                        elements.inline_styles.push(id);
                    }
                    if own.contains(DomDirtyFlags::SHADOW) {
                        elements.shadow_hosts.push(id);
                    }
                    flags |= own;
                }
                Some(NodeData::Text(_)) => has_text = true,
                _ => {}
            }
            n = self.next_in_tree_order(root, id);
        }
        if seen > SMALL_SUBTREE { self.dirty_tree_parents.large_scan += seen; }
        (flags, has_text, Some(elements))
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
        marks.resize(self.slot_count(), DocumentMark::Detached);
        let mut stack = vec![(doc, DocumentMark::Connected)];
        while let Some((n, state)) = stack.pop() {
            let Some(mark) = marks.get_mut(n.index()) else { continue };
            *mark = state;
            stack.extend(self.children(n).map(|child| (child, state)));
            if let Some(content) = self.template_content(n) { stack.push((content, DocumentMark::Template)); }
            if let Some(shadow) = self.shadow_root(n) { stack.push((shadow, state)); }
        }
        self.in_doc = InDocCache { root: Some(doc), marks };
    }

    /// True when `node`'s host-including root is `doc` (see
    /// [`Self::host_including_root`]): O(1) after
    /// [`Self::refresh_in_document_cache`] for `doc`, a walk otherwise.
    pub fn is_in_document(&self, doc: NodeId, node: NodeId) -> bool {
        if self.in_doc.root == Some(doc) {
            return self.in_doc.marks.get(node.index()).is_some_and(|&mark| mark != DocumentMark::Detached);
        }
        self.host_including_root(node) == doc
    }
}

#[cfg(test)]
mod tests {
    use super::DomDirtyFlags as F;
    use crate::node::{AttrNamespace, Namespace, ShadowMode};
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
        for hint in ["frame", "rules"] {
            dom.set_attr(t, hint, "all");
            assert!(dom.take_dirty_flags().contains(F::TABLE_HINT), "table {hint}");
        }
        for tag in ["col", "colgroup"] {
            let column = dom.create_element(Namespace::Html, tag);
            dom.set_attr(column, "width", "20");
            assert!(!dom.take_dirty_flags().contains(F::PRES_HINT));
            dom.append_child(t, column).unwrap();
            assert!(dom.take_dirty_flags().contains(F::PRES_HINT), "insert {tag}");
            dom.remove_attr(column, "width");
            assert!(dom.take_dirty_flags().contains(F::PRES_HINT), "resize {tag}");
        }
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
        let input = |name| dom.attr_affects_layout_input_on(img, AttrNamespace::None, name);
        assert!(!input("src") && !input("srcset") && input("alt"), "an <img>'s source reaches layout through its picture alone");
        let vid = dom.create_element(Namespace::Html, "video");
        let v_input = |name| dom.attr_affects_layout_input_on(vid, AttrNamespace::None, name);
        assert!(!v_input("src") && !v_input("controlslist") && !v_input("playsinline") && v_input("poster"));
        for node in [vid, img] {
            for name in ["width", "height"] {
                assert!(super::attr_flags(dom.element_data(node).unwrap(), AttrNamespace::None, name).contains(F::PRES_HINT));
                assert!(!dom.attr_affects_layout_input_on(node, AttrNamespace::None, name));
            }
        }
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
        assert!(f.contains(F::TREE | F::STYLE_SHEET | F::MEDIA_IMG | F::FRAME), "wrapper insert: {f:?}");
        dom.remove_child(a, wrapper).unwrap();
        let f = dom.take_dirty_flags();
        assert!(f.contains(F::TREE | F::STYLE_SHEET | F::MEDIA_IMG | F::FRAME), "wrapper removal: {f:?}");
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
        assert!(dom.take_dirty_flags().contains(F::SHADOW), "attach_shadow");
    }

    #[test]
    fn shadow_trees_and_their_sheets_are_listed_by_host() {
        let (mut dom, doc) = HtmlParser::parse_document("<style id=s>a{}</style><div id=a></div><p id=b>t</p>");
        let (s, a, b) = (by_id(&dom, doc, "s"), by_id(&dom, doc, "a"), by_id(&dom, doc, "b"));
        assert_eq!(dom.take_dirty().shadow_hosts, None, "a new document's are not known one by one");
        let root = dom.attach_shadow(a, ShadowMode::Open, false).unwrap();
        let d = dom.take_dirty();
        assert_eq!((d.flags.contains(F::SHADOW), d.shadow_hosts), (true, Some(vec![a])));
        let sheet = |dom: &mut Dom| {
            let style = dom.create_element(Namespace::Html, "style");
            let text = dom.create_text("p{}");
            dom.append_child(style, text).unwrap();
            (style, text)
        };
        let of_tree = |dom: &mut Dom, host: crate::NodeId, what: &str| {
            let d = dom.take_dirty();
            assert!(d.flags.contains(F::SHADOW) && !d.flags.contains(F::STYLE_SHEET), "{what}: {:?}", d.flags);
            assert_eq!(d.shadow_hosts, Some(vec![host]), "{what}");
        };
        let (style, text) = sheet(&mut dom);
        dom.append_child(root, style).unwrap();
        of_tree(&mut dom, a, "a sheet comes");
        dom.set_character_data(text, "p{top:0}");
        of_tree(&mut dom, a, "its text changes");
        dom.set_attr(style, "media", "print");
        of_tree(&mut dom, a, "its media changes");
        dom.detach(style);
        of_tree(&mut dom, a, "it goes");
        // A component, with a tree and a sheet of its own from before it is in the document.
        let card = dom.create_element(Namespace::Html, "div");
        let inner = dom.attach_shadow(card, ShadowMode::Open, false).unwrap();
        dom.append_child(inner, style).unwrap();
        dom.take_dirty();
        dom.append_child(b, card).unwrap();
        of_tree(&mut dom, card, "a component comes");
        dom.append_child(root, card).unwrap();
        of_tree(&mut dom, card, "it moves into another tree");
        dom.detach(a);
        of_tree(&mut dom, a, "the outer tree goes");
        // Those of the document itself.
        let (style, _) = sheet(&mut dom);
        dom.append_child(b, style).unwrap();
        dom.set_attr(s, "media", "print");
        let d = dom.take_dirty();
        assert!(d.flags.contains(F::STYLE_SHEET) && !d.flags.contains(F::SHADOW));
        assert_eq!(d.shadow_hosts, Some(vec![]));
    }

    #[test]
    fn dirty_tree_limit_counts_disjoint_roots_after_coalescing() {
        let (mut dom, doc) = parsed("<div id=menu></div>");
        let menu = by_id(&dom, doc, "menu");
        let mut labels = Vec::new();
        for _ in 0..=super::MAX_DIRTY_TREE_PARENTS {
            let item = dom.create_element(Namespace::Html, "div");
            let text = dom.create_text("item");
            dom.append_child(menu, item).unwrap();
            dom.append_child(item, text).unwrap();
            labels.push(text);
        }
        assert_eq!(dom.take_dirty().tree_parents, Some(vec![menu]));

        for &text in &labels[1..] { dom.set_character_data(text, "changed"); }
        let delta = dom.take_dirty();
        assert_eq!(delta.tree_parents.unwrap().len(), super::MAX_DIRTY_TREE_PARENTS);
        assert_eq!(delta.text_replacements.len(), super::MAX_DIRTY_TREE_PARENTS);

        for &text in &labels { dom.set_character_data(text, "again"); }
        let last = dom.create_element(Namespace::Html, "hr");
        dom.append_child(menu, last).unwrap();
        let delta = dom.take_dirty();
        assert_eq!(delta.tree_parents, Some(vec![menu]), "ancestor changed last");
        assert!(delta.text_replacements.is_empty());

        for &text in &labels { dom.set_character_data(text, "final"); }
        let delta = dom.take_dirty();
        assert_eq!(delta.tree_parents, None, "one more independent root than the limit");
        assert!(delta.text_replacements.is_empty());
        assert_eq!(dom.take_dirty().tree_parents, Some(Vec::new()));
    }

    #[test]
    fn restyle_keeps_disjoint_shadow_text_edits_and_queued_snapshots() {
        let (mut dom, doc) = parsed("<div id=host></div>");
        let host = by_id(&dom, doc, "host");
        let root = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
        let group = dom.create_element(Namespace::Html, "section");
        let heading = dom.create_text("first");
        let list = dom.create_element(Namespace::Html, "div");
        dom.append_child(root, group).unwrap();
        dom.append_child(group, heading).unwrap();
        dom.append_child(group, list).unwrap();
        let mut labels = Vec::new();
        for _ in 0..=super::MAX_DIRTY_TREE_PARENTS {
            let label = dom.create_element(Namespace::Html, "span");
            let text = dom.create_text("old");
            dom.append_child(label, text).unwrap();
            dom.append_child(list, label).unwrap();
            labels.push(label);
        }
        dom.take_dirty_for_restyle();
        dom.set_attr(host, "class", "on");
        assert_eq!(dom.take_dirty_for_restyle().attr_nodes, Some(vec![host]));
        dom.mark_element_snapshot_consumer();
        for &label in &labels {
            dom.set_character_data(dom.first_child(label).unwrap(), "new");
            dom.set_attr(label, "class", "active");
        }
        assert!(dom.dirty_attr_overflow_by_count());
        let delta = dom.take_dirty_for_restyle();
        let mut roots = delta.tree_parents.unwrap();
        assert_eq!(delta.text_replacements, roots);
        let mut expected = vec![host];
        expected.extend_from_slice(&labels);
        assert_eq!(delta.attr_nodes, Some(expected));
        roots.sort_unstable();
        labels.sort_unstable();
        assert_eq!(roots, labels);
        assert_eq!(dom.take_dirty_for_restyle().attr_nodes, Some(vec![]), "snapshots alone are not new changes");
        for &label in &labels { dom.set_character_data(dom.first_child(label).unwrap(), "last"); }
        dom.set_character_data(heading, "second");
        let delta = dom.take_dirty_for_restyle();
        assert_eq!(delta.tree_parents, Some(vec![group]));
        assert!(delta.text_replacements.is_empty(), "the heading cannot stand in for the nested labels");
    }

    #[test]
    fn restyle_never_recovers_from_incomplete_snapshots() {
        let (mut dom, doc) = parsed(&format!("<div id=list>{}</div>", "<i></i>".repeat(super::MAX_DIRTY_ATTR_NODES + 1)));
        let items: Vec<_> = dom.children(by_id(&dom, doc, "list")).collect();
        dom.set_attr(items[0], "class", "old");
        dom.take_dirty_for_restyle();
        for &item in &items { dom.set_attr(item, "class", "new"); }
        assert!(dom.dirty_attr_overflow_by_count());
        assert_eq!(dom.take_dirty_for_restyle().attr_nodes, None, "the first snapshot was retired at the take");
        dom.clear_element_snapshots();
        for &item in &items { dom.set_attr(item, "class", "again"); }
        dom.set_pseudo_state(items[0], crate::PseudoState::FOCUS, true);
        let delta = dom.take_dirty_for_restyle();
        assert_eq!((delta.attr_nodes, delta.tree_parents), (None, None), "focus reaches ancestors");
    }

    #[test]
    fn detached_aspects_count_when_the_branch_joins_the_document() {
        let (mut dom, doc) = parsed("<div id=list></div>");
        let list = by_id(&dom, doc, "list");
        let branch = dom.create_element(Namespace::Html, "section");
        let [sheet, table, frame, image] = ["style", "table", "iframe", "img"].map(|tag| {
            let node = dom.create_element(Namespace::Html, tag);
            dom.append_child(branch, node).unwrap();
            node
        });
        let text = dom.create_text("p{}");
        dom.append_child(sheet, text).unwrap();
        dom.set_attr(list, "class", "ready");
        dom.set_character_data(text, "p{color:red}");
        dom.set_attr(sheet, "media", "all");
        dom.set_attr(table, "border", "1");
        dom.set_attr(frame, "src", "about:blank");
        dom.set_attr(image, "width", "20");
        dom.set_attr(image, "style", "display:block");
        let delta = dom.take_dirty_for_restyle();
        assert_eq!(delta.flags, F::TREE | F::TEXT | F::ATTR);
        assert_eq!(delta.attr_nodes, Some(vec![list]));
        assert_eq!(delta.tree_parents, Some(vec![]));
        dom.append_child(list, branch).unwrap();
        let delta = dom.take_dirty_for_restyle();
        assert_eq!(delta.flags, F::TREE | F::STYLE_SHEET | F::TABLE_HINT | F::FRAME | F::MEDIA_IMG | F::INLINE_STYLE | F::PRES_HINT);
        assert_eq!(delta.pictures, Some(vec![image]));
        assert_eq!(delta.inline_styles, Some(vec![image]));
        assert_eq!(delta.tree_parents, Some(vec![list]));
    }

    #[test]
    fn large_branch_lists_late_aspects_and_repeated_moves_share_a_scan_budget() {
        let (mut dom, doc) = parsed(&format!("<div id=list>{}</div>", "<i></i>".repeat(2 * super::SMALL_SUBTREE)));
        let list = by_id(&dom, doc, "list");
        let branch = dom.create_element(Namespace::Html, "section");
        for _ in 0..super::SMALL_SUBTREE {
            let item = dom.create_element(Namespace::Html, "b");
            dom.append_child(branch, item).unwrap();
        }
        let image = dom.create_element(Namespace::Html, "img");
        dom.set_attr(image, "style", "display:block");
        dom.append_child(branch, image).unwrap();
        let host = dom.create_element(Namespace::Html, "div");
        dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
        dom.append_child(branch, host).unwrap();
        assert_eq!(dom.dirty_tree_parents.large_scan, 0, "building a detached branch scans nothing");
        dom.append_child(list, branch).unwrap();
        let delta = dom.take_dirty_for_restyle();
        assert_eq!(delta.flags, F::TREE | F::ATTR | F::MEDIA_IMG | F::INLINE_STYLE | F::SHADOW);
        assert_eq!(delta.tree_parents, Some(vec![list]));
        assert_eq!(delta.pictures, Some(vec![image]));
        assert_eq!(delta.inline_styles, Some(vec![image]));
        assert_eq!(delta.shadow_hosts, Some(vec![host]));
        dom.detach(branch);
        dom.append_child(list, branch).unwrap();
        let delta = dom.take_dirty_for_restyle();
        assert!(delta.flags.contains(F::RECONCILE_WALK) && delta.shadow_detached);
        assert_eq!(delta.pictures, None);
        dom.detach(branch);
        let delta = dom.take_dirty_for_restyle();
        assert!(delta.shadow_detached);
        assert_eq!(delta.pictures, Some(vec![image]), "a new cycle starts with its full budget");
    }

    #[test]
    fn coalesced_text_edit_covers_nested_structural_change() {
        let (mut dom, doc) = parsed("<div id=menu>old<span><i id=item></i></span></div>");
        let (menu, item) = (by_id(&dom, doc, "menu"), by_id(&dom, doc, "item"));
        dom.set_character_data(dom.first_child(menu).unwrap(), "new");
        let child = dom.create_element(Namespace::Html, "b");
        dom.append_child(item, child).unwrap();
        let delta = dom.take_dirty();
        assert_eq!(delta.tree_parents, Some(vec![menu]));
        assert!(delta.text_replacements.is_empty(), "the subtree needs a structural restyle");
    }

    #[test]
    fn text_replacement_follows_a_fragment_or_an_individual_child() {
        let (mut dom, doc) = HtmlParser::parse_document("<span id=label>0:00</span>");
        let label = by_id(&dom, doc, "label");
        dom.take_dirty();
        let fragment = dom.create_fragment();
        let text = dom.create_text("0:01");
        dom.append_child(fragment, text).unwrap();
        dom.replace_all(label, Some(fragment)).unwrap();
        assert_eq!(dom.take_dirty().text_replacements, [label]);
        let next = dom.create_text("0:02");
        dom.replace_child(label, next, text).unwrap();
        assert_eq!(dom.take_dirty().text_replacements, [label]);
        let icon = dom.create_element(Namespace::Html, "i");
        dom.append_child(fragment, icon).unwrap();
        dom.replace_all(label, Some(fragment)).unwrap();
        assert!(dom.take_dirty().text_replacements.is_empty());
    }

    #[test]
    fn changed_pictures_and_inline_styles_are_listed_one_by_one_whatever_the_tree_holds() {
        let filler = "<p>text</p>".repeat(2000);
        let (mut dom, doc) = HtmlParser::parse_document(&format!(
            "<div id=a>{filler}<picture id=pic><source id=src><img id=i></picture></div><div id=b></div>"));
        let [a, b, pic, src, i] = ["a", "b", "pic", "src", "i"].map(|id| by_id(&dom, doc, id));
        assert_eq!(dom.take_dirty().pictures, None, "a new document's are not known one by one");
        assert_eq!(dom.take_dirty().pictures, Some(vec![]));
        let img = dom.create_element(Namespace::Html, "img");
        dom.append_child(a, img).unwrap();
        let wrap = dom.create_element(Namespace::Html, "div");
        let (svg, image) = (dom.create_element(Namespace::Svg, "svg"), dom.create_element(Namespace::Svg, "image"));
        dom.append_child(svg, image).unwrap();
        dom.append_child(wrap, svg).unwrap();
        dom.append_child(b, wrap).unwrap();
        dom.set_attr(img, "src", "a.png");
        dom.set_attr(i, "class", "x");
        dom.set_attr(i, "style", "width:1vw");
        let delta = dom.take_dirty();
        assert!(delta.flags.contains(F::MEDIA_IMG | F::INLINE_STYLE));
        assert_eq!(delta.inline_styles, Some(vec![i]));
        assert_eq!(delta.pictures, Some(vec![img, svg, image]), "in the order of the changes; a class shows nothing else");
        dom.set_attr(image, "href", "b.png");
        dom.detach(src);
        dom.detach(wrap);
        assert_eq!(dom.take_dirty().pictures, Some(vec![image, src, pic, svg]), "a `<source>` leaves its `<picture>`");
        // A subtree too big to classify.
        dom.detach(a);
        let delta = dom.take_dirty();
        assert_eq!((delta.pictures, delta.inline_styles), (None, None));
        assert_eq!(dom.take_dirty().pictures, Some(vec![]));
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
        assert_eq!(td.text_replacements, [p]);
        dom.set_text_content(p, "v");
        dom.set_text_content(p, "w");
        assert_eq!(dom.take_dirty().text_replacements, [p]);
        dom.set_text_content(p, "");
        dom.set_text_content(p, "changed");
        assert!(dom.take_dirty().text_replacements.is_empty(), "the parent was empty in this batch");
        dom.set_text_content(p, "another");
        let child = dom.create_element(Namespace::Html, "b");
        dom.append_child(p, child).unwrap();
        assert!(dom.take_dirty().text_replacements.is_empty(), "a structural edit supersedes the hint");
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
    fn shadow_tree_changes_list_the_host_and_detached_work_lists_nothing() {
        let (mut dom, doc) = parsed("<div id=h><b id=s>x</b></div><p id=p></p>");
        let (h, s, p) = (by_id(&dom, doc, "h"), by_id(&dom, doc, "s"), by_id(&dom, doc, "p"));
        dom.take_dirty();
        let lists = |dom: &mut Dom| { let d = dom.take_dirty(); (d.tree_parents, d.attr_nodes) };
        let only = |node| (Some(vec![node]), Some(vec![]));
        let root = dom.attach_shadow(h, ShadowMode::Open, false).unwrap();
        assert_eq!(lists(&mut dom), only(h), "attach");
        let inner = dom.create_element(Namespace::Html, "div");
        dom.append_child(root, inner).unwrap();
        assert_eq!(lists(&mut dom), only(h), "a child of the shadow root renders in the host");
        let wrap = dom.create_element(Namespace::Html, "span");
        dom.append_child(inner, wrap).unwrap();
        assert_eq!(lists(&mut dom), only(inner), "an element in the shadow tree stands for itself");
        let slot = dom.create_element(Namespace::Html, "slot");
        dom.append_child(wrap, slot).unwrap();
        assert_eq!(lists(&mut dom), only(h), "a slot can take what another slot had");
        dom.set_attr(s, "class", "on");
        assert_eq!(lists(&mut dom), (Some(vec![]), Some(vec![s])), "a slotted element");
        dom.set_attr(s, "slot", "other");
        assert_eq!(lists(&mut dom), (Some(vec![h]), Some(vec![s])), "another slot takes it");
        dom.set_attr(slot, "name", "other");
        assert_eq!(lists(&mut dom), (Some(vec![h]), Some(vec![slot])), "the slot takes others");
        dom.remove_attr(s, "slot");
        assert_eq!(lists(&mut dom), (Some(vec![h]), Some(vec![s])), "no named slot takes it");
        // A copy with a shadow tree of its own, defined as a component is, before it is inserted.
        let copy = dom.clone_node(h, true, 100).unwrap();
        let copied = dom.attach_shadow(copy, ShadowMode::Open, false).unwrap();
        let label = dom.create_element(Namespace::Html, "i");
        dom.append_child(copied, label).unwrap();
        dom.set_custom_defined(copy, true);
        let d = dom.take_dirty();
        assert_eq!((d.tree_parents, d.attr_nodes), (Some(vec![]), Some(vec![])), "nothing of it is in a document");
        dom.append_child(p, copy).unwrap();
        let d = dom.take_dirty();
        assert_eq!((d.tree_parents, d.attr_nodes), (Some(vec![p]), Some(vec![])));
        assert!(d.flags.contains(F::TREE | F::SHADOW) && !d.flags.intersects(F::FRAME));
        dom.set_custom_defined(copy, false);
        assert_eq!(lists(&mut dom), (Some(vec![]), Some(vec![copy])));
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
                assert_eq!(dom.is_connected(doc, id), dom.node(id).is_some() && dom.composed_root(id) == doc, "{what}: connection {n}");
            }
        };
        check(&mut dom, "parsed");
        let tpl = by_id(&dom, doc, "t");
        let content = dom.template_content(tpl).unwrap();
        assert!(dom.is_in_document(doc, dom.first_child(content).unwrap()), "template content follows its host");
        let host = dom.create_element(Namespace::Html, "div");
        dom.append_child(content, host).unwrap();
        let shadow = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
        check(&mut dom, "shadow inside template");
        assert!(dom.is_in_document(doc, shadow) && !dom.is_connected(doc, shadow));
        dom.append_child(a, host).unwrap();
        assert!(dom.is_connected(doc, shadow));
        check(&mut dom, "moved out of template");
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
