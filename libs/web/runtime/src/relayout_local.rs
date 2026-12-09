//! Attribute and class changes without the whole-document restyle and layout.
//!
//! [`try_fast_attr_restyle`] takes the elements whose attributes, classes or
//! inline styles changed (the DOM's dirty set, or past its bound the elements
//! with a snapshot), keeps the changes a selector reads, widens them to the
//! siblings and `:has()` anchors they reach ([`AttrInvalidator`]) and restyles
//! only those subtrees. Paint-only results patch the laid-out tree in place; the others
//! stash their elements for the next layout, which [`try_local_subtree_relayout`]
//! tries first.
//!
//! [`try_local_subtree_relayout`] lays out the nearest block around each stashed
//! element on its own, at its old containing-block width, and splices the result
//! into the laid-out tree when its border box keeps its size (else it retries once
//! at the nearest enclosing scroll container, whose size its content cannot
//! change). It validates every candidate before it changes anything, and rejects
//! anything whose layout depends on more than the subtree and its width: floats,
//! out-of-flow and sticky descendants, counters, generated content, form
//! controls, frames, query containers, collapsing margins that changed, and
//! decorations or percentages from above.
//!
//! Cost: O(restyled elements) for the restyle and O(subtree boxes) per candidate,
//! at most [`MAX_LOCAL_RELAYOUT_NODES`] boxes each; `PaintIndex::refresh_subtree`
//! updates only the spliced subtrees and their ancestor chains.
#![forbid(unsafe_code)]

use crate::js_host::WebHost;
use crate::style_inval::{push_unique, snapshot_changes, snapshots_worth_diffing, AttrInvalidator, SnapshotChanges};
use crate::style_patch::blocks_decoration_propagation;
use crate::tree_build::{build_subtree_input_from, dom_node, is_replaced, layout_id, BuildContext, PSEUDO_ID_BASE};
use makepad_web_css::{
    AlignContent, AlignItems, AlignSelf, BoxSizing, BoxStyle, Clear, ComputedStyle, Content, Display, FlexDirection,
    Float, JustifySelf, LengthOrAuto, LengthPercentage, ListStyleType, Position, PropId, VerticalAlign, WritingMode,
};
use makepad_web_dom::{Dom, Namespace, NodeId, MAX_DIRTY_ATTR_NODES, MAX_DIRTY_TREE_PARENTS};
use makepad_web_layout::{
    compute_layout, CollapsedSeg, LayoutInputNode, LayoutNodeId, LineBox, LineItem, PaintContent, PaintNode,
    PaintableTree, TextFragment,
};
use makepad_web_types::{Point, Rect, TextMeasurer};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Max boxes in one locally relaid-out subtree.
pub(crate) const MAX_LOCAL_RELAYOUT_NODES: usize = 256;

/// Cap on orphaned dead slots left in `paint_tree.nodes` before forcing a full layout compaction.
const MAX_DEAD_PAINT_NODES: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LocalRelayoutResult {
    /// Every subtree was relaid out and spliced in place.
    Spliced {
        exact_bounds_preserved: bool,
        spliced_roots: Vec<usize>,
        /// True when `paint_tree.nodes.len()` grew or sibling subtrees were shifted vertically,
        /// requiring `PaintIndex` invalidation (O(1) lazy rebuild on next paint/hit-test).
        invalidate_index: bool,
        /// Element scrollers whose saved scroll offset was clamped after the splice (need `scroll` events).
        clamped_scrollers: Vec<LayoutNodeId>,
    },
    /// Only a full layout is exact; nothing was changed.
    FallbackFullLayout,
}

/// Elements whose attributes feed the layout input beyond their computed style
/// (spans, sources, values, list numbering, slots, foreign content).
fn feeds_layout_input(dom: &Dom, node: NodeId, attr_touched_layout: bool) -> bool {
    dom.element_data(node).is_some_and(|e| {
        if e.ns != Namespace::Html || e.shadow_root.is_some() || matches!(e.tag.as_str(), "body" | "html") {
            return true;
        }
        if !attr_touched_layout {
            return false;
        }
        is_replaced(e) || matches!(e.tag.as_str(),
            "td" | "th" | "col" | "colgroup" | "ol" | "option" | "optgroup" | "slot" | "object" | "picture" | "source"
                | "details" | "summary" | "dialog" | "frame" | "frameset" | "template")
    })
}

/// Appends the elements of a DOM dirty set to the pending ones; `false` when
/// together they are more than one incremental restyle takes and no element
/// snapshot can tell which of their changes a selector reads.
pub(crate) fn queue_attr_nodes(host: &mut WebHost, nodes: Vec<NodeId>, layout_input: &[NodeId]) -> bool {
    for &n in &nodes {
        if host.page.dom.element_snapshot(n).is_none() {
            host.page.dom.mark_element_snapshot_untracked(n);
        }
    }
    host.dirty.attr_nodes.extend(nodes);
    host.dirty.attr_layout_input.extend(layout_input.iter().copied());
    host.dirty.attr_nodes.len() <= MAX_DIRTY_ATTR_NODES || host.page.dom.element_snapshot_count() > 0
}

/// Queues the elements of a DOM dirty set that overflowed by its bound alone
/// (`Dom::dirty_attr_overflow_by_count`): each has a snapshot, uncapped. `false`
/// when there are too many to diff ([`snapshots_worth_diffing`]).
pub(crate) fn queue_snapshot_attr_overflow(host: &mut WebHost) -> bool {
    let ok = snapshots_worth_diffing(&host.page.dom);
    if ok {
        host.dirty.attr_nodes.extend(host.page.dom.element_snapshot_nodes());
    }
    ok
}

/// Appends the parent elements of a DOM structural/text edit to the pending ones;
/// `false` when together they exceed the incremental bound.
pub(crate) fn queue_tree_parents(host: &mut WebHost, parents: Vec<NodeId>) -> bool {
    push_unique(&mut host.dirty.tree_parents, parents);
    host.dirty.tree_parents.len() <= MAX_DIRTY_TREE_PARENTS
}

/// Restyles the pending attribute-changed and/or structurally mutated subtrees
/// incrementally, or asks for a full restyle (`dirty.style`) when that is not exact.
/// The element snapshots are taken once, here: only the changes a selector, a hint
/// or `attr()` reads restyle, each as far as it reaches.
pub(crate) fn try_fast_attr_restyle(host: &mut WebHost) {
    let nodes = std::mem::take(&mut host.dirty.attr_nodes);
    let layout_input = std::mem::take(&mut host.dirty.attr_layout_input);
    let tree_parents = std::mem::take(&mut host.dirty.tree_parents);
    if nodes.is_empty() && tree_parents.is_empty() {
        return;
    }
    let Some(mut changes) = snapshot_changes(host, nodes, &layout_input) else {
        host.dirty.style = true;
        return;
    };
    if tree_parents.is_empty() {
        // An attribute change that flipped `display: none <-> visible`, changed generated
        // `::before`/`::after`, or touched an inline `<svg>` can still restyle locally.
        if !restyle_changes(host, &changes, false) && !restyle_changes(host, &changes, true) {
            host.dirty.style = true;
        }
        return;
    }
    changes.add_structural(tree_parents);
    if !restyle_changes(host, &changes, true) {
        host.dirty.style = true;
    }
}

fn restyle_changes(host: &mut WebHost, changes: &SnapshotChanges, structural: bool) -> bool {
    let dom = &host.page.dom;
    if !host.has_rendered_once || changes.nodes().any(|n| feeds_layout_input(dom, n, changes.layout_input.contains(&n))) {
        return false;
    }
    if changes.mutated.is_empty() {
        return true;
    }
    let inv = host.paint_cache.attr_invalidator.get_or_insert_with(|| AttrInvalidator::build(&host.page.sheets, &host.shadow));
    let Some(roots) = inv.expand_reach(&host.page.dom, host.page.doc, &changes.mutated) else { return false };
    match (roots.is_empty(), structural) {
        (true, _) => true,
        (false, true) => crate::style_patch::recompute_structural_subtrees(host, &roots),
        (false, false) => crate::hover_fast::apply_incremental_restyle(host, &roots),
    }
}

impl WebHost {
    /// Lays out the subtrees an incremental restyle stashed, in place. Returns
    /// `Some(spliced_dom_roots)` (the DOM nodes of the actually spliced boxes,
    /// including any climbed scroll container) on success, or `None` when only a
    /// full layout is exact.
    pub(crate) fn layout_stashed_roots(&mut self, measurer: &mut dyn TextMeasurer) -> Option<Vec<NodeId>> {
        let roots = std::mem::take(&mut self.dirty.local_layout_roots);
        match try_local_subtree_relayout(self, &roots, measurer) {
            LocalRelayoutResult::Spliced { spliced_roots, invalidate_index, clamped_scrollers, .. } => {
                for id in clamped_scrollers {
                    self.queue_scroll_events(Some(id), true);
                }
                let vp = self.paint_tree.viewport_scroll;
                if self.paint_tree.set_viewport_scroll(vp) != vp {
                    self.queue_scroll_events(None, true);
                }
                if invalidate_index {
                    self.paint_cache.invalidate_layout();
                } else {
                    self.paint_cache.refresh_index_subtrees(&self.paint_tree, &spliced_roots);
                }
                self.dirty.paint = true;
                let dom_roots: Vec<NodeId> = spliced_roots.iter()
                    .filter_map(|&idx| self.paint_tree.nodes.get(idx).and_then(|n| n.id))
                    .filter_map(|id| dom_node(id, &self.owners))
                    .collect();
                Some(dom_roots)
            }
            LocalRelayoutResult::FallbackFullLayout => None,
        }
    }
}

/// One validated ancestor step of a normal-flow vertical height shift (`dy`).
struct VerticalShiftStep {
    /// Ancestor block container whose height grows by `dy` (unless `fixed_height`).
    parent: usize,
    /// Index of the growing child inside `tree.nodes[parent].children`.
    child_pos: usize,
    /// True when `parent` has a definite fixed height (stops climbing after shifting its following siblings).
    fixed_height: bool,
}

/// Validated vertical shift plan when a normal-flow block changes height by `dy`.
struct VerticalShiftPlan {
    dy: f32,
    steps: Vec<VerticalShiftStep>,
    /// True when validated on the exact IEEE-754 grid (0 ULP drift, unlimited edits);
    /// false for bounded interactive shifts (`< 65536 px`, `|dy| >= 2 px`, `< 64` edits).
    exact_grid: bool,
}

/// One validated subtree layout, ready to splice.
struct Staged {
    cand: usize,
    sub: PaintableTree,
    sub_root: usize,
    /// Generated box owners (`>= PSEUDO_ID_BASE`) produced by `build_subtree_input_from`.
    new_owners: HashMap<LayoutNodeId, NodeId>,
    /// Fast 1-to-1 topology match `(sub index, old index)`, or `None` for dynamic child splice.
    remap: Option<Vec<(usize, usize)>>,
    /// Old descendant indices of `cand` (excluding `cand`) when `remap` is `None`.
    old_desc: Vec<usize>,
    /// Preorder sub-node indices of `sub` rooted at `sub_root` when `remap` is `None`.
    sub_nodes: Vec<usize>,
    delta: Point,
    /// The candidate's real style, where the layout ran with a substitute.
    real_style: Option<ComputedStyle>,
    /// Optional normal-flow vertical shift plan when `cand`'s height changed by `dy`.
    shift_plan: Option<VerticalShiftPlan>,
    /// True when `cand` is `position: absolute` and its height changed (needs ancestor overflow refresh).
    refresh_ancestor_overflow: bool,
}

pub(crate) fn try_local_subtree_relayout(host: &mut WebHost, layout_roots: &[NodeId], measurer: &mut dyn TextMeasurer) -> LocalRelayoutResult {
    let fallback = LocalRelayoutResult::FallbackFullLayout;
    if !host.dirty.detached_owners.is_empty() {
        let pruned = std::mem::take(&mut host.dirty.detached_owners);
        if !host.owners.is_empty() {
            host.owners.retain(|_, owner| !pruned.contains(owner));
        }
    }
    if host.paint_tree.nodes.is_empty() || layout_roots.is_empty() {
        return fallback;
    }
    let mut cands: Vec<usize> = Vec::new();
    for &n in layout_roots {
        let Some(c) = host.paint_tree.index_of(layout_id(n)).and_then(|i| container_around(host, i)) else { return fallback };
        if crate::style_patch::in_multicol(&host.paint_tree, c) {
            return fallback;
        }
        if !cands.contains(&c) {
            cands.push(c);
        }
    }
    let min_cands = minimal(&host.paint_tree, cands);
    // Reject local splice if any existing out-of-flow (`absolute`/`fixed`) paint box was
    // detached, became `display: none`, or belongs to a DOM element at/under a candidate whose
    // paint subtree does not own it (its containing block lies outside the candidate, including
    // externally-CB'd `::before`/`::after` on a candidate itself).
    if !host.paint_tree.out_of_flow_nodes.is_empty() {
        let cand_set: HashSet<usize> = min_cands.iter().copied().collect();
        let cand_doms: HashSet<NodeId> = min_cands.iter()
            .filter_map(|&c| host.paint_tree.nodes[c].id)
            .filter_map(|id| dom_node(id, &host.owners))
            .collect();
        for &oof_idx in &host.paint_tree.out_of_flow_nodes {
            let Some(oof) = host.paint_tree.nodes.get(oof_idx) else { continue };
            let Some(id) = oof.id else { continue };
            let Some(dn) = dom_node(id, &host.owners) else { return fallback };
            if host.page.dom.composed_root(dn) != host.page.doc
                || host.styles.elements.get(&dn).is_none_or(|s| s.box_style.display == Display::None)
            {
                return fallback;
            }
            if std::iter::successors(Some(dn), |&n| host.page.dom.parent(n).or_else(|| host.page.dom.shadow_host(n)))
                .any(|a| cand_doms.contains(&a))
                && !std::iter::once(oof_idx).chain(ancestors(&host.paint_tree, oof_idx)).any(|p| cand_set.contains(&p))
            {
                return fallback;
            }
        }
    }
    let mut next_pseudo_id = host.dirty.next_pseudo_id.max(PSEUDO_ID_BASE);
    if next_pseudo_id > u32::MAX - (MAX_LOCAL_RELAYOUT_NODES as u32 * 4) {
        return fallback;
    }
    let mut staged: Vec<Staged> = Vec::new();
    let mut dead_delta = 0usize;
    for c in min_cands {
        let Some(s) = stage(host, c, measurer, false, &mut next_pseudo_id) else {
            return fallback;
        };
        if s.remap.is_none() {
            dead_delta += s.old_desc.len().saturating_sub(s.sub_nodes.len().saturating_sub(1));
            if host.dirty.dead_paint_nodes + dead_delta > MAX_DEAD_PAINT_NODES {
                return fallback;
            }
        }
        staged.push(s);
    }
    // A climb can reach a box that already contains another candidate (or match
    // another climbed candidate); keep only the minimal enclosing spliced roots.
    let keep: HashSet<usize> = minimal(&host.paint_tree, staged.iter().map(|s| s.cand).collect()).into_iter().collect();
    let mut seen = HashSet::new();
    staged.retain(|s| keep.contains(&s.cand) && seen.insert(s.cand));
    // A batch combining a vertical shift or ancestor-overflow refresh with any other staged root
    // falls back cleanly to full layout so pre-shift coordinates can never overwrite shifted boxes.
    if staged.len() > 1 && staged.iter().any(|s| s.shift_plan.is_some() || s.refresh_ancestor_overflow) {
        return fallback;
    }
    let spliced_roots: Vec<usize> = staged.iter().map(|s| s.cand).collect();
    let approx_shift_inc = staged.iter().any(|s| s.shift_plan.as_ref().is_some_and(|p| !p.exact_grid));
    host.dirty.next_pseudo_id = next_pseudo_id;
    let (exact, invalidate_index, added_dead, clamped_scrollers) = commit(&mut host.paint_tree, &mut host.owners, staged);
    host.dirty.dead_paint_nodes += added_dead;
    if approx_shift_inc {
        host.dirty.vertical_shift_edits = host.dirty.vertical_shift_edits.saturating_add(1);
    }
    LocalRelayoutResult::Spliced { exact_bounds_preserved: exact, spliced_roots, invalidate_index, clamped_scrollers }
}

fn ancestors(tree: &PaintableTree, i: usize) -> impl Iterator<Item = usize> + '_ {
    std::iter::successors(tree.nodes[i].parent, |&p| tree.nodes[p].parent)
}

/// `cands` without duplicates and without one inside another.
fn minimal(tree: &PaintableTree, mut cands: Vec<usize>) -> Vec<usize> {
    cands.sort_unstable();
    cands.dedup();
    let set: HashSet<usize> = cands.iter().copied().collect();
    cands.retain(|&c| !ancestors(tree, c).any(|a| set.contains(&a)));
    cands
}

/// True when `i` is an HTML `<textarea>` box eligible for fixed-size local relayout.
fn is_textarea_box(host: &WebHost, i: usize) -> bool {
    let n = &host.paint_tree.nodes[i];
    matches!(n.content, PaintContent::Box)
        && n.id.filter(|id| id.0 < PSEUDO_ID_BASE)
            .and_then(|id| dom_node(id, &host.owners))
            .and_then(|node| host.page.dom.element_data(node))
            .is_some_and(|e| e.is_html("textarea"))
}

/// The nearest container box (`<textarea>`, block, list-item, flow-root, or flex container)
/// of an element at or above `i`.
fn container_around(host: &WebHost, i: usize) -> Option<usize> {
    let tree = &host.paint_tree;
    if is_textarea_box(host, i) {
        return Some(i);
    }
    std::iter::once(i).chain(ancestors(tree, i)).find(|&k| {
        let n = &tree.nodes[k];
        matches!(n.content, PaintContent::Box) && n.id.is_some_and(|id| id.0 < PSEUDO_ID_BASE)
            && matches!(n.style.box_style.display, Display::Block | Display::ListItem | Display::FlowRoot | Display::Flex)
    })
}

/// The nearest enclosing box whose size its content cannot change: a scroll
/// container or a box with layout and size containment.
fn size_container_above(tree: &PaintableTree, i: usize) -> Option<usize> {
    ancestors(tree, i).find(|&k| {
        let bs = &tree.nodes[k].style.box_style;
        let contain = bs.ext.as_deref().and_then(|e| e.extra(PropId::Contain)).unwrap_or("");
        let has = |w: &str| contain.split_ascii_whitespace().any(|c| c == w);
        bs.is_scroll_container() || has("strict") || (has("layout") && has("size"))
    })
}

fn is_px_or_auto(l: &LengthOrAuto) -> bool {
    matches!(l, LengthOrAuto::Auto | LengthOrAuto::Length(LengthPercentage::Px(_)))
}

fn all_px_padding(bs: &BoxStyle) -> bool {
    [&bs.padding.top, &bs.padding.right, &bs.padding.bottom, &bs.padding.left]
        .iter()
        .all(|p| matches!(p, LengthPercentage::Px(_)))
}

/// Dynamic splices assign `cand`'s `tree_order` to inserted descendants; fall back if any
/// ancestor uses 3D perspective/preserve-3d (where `is_box_child` checks tree-order gaps)
/// or flex/grid `order` reordering.
fn ancestor_order_safe(tree: &PaintableTree, c: usize) -> bool {
    for a in ancestors(tree, c) {
        let an = &tree.nodes[a];
        let abs = &an.style.box_style;
        if abs.has_perspective()
            || abs.transform_style_preserve_3d()
            || (matches!(abs.display, Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid)
                && an.children.iter().any(|&ch| tree.nodes[ch].style.box_style.order != 0))
        {
            return false;
        }
    }
    true
}

/// True when `bs` stores an extended sizing expression (e.g. `calc-size(...)`) or `aspect-ratio`.
fn has_sizing_ext(bs: &BoxStyle) -> bool {
    bs.aspect_ratio.ratio.is_some()
        || bs.ext.as_deref().is_some_and(|e| {
            e.extra(PropId::Width).is_some()
                || e.extra(PropId::Height).is_some()
                || e.extra(PropId::MinWidth).is_some()
                || e.extra(PropId::MinHeight).is_some()
                || e.extra(PropId::MaxWidth).is_some()
                || e.extra(PropId::MaxHeight).is_some()
                || e.extra(PropId::FlexBasis).is_some()
        })
}

/// True when any property affecting `c`'s placement inside its parent or containing block
/// (box edges, display/position/insets, float/clear, order, grid placement, self-alignment,
/// transform, writing-space, visibility collapse) differs between `old` and `new`.
fn box_placement_changed(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    let (ob, nb) = (&old.box_style, &new.box_style);
    ob.margin != nb.margin
        || ob.padding != nb.padding
        || ob.border_width != nb.border_width
        || ob.display != nb.display
        || ob.position != nb.position
        || ob.inset != nb.inset
        || ob.float != nb.float
        || ob.clear != nb.clear
        || ob.order != nb.order
        || ob.grid_column_start != nb.grid_column_start
        || ob.grid_column_end != nb.grid_column_end
        || ob.grid_row_start != nb.grid_row_start
        || ob.grid_row_end != nb.grid_row_end
        || ob.justify_self != nb.justify_self
        || ob.align_self != nb.align_self
        || ob.ext.as_deref().and_then(|e| e.extra(PropId::JustifySelf))
            != nb.ext.as_deref().and_then(|e| e.extra(PropId::JustifySelf))
        || ob.ext.as_deref().and_then(|e| e.extra(PropId::AlignSelf))
            != nb.ext.as_deref().and_then(|e| e.extra(PropId::AlignSelf))
        || ob.vertical_align != nb.vertical_align
        || transform_changed(ob, nb)
        || old.inherited.direction != new.inherited.direction
        || old.inherited.writing_mode() != new.inherited.writing_mode()
        || (old.inherited.visibility == makepad_web_css::Visibility::Collapse)
            != (new.inherited.visibility == makepad_web_css::Visibility::Collapse)
}

/// True when `ob` and `nb` differ in transform properties that affect ancestor scrollable overflow or stacking.
fn transform_changed(ob: &BoxStyle, nb: &BoxStyle) -> bool {
    ob.transform != nb.transform
        || ob.translate != nb.translate
        || ob.rotate != nb.rotate
        || ob.scale != nb.scale
        || ob.transform_origin != nb.transform_origin
        || ob.ext.as_deref().map_or(0.0, |e| e.transform_origin_z)
            != nb.ext.as_deref().map_or(0.0, |e| e.transform_origin_z)
}

/// A marker whose text does not depend on a counter.
fn plain_marker(style: &ComputedStyle, marker: Option<&ComputedStyle>) -> bool {
    let counters = |s: &ComputedStyle| {
        let bs = &s.box_style;
        bs.counter_reset.iter().chain(&bs.counter_increment).chain(&bs.counter_set).all(|(name, _)| name == "list-item")
    };
    matches!(style.inherited.list_style_type, ListStyleType::None | ListStyleType::Disc | ListStyleType::Circle | ListStyleType::Square)
        && counters(style)
        && marker.is_none_or(|m| matches!(m.box_style.content, Content::Normal | Content::None | Content::Text(_)))
}

/// Next flat-tree ancestor of `cur` (crossing assigned `<slot>`s and shadow hosts).
pub(crate) fn flat_tree_parent(dom: &Dom, shadow: &crate::shadow_js::DocumentShadow, cur: NodeId) -> Option<NodeId> {
    let parent_sr = dom.parent(cur).and_then(|p| dom.shadow_root(p));
    let assigned_slot = match parent_sr {
        Some(sr) if shadow.manual_roots.contains(&sr) => shadow.manual_assigned_slot(dom, cur),
        Some(_) => dom.assigned_slot(cur),
        None => None,
    };
    assigned_slot.or_else(|| dom.parent(cur).or_else(|| dom.shadow_host(cur)))
}

/// True when any flat-tree ancestor's `text-decoration` (crossing assigned `<slot>`s, shadow
/// boundaries, and `display: contents` wrappers) propagates into `c`.
fn has_ancestor_text_decoration(host: &WebHost, c: usize) -> bool {
    let Some(node) = host.paint_tree.nodes[c].id.and_then(|id| dom_node(id, &host.owners)) else {
        return true;
    };
    let mut cur = node;
    for _ in 0..256 {
        let Some(next) = flat_tree_parent(&host.page.dom, &host.shadow, cur) else {
            return false;
        };
        cur = next;
        let Some(s) = host.styles.elements.get(&cur) else { continue };
        let bs = &s.box_style;
        if !bs.text_decoration_line.is_none()
            || bs.first_letter.is_some()
            || bs.ext.as_deref().is_some_and(|e| e.first_line.is_some())
        {
            return true;
        }
        if bs.display != Display::Contents
            && (matches!(bs.position, Position::Absolute | Position::Fixed)
                || bs.float != Float::None
                || matches!(bs.display, Display::InlineBlock | Display::InlineFlex | Display::InlineGrid | Display::InlineTable))
        {
            return false;
        }
    }
    true
}

/// True when `bs` carries an authored `filter: url(...)` string that full layout tags via
/// `with_tagged_filters` before building the paint tree.
fn has_filter_url_css(bs: &BoxStyle) -> bool {
    bs.ext.as_deref().and_then(|e| e.filter_css.as_deref()).is_some_and(|s| s.contains("url("))
}

/// True when any ancestor above `c` (before reaching horizontal size/inline-size containment)
/// sizes itself shrink-to-fit / intrinsically from descendants, so laying out `c` against its
/// parent's cached width could miss a shrink or growth of that ancestor.
fn has_shrink_to_fit_ancestor(host: &WebHost, c: usize) -> bool {
    let tree = &host.paint_tree;
    if ancestors(tree, c).any(|a| tree.nodes[a].style.inherited.writing_mode() != WritingMode::HorizontalTb) {
        return true;
    }
    let intrinsic_kw = |l: &LengthOrAuto| {
        matches!(
            l,
            LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_) | LengthOrAuto::Content
        )
    };
    for a in ancestors(tree, c) {
        let an = &tree.nodes[a];
        let abs = &an.style.box_style;
        // Tables, grids, and rendered `<legend>` boxes size columns/tracks/legends from
        // intrinsic content widths even under `contain: inline-size`, so reject them first.
        let is_legend = an.id
            .and_then(|id| dom_node(id, &host.owners))
            .and_then(|dn| host.page.dom.element_data(dn))
            .is_some_and(|e| e.is_html("legend"));
        let is_table_or_grid = matches!(
            abs.display,
            Display::Table | Display::InlineTable | Display::TableCell | Display::Grid | Display::InlineGrid
        );
        if is_table_or_grid || is_legend {
            return true;
        }
        // Match `sizing_intrinsic::contained_size_with_ratio` and restrict early stops to plain
        // block containers (never tables, grids, flex containers, inlines, or anonymous boxes).
        let can_contain_size = an.id.is_some()
            && matches!(
                abs.display,
                Display::Block | Display::FlowRoot | Display::ListItem | Display::InlineBlock
            );
        let contain = abs.ext.as_deref().and_then(|e| e.extra(PropId::Contain)).unwrap_or("");
        if can_contain_size
            && contain.split_ascii_whitespace().any(|w| w == "strict" || w == "size" || w == "inline-size")
        {
            return false;
        }
        if intrinsic_kw(&abs.width)
            || intrinsic_kw(&abs.min_width)
            || intrinsic_kw(&abs.max_width)
            || has_sizing_ext(abs)
        {
            return true;
        }
        let in_flow = !matches!(abs.position, Position::Absolute | Position::Fixed);
        let parent_bs = an.parent.map(|gp| &tree.nodes[gp].style.box_style);
        let is_row_flex_item = in_flow
            && parent_bs.is_some_and(|pbs| {
                matches!(pbs.display, Display::Flex | Display::InlineFlex)
                    && matches!(pbs.flex_direction, FlexDirection::Row | FlexDirection::RowReverse)
            });
        let is_flex_or_grid_item = in_flow
            && parent_bs.is_some_and(|pbs| {
                matches!(pbs.display, Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid)
            });
        // An in-flow flex or grid item with `min-width: auto` (and not a scroll container) has a
        // content-dependent automatic minimum size even when `flex-basis` or `width` is definite.
        if is_flex_or_grid_item
            && !matches!(abs.min_width, LengthOrAuto::Length(LengthPercentage::Px(_)))
            && !abs.is_scroll_container()
        {
            return true;
        }
        // In a horizontal row flex container, an in-flow item's main-axis base size comes from
        // `flex-basis` when non-`auto`.
        let eff_w = if is_row_flex_item && !matches!(abs.flex_basis, LengthOrAuto::Auto) {
            &abs.flex_basis
        } else {
            &abs.width
        };
        if intrinsic_kw(eff_w) {
            return true;
        }
        if matches!(eff_w, LengthOrAuto::Auto) {
            let justify_stretch =
                matches!(abs.justify_self, JustifySelf::Auto | JustifySelf::Normal | JustifySelf::Stretch);
            let shrink = abs.float != Float::None
                || matches!(abs.display, Display::InlineBlock | Display::InlineFlex | Display::InlineGrid)
                || (!in_flow
                    && (!justify_stretch
                        || matches!(abs.inset.left, LengthOrAuto::Auto)
                        || matches!(abs.inset.right, LengthOrAuto::Auto)))
                || is_flex_or_grid_item;
            if shrink {
                return true;
            }
        }
    }
    false
}

/// True when `c`'s exported baseline can reach a baseline-aligned inline, flex, grid, or
/// table-cell ancestor (so changing lines inside `c` could reposition siblings even if `c`'s
/// outer size stays unchanged).
fn is_baseline_exposed(tree: &PaintableTree, c: usize, nb: &BoxStyle, eff_scroll: bool) -> bool {
    let mut cur = c;
    loop {
        let cn = &tree.nodes[cur];
        let cbs = if cur == c { nb } else { &cn.style.box_style };
        let cur_scroll = if cur == c { eff_scroll } else { cbs.is_scroll_container() };
        let va = matches!(
            cbs.vertical_align,
            makepad_web_css::VerticalAlign::Baseline
                | makepad_web_css::VerticalAlign::Sub
                | makepad_web_css::VerticalAlign::Super
                | makepad_web_css::VerticalAlign::Length(_)
        );
        if cur != c && (cn.marker.is_some() || cn.marker_image.is_some()) {
            return true;
        }
        if cbs.display == Display::TableCell && cbs.vertical_align == makepad_web_css::VerticalAlign::Baseline {
            return true;
        }
        // Inline layout uses a scroll container's bottom margin edge (fixed) except for
        // inline-flex / inline-grid, whereas block/flex/grid ancestors still export
        // clamped content baselines through block scroll containers.
        if matches!(cbs.display, Display::Inline | Display::InlineBlock | Display::InlineFlex | Display::InlineGrid)
            && va
            && (!cur_scroll || matches!(cbs.display, Display::InlineFlex | Display::InlineGrid))
        {
            return true;
        }
        let Some(p) = cn.parent else { return false };
        let pbs = &tree.nodes[p].style.box_style;
        if matches!(pbs.display, Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid) {
            let self_ext = cbs.ext.as_deref().and_then(|e| e.extra(PropId::AlignSelf));
            let parent_ext = pbs.ext.as_deref().and_then(|e| e.extra(PropId::AlignItems));
            if matches!(cbs.align_self, AlignSelf::Baseline)
                || self_ext.is_some_and(|v| v.contains("baseline"))
                || (matches!(cbs.align_self, AlignSelf::Auto)
                    && self_ext.is_none()
                    && (matches!(pbs.align_items, AlignItems::Baseline)
                        || parent_ext.is_some_and(|v| v.contains("baseline"))))
            {
                return true;
            }
        }
        if matches!(cbs.position, Position::Absolute | Position::Fixed)
            || (matches!(cbs.display, Display::Inline | Display::InlineBlock) && cur_scroll)
        {
            return false;
        }
        cur = p;
    }
}

/// Checks every box under `c` for a layout that depends on more than the subtree.
fn preflight(host: &WebHost, c: usize, allow_abs_root: bool) -> Option<()> {
    let tree = &host.paint_tree;
    let mut stack = vec![c];
    let mut count = 0;
    while let Some(i) = stack.pop() {
        count += 1;
        if count > MAX_LOCAL_RELAYOUT_NODES {
            return None;
        }
        let u = &tree.nodes[i];
        let bs = &u.style.box_style;
        let pos_ok = match bs.position {
            Position::Absolute => i == c && allow_abs_root,
            Position::Fixed => false,
            Position::Sticky => i == c && !allow_abs_root,
            _ => true,
        };
        let id_ok = u.id.is_none_or(|id| !tree.subframes.contains_key(&id) && (i != c || id.0 < PSEUDO_ID_BASE));
        if !pos_ok || !id_ok || u.stacking_parent.is_some() || bs.float != Float::None || bs.clear != Clear::None
            || u.is_ib_wrapper() || !u.collapsed_edges.is_empty() || bs.is_query_container()
            || u.style.inherited.writing_mode() != WritingMode::HorizontalTb
            || crate::tree_build::style_uses_named_counters_or_quotes(&u.style)
            || has_filter_url_css(bs)
        {
            return None;
        }
        if u.marker.is_some() {
            let node = u.id.and_then(|id| dom_node(id, &host.owners))?;
            let new = host.styles.elements.get(&node)?;
            if !plain_marker(&u.style, host.styles.marker.get(&node)) || !plain_marker(new, host.styles.marker.get(&node)) {
                return None;
            }
        }
        if let Some(node) = u.id.and_then(|id| dom_node(id, &host.owners)) {
            let uses_cq = crate::tree_build::style_uses_named_counters_or_quotes;
            let reject_s = |s: &ComputedStyle| uses_cq(s) || has_filter_url_css(&s.box_style);
            if host.styles.elements.get(&node).is_some_and(reject_s)
                || host.styles.before.get(&node).is_some_and(reject_s)
                || host.styles.after.get(&node).is_some_and(reject_s)
                || host.styles.marker.get(&node).is_some_and(reject_s)
            {
                return None;
            }
        }
        stack.extend_from_slice(&u.children);
    }
    // A decoration from above or an ancestor `line-clamp` reaches the text/lines inside
    // (or alters opacity/visibility on clamped-out out-of-flow descendants) but not a layout
    // of the subtree alone.
    if has_ancestor_text_decoration(host, c) || has_ancestor_line_clamp(host, c) {
        return None;
    }
    Some(())
}

/// True when any flat-tree DOM ancestor above `c` applies `line-clamp` / `-webkit-line-clamp`
/// (crossing slots, shadow boundaries, and out-of-flow containing-block boundaries).
fn has_ancestor_line_clamp(host: &WebHost, c: usize) -> bool {
    let Some(node) = host.paint_tree.nodes[c].id.and_then(|id| dom_node(id, &host.owners)) else {
        return true;
    };
    crate::style_patch::has_ancestor_line_clamp_dom(&host.page.dom, &host.shadow, &host.styles, node)
}

/// True when a float's margin box can reach the candidate's lines.
fn float_overlaps(tree: &PaintableTree, c: usize) -> bool {
    let b = tree.nodes[c].border_box;
    tree.nodes.iter().enumerate().any(|(i, n)| {
        if n.style.box_style.float == Float::None || i == c {
            return false;
        }
        let m = &n.style.box_style.margin;
        let px = |l: &LengthOrAuto| match l {
            LengthOrAuto::Auto => Some(0.0),
            LengthOrAuto::Length(LengthPercentage::Px(v)) => Some(*v),
            _ => None,
        };
        let (Some(t), Some(r), Some(bt), Some(l)) = (px(&m.top), px(&m.right), px(&m.bottom), px(&m.left)) else { return true };
        let fb = n.border_box;
        let (x0, y0, x1, y1) = (fb.x - l.max(0.), fb.y - t.max(0.), fb.x + fb.width + r.max(0.), fb.y + fb.height + bt.max(0.));
        x0 < b.x + b.width && x1 > b.x && y0 < b.y + b.height && y1 > b.y
    })
}

/// How a flex parent lays the candidate out, when a fixed-width box at its old
/// border width is exact: a column container whose height its items decide.
fn flex_item_ok(parent: &ComputedStyle, item: &ComputedStyle) -> bool {
    let (p, s) = (&parent.box_style, &item.box_style);
    let stretch = match s.align_self {
        AlignSelf::Auto => matches!(p.align_items, AlignItems::Normal | AlignItems::Stretch),
        AlignSelf::Normal | AlignSelf::Stretch => true,
        _ => false,
    };
    let auto = |l: &LengthOrAuto| matches!(l, LengthOrAuto::Auto);
    matches!(p.flex_direction, FlexDirection::Column | FlexDirection::ColumnReverse)
        && stretch
        && !has_sizing_ext(p)
        && !has_sizing_ext(s)
        && [&s.width, &s.min_width, &s.max_width].into_iter().all(auto)
        && !auto(&s.margin.left) && !auto(&s.margin.right)
        && [&p.height, &p.min_height, &p.max_height].into_iter().all(auto)
        && s.flex_grow == 0.0
        && matches!(s.flex_basis, LengthOrAuto::Auto)
        && matches!(s.display, Display::Block | Display::FlowRoot | Display::Flex)
}

/// True when a style has a percentage height anywhere under `c` (a flex item's
/// definite size reaches them; a layout of the subtree alone does not).
fn percent_heights(tree: &PaintableTree, c: usize) -> bool {
    let mut stack = vec![c];
    while let Some(i) = stack.pop() {
        let bs = &tree.nodes[i].style.box_style;
        if ![&bs.height, &bs.min_height, &bs.max_height].iter().all(|l| is_px_or_auto(l)) {
            return true;
        }
        stack.extend_from_slice(&tree.nodes[i].children);
    }
    false
}

fn shift(r: Rect, d: Point) -> Rect {
    Rect { x: r.x + d.x, y: r.y + d.y, ..r }
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.01
}

/// True when an `position: absolute` container has definite width (independent of children)
/// and is top-anchored (`bottom: auto`), so growing/shrinking its height changes no normal-flow boxes.
fn abs_container_ok(tree: &PaintableTree, c: usize, style: &ComputedStyle) -> bool {
    let bs = &style.box_style;
    let is_table = matches!(bs.display, Display::Table | Display::InlineTable | Display::TableCell);
    let justify_stretch = matches!(bs.justify_self, JustifySelf::Auto | JustifySelf::Normal | JustifySelf::Stretch);
    let definite_width = matches!(bs.width, LengthOrAuto::Length(_))
        || (matches!(bs.width, LengthOrAuto::Auto)
            && !is_table
            && justify_stretch
            && !matches!(bs.inset.left, LengthOrAuto::Auto)
            && !matches!(bs.inset.right, LengthOrAuto::Auto));
    bs.position == Position::Absolute
        && definite_width
        && is_px_or_auto(&bs.min_width)
        && is_px_or_auto(&bs.max_width)
        && !has_sizing_ext(bs)
        && !matches!(bs.inset.top, LengthOrAuto::Auto)
        && matches!(bs.inset.bottom, LengthOrAuto::Auto)
        && [&bs.height, &bs.min_height, &bs.max_height].iter().all(|l| is_px_or_auto(l))
        && style.inherited.writing_mode() == WritingMode::HorizontalTb
        && ancestors(tree, c).all(|a| tree.nodes[a].style.inherited.writing_mode() == WritingMode::HorizontalTb)
}

/// Collects all descendant indices of `root` in `tree` (excluding `root`).
fn collect_descendants(tree: &PaintableTree, root: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut stack = tree.nodes[root].children.clone();
    while let Some(i) = stack.pop() {
        out.push(i);
        stack.extend_from_slice(&tree.nodes[i].children);
    }
    out
}

/// Validates every box in freshly laid-out `sub` (rooted at `sub_root`) for a dynamic splice
/// into `tree`, returning all preorder sub-node indices (starting with `sub_root`).
fn validate_dynamic_sub(sub: &PaintableTree, sub_root: usize) -> Option<Vec<usize>> {
    let mut sub_nodes = Vec::new();
    let mut stack = vec![sub_root];
    while let Some(s) = stack.pop() {
        let sn = &sub.nodes[s];
        if sn.is_ib_wrapper() || sn.stacking_parent.is_some() || !sn.collapsed_edges.is_empty() {
            return None;
        }
        if s != sub_root && matches!(sn.style.box_style.position, Position::Absolute | Position::Fixed | Position::Sticky) {
            return None;
        }
        if s != sub_root && (sn.style.box_style.float != Float::None || sn.style.box_style.clear != Clear::None) {
            return None;
        }
        // Spliced descendants share `cand`'s `tree_order`; fall back when `order`, 3D contexts,
        // or child stacking/transforms need distinct tree-order positions.
        let sbs = &sn.style.box_style;
        if sbs.order != 0
            || sbs.transform_style_preserve_3d()
            || sbs.has_perspective()
            || has_filter_url_css(sbs)
            || (s != sub_root && (sbs.z_index.is_some() || sn.style.has_transform()))
        {
            return None;
        }
        sub_nodes.push(s);
        if sub_nodes.len() > MAX_LOCAL_RELAYOUT_NODES {
            return None;
        }
        for &ch in sn.children.iter().rev() {
            stack.push(ch);
        }
    }
    let set: HashSet<usize> = sub_nodes.iter().copied().collect();
    let fonts = sub.font_table.len() as u32;
    let frag_ok = |t: &TextFragment| set.contains(&t.owner) && t.font_id < fonts;
    let ok = sub_nodes.iter().all(|&s| {
        let n = &sub.nodes[s];
        n.marker.as_ref().is_none_or(frag_ok) && n.lines.iter().flat_map(|l| &l.items).all(|item| match item {
            LineItem::Text(t) => frag_ok(t),
            LineItem::InlineBox { node, .. } | LineItem::Atomic { node } => set.contains(node),
        })
    });
    ok.then_some(sub_nodes)
}

/// Smallest power of two `>= 2.0 * max_abs.max(1.0)` (capped at `4_194_304.0` so `base <= 2^23`
/// and `ulp(base) <= 1.0`, keeping all integer pixels exact up to 4M px).
/// Any finite value passing [`on_shift_grid`] is an exact integer multiple of `ulp(base) = base * 2^-23`
/// with `|x| <= base / 2`, so every `f32` sum `a + b` of grid values in range has zero rounding error
/// in both full block layout and incremental `+= dy` shifts.
fn shift_grid_base(max_abs: f32) -> Option<f32> {
    if !max_abs.is_finite() || max_abs > 4_194_304.0 {
        return None;
    }
    let target = max_abs.max(1.0) * 2.0;
    let bits = target.to_bits();
    let pow2_bits = if (bits & 0x007f_ffff) == 0 {
        bits
    } else {
        (bits & 0x7f80_0000).checked_add(0x0080_0000)?
    };
    let b = f32::from_bits(pow2_bits);
    (b.is_finite() && b >= 2.0).then_some(b)
}

/// True iff `x` is finite, `|x| <= base * 0.5`, and `x` is an exact integer multiple of `ulp(base)`.
fn on_shift_grid(x: f32, base: f32) -> bool {
    if !x.is_finite() {
        return false;
    }
    let ax = x.abs();
    ax <= base * 0.5 && ((base + ax) - base) == ax
}

fn shift_on_grid(v: f32, dy: f32, base: f32) -> bool {
    on_shift_grid(v, base) && on_shift_grid(v + dy, base) && ((v + dy) - v) == dy
}

fn rect_y_on_grid(r: Rect, dy: f32, base: f32, shifted: bool) -> bool {
    if shifted {
        shift_on_grid(r.y, dy, base)
            && on_shift_grid(r.height, base)
            && shift_on_grid(r.bottom(), dy, base)
    } else {
        on_shift_grid(r.y, base)
            && on_shift_grid(r.height, base)
            && on_shift_grid(r.bottom(), base)
    }
}

fn vertical_edges_on_grid(bs: &BoxStyle, base: f32) -> bool {
    let px_ok = |lp: &LengthPercentage| matches!(lp, LengthPercentage::Px(v) if on_shift_grid(*v, base));
    let px_or_auto_ok = |la: &LengthOrAuto| {
        matches!(la, LengthOrAuto::Auto) || matches!(la, LengthOrAuto::Length(LengthPercentage::Px(v)) if on_shift_grid(*v, base))
    };
    let non_neg_px_or_auto_ok = |la: &LengthOrAuto| {
        matches!(la, LengthOrAuto::Auto) || matches!(la, LengthOrAuto::Length(LengthPercentage::Px(v)) if *v >= 0.0 && on_shift_grid(*v, base))
    };
    !has_sizing_ext(bs)
        && bs.aspect_ratio == Default::default()
        && on_shift_grid(bs.border_width.top, base)
        && on_shift_grid(bs.border_width.bottom, base)
        && px_ok(&bs.padding.top)
        && px_ok(&bs.padding.bottom)
        && non_neg_px_or_auto_ok(&bs.margin.top)
        && non_neg_px_or_auto_ok(&bs.margin.bottom)
        && px_or_auto_ok(&bs.height)
        && px_or_auto_ok(&bs.min_height)
        && px_or_auto_ok(&bs.max_height)
        && match bs.position {
            Position::Static => true,
            Position::Relative => px_or_auto_ok(&bs.inset.top) && px_or_auto_ok(&bs.inset.bottom),
            _ => false,
        }
}

fn bump_max_val(max_abs: &mut f32, v: f32) {
    if !v.is_finite() {
        *max_abs = f32::INFINITY;
    } else {
        *max_abs = max_abs.max(v.abs());
    }
}

fn bump_max_rect(max_abs: &mut f32, r: Rect, dy: f32) {
    for v in [r.y, r.height, r.bottom(), r.y + dy, r.bottom() + dy, r.height + dy] {
        bump_max_val(max_abs, v);
    }
}

fn bump_max_subtree(tree: &PaintableTree, root: usize, dy: f32, max_abs: &mut f32) {
    let mut stack = vec![root];
    while let Some(i) = stack.pop() {
        let n = &tree.nodes[i];
        bump_max_rect(max_abs, n.border_box, dy);
        bump_max_rect(max_abs, n.padding_box, dy);
        bump_max_rect(max_abs, n.content_box, dy);
        bump_max_rect(max_abs, n.overflow_rect, dy);
        if let Some(m) = &n.marker {
            bump_max_rect(max_abs, m.rect, dy);
        }
        if let Some((_, r)) = &n.marker_image {
            bump_max_rect(max_abs, *r, dy);
        }
        for s in &n.column_rules {
            bump_max_rect(max_abs, s.rect, dy);
        }
        for r in &n.column_boxes {
            bump_max_rect(max_abs, *r, dy);
        }
        for s in &n.collapsed_edges {
            bump_max_rect(max_abs, s.rect, dy);
        }
        for l in &n.lines {
            bump_max_rect(max_abs, l.rect, dy);
            bump_max_val(max_abs, l.baseline);
            bump_max_val(max_abs, l.baseline + dy);
            for it in &l.items {
                match it {
                    LineItem::Text(t) => bump_max_rect(max_abs, t.rect, dy),
                    LineItem::InlineBox { rect, .. } => bump_max_rect(max_abs, *rect, dy),
                    LineItem::Atomic { .. } => {}
                }
            }
        }
        stack.extend_from_slice(&n.children);
    }
}

/// Checks that a preceding sibling (and any non-margin-isolated descendants whose vertical margins
/// can collapse into `parent`'s flow accumulation) contributes only exact grid values.
fn preceding_sibling_on_grid(tree: &PaintableTree, root: usize, base: f32) -> bool {
    let px_ok = |lp: &LengthPercentage| matches!(lp, LengthPercentage::Px(v) if on_shift_grid(*v, base));
    let non_neg_px_or_auto_ok = |la: &LengthOrAuto| {
        matches!(la, LengthOrAuto::Auto) || matches!(la, LengthOrAuto::Length(LengthPercentage::Px(v)) if *v >= 0.0 && on_shift_grid(*v, base))
    };
    let mut stack = vec![root];
    while let Some(i) = stack.pop() {
        let n = &tree.nodes[i];
        let bs = &n.style.box_style;
        if !rect_y_on_grid(n.border_box, 0.0, base, false)
            || !on_shift_grid(bs.border_width.top, base)
            || !on_shift_grid(bs.border_width.bottom, base)
            || !px_ok(&bs.padding.top)
            || !px_ok(&bs.padding.bottom)
            || !non_neg_px_or_auto_ok(&bs.margin.top)
            || !non_neg_px_or_auto_ok(&bs.margin.bottom)
        {
            return false;
        }
        let fenced_top = bs.border_width.top > 0.0 || matches!(bs.padding.top, LengthPercentage::Px(v) if v > 0.0);
        let fenced_bot = bs.border_width.bottom > 0.0 || matches!(bs.padding.bottom, LengthPercentage::Px(v) if v > 0.0);
        let margin_isolated = bs.is_scroll_container()
            || matches!(
                bs.display,
                Display::FlowRoot
                    | Display::Flex
                    | Display::InlineFlex
                    | Display::Grid
                    | Display::InlineGrid
                    | Display::Table
                    | Display::InlineTable
            )
            || (fenced_top && fenced_bot);
        if !margin_isolated {
            stack.extend_from_slice(&n.children);
        }
    }
    true
}

fn style_font_on_grid(
    style: &ComputedStyle,
    base: f32,
    measurer: &mut dyn TextMeasurer,
    inherited_cache: &mut HashMap<usize, bool>,
) -> bool {
    let key = Arc::as_ptr(&style.inherited) as usize;
    if let Some(&ok) = inherited_cache.get(&key) {
        return ok;
    }
    let spec = style.inherited.font();
    let m = measurer.font_metrics(&spec);
    let lh = style.inherited.line_height_px(m.line_height);
    let half_leading = (lh - (m.ascent + m.descent)) * 0.5;
    let ok = on_shift_grid(spec.size_px, base)
        && on_shift_grid(m.ascent, base)
        && on_shift_grid(m.descent, base)
        && on_shift_grid(m.line_height, base)
        && on_shift_grid(style.inherited.font_size, base)
        && on_shift_grid(lh, base)
        && on_shift_grid(half_leading, base)
        && on_shift_grid(m.ascent + half_leading, base)
        && on_shift_grid(m.descent + half_leading, base);
    inherited_cache.insert(key, ok);
    ok
}

fn has_first_line_or_letter(bs: &BoxStyle) -> bool {
    bs.first_letter.is_some() || bs.ext.as_deref().is_some_and(|e| e.first_line.is_some())
}

fn is_fieldset_or_legend_node(host: &WebHost, idx: usize) -> bool {
    host.paint_tree.nodes[idx]
        .id
        .and_then(|id| dom_node(id, &host.owners))
        .and_then(|dn| host.page.dom.element_data(dn))
        .is_some_and(|e| e.is_html("fieldset") || e.is_html("legend"))
}

fn check_cached_font_id(
    tree: &PaintableTree,
    font_id: u32,
    style: &ComputedStyle,
    base: f32,
    measurer: &mut dyn TextMeasurer,
    font_cache: &mut [Option<(makepad_web_types::FontMetrics, bool)>],
) -> bool {
    let idx = font_id as usize;
    let Some(spec) = tree.font_table.get(idx) else { return false };
    let (metrics, font_exact) = if let Some(cached) = font_cache.get(idx).copied().flatten() {
        cached
    } else {
        let m = measurer.font_metrics(spec);
        let ok = on_shift_grid(spec.size_px, base)
            && on_shift_grid(m.ascent, base)
            && on_shift_grid(m.descent, base)
            && on_shift_grid(m.line_height, base);
        if let Some(slot) = font_cache.get_mut(idx) {
            *slot = Some((m, ok));
        }
        (m, ok)
    };
    if !font_exact {
        return false;
    }
    let lh = style.inherited.line_height_px(metrics.line_height);
    let half_leading = (lh - (metrics.ascent + metrics.descent)) * 0.5;
    on_shift_grid(style.inherited.font_size, base)
        && on_shift_grid(lh, base)
        && on_shift_grid(half_leading, base)
        && on_shift_grid(metrics.ascent + half_leading, base)
        && on_shift_grid(metrics.descent + half_leading, base)
}

/// Checks whether shifting every box in `sub_root`'s subtree vertically by `dy` is exact for
/// addition-only geometry relative to full layout: no viewport-fixed/sticky/abspos/float/clear/
/// transform/stacking/ib/fieldset/`::first-line`/`::first-letter`, no layout mode with non-grid
/// vertical divisions, and every vertical coordinate, edge, strut font, marker style, and
/// fragment metric lies on `base`'s IEEE-754 grid.
fn sibling_subtree_shift_ok(
    host: &WebHost,
    sub_root: usize,
    dy: f32,
    base: f32,
    measurer: &mut dyn TextMeasurer,
    font_cache: &mut [Option<(makepad_web_types::FontMetrics, bool)>],
    inherited_cache: &mut HashMap<usize, bool>,
) -> bool {
    let tree = &host.paint_tree;
    let mut stack = vec![sub_root];
    while let Some(i) = stack.pop() {
        let n = &tree.nodes[i];
        let bs = &n.style.box_style;
        let display_ok = match bs.display {
            Display::Block | Display::FlowRoot | Display::ListItem | Display::Inline | Display::InlineBlock | Display::Contents => true,
            Display::Flex | Display::InlineFlex => {
                matches!(bs.flex_direction, FlexDirection::Row | FlexDirection::RowReverse)
                    && bs.flex_wrap == makepad_web_css::FlexWrap::NoWrap
                    && matches!(bs.align_items, AlignItems::Normal | AlignItems::Stretch | AlignItems::FlexStart)
                    && matches!(bs.align_content, AlignContent::Stretch | AlignContent::FlexStart)
                    && matches!(bs.row_gap, LengthPercentage::Px(v) if on_shift_grid(v, base))
                    && bs.ext.as_deref().is_none_or(|e| {
                        e.extra(PropId::AlignItems).is_none() && e.extra(PropId::AlignContent).is_none()
                    })
            }
            _ => false,
        };
        let align_self_ok = matches!(bs.align_self, AlignSelf::Auto | AlignSelf::Normal | AlignSelf::Stretch | AlignSelf::FlexStart)
            && bs.ext.as_deref().is_none_or(|e| e.extra(PropId::AlignSelf).is_none());
        let valign_ok = match bs.vertical_align {
            VerticalAlign::Baseline | VerticalAlign::Top | VerticalAlign::Bottom | VerticalAlign::TextTop | VerticalAlign::TextBottom => true,
            VerticalAlign::Length(v) => on_shift_grid(v, base),
            VerticalAlign::Middle | VerticalAlign::Sub | VerticalAlign::Super => false,
        };
        // Check the node's own strut font whenever it establishes lines or outside markers
        // (including atomic-only lines, `list-style-type: none` with `list-style-image`, and
        // `::before { display: list-item }` pseudo-element list items).
        let block_strut_ok = if !n.lines.is_empty() || n.marker.is_some() || n.marker_image.is_some() {
            style_font_on_grid(&n.style, base, measurer, inherited_cache)
        } else {
            true
        };
        // Also check any `::marker` pseudo-element style when outside text/image markers are present.
        let marker_style = if n.marker.is_some() || n.marker_image.is_some() {
            let Some(dn) = n.id.and_then(|id| dom_node(id, &host.owners)) else {
                return false;
            };
            host.styles.marker.get(&dn)
        } else {
            None
        };
        let marker_style_ok = marker_style
            .is_none_or(|ms| style_font_on_grid(ms, base, measurer, inherited_cache));
        if !display_ok
            || !align_self_ok
            || !valign_ok
            || !block_strut_ok
            || !marker_style_ok
            || has_first_line_or_letter(bs)
            || is_fieldset_or_legend_node(host, i)
            || matches!(bs.position, Position::Absolute | Position::Fixed | Position::Sticky)
            || bs.float != Float::None
            || bs.clear != Clear::None
            || n.style.inherited.writing_mode() != WritingMode::HorizontalTb
            || n.style.has_transform()
            || n.stacking_parent.is_some()
            || n.is_ib_wrapper()
            || has_special_container_ext(bs)
            || !vertical_edges_on_grid(bs, base)
            || !rect_y_on_grid(n.border_box, dy, base, true)
            || !rect_y_on_grid(n.padding_box, dy, base, true)
            || !rect_y_on_grid(n.content_box, dy, base, true)
            || !rect_y_on_grid(n.overflow_rect, dy, base, true)
            || n.marker.as_ref().is_some_and(|m| {
                !rect_y_on_grid(m.rect, dy, base, true)
                    || !check_cached_font_id(tree, m.font_id, &n.style, base, measurer, font_cache)
                    || marker_style.is_some_and(|ms| {
                        !check_cached_font_id(tree, m.font_id, ms, base, measurer, font_cache)
                    })
            })
            || n.marker_image.as_ref().is_some_and(|(_, r)| !rect_y_on_grid(*r, dy, base, true))
            || n.column_rules.iter().any(|s| !rect_y_on_grid(s.rect, dy, base, true))
            || n.column_boxes.iter().any(|r| !rect_y_on_grid(*r, dy, base, true))
            || n.collapsed_edges.iter().any(|s| !rect_y_on_grid(s.rect, dy, base, true))
            || n.lines.iter().any(|l| {
                !rect_y_on_grid(l.rect, dy, base, true)
                    || !shift_on_grid(l.baseline, dy, base)
                    || l.items.iter().any(|it| match it {
                        LineItem::Text(t) => {
                            let owner = tree.nodes.get(t.owner).unwrap_or(n);
                            !rect_y_on_grid(t.rect, dy, base, true)
                                || !check_cached_font_id(tree, t.font_id, &owner.style, base, measurer, font_cache)
                                || !style_font_on_grid(&owner.style, base, measurer, inherited_cache)
                        }
                        LineItem::InlineBox { node, rect } => {
                            let Some(ib) = tree.nodes.get(*node) else { return true };
                            !rect_y_on_grid(*rect, dy, base, true)
                                || !style_font_on_grid(&ib.style, base, measurer, inherited_cache)
                        }
                        LineItem::Atomic { node } => {
                            let Some(at) = tree.nodes.get(*node) else { return true };
                            !style_font_on_grid(&at.style, base, measurer, inherited_cache)
                        }
                    })
            })
        {
            return false;
        }
        stack.extend_from_slice(&n.children);
    }
    true
}

/// True when `sub_root`'s subtree contains any `position: absolute` descendant (which could
/// anchor to a growing ancestor's bottom edge).
fn subtree_has_abspos(tree: &PaintableTree, sub_root: usize) -> bool {
    let mut stack = vec![sub_root];
    while let Some(i) = stack.pop() {
        let n = &tree.nodes[i];
        if n.style.box_style.position == Position::Absolute {
            return true;
        }
        stack.extend_from_slice(&n.children);
    }
    false
}

/// True when `bs` uses multicol, containment, or content-visibility that prevents simple vertical shifting.
fn has_special_container_ext(bs: &BoxStyle) -> bool {
    bs.ext.as_deref().is_some_and(|e| {
        e.extra(PropId::ColumnCount).is_some()
            || e.extra(PropId::ColumnWidth).is_some()
            || e.extra(PropId::Contain).is_some_and(|v| v != "none")
            || e.extra(PropId::ContentVisibility).is_some_and(|v| v != "visible")
    })
}

/// True when every ancestor above `c` is unclipped, non-scrolling, free of transforms,
/// floats, viewport-fixed children, and overflowing fixed/max-height boxes, and the root
/// is LTR horizontal-tb, so [`refresh_overflow_up`] matches `paintable_emit` identically.
fn ancestor_overflow_refresh_ok(tree: &PaintableTree, c: usize) -> bool {
    let is_zero_px = |l: &LengthOrAuto| matches!(l, LengthOrAuto::Length(LengthPercentage::Px(v)) if *v == 0.0);
    if let Some(root) = tree.nodes.first() {
        let rbs = &root.style.box_style;
        let root_reversed_flex = matches!(rbs.display, Display::Flex | Display::InlineFlex)
            && (matches!(rbs.flex_direction, FlexDirection::RowReverse | FlexDirection::ColumnReverse)
                || rbs.flex_wrap == makepad_web_css::FlexWrap::WrapReverse);
        if root.style.inherited.writing_mode() != WritingMode::HorizontalTb
            || root.style.inherited.direction != makepad_web_css::Direction::Ltr
            || root_reversed_flex
            || !matches!(rbs.width, LengthOrAuto::Auto)
            || !matches!(rbs.min_width, LengthOrAuto::Auto)
            || !matches!(rbs.max_width, LengthOrAuto::Auto)
            || has_sizing_ext(rbs)
            || !is_zero_px(&rbs.margin.left)
            || !is_zero_px(&rbs.margin.right)
            || !is_zero_px(&rbs.margin.bottom)
            || !close(root.border_box.x, 0.0)
            || !close(root.border_box.width, tree.viewport.width)
        {
            return false;
        }
    }
    for a in ancestors(tree, c) {
        let pn = &tree.nodes[a];
        let pbs = &pn.style.box_style;
        if pbs.is_scroll_container()
            || pbs.clip_axes() != (false, false)
            || pn.style.has_transform()
            || pn.children.iter().any(|&ch| {
                let cn = &tree.nodes[ch];
                cn.style.has_transform()
                    || cn.style.box_style.float != Float::None
                    || cn.style.box_style.position == Position::Fixed
            })
        {
            return false;
        }
        if !matches!(pbs.height, LengthOrAuto::Auto) || !matches!(pbs.max_height, LengthOrAuto::Auto) {
            let mut stack: Vec<usize> = pn.children.clone();
            while let Some(ch) = stack.pop() {
                let cn = &tree.nodes[ch];
                if cn.style.is_out_of_flow() {
                    continue;
                }
                if cn.border_box.bottom() > pn.padding_box.bottom() + 0.01
                    || !is_zero_px(&cn.style.box_style.margin.bottom)
                    || cn.style.box_style.position == Position::Relative
                {
                    return false;
                }
                stack.extend_from_slice(&cn.children);
            }
        }
    }
    true
}

/// Nearest enclosing BFC root for `idx` (strict subset of `bfc::independent_box` plus
/// out-of-flow/root, so any float that shares a BFC in full layout maps to the same root).
fn bfc_root_of(tree: &PaintableTree, mut idx: usize) -> usize {
    loop {
        let n = &tree.nodes[idx];
        let bs = &n.style.box_style;
        let establishes_bfc = n.parent.is_none()
            || bs.float != Float::None
            || matches!(bs.position, Position::Absolute | Position::Fixed)
            || matches!(
                bs.display,
                Display::FlowRoot | Display::InlineBlock | Display::Flex | Display::InlineFlex
                    | Display::Grid | Display::InlineGrid | Display::Table | Display::InlineTable | Display::TableCell
            )
            || bs.is_scroll_container();
        if establishes_bfc {
            return idx;
        }
        idx = n.parent.unwrap();
    }
}

/// True when any float in the shared BFC of any `step.parent`, or any existing out-of-flow
/// (`absolute`/`fixed`) box in the flat-tree DOM subtree of any `step.parent`, can be affected
/// by shifting siblings or growing ancestors in `steps`.
fn shift_plan_touches_oof(host: &WebHost, steps: &[VerticalShiftStep]) -> bool {
    let tree = &host.paint_tree;
    let bfcs: HashSet<usize> = steps.iter().map(|s| bfc_root_of(tree, s.parent)).collect();
    if tree.nodes.iter().any(|n| {
        n.style.box_style.float != Float::None
            && n.parent.map_or(true, |p| bfcs.contains(&bfc_root_of(tree, p)))
    }) {
        return true;
    }
    if tree.out_of_flow_nodes.is_empty() {
        return false;
    }
    let mut affected_doms: HashSet<NodeId> = HashSet::new();
    for step in steps {
        let Some(pd) = tree.nodes[step.parent].id.and_then(|id| dom_node(id, &host.owners)) else {
            return true;
        };
        affected_doms.insert(pd);
    }
    if affected_doms.is_empty() {
        return false;
    }
    let dom = &host.page.dom;
    let shadow = &host.shadow;
    for &oof_idx in &tree.out_of_flow_nodes {
        let Some(oof) = tree.nodes.get(oof_idx) else { continue };
        let Some(dn) = oof.id.and_then(|id| dom_node(id, &host.owners)) else { return true };
        let mut cur = dn;
        let mut reached_root = false;
        for _ in 0..256 {
            if affected_doms.contains(&cur) {
                return true;
            }
            let parent_sr = dom.parent(cur).and_then(|p| dom.shadow_root(p));
            let assigned_slot = match parent_sr {
                Some(sr) if shadow.manual_roots.contains(&sr) => shadow.manual_assigned_slot(dom, cur),
                Some(_) => dom.assigned_slot(cur),
                None => None,
            };
            let Some(next) = assigned_slot.or_else(|| dom.parent(cur).or_else(|| dom.shadow_host(cur))) else {
                reached_root = true;
                break;
            };
            cur = next;
        }
        if !reached_root {
            return true;
        }
    }
    false
}

/// Structural-only check for Regime 2 (bounded interactive vertical shifts below 65536 px with
/// `|dy| >= 2 px` and `< 64` edits since full layout): preserves every structural, margin-clamp,
/// non-negative-margin, writing-mode, transform, OOF, float, and percentage-height invariant
/// without rejecting real-page fractional font metrics or `vertical-align: middle`.
fn non_neg_vertical_margins_subtree(tree: &PaintableTree, root: usize, stop_at_isolated: bool) -> bool {
    let non_neg = |la: &LengthOrAuto| {
        matches!(la, LengthOrAuto::Auto)
            || matches!(la, LengthOrAuto::Length(LengthPercentage::Px(v)) if v.is_finite() && *v >= 0.0)
    };
    let mut stack = vec![root];
    while let Some(i) = stack.pop() {
        let n = &tree.nodes[i];
        let bs = &n.style.box_style;
        if !non_neg(&bs.margin.top) || !non_neg(&bs.margin.bottom) {
            return false;
        }
        if stop_at_isolated {
            let fenced_top = bs.border_width.top > 0.0 || matches!(bs.padding.top, LengthPercentage::Px(v) if v > 0.0);
            let fenced_bot = bs.border_width.bottom > 0.0 || matches!(bs.padding.bottom, LengthPercentage::Px(v) if v > 0.0);
            let margin_isolated = bs.is_scroll_container()
                || matches!(
                    bs.display,
                    Display::FlowRoot | Display::Flex | Display::InlineFlex | Display::Grid
                        | Display::InlineGrid | Display::Table | Display::InlineTable
                )
                || (fenced_top && fenced_bot);
            if margin_isolated {
                continue;
            }
        }
        stack.extend_from_slice(&n.children);
    }
    true
}

fn sibling_subtree_structural_ok(host: &WebHost, sub_root: usize) -> bool {
    let tree = &host.paint_tree;
    let non_neg = |la: &LengthOrAuto| {
        matches!(la, LengthOrAuto::Auto)
            || matches!(la, LengthOrAuto::Length(LengthPercentage::Px(v)) if v.is_finite() && *v >= 0.0)
    };
    let mut stack = vec![sub_root];
    while let Some(i) = stack.pop() {
        let n = &tree.nodes[i];
        let bs = &n.style.box_style;
        if is_fieldset_or_legend_node(host, i)
            || matches!(bs.position, Position::Absolute | Position::Fixed | Position::Sticky)
            || bs.float != Float::None
            || bs.clear != Clear::None
            || n.style.inherited.writing_mode() != WritingMode::HorizontalTb
            || n.style.has_transform()
            || n.stacking_parent.is_some()
            || n.is_ib_wrapper()
            || has_special_container_ext(bs)
            || !non_neg(&bs.margin.top)
            || !non_neg(&bs.margin.bottom)
        {
            return false;
        }
        if i == sub_root
            && (has_sizing_ext(bs) || ![&bs.height, &bs.min_height, &bs.max_height].iter().all(|l| is_px_or_auto(l)))
        {
            return false;
        }
        stack.extend_from_slice(&n.children);
    }
    true
}

/// Validates that changing normal-flow block `c`'s height by `dy` can be propagated cleanly
/// by shifting following siblings and auto-height block ancestors vertically by `dy`.
/// Uses Regime 1 (exact IEEE-754 grid, 0 ULP drift, unlimited edits) when all vertical inputs
/// lie on the grid, and Regime 2 (bounded interactive shifts `< 65536 px`, `|dy| >= 2 px`,
/// `< 64` edits since full layout) on ordinary pages with fractional font metrics.
fn validate_vertical_shift(
    host: &WebHost,
    c: usize,
    new_h: f32,
    measurer: &mut dyn TextMeasurer,
) -> Option<VerticalShiftPlan> {
    let tree = &host.paint_tree;
    let old_h = tree.nodes[c].border_box.height;
    let dy = new_h - old_h;
    if !dy.is_finite()
        || !new_h.is_finite()
        || new_h <= 0.0
        || old_h + dy != new_h
        || !ancestor_overflow_refresh_ok(tree, c)
    {
        return None;
    }
    let mut steps = Vec::new();
    let mut max_abs = 0.0_f32;
    bump_max_val(&mut max_abs, dy);
    bump_max_val(&mut max_abs, old_h);
    bump_max_val(&mut max_abs, new_h);
    bump_max_rect(&mut max_abs, tree.nodes[c].border_box, dy);
    bump_max_rect(&mut max_abs, tree.nodes[c].padding_box, dy);
    bump_max_rect(&mut max_abs, tree.nodes[c].content_box, dy);
    bump_max_rect(&mut max_abs, tree.nodes[c].overflow_rect, dy);
    let mut cur = c;
    loop {
        let Some(parent) = tree.nodes[cur].parent else {
            break;
        };
        let pnode = &tree.nodes[parent];
        let pbs = &pnode.style.box_style;
        if !matches!(pbs.display, Display::Block | Display::FlowRoot)
            || !matches!(pnode.content, PaintContent::Box)
            || is_fieldset_or_legend_node(host, parent)
            || pnode.style.inherited.writing_mode() != WritingMode::HorizontalTb
            || pnode.is_ib_wrapper()
            || !pnode.lines.is_empty()
            || pnode.marker.is_some()
            || pnode.marker_image.is_some()
            || !pnode.collapsed_edges.is_empty()
            || pnode.stacking_parent.is_some()
            || !matches!(pbs.position, Position::Static | Position::Relative)
            || pbs.float != Float::None
            || pbs.clear != Clear::None
            || pbs.is_query_container()
            || pbs.is_scroll_container()
            || pbs.clip_axes() != (false, false)
            || pnode.style.has_transform()
            || pbs.aspect_ratio != Default::default()
            || pbs.align_content != AlignContent::Stretch
            || pbs.ext.as_deref().and_then(|e| e.extra(PropId::AlignContent)).is_some()
            || pbs.ext.as_deref().and_then(|e| e.extra(PropId::MarginTrim)).is_some_and(|v| v != "none")
            || has_special_container_ext(pbs)
        {
            return None;
        }
        let child_pos = pnode.children.iter().position(|&ch| ch == cur)?;
        if has_sizing_ext(pbs) {
            return None;
        }
        let parent_block_fc = pnode.parent.is_none_or(|gp| {
            let gbs = &tree.nodes[gp].style.box_style;
            matches!(gbs.display, Display::Block | Display::FlowRoot | Display::ListItem)
                && !is_fieldset_or_legend_node(host, gp)
        });
        let is_fixed_h = parent_block_fc
            && matches!(pbs.height, LengthOrAuto::Length(LengthPercentage::Px(_)))
            && matches!(pbs.min_height, LengthOrAuto::Auto)
            && matches!(pbs.max_height, LengthOrAuto::Auto);
        let is_auto_h = matches!(pbs.height, LengthOrAuto::Auto)
            && matches!(pbs.min_height, LengthOrAuto::Auto)
            && matches!(pbs.max_height, LengthOrAuto::Auto)
            && pnode.content_box.height + dy > 0.0
            && pnode.padding_box.height + dy > 0.0
            && pnode.border_box.height + dy > 0.0;
        if !is_fixed_h && !is_auto_h {
            return None;
        }
        bump_max_rect(&mut max_abs, pnode.border_box, dy);
        bump_max_rect(&mut max_abs, pnode.padding_box, dy);
        bump_max_rect(&mut max_abs, pnode.content_box, dy);
        bump_max_rect(&mut max_abs, pnode.overflow_rect, dy);
        // No sibling in `parent` may be floated, cleared, out-of-flow, sticky, transformed, or reparented.
        for (idx, &ch) in pnode.children.iter().enumerate() {
            let cn = &tree.nodes[ch];
            let cbs = &cn.style.box_style;
            if matches!(cbs.position, Position::Absolute | Position::Fixed | Position::Sticky)
                || cbs.float != Float::None
                || cbs.clear != Clear::None
                || cn.style.has_transform()
                || cn.stacking_parent.is_some()
                || cn.is_ib_wrapper()
            {
                return None;
            }
            if idx < child_pos {
                if is_auto_h && subtree_has_abspos(tree, ch) {
                    return None;
                }
                bump_max_rect(&mut max_abs, cn.border_box, 0.0);
                bump_max_rect(&mut max_abs, cn.overflow_rect, 0.0);
            } else if idx > child_pos {
                bump_max_subtree(tree, ch, dy, &mut max_abs);
            }
        }
        if is_fixed_h {
            steps.push(VerticalShiftStep { parent, child_pos, fixed_height: true });
            break;
        }
        steps.push(VerticalShiftStep { parent, child_pos, fixed_height: false });
        cur = parent;
    }

    if shift_plan_touches_oof(host, &steps) {
        return None;
    }

    // Regime 1: exact IEEE-754 grid validation (0 ULP drift, unlimited edits).
    let no_ancestor_first_line = !ancestors(tree, c).any(|a| has_first_line_or_letter(&tree.nodes[a].style.box_style));
    let exact_ok = no_ancestor_first_line
        && shift_grid_base(max_abs).is_some_and(|base| {
            if !on_shift_grid(dy, base)
                || !on_shift_grid(old_h, base)
                || !on_shift_grid(new_h, base)
                || !rect_y_on_grid(tree.nodes[c].border_box, 0.0, base, false)
                || !vertical_edges_on_grid(&tree.nodes[c].style.box_style, base)
            {
                return false;
            }
            let mut font_cache = vec![None; tree.font_table.len()];
            let mut inherited_cache = HashMap::new();
            for step in &steps {
                let pnode = &tree.nodes[step.parent];
                if !vertical_edges_on_grid(&pnode.style.box_style, base)
                    || !rect_y_on_grid(pnode.border_box, 0.0, base, false)
                    || !rect_y_on_grid(pnode.padding_box, 0.0, base, false)
                    || !rect_y_on_grid(pnode.content_box, 0.0, base, false)
                    || !rect_y_on_grid(pnode.overflow_rect, 0.0, base, false)
                {
                    return false;
                }
                if !step.fixed_height
                    && (!shift_on_grid(pnode.border_box.height, dy, base)
                        || !shift_on_grid(pnode.padding_box.height, dy, base)
                        || !shift_on_grid(pnode.content_box.height, dy, base)
                        || !shift_on_grid(pnode.border_box.bottom(), dy, base)
                        || !shift_on_grid(pnode.overflow_rect.height, dy, base)
                        || !shift_on_grid(pnode.overflow_rect.bottom(), dy, base))
                {
                    return false;
                }
                for (idx, &ch) in pnode.children.iter().enumerate() {
                    if idx < step.child_pos && !preceding_sibling_on_grid(tree, ch, base) {
                        return false;
                    }
                    if idx > step.child_pos
                        && !sibling_subtree_shift_ok(host, ch, dy, base, measurer, &mut font_cache, &mut inherited_cache)
                    {
                        return false;
                    }
                }
            }
            true
        });
    if exact_ok {
        return Some(VerticalShiftPlan { dy, steps, exact_grid: true });
    }

    // Regime 2: bounded interactive fast shift for ordinary documents (`< 65536 px`, `|dy| >= 2 px`,
    // `< 64` shifts since the last full layout) so fractional font metrics and `vertical-align: middle`
    // stay on the 0-full-layout path while keeping cumulative `f32` rounding strictly subpixel.
    if max_abs < 65_536.0 && dy.abs() >= 2.0 && host.dirty.vertical_shift_edits < 64 {
        let non_neg = |la: &LengthOrAuto| {
            matches!(la, LengthOrAuto::Auto)
                || matches!(la, LengthOrAuto::Length(LengthPercentage::Px(v)) if v.is_finite() && *v >= 0.0)
        };
        let cbs = &tree.nodes[c].style.box_style;
        let structural_ok = non_neg(&cbs.margin.top)
            && non_neg(&cbs.margin.bottom)
            && steps.iter().all(|step| {
                let pnode = &tree.nodes[step.parent];
                let pbs = &pnode.style.box_style;
                non_neg(&pbs.margin.top)
                    && non_neg(&pbs.margin.bottom)
                    && pnode.children.iter().enumerate().all(|(idx, &ch)| {
                        if idx < step.child_pos {
                            non_neg_vertical_margins_subtree(tree, ch, true)
                        } else if idx > step.child_pos {
                            sibling_subtree_structural_ok(host, ch)
                        } else {
                            true
                        }
                    })
            });
        if structural_ok {
            return Some(VerticalShiftPlan { dy, steps, exact_grid: false });
        }
    }
    None
}

/// Fast local relayout for a `<textarea>` whose border-box dimensions are independent of its
/// text value (no intrinsic width keyword), regardless of whether its parent is flex, grid, or block.
fn stage_textarea(
    host: &WebHost,
    c: usize,
    node: NodeId,
    new_style: &ComputedStyle,
    measurer: &mut dyn TextMeasurer,
    next_pseudo_id: &mut u32,
) -> Option<Staged> {
    let tree = &host.paint_tree;
    let old = &tree.nodes[c];
    let id = old.id.filter(|id| id.0 < PSEUDO_ID_BASE)?;
    let (ob, nb) = (&old.style.box_style, &new_style.box_style);
    let has_intrinsic_kw = |l: &LengthOrAuto| {
        matches!(
            l,
            LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_) | LengthOrAuto::Content
        )
    };
    let intrinsic_size_kw = [
        &nb.width, &nb.min_width, &nb.max_width, &nb.height, &nb.min_height, &nb.max_height, &nb.flex_basis,
    ]
        .into_iter()
        .any(has_intrinsic_kw);
    // `size_textarea` turns `(Visible, Visible)` into `(Auto, Auto)` on the painted box's used style.
    let (eff_ox, eff_oy) = if nb.overflow_x == makepad_web_css::Overflow::Visible && nb.overflow_y == makepad_web_css::Overflow::Visible {
        (makepad_web_css::Overflow::Auto, makepad_web_css::Overflow::Auto)
    } else {
        (nb.overflow_x, nb.overflow_y)
    };
    let is_scroll = |o| matches!(o, makepad_web_css::Overflow::Hidden | makepad_web_css::Overflow::Scroll | makepad_web_css::Overflow::Auto);
    let eff_scroll = is_scroll(eff_ox) && is_scroll(eff_oy);
    let baseline_exposed = is_baseline_exposed(tree, c, nb, eff_scroll);
    let display_ok = matches!(
        nb.display,
        Display::Block | Display::InlineBlock | Display::FlowRoot | Display::Inline | Display::Flex | Display::InlineFlex
    );
    let definite_height = [&nb.height, &nb.min_height, &nb.max_height].into_iter().all(|l| is_px_or_auto(l));
    if intrinsic_size_kw
        || !display_ok
        || !definite_height
        || !eff_scroll
        || baseline_exposed
        || has_filter_url_css(ob)
        || has_filter_url_css(nb)
        || (!blocks_decoration_propagation(old) && has_ancestor_text_decoration(host, c))
        || has_ancestor_line_clamp(host, c)
        || has_sizing_ext(ob)
        || has_sizing_ext(nb)
        || ob.width != nb.width
        || ob.min_width != nb.min_width
        || ob.max_width != nb.max_width
        || ob.height != nb.height
        || ob.min_height != nb.min_height
        || ob.max_height != nb.max_height
        || ob.box_sizing != nb.box_sizing
        || ob.flex_grow != nb.flex_grow
        || ob.flex_shrink != nb.flex_shrink
        || ob.flex_basis != nb.flex_basis
        || box_placement_changed(&old.style, new_style)
        || old.style.inherited.font_size != new_style.inherited.font_size
        || old.style.inherited.line_height != new_style.inherited.line_height
        || old.style.inherited.font_family != new_style.inherited.font_family
        || old.style.inherited.font_weight != new_style.inherited.font_weight
        || old.style.inherited.font_italic != new_style.inherited.font_italic
        || new_style.inherited.writing_mode() != WritingMode::HorizontalTb
        || ancestors(tree, c).any(|a| tree.nodes[a].style.inherited.writing_mode() != WritingMode::HorizontalTb)
        || old.border_box.width <= 0.0
        || old.border_box.height <= 0.0
        || !all_px_padding(nb)
        || ob.overflow_x != eff_ox
        || ob.overflow_y != eff_oy
        || tree.canvas_background_node == Some(c)
        || old.stacking_parent.is_some()
        || old.is_ib_wrapper()
        || nb.is_query_container()
        || !ancestor_order_safe(tree, c)
    {
        return None;
    }
    let (built, after_pseudo) = build_subtree_input_from(
        node,
        BuildContext {
            dom: &host.page.dom,
            styles: &host.styles,
            pictures: &host.page.pictures,
            shadow: &host.shadow,
            focus: host.input.focus,
            caret: host.input.caret,
            measurer: &mut *measurer,
        },
        *next_pseudo_id,
    );
    let mut root = built.root?;
    let LayoutInputNode::Element { style: root_style, .. } = &mut root else { return None };
    fn effective_extra(bs: &BoxStyle, p: PropId) -> Option<&str> {
        bs.ext.as_deref().and_then(|e| e.extra(p))
    }
    if ob.aspect_ratio != root_style.box_style.aspect_ratio
        || effective_extra(ob, PropId::Contain) != effective_extra(&root_style.box_style, PropId::Contain)
        || effective_extra(ob, PropId::ContainIntrinsicWidth) != effective_extra(&root_style.box_style, PropId::ContainIntrinsicWidth)
        || effective_extra(ob, PropId::ContainIntrinsicHeight) != effective_extra(&root_style.box_style, PropId::ContainIntrinsicHeight)
    {
        return None;
    }
    // `size_textarea` adds `contain: inline-size` for an auto inline size and `contain: size`
    // for an auto block size. When an author specifies both width and height (e.g. `width: 100%;
    // height: 30px`), full layout measures the text content if an ancestor queries intrinsic widths.
    let ta_contain = effective_extra(&root_style.box_style, PropId::Contain).unwrap_or("");
    let ta_inline_contained = ta_contain.split_ascii_whitespace().any(|w| w == "strict" || w == "size" || w == "inline-size");
    let ta_block_contained = ta_contain.split_ascii_whitespace().any(|w| w == "strict" || w == "size");
    if !ta_inline_contained && has_shrink_to_fit_ancestor(host, c) {
        return None;
    }
    let in_col_flex = old.parent.is_some_and(|p| {
        let pbs = &tree.nodes[p].style.box_style;
        matches!(pbs.display, Display::Flex | Display::InlineFlex)
            && matches!(pbs.flex_direction, FlexDirection::Column | FlexDirection::ColumnReverse)
    });
    if in_col_flex && !ta_block_contained && !is_px_or_auto(&nb.flex_basis) {
        return None;
    }
    let real_style = Some(root_style.clone());
    let bs = &mut root_style.box_style;
    bs.width = LengthOrAuto::Length(LengthPercentage::Px(old.border_box.width));
    bs.height = LengthOrAuto::Length(LengthPercentage::Px(old.border_box.height));
    bs.box_sizing = BoxSizing::BorderBox;
    bs.min_width = LengthOrAuto::Auto;
    bs.max_width = LengthOrAuto::Auto;
    bs.min_height = LengthOrAuto::Auto;
    bs.max_height = LengthOrAuto::Auto;
    bs.margin.top = LengthOrAuto::Length(LengthPercentage::Px(0.0));
    bs.margin.right = LengthOrAuto::Length(LengthPercentage::Px(0.0));
    bs.margin.bottom = LengthOrAuto::Length(LengthPercentage::Px(0.0));
    bs.margin.left = LengthOrAuto::Length(LengthPercentage::Px(0.0));
    bs.position = Position::Static;
    bs.display = if matches!(nb.display, Display::Flex | Display::InlineFlex) {
        Display::Flex
    } else {
        Display::FlowRoot
    };
    let mut wrapper_style = ComputedStyle::default();
    let wb = &mut wrapper_style.box_style;
    wb.display = Display::Block;
    wb.width = LengthOrAuto::Length(LengthPercentage::Px(old.border_box.width));
    wb.margin.left = LengthOrAuto::Length(LengthPercentage::Px(old.border_box.x));
    wb.margin.top = LengthOrAuto::Length(LengthPercentage::Px(old.border_box.y));
    let wrapper = LayoutInputNode::element(u32::MAX, "div", wrapper_style, vec![root]);
    let sub = compute_layout(&wrapper, host.viewport, measurer);
    let &[sub_root] = sub.nodes.first()?.children.as_slice() else { return None };
    let fresh = &sub.nodes[sub_root];
    if fresh.id != Some(id)
        || !close(fresh.border_box.width, old.border_box.width)
        || !close(fresh.border_box.height, old.border_box.height)
    {
        return None;
    }
    let delta = Point::new(old.border_box.x - fresh.border_box.x, old.border_box.y - fresh.border_box.y);
    let sub_nodes = validate_dynamic_sub(&sub, sub_root)?;
    let old_desc = collect_descendants(tree, c);
    *next_pseudo_id = after_pseudo;
    Some(Staged {
        cand: c,
        sub,
        sub_root,
        new_owners: built.owners,
        remap: None,
        old_desc,
        sub_nodes,
        delta,
        real_style,
        shift_plan: None,
        refresh_ancestor_overflow: false,
    })
}

/// Lays out the subtree of candidate `c` on its own and validates it against
/// the old one; at a size change, tries a size container above or a validated
/// normal-flow vertical shift.
fn stage(
    host: &WebHost,
    c: usize,
    measurer: &mut dyn TextMeasurer,
    climbed: bool,
    next_pseudo_id: &mut u32,
) -> Option<Staged> {
    let tree = &host.paint_tree;
    let old = &tree.nodes[c];
    let id = old.id.filter(|id| id.0 < PSEUDO_ID_BASE)?;
    let node = dom_node(id, &host.owners)?;
    let data = host.page.dom.element_data(node)?;
    let new_style = host.styles.elements.get(&node)?;
    if data.is_html("textarea") {
        return stage_textarea(host, c, node, new_style, measurer, next_pseudo_id);
    }
    let parent = old.parent?;
    let pnode = &tree.nodes[parent];
    if tree.canvas_background_node == Some(c) || data.is_html("body") || data.is_html("html")
        || data.is_html("legend") || data.is_html("fieldset")
        || pnode.is_ib_wrapper() || !matches!(pnode.content, PaintContent::Box)
    {
        return None;
    }
    let (ob, nb) = (&old.style.box_style, &new_style.box_style);
    let is_abs = abs_container_ok(tree, c, new_style)
        && ob.position == Position::Absolute
        && ob.width == nb.width
        && ob.min_width == nb.min_width
        && ob.max_width == nb.max_width
        && ob.box_sizing == nb.box_sizing;
    // A flex item whose outer width is independently content-free (definite flex-basis/width
    // with non-auto min-width in a row container, or definite width in a column container)
    // and whose sizing/flex styles did not change can be laid out at its old border width.
    let flex_dir = pnode.style.box_style.flex_direction;
    let flex_width_content_independent = match flex_dir {
        FlexDirection::Row | FlexDirection::RowReverse => {
            let baseline = matches!(nb.align_self, AlignSelf::Baseline)
                || (matches!(nb.align_self, AlignSelf::Auto) && matches!(pnode.style.box_style.align_items, AlignItems::Baseline));
            !baseline
                && (matches!(nb.flex_basis, LengthOrAuto::Length(LengthPercentage::Px(_)))
                    || (matches!(nb.flex_basis, LengthOrAuto::Auto)
                        && matches!(nb.width, LengthOrAuto::Length(LengthPercentage::Px(_)))))
                && (nb.is_scroll_container() || matches!(nb.min_width, LengthOrAuto::Length(LengthPercentage::Px(_))))
                && is_px_or_auto(&nb.min_width)
                && is_px_or_auto(&nb.max_width)
        }
        FlexDirection::Column | FlexDirection::ColumnReverse => {
            matches!(nb.width, LengthOrAuto::Length(LengthPercentage::Px(_)))
                && matches!(nb.height, LengthOrAuto::Length(LengthPercentage::Px(_)))
                && is_px_or_auto(&nb.min_width)
                && is_px_or_auto(&nb.max_width)
                && matches!(nb.flex_basis, LengthOrAuto::Auto)
                && (nb.is_scroll_container() || matches!(nb.min_height, LengthOrAuto::Length(LengthPercentage::Px(_))))
        }
    };
    let flex_same_box = !is_abs
        && pnode.style.box_style.display == Display::Flex
        && flex_width_content_independent
        && !percent_heights(tree, c)
        && !has_sizing_ext(ob)
        && !has_sizing_ext(nb)
        && ob.box_sizing == nb.box_sizing
        && ob.flex_grow == nb.flex_grow
        && ob.flex_shrink == nb.flex_shrink
        && ob.flex_basis == nb.flex_basis
        && ob.align_self == nb.align_self
        && ob.ext.as_deref().and_then(|e| e.extra(PropId::AlignSelf))
            == nb.ext.as_deref().and_then(|e| e.extra(PropId::AlignSelf))
        && ob.order == nb.order
        && ob.width == nb.width
        && ob.min_width == nb.min_width
        && ob.max_width == nb.max_width
        && ob.height == nb.height
        && ob.min_height == nb.min_height
        && ob.max_height == nb.max_height
        && matches!(nb.display, Display::Block | Display::FlowRoot | Display::Flex);
    let flex = if is_abs {
        false
    } else {
        match pnode.style.box_style.display {
            Display::Block | Display::ListItem | Display::FlowRoot => false,
            Display::Flex if (flex_item_ok(&pnode.style, &old.style) && flex_item_ok(&pnode.style, new_style) && !percent_heights(tree, c)) || flex_same_box => true,
            _ => return None,
        }
    };
    // The candidate's place among its siblings stays put only with the same box edges, margins,
    // float/clear participation, and transform (transform alters ancestor scrollable overflow).
    if box_placement_changed(&old.style, new_style)
        || ((flex || is_abs) && !all_px_padding(nb))
        || ob.overflow_x != nb.overflow_x || ob.overflow_y != nb.overflow_y
        || (!is_abs && is_baseline_exposed(tree, c, nb, nb.is_scroll_container()))
        || (!is_abs && has_shrink_to_fit_ancestor(host, c))
        || has_sizing_ext(ob) || has_sizing_ext(nb)
        || old.border_box.width <= 0.0 || old.border_box.height <= 0.0
        || ![&nb.height, &nb.min_height, &nb.max_height].iter().all(|l| is_px_or_auto(l))
    {
        return None;
    }
    preflight(host, c, is_abs)?;
    // A margin that changed inside can collapse through the candidate's edges unless fenced
    // by a positive border or positive pixel padding (percentage/calc padding depends on
    // `cb_width`, which can suffer `f32` reconstruction rounding in `pnode.content_box.width`).
    let fenced_top = nb.border_width.top > 0.0 || matches!(nb.padding.top, LengthPercentage::Px(v) if v > 0.0);
    let fenced_bot = nb.border_width.bottom > 0.0 || matches!(nb.padding.bottom, LengthPercentage::Px(v) if v > 0.0);
    let isolated = nb.is_scroll_container() || matches!(nb.display, Display::FlowRoot | Display::Flex) || flex || is_abs
        || (fenced_top && fenced_bot);
    if !isolated && margin_collapse_changed(host, c) {
        return None;
    }
    if !is_abs && float_overlaps(tree, c) {
        return None;
    }
    let (built, after_pseudo) = build_subtree_input_from(
        node,
        BuildContext {
            dom: &host.page.dom,
            styles: &host.styles,
            pictures: &host.page.pictures,
            shadow: &host.shadow,
            focus: host.input.focus,
            caret: host.input.caret,
            measurer: &mut *measurer,
        },
        *next_pseudo_id,
    );
    let mut root = built.root?;
    let LayoutInputNode::Element { style: root_style, .. } = &mut root else { return None };
    let mut real_style = None;
    let cb_width = if flex || is_abs {
        real_style = Some(root_style.clone());
        let bs = &mut root_style.box_style;
        // Preserve `box_sizing` so authored `content-box` heights keep their border+padding.
        bs.width = if bs.box_sizing == BoxSizing::BorderBox {
            LengthOrAuto::Length(LengthPercentage::Px(old.border_box.width))
        } else {
            LengthOrAuto::Length(LengthPercentage::Px(old.content_box.width))
        };
        bs.min_width = LengthOrAuto::Auto;
        bs.max_width = LengthOrAuto::Auto;
        bs.margin.left = LengthOrAuto::Length(LengthPercentage::Px(0.0));
        bs.margin.right = LengthOrAuto::Length(LengthPercentage::Px(0.0));
        if is_abs {
            bs.margin.top = LengthOrAuto::Length(LengthPercentage::Px(0.0));
            bs.margin.bottom = LengthOrAuto::Length(LengthPercentage::Px(0.0));
            bs.position = Position::Static;
        }
        if bs.display != Display::Flex {
            bs.display = Display::FlowRoot;
        }
        old.border_box.width
    } else {
        pnode.content_box.width
    };
    let px = |l: &LengthOrAuto| if let LengthOrAuto::Length(LengthPercentage::Px(v)) = l { *v } else { 0.0 };
    let mx = if flex || is_abs { 0.0 } else { px(&nb.margin.left) };
    let my = if is_abs { 0.0 } else { px(&nb.margin.top) };
    let mut wrapper_style = pnode.style.anonymous_block();
    let wb = &mut wrapper_style.box_style;
    wb.width = LengthOrAuto::Length(LengthPercentage::Px(cb_width));
    wb.margin.left = LengthOrAuto::Length(LengthPercentage::Px(old.border_box.x - mx));
    wb.margin.top = LengthOrAuto::Length(LengthPercentage::Px(old.border_box.y - my));
    let wrapper = LayoutInputNode::element(u32::MAX, "div", wrapper_style, vec![root]);
    let sub = compute_layout(&wrapper, host.viewport, measurer);
    let &[sub_root] = sub.nodes.first()?.children.as_slice() else { return None };
    let fresh = &sub.nodes[sub_root];
    if fresh.id != Some(id) {
        return None;
    }
    let width_same = fresh.border_box.width == old.border_box.width;
    let height_same = fresh.border_box.height == old.border_box.height;
    let mut shift_plan = None;
    let mut refresh_ancestor_overflow = false;
    if !width_same {
        return if climbed { None } else { stage(host, size_container_above(tree, c)?, measurer, true, next_pseudo_id) };
    }
    if !height_same {
        if is_abs {
            refresh_ancestor_overflow = true;
        } else if let Some(sc) = (!climbed).then(|| size_container_above(tree, c)).flatten() {
            if let Some(climbed_stage) = stage(host, sc, measurer, true, next_pseudo_id) {
                return Some(climbed_stage);
            }
            if !isolated || flex {
                return None;
            }
            shift_plan = Some(validate_vertical_shift(host, c, fresh.border_box.height, measurer)?);
        } else {
            if !isolated || flex {
                return None;
            }
            shift_plan = Some(validate_vertical_shift(host, c, fresh.border_box.height, measurer)?);
        }
    }
    let delta = Point::new(old.border_box.x - fresh.border_box.x, old.border_box.y - fresh.border_box.y);
    // What overflows on an axis the candidate does not clip reaches its ancestors' overflow.
    let (clip_x, clip_y) = nb.clip_axes();
    let (ov, oo) = (shift(fresh.overflow_rect, delta), old.overflow_rect);
    if !clip_x && !(ov.x == oo.x && ov.width == oo.width) {
        return None;
    }
    if !clip_y && height_same && !(ov.y == oo.y && ov.height == oo.height) {
        if is_abs {
            refresh_ancestor_overflow = true;
        } else {
            return None;
        }
    }
    if refresh_ancestor_overflow && !ancestor_overflow_refresh_ok(tree, c) {
        return if climbed { None } else { stage(host, size_container_above(tree, c)?, measurer, true, next_pseudo_id) };
    }
    if let Some(remap) = built.owners.is_empty().then(|| match_topology(tree, &sub, sub_root, c)).flatten() {
        // When `c` is not margin-isolated, any box width/height or line-emptiness change inside `c`
        // can change percentage margin resolution, `collapses_bottom_out`, or `collapse_through`.
        let collapse_stable = isolated
            || remap.iter().all(|&(s, o)| {
                let (sn, on) = (&sub.nodes[s], &tree.nodes[o]);
                sn.content_box.width == on.content_box.width
                    && sn.border_box.width == on.border_box.width
                    && sn.border_box.height == on.border_box.height
                    && sn.content_box.height == on.content_box.height
                    && sn.lines.is_empty() == on.lines.is_empty()
            });
        if collapse_stable {
            return Some(Staged {
                cand: c,
                sub,
                sub_root,
                new_owners: HashMap::new(),
                remap: Some(remap),
                old_desc: Vec::new(),
                sub_nodes: Vec::new(),
                delta,
                real_style,
                shift_plan,
                refresh_ancestor_overflow,
            });
        }
    }
    if !isolated || !ancestor_order_safe(tree, c) {
        return None;
    }
    let sub_nodes = validate_dynamic_sub(&sub, sub_root)?;
    let old_desc = collect_descendants(tree, c);
    *next_pseudo_id = after_pseudo;
    Some(Staged {
        cand: c,
        sub,
        sub_root,
        new_owners: built.owners,
        remap: None,
        old_desc,
        sub_nodes,
        delta,
        real_style,
        shift_plan,
        refresh_ancestor_overflow,
    })
}

/// True when a box under `c` (or `c`) changed any property that affects margin values or
/// margin-collapsing eligibility (`bfc.rs:448-450, 552`): margins, padding, border widths,
/// height/min/max-height, display, overflow, `align-content`, `contain`, or `margin-trim`.
fn margin_collapse_changed(host: &WebHost, c: usize) -> bool {
    let tree = &host.paint_tree;
    fn extra(bs: &BoxStyle, p: PropId) -> Option<&str> {
        bs.ext.as_deref().and_then(|e| e.extra(p))
    }
    let mut stack = vec![c];
    while let Some(i) = stack.pop() {
        let u = &tree.nodes[i];
        let new = u.id.and_then(|id| dom_node(id, &host.owners)).and_then(|n| host.styles.elements.get(&n));
        if let Some(s) = new {
            let (ob, nb) = (&u.style.box_style, &s.box_style);
            if ob.margin != nb.margin
                || ob.padding != nb.padding
                || ob.border_width != nb.border_width
                || ob.height != nb.height
                || ob.min_height != nb.min_height
                || ob.max_height != nb.max_height
                || has_sizing_ext(ob) != has_sizing_ext(nb)
                || ob.display != nb.display
                || ob.overflow_x != nb.overflow_x
                || ob.overflow_y != nb.overflow_y
                || ob.align_content != nb.align_content
                || extra(ob, PropId::AlignContent) != extra(nb, PropId::AlignContent)
                || extra(ob, PropId::Contain) != extra(nb, PropId::Contain)
                || extra(ob, PropId::MarginTrim) != extra(nb, PropId::MarginTrim)
                || makepad_web_layout::style_establishes_bfc(&u.style) != makepad_web_layout::style_establishes_bfc(s)
            {
                return true;
            }
        }
        stack.extend_from_slice(&u.children);
    }
    false
}

/// Pairs the fresh boxes with the old ones one to one, and checks that every
/// index the fresh boxes hold (line owners, inline boxes, atomics, fonts) maps.
fn match_topology(tree: &PaintableTree, sub: &PaintableTree, sub_root: usize, c: usize) -> Option<Vec<(usize, usize)>> {
    let mut remap = Vec::new();
    let mut stack = vec![(sub_root, c)];
    while let Some((s, o)) = stack.pop() {
        let (sn, on) = (&sub.nodes[s], &tree.nodes[o]);
        if sn.id != on.id || sn.children.len() != on.children.len()
            || std::mem::discriminant(&sn.content) != std::mem::discriminant(&on.content)
            || sn.is_ib_wrapper() != on.is_ib_wrapper() || sn.stacking_parent.is_some() || on.stacking_parent.is_some()
            || sn.style.box_style.position != on.style.box_style.position
            || (s != sub_root && matches!(sn.style.box_style.position, Position::Absolute | Position::Fixed | Position::Sticky))
            || sn.style.box_style.float != Float::None || sn.style.box_style.clear != Clear::None
            || has_filter_url_css(&sn.style.box_style)
            || sn.marker.is_some() != on.marker.is_some() || !sn.collapsed_edges.is_empty()
            || sn.inline_parent_id != on.inline_parent_id
        {
            return None;
        }
        remap.push((s, o));
        if remap.len() > MAX_LOCAL_RELAYOUT_NODES {
            return None;
        }
        stack.extend(sn.children.iter().copied().zip(on.children.iter().copied()));
    }
    let map: HashMap<usize, usize> = remap.iter().copied().collect();
    let fonts = sub.font_table.len() as u32;
    let frag_ok = |t: &TextFragment| map.contains_key(&t.owner) && t.font_id < fonts;
    let ok = remap.iter().all(|&(s, _)| {
        let n = &sub.nodes[s];
        n.marker.as_ref().is_none_or(frag_ok) && n.lines.iter().flat_map(|l| &l.items).all(|item| match item {
            LineItem::Text(t) => frag_ok(t),
            LineItem::InlineBox { node, .. } | LineItem::Atomic { node } => map.contains_key(node),
        })
    });
    ok.then_some(remap)
}

/// The index of `font` in `table`, added when it is not there yet.
fn intern(table: &mut Vec<makepad_web_types::FontSpec>, font: &makepad_web_types::FontSpec) -> u32 {
    let at = table.iter().position(|f| f == font).unwrap_or_else(|| {
        table.push(font.clone());
        table.len() - 1
    });
    at as u32
}

fn remap_fragment(t: &TextFragment, map: &HashMap<usize, usize>, fonts: &[u32], d: Point) -> TextFragment {
    TextFragment { owner: map[&t.owner], font_id: fonts[t.font_id as usize], rect: shift(t.rect, d), ..t.clone() }
}

fn remap_line(l: &LineBox, map: &HashMap<usize, usize>, fonts: &[u32], d: Point) -> LineBox {
    LineBox {
        rect: shift(l.rect, d),
        baseline: l.baseline + d.y,
        items: l.items.iter().map(|item| match item {
            LineItem::Text(t) => LineItem::Text(remap_fragment(t, map, fonts, d)),
            LineItem::InlineBox { node, rect } => LineItem::InlineBox { node: map[node], rect: shift(*rect, d) },
            LineItem::Atomic { node } => LineItem::Atomic { node: map[node] },
        }).collect(),
    }
}

fn shift_seg(s: &CollapsedSeg, d: Point) -> CollapsedSeg {
    CollapsedSeg { rect: shift(s.rect, d), ..*s }
}

fn shift_subtree_y(tree: &mut PaintableTree, root: usize, dy: f32) {
    let d = Point::new(0.0, dy);
    let mut stack = vec![root];
    while let Some(i) = stack.pop() {
        let n = &mut tree.nodes[i];
        n.border_box.y += dy;
        n.padding_box.y += dy;
        n.content_box.y += dy;
        n.overflow_rect.y += dy;
        for l in &mut n.lines {
            l.rect.y += dy;
            l.baseline += dy;
            for item in &mut l.items {
                match item {
                    LineItem::Text(t) => t.rect.y += dy,
                    LineItem::InlineBox { rect, .. } => rect.y += dy,
                    LineItem::Atomic { .. } => {}
                }
            }
        }
        if let Some(m) = n.marker.as_mut() {
            m.rect.y += dy;
        }
        if let Some((_, r)) = n.marker_image.as_mut() {
            r.y += dy;
        }
        for s in &mut n.column_rules {
            s.rect.y += dy;
        }
        for r in &mut n.column_boxes {
            r.y += dy;
        }
        for s in &mut n.collapsed_edges {
            *s = shift_seg(s, d);
        }
        stack.extend_from_slice(&n.children);
    }
}

fn rect_union(a: Rect, b: Rect) -> Rect {
    if b.width <= 0.0 && b.height <= 0.0 {
        return a;
    }
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    Rect::new(x0, y0, a.right().max(b.right()) - x0, a.bottom().max(b.bottom()) - y0)
}

/// True when `a` and `b` differ in any property cached by `PaintIndex` (stacking context
/// membership, z-index, flex order, scroll/clip/fixed/sticky/backdrop-filter flags), requiring
/// a full index rebuild rather than a bounds-only refresh.
fn index_props_differ(a: &ComputedStyle, b: &ComputedStyle, is_inline: bool, parent_is_flex_or_grid: bool) -> bool {
    let (ab, bb) = (&a.box_style, &b.box_style);
    let fixed_bg = |bs: &BoxStyle| {
        bs.has_background_image()
            && bs.ext.as_deref().and_then(|e| e.extra(PropId::BackgroundAttachment)).is_some_and(|v| v.contains("fixed"))
    };
    let is_fg = |d: Display| matches!(d, Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid);
    makepad_web_css::forms_stacking_context(a, is_inline, parent_is_flex_or_grid)
        != makepad_web_css::forms_stacking_context(b, is_inline, parent_is_flex_or_grid)
        || is_fg(ab.display) != is_fg(bb.display)
        || ab.z_index != bb.z_index
        || ab.order != bb.order
        || ab.position != bb.position
        || ab.mix_blend_mode != bb.mix_blend_mode
        || ab.isolation != bb.isolation
        || (ab.opacity < 1.0) != (bb.opacity < 1.0)
        || ab.transform_style_preserve_3d() != bb.transform_style_preserve_3d()
        || ab.has_perspective() != bb.has_perspective()
        || ab.backface_hidden != bb.backface_hidden
        || ab.will_change(true) != bb.will_change(true)
        || transform_changed(ab, bb)
        || ab.is_scroll_container() != bb.is_scroll_container()
        || ab.clip_axes() != bb.clip_axes()
        || ab.filter.is_empty() != bb.filter.is_empty()
        || ab.backdrop_filter.is_empty() != bb.backdrop_filter.is_empty()
        || ab.ext.as_deref().and_then(|e| e.backdrop_filter_css.as_deref())
            != bb.ext.as_deref().and_then(|e| e.backdrop_filter_css.as_deref())
        || ab.ext.as_deref().and_then(|e| e.filter_css.as_deref())
            != bb.ext.as_deref().and_then(|e| e.filter_css.as_deref())
        || ab.clip_path != bb.clip_path
        || ab.ext.as_deref().and_then(|e| e.extra(PropId::ClipPath))
            != bb.ext.as_deref().and_then(|e| e.extra(PropId::ClipPath))
        || ab.ext.as_deref().and_then(|e| e.extra(PropId::Clip))
            != bb.ext.as_deref().and_then(|e| e.extra(PropId::Clip))
        || ab.ext.as_deref().and_then(|e| e.extra(PropId::Contain))
            != bb.ext.as_deref().and_then(|e| e.extra(PropId::Contain))
        || ab.mask() != bb.mask()
        || fixed_bg(ab) != fixed_bg(bb)
        || ab.ext.as_deref().and_then(|e| e.extra(PropId::ContentVisibility))
            != bb.ext.as_deref().and_then(|e| e.extra(PropId::ContentVisibility))
}

fn refresh_overflow_up(tree: &mut PaintableTree, mut cur: usize) {
    while let Some(p) = tree.nodes[cur].parent {
        let mut ov = tree.nodes[p].padding_box;
        for l in &tree.nodes[p].lines {
            ov = rect_union(ov, l.rect);
        }
        let kids = tree.nodes[p].children.clone();
        for ch in kids {
            if tree.is_viewport_fixed(ch) {
                continue;
            }
            let cn = &tree.nodes[ch];
            let (ch_clip_x, ch_clip_y) = cn.style.box_style.clip_axes();
            let mut c_rect = rect_union(cn.border_box, cn.overflow_rect);
            if ch_clip_x {
                c_rect.x = cn.border_box.x;
                c_rect.width = cn.border_box.width;
            }
            if ch_clip_y {
                c_rect.y = cn.border_box.y;
                c_rect.height = cn.border_box.height;
            }
            ov = rect_union(ov, c_rect);
        }
        tree.nodes[p].overflow_rect = ov;
        let (p_clip_x, p_clip_y) = tree.nodes[p].style.box_style.clip_axes();
        if p_clip_x && p_clip_y {
            break;
        }
        cur = p;
    }
    if let Some(root) = tree.nodes.first() {
        let extent = rect_union(root.border_box, root.overflow_rect);
        tree.content_size.width = extent.right().max(0.0);
        tree.content_size.height = extent.bottom().max(0.0);
    }
}

fn blank_dead_node() -> PaintNode {
    PaintNode::blank()
}

/// Splices every staged subtree into `tree` (supporting both 1-to-1 and dynamic child splices,
/// plus normal-flow vertical sibling shifts). Returns
/// `(exact_bounds_preserved, invalidate_index, added_dead, clamped_scrollers)`.
fn commit(
    tree: &mut PaintableTree,
    owners: &mut HashMap<LayoutNodeId, NodeId>,
    staged: Vec<Staged>,
) -> (bool, bool, usize, Vec<LayoutNodeId>) {
    let initial_len = tree.nodes.len();
    let mut exact = true;
    let mut invalidate_index = false;
    let mut added_dead = 0usize;

    // Phase 1: capture all non-zero scroll offsets across the ENTIRE batch (so moving a scroller
    // between two spliced containers preserves its scroll position) and remove all old descendant
    // index/owner entries BEFORE inserting new entries.
    let mut all_scrolls: HashMap<LayoutNodeId, Point> = HashMap::new();
    for s in &staged {
        if let Some(id) = tree.nodes[s.cand].id {
            if tree.nodes[s.cand].scroll_offset != Point::ZERO {
                all_scrolls.insert(id, tree.nodes[s.cand].scroll_offset);
            }
        }
        if let Some(remap) = &s.remap {
            for &(_, oi) in remap {
                let n = &tree.nodes[oi];
                for l in &n.lines {
                    for item in &l.items {
                        if let LineItem::Text(t) = item {
                            if let Some(tid) = t.node.filter(|id| id.0 >= PSEUDO_ID_BASE) {
                                owners.remove(&tid);
                            }
                        }
                    }
                }
                if let Some(id) = n.id {
                    if n.scroll_offset != Point::ZERO {
                        all_scrolls.insert(id, n.scroll_offset);
                    }
                }
            }
        } else {
            for l in &tree.nodes[s.cand].lines {
                for item in &l.items {
                    if let LineItem::Text(t) = item {
                        if let Some(tid) = t.node.filter(|id| id.0 >= PSEUDO_ID_BASE) {
                            owners.remove(&tid);
                        }
                    }
                }
            }
            for &oi in &s.old_desc {
                let n = &tree.nodes[oi];
                for l in &n.lines {
                    for item in &l.items {
                        if let LineItem::Text(t) = item {
                            if let Some(tid) = t.node.filter(|id| id.0 >= PSEUDO_ID_BASE) {
                                owners.remove(&tid);
                            }
                        }
                    }
                }
                if let Some(id) = n.id {
                    if n.scroll_offset != Point::ZERO {
                        all_scrolls.insert(id, n.scroll_offset);
                    }
                    tree.remove_index_if(id, oi);
                    if id.0 >= PSEUDO_ID_BASE {
                        owners.remove(&id);
                    }
                }
            }
        }
    }

    // Phase 2: write each staged subtree into `tree`, updating `index`, `owners`, and vertical shifts.
    for s in staged {
        let fonts: Vec<u32> = s.sub.font_table.iter().map(|f| intern(&mut tree.font_table, f)).collect();
        if let Some(remap) = s.remap {
            let map: HashMap<usize, usize> = remap.iter().copied().collect();
            for &(si, oi) in &remap {
                let parent_is_fg = tree.nodes[oi].parent.is_some_and(|p| matches!(
                    tree.nodes[p].style.box_style.display,
                    Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
                ));
                let (sn, on) = (&s.sub.nodes[si], &mut tree.nodes[oi]);
                let border_box = shift(sn.border_box, s.delta);
                exact &= border_box == on.border_box;
                let effective_new = if oi == s.cand {
                    s.real_style.as_ref().unwrap_or(&sn.style)
                } else {
                    &sn.style
                };
                if !invalidate_index
                    && index_props_differ(&on.style, effective_new, sn.content == PaintContent::Inline, parent_is_fg)
                {
                    invalidate_index = true;
                }
                on.style = sn.style.clone();
                on.border_box = border_box;
                on.padding_box = shift(sn.padding_box, s.delta);
                on.content_box = shift(sn.content_box, s.delta);
                on.overflow_rect = shift(sn.overflow_rect, s.delta);
                on.lines = sn.lines.iter().map(|l| remap_line(l, &map, &fonts, s.delta)).collect();
                on.marker = sn.marker.as_ref().map(|m| remap_fragment(m, &map, &fonts, s.delta));
                on.marker_image = sn.marker_image.map(|(p, r)| (p, shift(r, s.delta)));
                on.column_rules = sn.column_rules.iter().map(|seg| shift_seg(seg, s.delta)).collect();
                on.column_boxes = sn.column_boxes.iter().map(|r| shift(*r, s.delta)).collect();
                on.intrinsic_size = sn.intrinsic_size;
                on.grid_tracks = sn.grid_tracks.clone();
                on.grid_all_tracks = sn.grid_all_tracks.clone();
                on.grid_explicit_range = sn.grid_explicit_range.clone();
                on.content = sn.content.clone();
                on.inline_parent_id = sn.inline_parent_id;
            }
        } else {
            exact = false;
            let cand_parent = tree.nodes[s.cand].parent;
            let cand_tree_order = tree.nodes[s.cand].tree_order;
            // Allocate recycled slots in strictly ascending order (`cand < free_slots[0] < ... < new`)
            // while traversing `s.sub_nodes` in preorder so `parent_idx < child_idx` holds globally.
            let mut free_slots = s.old_desc;
            free_slots.sort_unstable();
            let mut free_iter = free_slots.into_iter();
            let mut map: HashMap<usize, usize> = HashMap::with_capacity(s.sub_nodes.len());
            map.insert(s.sub_root, s.cand);
            for &si in &s.sub_nodes {
                if si == s.sub_root {
                    continue;
                }
                let oi = if let Some(slot) = free_iter.next() {
                    slot
                } else {
                    let idx = tree.nodes.len();
                    tree.nodes.push(blank_dead_node());
                    idx
                };
                map.insert(si, oi);
            }
            // Neutralize any unused old slots so they hold no stale references.
            for dead in free_iter {
                added_dead += 1;
                tree.nodes[dead] = blank_dead_node();
            }
            let mut indexed_ids: HashSet<LayoutNodeId> = HashSet::new();
            let mut used_owner_ids: HashSet<LayoutNodeId> = HashSet::new();
            for &si in &s.sub_nodes {
                let oi = map[&si];
                let sn = &s.sub.nodes[si];
                let mut node = sn.clone();
                node.parent = if si == s.sub_root { cand_parent } else { sn.parent.and_then(|p| map.get(&p).copied()) };
                node.children = sn.children.iter().map(|c| map[c]).collect();
                node.tree_order = cand_tree_order;
                node.border_box = shift(sn.border_box, s.delta);
                node.padding_box = shift(sn.padding_box, s.delta);
                node.content_box = shift(sn.content_box, s.delta);
                node.overflow_rect = shift(sn.overflow_rect, s.delta);
                node.lines = sn.lines.iter().map(|l| remap_line(l, &map, &fonts, s.delta)).collect();
                for l in &node.lines {
                    for item in &l.items {
                        if let LineItem::Text(t) = item {
                            if let Some(tid) = t.node.filter(|id| id.0 >= PSEUDO_ID_BASE) {
                                used_owner_ids.insert(tid);
                            }
                        }
                    }
                }
                node.marker = sn.marker.as_ref().map(|m| remap_fragment(m, &map, &fonts, s.delta));
                node.marker_image = sn.marker_image.map(|(p, r)| (p, shift(r, s.delta)));
                node.column_rules = sn.column_rules.iter().map(|seg| shift_seg(seg, s.delta)).collect();
                node.column_boxes = sn.column_boxes.iter().map(|r| shift(*r, s.delta)).collect();
                node.scroll_offset = Point::ZERO;
                if let Some(id) = node.id {
                    if id.0 >= PSEUDO_ID_BASE {
                        used_owner_ids.insert(id);
                    }
                    if indexed_ids.insert(id) {
                        tree.set_index(id, oi);
                    }
                }
                tree.nodes[oi] = node;
            }
            for (id, owner) in s.new_owners {
                if used_owner_ids.contains(&id) {
                    owners.insert(id, owner);
                }
            }
            // Dynamic child topology changed `children` vectors; invalidate PaintIndex so BVH & flags stay exact.
            invalidate_index = true;
        }
        if let Some(real) = s.real_style {
            tree.nodes[s.cand].style = Arc::new(real);
        }
        if let Some(plan) = s.shift_plan {
            exact = false;
            invalidate_index = true;
            for step in &plan.steps {
                let siblings: Vec<usize> = tree.nodes[step.parent].children[step.child_pos + 1..].to_vec();
                for sib in siblings {
                    shift_subtree_y(tree, sib, plan.dy);
                }
                if !step.fixed_height {
                    let pn = &mut tree.nodes[step.parent];
                    pn.border_box.height += plan.dy;
                    pn.padding_box.height += plan.dy;
                    pn.content_box.height += plan.dy;
                }
            }
            refresh_overflow_up(tree, s.cand);
        } else if s.refresh_ancestor_overflow {
            exact = false;
            invalidate_index = true;
            refresh_overflow_up(tree, s.cand);
        }
    }
    // Phase 3: restore saved scroll offsets once every destination entry exists in `tree`,
    // tracking any scrollers whose offsets were clamped so callers queue `scroll` events.
    let mut clamped_scrollers = Vec::new();
    for (id, offset) in all_scrolls {
        if let Some(clamped) = tree.set_scroll_offset(id, offset) {
            if clamped != offset {
                clamped_scrollers.push(id);
            }
        }
    }
    if tree.nodes.len() != initial_len {
        invalidate_index = true;
    }
    (exact, invalidate_index, added_dead, clamped_scrollers)
}

#[cfg(test)]
#[path = "relayout_local_tests.rs"]
mod tests;
