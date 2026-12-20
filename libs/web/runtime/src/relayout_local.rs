//! Attribute and class changes without the whole-document restyle and layout.
//!
//! [`try_fast_attr_restyle`] takes the elements whose attributes, classes or
//! inline styles changed (the DOM's dirty set, or past its bound the elements
//! with a snapshot), keeps the changes a selector reads, widens them to the
//! siblings and `:has()` anchors they reach ([`AttrInvalidator`]) and restyles
//! only those subtrees. Paint-only results patch the laid-out tree in place; the others
//! stash their elements for the next layout, which [`WebHost::layout_stashed_roots`]
//! tries first.
//!
//! [`WebHost::layout_stashed_roots`] lays out the nearest block around each stashed
//! element or the row that determines its flex size, and splices the result
//! into the laid-out tree when its border box keeps its size (else it retries once
//! at the nearest enclosing scroll container, whose size its content cannot
//! change); a picture box whose `px` size its picture cannot change lays out alone.
//! It validates every candidate before it changes anything, and rejects
//! anything whose layout depends on more than the subtree and its width: floats,
//! out-of-flow and sticky descendants, counters, generated content, form
//! controls, frames, query containers, collapsing margins that changed, and
//! decorations or percentages from above. An absolutely positioned box takes a way of its own
//! ([`overlay`]).
//!
//! Fixed-size local updates lay out the affected subtrees. A height change can
//! also shift following siblings, and out-of-flow validation can visit boxes
//! elsewhere in the document. Unproven placement falls back to full layout.
#![forbid(unsafe_code)]

use crate::js_host::WebHost;
pub(crate) use crate::shadow_js::{flat_ancestors, flat_parent_element, flat_tree_parent};
use crate::style_inval::{snapshot_changes, AttrInvalidator, SnapshotChanges};
use crate::style_patch::blocks_decoration_propagation;
use crate::tree_build::{build_subtree_input_from, dom_node, is_replaced, layout_id, BuildContext, PSEUDO_ID_BASE};
use makepad_web_css::{
    AlignContent, AlignItems, AlignSelf, BoxSizing, BoxStyle, Clear, ComputedStyle, Content, Display, FlexDirection,
    Float, JustifySelf, LengthOrAuto, LengthPercentage, ListStyleType, Overflow, Position, PropId, TransformOp,
    VerticalAlign, WritingMode,
};
use makepad_web_dom::{Dom, Namespace, NodeId, MAX_DIRTY_ATTR_NODES};
use makepad_web_layout::{
    compute_local_layout, LayoutInputNode, LayoutNodeId, LayoutWork, LineBox, LineItem, LocalPlacement,
    PaintContent, PaintNode, PaintableTree, TextFragment,
};
use makepad_web_types::{Point, Rect, TextMeasurer};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[path = "relayout_overlay.rs"]
pub(crate) mod overlay;

/// Cap on orphaned dead slots left in `paint_tree.nodes` before forcing a full layout compaction.
const MAX_DEAD_PAINT_NODES: usize = 512;

/// Cumulative work for the top-level document, including abandoned local layout attempts.
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderWorkStats {
    /// Fragments produced by all layouts, including copies. See
    /// [`crate::PageSession::layout_work`] for actual formatting work.
    pub boxes_laid_out: usize,
    pub display_lists_rebuilt: usize,
}

/// What layout reads of a changed element beyond its computed style.
enum LayoutInput {
    Unread,
    /// What the box of this element shows (a source, a value).
    Box(NodeId),
    /// An inline SVG has one replaced box for the whole picture.
    Svg(NodeId),
    /// Spans, list numbering, foreign content: what boxes there are, or where.
    Tree,
}

fn layout_input(dom: &Dom, node: NodeId, attr_touched_layout: bool) -> LayoutInput {
    let Some(e) = dom.element_data(node) else { return LayoutInput::Unread };
    if e.ns == Namespace::Svg {
        let svg = crate::svg_geometry::outer_svg(dom, node).unwrap_or(node);
        if dom.is_element(svg, Namespace::Svg, "svg")
            && dom.parent(svg).and_then(|p| dom.element_data(p)).is_some_and(|p| p.ns == Namespace::Html)
        {
            return LayoutInput::Svg(svg);
        }
    }
    if e.ns != Namespace::Html { return LayoutInput::Tree; }
    if !attr_touched_layout { return LayoutInput::Unread; }
    match e.tag.as_str() {
        _ if is_replaced(e) => LayoutInput::Box(node),
        "option" | "optgroup" => dom.ancestors(node).find(|&a| dom.is_element(a, Namespace::Html, "select"))
            .map_or(LayoutInput::Tree, LayoutInput::Box),
        "td" | "th" | "col" | "colgroup" | "ol" | "object" | "picture" | "source"
            | "details" | "summary" | "dialog" | "frame" | "frameset" | "template" => LayoutInput::Tree,
        _ => LayoutInput::Unread,
    }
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
    // A recovered overflow can list all pending snapshots, including
    // those queued by earlier reconciliations before this style flush.
    let pending = &mut host.dirty.attr_nodes;
    if nodes.starts_with(pending) {
        *pending = nodes;
    } else if nodes.len() > MAX_DIRTY_ATTR_NODES {
        crate::session::push_unique(pending, nodes);
    } else {
        pending.extend(nodes);
    }
    host.dirty.attr_layout_input.extend(layout_input.iter().copied());
    host.dirty.attr_nodes.len() <= MAX_DIRTY_ATTR_NODES || host.page.dom.element_snapshot_count() > 0
}

/// Keep each DOM origin until selector reach has been computed. A slot
/// and its assigned child can have different sets of selector ancestors.
pub(crate) fn queue_tree_parents(host: &mut WebHost, parents: Vec<NodeId>) {
    let pending = &mut host.dirty.tree_parents;
    if pending.is_empty() {
        *pending = parents;
    } else {
        crate::style_inval::push_unique(pending, parents);
    }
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
    let Some(changes) = snapshot_changes(host, nodes, &layout_input) else {
        host.dirty.style = true;
        return;
    };
    if !tree_parents.is_empty() && (!host.animations.removed.is_empty() || !host.base_styles.elements.is_empty())
        && !host.animations.end_detached(&host.page.dom, host.page.doc, &mut host.base_styles, &mut host.styles, host.clock.anim_now())
    {
        host.dirty.style = true;
        return;
    }
    if !restyle_changes(host, changes, tree_parents) {
        host.dirty.style = true;
    }
}

fn restyle_changes(host: &mut WebHost, mut changes: SnapshotChanges, tree_parents: Vec<NodeId>) -> bool {
    let dom = &host.page.dom;
    let attrs = changes.mutated.len();
    let inv = host.paint_cache.attr_invalidator.get_or_insert_with(|| AttrInvalidator::build(&host.page.sheets, &host.shadow));
    changes.add_structural(dom, inv, &tree_parents);
    if !host.has_rendered_once { return false; }
    let Some(mut roots) = inv.expand_reach(dom, host.page.doc, &changes.mutated) else { return false };
    let mut boxes = Vec::new();
    let mut pictures = Vec::new();
    for n in changes.nodes() {
        match layout_input(dom, n, changes.layout_input.contains(&n)) {
            LayoutInput::Unread => {}
            LayoutInput::Box(b) => boxes.push((b, changes.control_state.contains(&n))),
            LayoutInput::Svg(svg) => {
                if host.frame_view.is_some() { return false; }
                // Refresh the source and document definitions through the
                // ordinary restyle. Only the root supplies intrinsic dimensions.
                pictures.push(svg);
                if n == svg && changes.layout_input.contains(&n) { boxes.push((n, false)); }
            }
            LayoutInput::Tree => return false,
        }
    }
    if !pictures.is_empty() {
        roots.extend(pictures.iter().copied());
        roots = crate::hover_fast::minimal_roots(dom, roots);
    }
    // A class or attribute can also change the box tree (display, generated content, SVG).
    if !roots.is_empty() {
        let found: HashSet<NodeId> = roots.iter().copied().collect();
        let holding: HashSet<NodeId> = tree_parents.iter()
            .filter_map(|&p| std::iter::once(p).chain(flat_ancestors(dom, p)).find(|n| found.contains(n))).collect();
        let (edited, changed): (Vec<NodeId>, Vec<NodeId>) = roots.iter().copied().partition(|n| holding.contains(n));
        // A relational selector can extend several edits to a common
        // ancestor and its siblings. Recheck that ancestor and its children,
        // but descend only where the edits or a changed style require it.
        let child_list = match edited.as_slice() {
            [p] if !std::iter::once(&host.engine).chain(host.shadow.shadow_engines.values()).any(|e| e.has_style_queries())
                && changes.mutated.iter().enumerate().all(|(i, &(n, _))| {
                    if n == *p { return i >= attrs; }
                    let mut child = n;
                    while let Some(parent) = dom.parent(child) {
                        if parent == *p { return dom.dirty_bits(child) != 0; }
                        child = parent;
                    }
                    false
                })
                && !inv.structural_descendants.crosses(dom, *p) => Some(crate::style_restyle::ChildListChange {
                    parent: *p, edits: &tree_parents, only_structure: attrs == 0 && tree_parents == [*p],
                }),
            _ => None,
        };
        let applied = (changed.is_empty() || crate::hover_fast::apply_incremental_restyle(host, &changed))
            && (edited.is_empty() || crate::style_restyle::recompute_structural_subtrees(host, &edited, child_list));
        if !applied { return false; }
        let mut dirty = clear_dirty_branches(&mut host.page.dom, roots);
        // A structural edit must retain the parent of changed text even if a
        // second replacement removes that text id before layout. A paint-only
        // patch already invalidated exactly the fragments it couldn't reuse.
        if !edited.is_empty() || host.dirty.layout || !host.dirty.local_layout_roots.is_empty() {
            dirty.retain(|&n| host.page.dom.element_data(n).is_some());
            host.page.note_layout_changes(dirty.into_iter());
        }
    }
    // A hidden SVG skipped by the cascade can still supply filters,
    // masks and clip paths to boxes outside that subtree.
    pictures.retain(|n| !host.styles.elements.contains_key(n) && host.page.dom.composed_root(*n) == host.page.doc);
    if !pictures.is_empty() {
        pictures.sort_unstable();
        pictures.dedup();
        crate::svg_embed::sync_inline_svgs_incremental(host, &pictures);
    }
    if !boxes.is_empty() {
        // Form patches can touch other host state. Gather the remaining
        // boxes, then build the pending roots' membership only once.
        let roots: Vec<_> = boxes.into_iter().filter_map(|(node, state_alone)| {
            host.paint_tree.index_of(layout_id(node))?;
            (!(state_alone && crate::form_build::patch_control(host, node))).then_some(node)
        }).collect();
        if !roots.is_empty() { crate::style_inval::push_unique(&mut host.dirty.local_layout_roots, roots); }
    }
    true
}

/// Clears the dirty bits of `roots` and of every marked node under them, bottom up so a future
/// descendant edit propagates through every cleared ancestor. Returns those nodes.
pub(crate) fn clear_dirty_branches(dom: &mut Dom, roots: Vec<NodeId>) -> Vec<NodeId> {
    let mut dirty = roots;
    let mut i = 0;
    while i < dirty.len() {
        let n = dirty[i];
        if dom.has_dirty_descendants(n) {
            dirty.extend(dom.children(n).chain(dom.shadow_root(n)).filter(|&c| dom.dirty_bits(c) != 0));
        }
        i += 1;
    }
    for &n in dirty.iter().rev() { dom.clear_dirty_bits(n); }
    dirty
}

impl WebHost {
    pub(crate) fn record_layout_work(&self, work: LayoutWork) {
        if self.frame_view.is_none() {
            let mut total = self.page.layout_work.get();
            total += work;
            self.page.layout_work.set(total);
        }
    }

    /// An independent child of a pending block may stay in place. Apply a
    /// fade to its actual box before either layout path takes it. A cache
    /// entry excludes positioned descendants and their stacking links.
    pub(crate) fn sample_retained_opacity(&mut self, node: NodeId, restacked: &mut Vec<usize>) -> bool {
        let &[root] = self.dirty.local_layout_roots.as_slice() else { return false };
        let Some(reuse) = &self.page.layout_reuse else { return false };
        let id = layout_id(node);
        if reuse.dirty.contains(&id) || !reuse.cache.contains(id) || self.page.dom.parent(node) != Some(root) { return false; }
        let Some(i) = self.paint_tree.index_of(id) else { return false };
        let n = &self.paint_tree.nodes[i];
        let Some(parent) = n.parent.map(|p| &self.paint_tree.nodes[p]) else { return false };
        let Some(style) = self.styles.elements.get_arc(&node) else { return false };
        if parent.id != Some(layout_id(root)) || parent.style.is_out_of_flow()
            || !matches!(parent.style.box_style.display, Display::Block | Display::FlowRoot)
            || !matches!(n.style.box_style.display, Display::Flex | Display::Grid | Display::FlowRoot)
            || !crate::style_patch::same_except_opacity(&n.style, style)
        { return false; }
        if n.style == *style { return true; }
        if n.style.box_style.opacity_stacks() != style.box_style.opacity_stacks() { restacked.push(i); }
        if let Some(scene) = self.paint_cache.scene.as_mut() { scene.changed(id); }
        self.paint_tree.nodes[i].style = Arc::clone(style);
        true
    }

    fn invalidate_splice(&mut self, parent: usize, tail: usize, moved: &[usize]) {
        let index = self.paint_cache.take_index();
        let scene = self.paint_cache.scene.take();
        self.paint_cache.invalidate_layout();
        if let Some(mut index) = index {
            if index.refresh_tail(&self.paint_tree, parent, tail, moved) {
                self.paint_cache.restore_index(index);
                self.paint_cache.scene = scene.and_then(|base| base.splice(parent, tail, moved));
            }
        }
    }

    /// One child-list edit. Match the retained ends by identity, not style or
    /// text. The layout cache certifies which formatting roots are independent
    /// and holds the exact positions of all their descendants.
    pub(crate) fn splice_block_children(&mut self, measurer: &mut dyn TextMeasurer) -> Option<()> {
        let &[node] = self.dirty.local_layout_roots.as_slice() else { return None };
        let dom = &self.page.dom;
        let tree = &self.paint_tree;
        let reuse = self.page.layout_reuse.as_ref()?;
        let id = layout_id(node);
        let index = tree.index_of(id)?;
        let list = &tree.nodes[index];
        let element = dom.element_data(node)?;
        if !matches!(list.style.box_style.display, Display::Block | Display::FlowRoot)
            || list.children.is_empty() || tree.viewport != self.viewport || element.ns != Namespace::Html
            || element.shadow_root.is_some() || element.is_html("slot") || element.is_html("details") || is_replaced(element)
            || self.styles.has_named_counters_or_quotes || self.styles.before.contains_key(&node) || self.styles.after.contains_key(&node)
            || self.styles.elements.get(&node) != Some(&list.style)
            || self.dirty.layout_approx_full || tree.canvas_background_node == Some(index)
        { return None; }
        let old = &list.children;
        let now: Vec<_> = dom.children(node).collect();
        let reorder = now.len() == old.len();
        if now.is_empty() { return None; }
        let matches = |(&c, &k): (&NodeId, &usize)| tree.nodes[k].id == Some(layout_id(c));
        let start = now.iter().zip(old.iter()).take_while(|&pair| matches(pair)).count();
        let common = old.len().min(now.len());
        if reorder && start == old.len() || !reorder && !now.iter().rev().zip(old.iter().rev()).take(common - start).all(matches)
            || !reuse.cache.contains(tree.nodes[*old.first()?].id?)
        { return None; }
        // Moving several nodes through a fragment invalidates the style
        // of every descendant, including the shadow tree. Check each whole
        // affected row once, never a dirty box outside this list.
        let mut check = HashSet::new();
        for &changed in &reuse.dirty {
            if changed == id { continue; }
            let row = if let Some(k) = tree.index_of(changed) {
                let i = std::iter::once(k).chain(ancestors(tree, k)).find(|&r| tree.nodes[r].parent == Some(index))?;
                tree.nodes[i].id?
            } else {
                // A sibling selector can reveal a previously boxless
                // descendant of an otherwise unchanged row.
                let n = dom_node(changed, &self.owners)?;
                let Some(row) = std::iter::once(n).chain(flat_ancestors(dom, n)).find(|&r| dom.parent(r) == Some(node))
                    else { continue };
                if tree.index_of(layout_id(row)).is_none() { continue; }
                layout_id(row)
            };
            if !reorder { return None; }
            check.insert(row);
        }
        let removed = start..start + old.len() - common;
        let order = if reorder {
            Some(now.iter().map(|&n| tree.index_of(layout_id(n))).collect::<Option<Vec<_>>>()?)
        } else { None };
        let changed: Vec<_> = if check.is_empty() { Vec::new() } else {
            now.iter().copied().filter(|&n| check.contains(&layout_id(n))).collect()
        };
        let incoming = if reorder { &changed[..] } else { &now[start..start + now.len() - common] };
        if !incoming.iter().all(|&n| dom.element_data(n).is_some_and(|e| e.ns == Namespace::Html
            && !e.is_html("slot")) && (reorder || tree.index_of(layout_id(n)).is_none()))
        { return None; }
        for &i in &old[removed.clone()] {
            let child = dom_node(tree.nodes[i].id?, &self.owners)?;
            if dom.composed_root(child) == self.page.doc { return None; }
        }
        let added = if incoming.is_empty() { None } else {
            let rows = crate::tree_build::build_sibling_inputs(incoming, subtree_context(self, measurer))?;
            let mut style = list.style.anonymous_block();
            // The input rows already inherited from the list. The anonymous
            // wrapper supplies the document's root font for the cache key.
            let root = &tree.root()?.style.inherited;
            let inherited = Arc::make_mut(&mut style.inherited);
            inherited.font_size = root.font_size;
            inherited.root_font_size = root.root_font_size;
            style.box_style.width = LengthOrAuto::px(list.content_box.width);
            let wrapper = LayoutInputNode::element(u32::MAX, "div", style, rows);
            let (sub, cache, mut work) = makepad_web_layout::compute_layout_reusing(
                &wrapper, self.viewport, measurer, None, makepad_web_layout::Reuse::Blocks, None);
            work.in_flow_laid_out = work.in_flow_laid_out.saturating_sub(work.full_passes);
            self.record_layout_work(work);
            self.page.local_layout_boxes.set(self.page.local_layout_boxes.get() + sub.nodes.len());
            if !sub.root()?.children.iter().map(|&i| sub.nodes[i].id).eq(incoming.iter().map(|&n| Some(layout_id(n)))) { return None; }
            Some((sub, cache))
        };
        let prior_len = self.paint_tree.nodes.len();
        // A tail refresh only updates descendants of the edited list.
        // Only following blocks move. The flex growth check requires
        // every other item to keep its size and position.
        let rebuild_index = reorder || std::iter::once(index).chain(ancestors(tree, index)).any(|k| {
            tree.nodes[k].parent.is_some_and(|p| matches!(tree.nodes[p].style.box_style.display, Display::Block | Display::FlowRoot)
                && tree.nodes[p].children.iter().rev().find(|&&c| !tree.nodes[c].style.is_out_of_flow()) != Some(&k))
        });
        let following = old[removed.end..].to_vec();
        let reuse = self.page.layout_reuse.as_mut()?;
        let retained_subtrees = if let Some(order) = order {
            reuse.cache.reorder_blocks(&mut self.paint_tree, index, order, added)?
        } else {
            reuse.cache.splice_blocks(&mut self.paint_tree, index, removed, added)?
        };
        reuse.dirty.clear();
        self.record_layout_work(LayoutWork { retained_subtrees, ..Default::default() });
        for i in std::iter::once(index).chain(ancestors(&self.paint_tree, index)) {
            let Some(node) = self.paint_tree.nodes[i].id.and_then(|id| dom_node(id, &self.owners)) else { continue };
            if let Some(container) = self.styles.containers.get_mut(&node) {
                *container = crate::tree_build::ContainerBox::of(&self.paint_tree, node);
            }
        }
        let pruned = std::mem::take(&mut self.dirty.detached_owners);
        if !pruned.is_empty() { self.owners.retain(|_, owner| !pruned.contains(owner)); }
        let vp = self.paint_tree.viewport_scroll;
        if self.paint_tree.set_viewport_scroll(vp) != vp { self.queue_scroll_events(None, true); }
        if rebuild_index {
            self.paint_cache.invalidate_layout();
        } else {
            self.invalidate_splice(index, prior_len.min(self.paint_tree.nodes.len()), &following);
        }
        self.dirty.paint = true;
        Some(())
    }

    /// Only a size read can leave this work pending. A later geometry
    /// read must still see the layout after the edit.
    pub(crate) fn box_size_read(&self, node: NodeId, measurer: &mut dyn TextMeasurer, query: SizeQuery) -> Option<BoxSizeRead> {
        let tree = &self.paint_tree;
        let dom = &self.page.dom;
        let i = tree.index_of(layout_id(node))?;
        let target = &tree.nodes[i];
        if target.content != PaintContent::Box || target.fragment_count > 1
            || self.styles.has_named_counters_or_quotes || dom.subtree_root(node) != self.page.doc
            // A change in scrollable overflow can restyle in-flow siblings
            // through a scroll-state query even without a visible gutter.
            || !self.page.scroll_state.snapping.watch.containers.is_empty()
        {
            return None;
        }
        let row = size_in_row(self, node, i, measurer, query);
        if query == SizeQuery::Scroll {
            // A fresh subtree contains the scrollable overflow of its own
            // scrollers. Earlier rows and positioned layers only prove the
            // outer dimensions of a retained box.
            return row.filter(|r| matches!(r, BoxSizeRead::Measured(tree)
                if tree.find(layout_id(node)).is_some_and(|n| n.style.box_style.is_scroll_container())));
        }
        if row.is_some() { return row; }
        // An absolutely positioned subtree contributes no intrinsic size to
        // the block around it. A themed scrollbar can still change its size.
        if target.style.box_style.display != Display::Block
            || !matches!(target.style.box_style.position, Position::Relative | Position::Absolute)
            || dom.shadow_root(node).is_some()
        { return None; }
        for k in std::iter::once(i).chain(ancestors(tree, i)) {
            if conditional_gutter(&tree.nodes[k]) { return None; }
            let bs = &tree.nodes[k].style.box_style;
            if matches!(bs.overflow_x, Overflow::Hidden | Overflow::Clip)
                && matches!(bs.overflow_y, Overflow::Hidden | Overflow::Clip)
                && tree.clips_within_border_box(k)
            { break; }
        }
        self.dirty.local_layout_roots.iter().all(|&root| {
            // Require both the old paint ancestry and the current DOM to
            // place the same absolute box inside the measured block.
            let mut independent = false;
            for child in std::iter::once(root).chain(dom.ancestors(root)) {
                if child == node { return independent; }
                if independent { continue; }
                let Some(style) = self.styles.elements.get(&child) else { continue };
                if style.box_style.position != Position::Absolute { continue; }
                let Some(k) = tree.index_of(layout_id(child)) else { continue };
                let old = &tree.nodes[k];
                independent = old.style.box_style.position == Position::Absolute
                    && old.style.box_style.display == style.box_style.display
                    && ancestors(tree, k).take_while(|&a| !conditional_gutter(&tree.nodes[a])).any(|a| a == i);
            }
            false
        }).then_some(BoxSizeRead::Current)
    }

    /// Lays out the subtrees an incremental restyle stashed, in place. Returns
    /// `Some(spliced_dom_roots)` (the DOM nodes of the actually spliced boxes,
    /// including any climbed scroll container) on success, or `None` when only a
    /// full layout is exact.
    pub(crate) fn layout_stashed_roots(&mut self, measurer: &mut dyn TextMeasurer) -> Option<Vec<NodeId>> {
        let roots = std::mem::take(&mut self.dirty.local_layout_roots);
        let pruned = std::mem::take(&mut self.dirty.detached_owners);
        if let [node] = roots.as_slice() {
            if pruned.is_empty() && move_absolute_leaf(self, *node).is_some() {
                return Some(roots);
            }
        }
        if !pruned.is_empty() { self.owners.retain(|_, owner| !pruned.contains(owner)); }
        let (mut staged, mut overlays) = stage_subtrees(self, &roots, measurer)?;
        overlays.retain_mut(|o| {
            let Some(s) = o.take_matching(self) else { return true };
            staged.push(s);
            false
        });
        let spliced: Vec<usize> = staged.iter().map(|s| s.cand).collect();
        if staged.iter().any(|s| matches!(&s.ancestors, AncestorUpdate::Shift(p) if !p.exact_grid)) {
            self.dirty.vertical_shift_edits = self.dirty.vertical_shift_edits.saturating_add(1);
        }
        // Matched subtrees leave every other fragment's slot and local
        // origin intact. No entry containing a rewritten box may be used
        // until its placement, offsets and font trace have been recorded again.
        if let Some(reuse) = &mut self.page.layout_reuse {
            let stable = staged.iter().all(|s| {
                let (Splice::Matched(pairs), AncestorUpdate::None) = (&s.splice, &s.ancestors) else { return false };
                reuse.dirty.extend(pairs.iter().filter_map(|&(_, i)| self.paint_tree.nodes[i].id));
                true
            });
            if !stable { self.page.forget_layout(); }
        }
        let (mut invalidate_index, added_dead, clamped) = commit(&mut self.paint_tree, &mut self.owners, &mut self.pseudo_boxes, staged);
        self.dirty.dead_paint_nodes += added_dead;
        for id in clamped { self.queue_scroll_events(Some(id), true); }
        invalidate_index |= !overlays.is_empty();
        let placed: Vec<NodeId> = overlays.iter().map(|o| o.node).collect();
        let replacement = match (spliced.as_slice(), overlays.as_slice()) {
            ([], [o]) => o.replaced_tail(&self.paint_tree),
            _ => None,
        };
        for o in overlays {
            if overlay::place(self, o).is_none() {
                // The tree is no start for the full layout that has to follow.
                self.page.forget_layout();
                return None;
            }
        }
        let vp = self.paint_tree.viewport_scroll;
        if self.paint_tree.set_viewport_scroll(vp) != vp { self.queue_scroll_events(None, true); }
        if let Some((parent, tail)) = replacement {
            self.invalidate_splice(parent, tail, &[]);
        } else if invalidate_index {
            self.paint_cache.invalidate_layout();
        } else {
            self.paint_cache.refresh_index_subtrees(&self.paint_tree, &spliced);
        }
        self.dirty.paint = true;
        Some(spliced.into_iter().filter_map(|i| self.paint_tree.nodes[i].id)
            .filter_map(|id| dom_node(id, &self.owners)).chain(placed).collect())
    }
}

/// Moving one empty, absolutely positioned box with a definite width and a free right
/// edge leaves its containing block unchanged while the projected box fits inside it.
/// Recompute x from the containing block on every move so fractional positions never drift.
fn move_absolute_leaf(host: &mut WebHost, node: NodeId) -> Option<()> {
    let tree = &mut host.paint_tree;
    let i = tree.index_of(layout_id(node))?;
    let n = &tree.nodes[i];
    let parent = &tree.nodes[n.parent?];
    let style = host.styles.elements.get_arc(&node)?;
    let bs = &style.box_style;
    let (LengthOrAuto::Length(LengthPercentage::Px(old)), LengthOrAuto::Length(LengthPercentage::Px(left))) =
        (&n.style.box_style.pos.inset.left, &bs.pos.inset.left) else { return None };
    let area = parent.padding_box;
    if bs.position != Position::Absolute || old == left || !bs.pos.inset.right.is_auto()
        || !matches!(bs.width, LengthOrAuto::Length(LengthPercentage::Percent(_) | LengthPercentage::Px(_)))
        || bs.margin.left != LengthOrAuto::px(0.) || has_sizing_ext(bs)
        || bs.motion_path().is_some() || crate::anchor_used::names_anchor(style) || crate::anchor_used::reads_anchors(style)
        || bs.ext.as_deref().is_some_and(|e| e.extra(PropId::PositionVisibility).is_some())
        || bs.display != Display::Block || parent.style.box_style.display != Display::Block
        || parent.style.box_style.position == Position::Static || area != parent.border_box
        || parent.style.inherited.writing_mode() != WritingMode::HorizontalTb
        || style.inherited.writing_mode() != WritingMode::HorizontalTb
        || n.border_box.x != area.x + old || n.border_box != n.padding_box
        || n.border_box != n.content_box || n.border_box != n.overflow_rect
        || n.fragment_count > 1 || n.stacking_parent().is_some() || n.inline_parent_id.is_some()
        || n.content != PaintContent::Box || !n.children.is_empty() || !n.lines.is_empty()
        || host.page.dom.first_child(node).is_some() || host.page.dom.shadow_root(node).is_some()
        || host.styles.before.contains_key(&node) || host.styles.after.contains_key(&node)
        || crate::style_patch::in_multicol(tree, i)
    {
        return None;
    }
    let mut moved = (*n.style).clone();
    moved.box_style.pos_mut().inset.left = bs.pos.inset.left.clone();
    if moved != **style { return None; }
    let inside = |tree: &PaintableTree| {
        let m = tree.node_transform(i);
        (!bs.has_transform() || m.is_some()) && crate::transform_patch::contains(area, tree.coverage_under(i, m))
    };
    if !inside(tree) { return None; }
    let previous = n.border_box;
    let place = |n: &mut PaintNode, r| {
        n.border_box = r;
        n.padding_box = r;
        n.content_box = r;
        n.overflow_rect = r;
    };
    place(&mut tree.nodes[i], Rect { x: area.x + left, ..previous });
    if !inside(tree) {
        place(&mut tree.nodes[i], previous);
        return None;
    }
    tree.nodes[i].style = Arc::clone(style);
    host.paint_cache.refresh_index_position(tree, i);
    host.dirty.paint = true;
    Some(())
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

/// The generated boxes and text of a subtree laid out alone.
struct Generated {
    owners: HashMap<LayoutNodeId, NodeId>,
    pseudo_boxes: crate::pseudo_element_js::PseudoBoxes,
}

/// Keep paired slots when the box topology matches. Otherwise recycle the old
/// descendants and install the new subtree in preorder, including its generated boxes.
enum Splice {
    Matched(Vec<(usize, usize)>),
    Replace { old_desc: Vec<usize>, sub_nodes: Vec<usize>, generated: Generated },
}

impl Splice {
    fn replace(tree: &PaintableTree, cand: usize, sub: &PaintableTree, root: usize, generated: Generated) -> Option<Self> {
        let sub_nodes = validate_dynamic_sub(sub, root, false)?;
        Some(Self::Replace { old_desc: collect_descendants(tree, cand), sub_nodes, generated })
    }
}

/// Work outside the spliced subtree, validated before committing any boxes.
enum AncestorUpdate {
    None,
    Overflow,
    Shift(VerticalShiftPlan),
}

struct Staged {
    cand: usize,
    sub: PaintableTree,
    sub_root: usize,
    splice: Splice,
    /// The candidate's real style, where the layout ran with a substitute.
    real_style: Option<Arc<ComputedStyle>>,
    ancestors: AncestorUpdate,
}

/// Prepare every replacement against the same tree. A failure leaves all boxes and
/// generated IDs available for a full layout.
fn stage_subtrees(host: &mut WebHost, layout_roots: &[NodeId], measurer: &mut dyn TextMeasurer) -> Option<(Vec<Staged>, Vec<overlay::Overlay>)> {
    if host.paint_tree.nodes.is_empty() || layout_roots.is_empty() {
        return None;
    }
    let mut next_pseudo_id = host.dirty.next_pseudo_id.max(PSEUDO_ID_BASE);
    // What is in a box laid out alone is laid out with it.
    let alone: HashSet<NodeId> = layout_roots.iter().copied().filter(|&n| overlay::changes_place(host, n)).collect();
    let in_one = |host: &WebHost, n: NodeId, set: &HashSet<NodeId>| !set.is_empty() && flat_ancestors(&host.page.dom, n).any(|a| set.contains(&a));
    let mut overlays: Vec<overlay::Overlay> = Vec::new();
    for &n in layout_roots {
        if alone.contains(&n) && !in_one(host, n, &alone) && overlays.iter().all(|o| o.node != n) {
            overlays.push(overlay::stage(host, n, measurer, &mut next_pseudo_id)?);
        }
    }
    let mut cands: Vec<usize> = Vec::new();
    let mut pictures: Vec<Staged> = Vec::new();
    for &n in layout_roots {
        if alone.contains(&n) || in_one(host, n, &alone) { continue; }
        let i = host.paint_tree.index_of(layout_id(n))?;
        if let Some(s) = stage_fixed_picture(host, i, measurer) {
            pictures.push(s);
            continue;
        }
        let c = container_around(host, i)?;
        if crate::style_patch::in_multicol(&host.paint_tree, i) {
            return None;
        }
        cands.push(c);
    }
    let min_cands = minimal(&host.paint_tree, cands);
    if !out_of_flow_stays(host, &min_cands, &overlays) { return None; }
    let mut staged: Vec<Staged> = Vec::new();
    let mut dead_delta: usize = overlays.iter().map(|o| overlay::dead_slots(&host.paint_tree, o)).sum();
    let mut enclosing = false;
    for c in min_cands {
        // Reserve room for both generated pseudos and their text, a marker
        // and control content, even when a splice covers a large subtree.
        if (u32::MAX - next_pseudo_id) as usize <= host.page.dom.node_count().saturating_mul(8) {
            return None;
        }
        let Some(s) = stage(host, c, measurer, false, &mut next_pseudo_id) else {
            // The box out of flow around it holds whatever it moves.
            let node = overlay::overlay_around(host, c)?;
            if overlays.iter().all(|o| o.node != node) {
                let o = overlay::stage(host, node, measurer, &mut next_pseudo_id)?;
                dead_delta += overlay::dead_slots(&host.paint_tree, &o);
                overlays.push(o);
                enclosing = true;
            }
            continue;
        };
        if let Splice::Replace { old_desc, sub_nodes, .. } = &s.splice {
            dead_delta += old_desc.len().saturating_sub(sub_nodes.len().saturating_sub(1));
        }
        staged.push(s);
    }
    if host.dirty.dead_paint_nodes + dead_delta > MAX_DEAD_PAINT_NODES { return None; }
    staged.extend(pictures);
    if !overlays.is_empty() {
        let tree = &host.paint_tree;
        let held: HashSet<usize> = overlays.iter().filter_map(|o| o.old).collect();
        staged.retain(|s| !std::iter::once(s.cand).chain(ancestors(tree, s.cand)).any(|i| held.contains(&i)));
        // A positioned block may already include the overlay in its own splice.
        // Do not install either box twice or place one into a recycled slot.
        let containers: HashSet<_> = staged.iter().map(|s| s.cand).collect();
        if overlays.iter().any(|o| std::iter::once(o.holder).chain(ancestors(tree, o.holder)).any(|i| containers.contains(&i))) {
            return None;
        }
        if enclosing {
            // One of them can be inside another.
            let nodes: HashSet<NodeId> = overlays.iter().map(|o| o.node).collect();
            overlays.retain(|o| !in_one(host, o.node, &nodes));
            let cands: Vec<usize> = staged.iter().map(|s| s.cand).collect();
            if !out_of_flow_stays(host, &cands, &overlays) { return None; }
        }
    }
    // A climb can reach a box that already contains another candidate (or match
    // another climbed candidate, or hold a picture box); keep only the minimal enclosing
    // spliced roots.
    let mut keep: HashSet<usize> = minimal(&host.paint_tree, staged.iter().map(|s| s.cand).collect()).into_iter().collect();
    staged.retain(|s| keep.remove(&s.cand));
    // A batch combining a vertical shift or ancestor-overflow refresh with any other staged root
    // falls back cleanly to full layout so pre-shift coordinates can never overwrite shifted boxes.
    if staged.len() + overlays.len() > 1 && staged.iter().any(|s| !matches!(s.ancestors, AncestorUpdate::None)) {
        return None;
    }
    if moves_anchored_box(&host.paint_tree, &staged) {
        return None;
    }
    // A second change can move the anchor or change which box has its name.
    if layout_roots.len() > 1 && overlays.iter().any(|o|
        host.styles.elements.get(&o.node).is_some_and(crate::anchor_used::reads_anchors))
    { return None; }
    host.dirty.next_pseudo_id = next_pseudo_id;
    Some((staged, overlays))
}

/// A splice owns every positioned box parented to a containing block inside
/// it, including boxes the new layout removes. Reject boxes that escape the
/// splice but depend on its DOM or a stacking context it holds.
fn out_of_flow_stays(host: &WebHost, cands: &[usize], overlays: &[overlay::Overlay]) -> bool {
    let tree = &host.paint_tree;
    if tree.out_of_flow_nodes.is_empty() || cands.is_empty() && overlays.is_empty() { return true; }
    let held: HashSet<usize> = overlays.iter().filter_map(|o| o.old).collect();
    let cand_set: HashSet<usize> = cands.iter().copied().collect();
    let cand_doms: HashSet<NodeId> = cands.iter()
        .filter_map(|&c| tree.nodes[c].id)
        .filter_map(|id| dom_node(id, &host.owners))
        .chain(overlays.iter().map(|o| o.node))
        .collect();
    tree.out_of_flow_nodes.iter().all(|&oof_idx| {
        let Some(oof) = tree.nodes.get(oof_idx) else { return true };
        let Some(id) = oof.id else { return true };
        let within = |i| std::iter::once(i).chain(ancestors(tree, i)).any(|p| held.contains(&p) || cand_set.contains(&p));
        if within(oof_idx) { return true; }
        if oof.stacking_parent().is_some_and(within) { return false; }
        let Some(dn) = dom_node(id, &host.owners) else { return false };
        host.page.dom.composed_root(dn) == host.page.doc
            && host.styles.elements.get(&dn).is_some_and(|s| s.box_style.display != Display::None)
            && !std::iter::once(dn).chain(flat_ancestors(&host.page.dom, dn)).any(|a| cand_doms.contains(&a))
    })
}

/// True when the splices could move a box that anchors place: one of their boxes is such a box,
/// has an anchor name or scope, or is the default anchor of a box elsewhere, or boxes around
/// them move too. Cost: O(out-of-flow boxes), and O(spliced boxes) when anchors place one.
fn moves_anchored_box(tree: &PaintableTree, staged: &[Staged]) -> bool {
    use crate::anchor_used::{names_anchor, reads_anchors};
    if staged.iter().any(|s| s.real_style.as_deref().is_some_and(reads_anchors)
        || s.sub.out_of_flow_nodes.iter().any(|&i| reads_anchors(&s.sub.nodes[i].style)))
    {
        return true;
    }
    let placed: HashSet<usize> = tree.out_of_flow_nodes.iter().copied()
        .filter(|&i| tree.nodes.get(i).is_some_and(|n| reads_anchors(&n.style))).collect();
    if placed.is_empty() { return false; }
    let anchors: HashSet<LayoutNodeId> = placed.iter().filter_map(|&i| Some(tree.nodes[i].anchor_scroll()?.anchor)).collect();
    let is_anchor = |n: &PaintNode| names_anchor(&n.style) || n.id.is_some_and(|id| anchors.contains(&id));
    staged.iter().any(|s| !matches!(s.ancestors, AncestorUpdate::None)
        || s.sub.nodes.iter().any(is_anchor)
        || std::iter::once(s.cand).chain(collect_descendants(tree, s.cand)).any(|i| placed.contains(&i) || is_anchor(&tree.nodes[i])))
}

/// A change in scrollable overflow may reserve or release space. Root
/// overflow can also propagate from the body.
fn conditional_gutter(n: &PaintNode) -> bool {
    let bs = &n.style.box_style;
    let (x, y) = (bs.overflow_x, bs.overflow_y);
    if n.parent.is_some() && x != Overflow::Auto && y != Overflow::Auto { return false; }
    if bs.scrollbar_thickness(&n.style.inherited) == 0. { return false; }
    let (fixed_x, fixed_y) = bs.fixed_scrollbars(&n.style.inherited, x, y);
    n.parent.is_none() || (x == Overflow::Auto && !fixed_x) || (y == Overflow::Auto && !fixed_y)
}

fn ancestors(tree: &PaintableTree, i: usize) -> impl Iterator<Item = usize> + '_ {
    std::iter::successors(tree.nodes[i].parent, |&p| tree.nodes[p].parent)
}

pub(crate) enum BoxSizeRead {
    Current,
    Measured(Box<PaintableTree>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SizeQuery {
    Outer,
    ClientWidth,
    Scroll,
}

/// A conditional horizontal track can change only the viewport height.
/// A block with a local height breaks the chain of percentage heights.
/// Flex items can instead take their height from the line, so follow that
/// dependency through the outermost flex container. Orthogonal text can
/// use the viewport height even when the containing block is indefinite.
fn row_uses_viewport_height(tree: &PaintableTree, changed: usize, read: usize) -> bool {
    let mut basis = false;
    let mut local = false;
    let mut scope = read;
    for a in ancestors(tree, changed) {
        let n = &tree.nodes[a];
        let bs = &n.style.box_style;
        if !matches!(bs.display, Display::Block | Display::FlowRoot | Display::Flex)
            || has_sizing_ext(bs)
        { return true; }
        if n.style.is_out_of_flow() {
            // The viewport can size a positioned outer block, but its height
            // cannot pass through an ordinary block with its own local basis.
            if !local || basis || n.parent != Some(0) || bs.display != Display::Block
                || tree.nodes[0].style.box_style.ext.as_ref().is_some_and(|e| e.quirks_root)
            { return true; }
            break;
        }
        if bs.display == Display::Flex {
            basis = true;
            scope = a;
        }
        if local_height_constraints(bs) && !n.parent.is_some_and(|p| lays_out_items(tree.nodes[p].style.box_style.display)) {
            basis = false;
            local = n.id.is_some() && bs.display != Display::Flex;
        }
    }
    if basis { return true; }
    let mut stack = vec![scope];
    while let Some(k) = stack.pop() {
        let n = &tree.nodes[k];
        if n.style.is_out_of_flow() {
            if n.style.box_style.ext.as_ref().is_some_and(|e| e.extra(PropId::WrapFlow).is_some()) { return true; }
            continue;
        }
        if n.style.inherited.writing_mode().is_vertical() { return true; }
        stack.extend_from_slice(&n.children);
    }
    false
}

/// Independent formatting contexts stacked in an ordinary block. A row can
/// change the block's auto height, but that height is indefinite when sizing
/// the row itself or an earlier sibling. Require the same rows in both trees.
fn size_in_row(host: &WebHost, node: NodeId, i: usize, measurer: &mut dyn TextMeasurer, query: SizeQuery) -> Option<BoxSizeRead> {
    let tree = &host.paint_tree;
    let dom = &host.page.dom;
    let roots = &host.dirty.local_layout_roots;
    let changed = container_around(host, tree.index_of(layout_id(*roots.first()?))?)?;
    let old = &tree.nodes[changed];
    let parent = old.parent?;
    let block = &tree.nodes[parent];
    let bs = &block.style.box_style;
    if !matches!(old.style.box_style.display, Display::Flex | Display::FlowRoot)
        || !matches!(bs.display, Display::Block | Display::FlowRoot)
        || !matches!(bs.position, Position::Static | Position::Relative)
        || !local_height_constraints(bs) || has_sizing_ext(bs)
        || !block.lines.is_empty() || block.is_ib_wrapper() || is_fieldset_or_legend_node(host, parent)
        || !matches!(tree.nodes[block.parent?].style.box_style.display, Display::Block | Display::FlowRoot)
        || tree.floats_in_bfc(tree.bfc_root_of(parent)).len() != 0
    { return None; }
    // An ordinary block above the edited row can change height without
    // changing its client width. Require a content-independent width all
    // the way up and check both the old paint ancestry and the current DOM.
    let enclosing = query == SizeQuery::ClientWidth && ancestors(tree, changed).any(|a| a == i);
    if enclosing {
        let target = &tree.nodes[i];
        let b = &target.style.box_style;
        if b.display != Display::Block || !matches!(b.position, Position::Static | Position::Relative)
            || !b.width.is_auto() || b.is_scroll_container() || target.is_ib_wrapper()
            || !matches!(tree.nodes[target.parent?].style.box_style.display, Display::Block | Display::FlowRoot)
            || dom.is_element(node, Namespace::Html, "body") || is_fieldset_or_legend_node(host, i)
        { return None; }
    }
    let mut read = if enclosing { changed } else { i };
    while tree.nodes[read].parent != Some(parent) {
        if tree.nodes[read].style.is_out_of_flow() { return None; }
        read = tree.nodes[read].parent?;
    }
    if read != changed && !block.children.iter().take_while(|&&k| k != changed).any(|&k| k == read) {
        return None;
    }
    let p = dom_node(block.id?, &host.owners)?;
    let row_node = |row: usize| {
        let item = &tree.nodes[row];
        let n = dom_node(item.id?, &host.owners)?;
        if !matches!(item.style.box_style.display, Display::Flex | Display::FlowRoot)
            || item.style.is_out_of_flow() || item.style.box_style.float != Float::None
            || dom.parent(n) != Some(p) || flat_parent_element(dom, n) != Some(p)
            || box_placement_changed(&item.style, host.styles.elements.get(&n)?)
        { return None; }
        Some(n)
    };
    let inside = |child, row| child == row || flat_ancestors(dom, child).any(|a| a == row);
    let row = row_node(changed)?;
    if enclosing {
        if !inside(row, node) { return None; }
    } else if !inside(node, if read == changed { row } else { row_node(read)? }) { return None; }
    for &edit in roots {
        let k = tree.index_of(layout_id(edit))?;
        if !inside(edit, row) || k != changed && !ancestors(tree, k).any(|a| a == changed) { return None; }
    }
    if crate::layout_worklet::active(host) || crate::style_patch::in_multicol(tree, parent)
        || ancestors(tree, changed).any(|a| {
            let n = &tree.nodes[a];
            let gutter = if a == 0 {
                let (x, y) = tree.conditional_viewport_scrollbars();
                y || x && row_uses_viewport_height(tree, changed, read)
            } else { conditional_gutter(n) };
            gutter || n.style.box_style.is_query_container()
                || crate::anchor_used::reads_anchors(&n.style) || n.style.box_style.float != Float::None
        })
    { return None; }
    if enclosing || read != changed {
        return (!has_shrink_to_fit_ancestor(host, changed) && !has_ancestor_line_clamp(host, changed))
            .then_some(BoxSizeRead::Current);
    }
    // Keep ordinary block runs and column lists on the in-place path.
    // Those reads should leave the next edit with current row positions.
    if old.style.box_style.display != Display::Flex || !old.style.box_style.flex_direction.is_row() {
        return None;
    }
    // A height change can require moving distant siblings and recomputing
    // absolute positions. No previously positioned box is installed or
    // retired here. The wrapper still rejects new boxes escaping the row.
    let pseudo = host.dirty.next_pseudo_id.max(PSEUDO_ID_BASE);
    if (u32::MAX - pseudo) as usize <= dom.node_count().saturating_mul(8)
        || !local_height_constraints(&host.styles.elements.get(&row)?.box_style)
    { return None; }
    let measured = measure_subtree(host, changed, measurer, false, pseudo)?;
    let sub = measured.sub;
    let target_slot = sub.index_of(layout_id(node))?;
    let target = &sub.nodes[target_slot];
    if !measured.isolated || sub.nodes[measured.sub_root].border_box.width != old.border_box.width
        || target.content != PaintContent::Box || target.fragment_count > 1
        || std::iter::once(target_slot).chain(ancestors(&sub, target_slot)).any(|k| sub.nodes[k].style.is_out_of_flow())
        || sub.nodes.iter().any(|n| n.style.box_style.is_query_container() || n.content == PaintContent::Frame
            || n.style.inherited.writing_mode().is_vertical()
            || crate::anchor_used::reads_anchors(&n.style))
    { return None; }
    Some(BoxSizeRead::Measured(Box::new(sub)))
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
/// of an element at or above `i`, widened to include dependent flex siblings.
fn container_around(host: &WebHost, i: usize) -> Option<usize> {
    let tree = &host.paint_tree;
    if is_textarea_box(host, i) {
        return Some(i);
    }
    // The rows of a list box are built with it, and its size follows them.
    let list = std::iter::once(i).chain(ancestors(tree, i)).find(|&k| tree.nodes[k].style.box_style.ext.as_ref().is_some_and(|e| e.select_listbox));
    let i = match list { Some(list) => tree.nodes[list].parent?, None => i };
    let container = |&k: &usize| {
        let n = &tree.nodes[k];
        matches!(n.content, PaintContent::Box) && n.id.is_some_and(|id| id.0 < PSEUDO_ID_BASE)
            && matches!(n.style.box_style.display, Display::Block | Display::ListItem | Display::FlowRoot | Display::Flex)
    };
    let c = std::iter::once(i).chain(ancestors(tree, i)).find(container)?;
    // A changed margin, padding or width can move siblings. Include the
    // parent formatting context instead of positioning the box at its old origin.
    let old = &tree.nodes[c];
    let c = if old.id.and_then(|id| dom_node(id, &host.owners)).and_then(|n| host.styles.elements.get(&n))
        .is_some_and(|new| box_placement_changed(&old.style, new) || !same_width_constraints(&old.style.box_style, &new.box_style))
        && !old.style.is_out_of_flow()
    {
        old.parent.filter(container)?
    } else {
        c
    };
    // Include the formatting context that decides the width, even when
    // several nested items export the edited text's intrinsic size. An
    // inline-block or max-content box may itself get a new width, so it
    // needs its containing block as well.
    let intrinsic = has_shrink_to_fit_ancestor(host, c);
    let mut candidate = c;
    let mut child = c;
    for parent in ancestors(tree, c) {
        let item = &tree.nodes[child].style;
        let b = &item.box_style;
        let bs = &tree.nodes[parent].style.box_style;
        if item.is_out_of_flow() || b.float != Float::None
            || !matches!(b.display, Display::Block | Display::FlowRoot | Display::Flex | Display::InlineBlock | Display::InlineFlex)
        {
            break;
        }
        let sizes_items = bs.display == Display::Flex && !flex_size_independent(bs, b)
            && !(child != candidate && bs.flex_direction.is_row() && fixed_growing_item(&tree.nodes[child]));
        let shrink = b.width.is_intrinsic() || b.limits.min_width.is_intrinsic() || b.limits.max_width.is_intrinsic()
            || b.width.is_auto() && matches!(b.display, Display::InlineBlock | Display::InlineFlex);
        if (sizes_items || shrink) && container(&parent) {
            candidate = parent;
        }
        if !intrinsic { break; }
        child = parent;
    }
    Some(candidate)
}

fn subtree_context<'a>(host: &'a WebHost, measurer: &'a mut dyn TextMeasurer) -> BuildContext<'a> {
    crate::paint_worklet::enter(host);
    BuildContext {
        dom: &host.page.dom, styles: &host.styles, url: host.active_doc_url(), pictures: &host.page.pictures,
        shadow: &host.shadow, selected: &host.attrs.option_selected, focus: host.input.focus, caret: host.input.caret, measurer,
    }
}

fn subtree_input(host: &WebHost, node: NodeId, next_pseudo: u32, measurer: &mut dyn TextMeasurer) -> (crate::tree_build::BuiltTree, u32) {
    build_subtree_input_from(node, subtree_context(host, measurer), next_pseudo)
}

fn layout_in_wrapper(host: &WebHost, style: ComputedStyle, root: LayoutInputNode, placement: LocalPlacement<'_>,
    measurer: &mut dyn TextMeasurer) -> Option<(PaintableTree, usize)> {
    let wrapper = LayoutInputNode::element(u32::MAX, "div", style, vec![root]);
    let (sub, mut work) = compute_local_layout(&wrapper, host.paint_tree.viewport, measurer, placement);
    work.in_flow_laid_out = work.in_flow_laid_out.saturating_sub(work.full_passes);
    host.record_layout_work(work);
    host.page.local_layout_boxes.set(host.page.local_layout_boxes.get() + sub.nodes.len());
    let &[root] = &sub.nodes.first()?.children[..] else { return None };
    Some((sub, root))
}

/// The picture box at `i` (`<img>`, `<svg>`, ...) laid out alone, in place, when its used size
/// is definite (CSS 2 §10.3.2, §10.6.2) and only its picture changed: what
/// it shows then moves and sizes nothing around it. A flex or grid item is left to its
/// container, whose sizing reads the picture's natural size. Its `overflow` may also turn
/// between `visible` and `clip` (an `<img>` clips once it has a source): neither makes it a
/// scroll container, so only its own overflow area can change, which must stay the same.
fn stage_fixed_picture(host: &WebHost, i: usize, measurer: &mut dyn TextMeasurer) -> Option<Staged> {
    let tree = &host.paint_tree;
    let old = &tree.nodes[i];
    let is_picture = |c: &PaintContent| matches!(c, PaintContent::Replaced | PaintContent::Image(_) | PaintContent::Svg(_)
        | PaintContent::Canvas(_) | PaintContent::Video(_));
    if !is_picture(&old.content) || !old.children.is_empty() || old.inline_parent_id.is_some() { return None; }
    let id = old.id.filter(|id| id.0 < PSEUDO_ID_BASE)?;
    let node = dom_node(id, &host.owners)?;
    let style = host.styles.elements.get(&node)?;
    let parent = &tree.nodes[old.parent?];
    let (bs, pbs) = (&style.box_style, &parent.style.box_style);
    if !matches!(bs.position, Position::Static | Position::Relative) || !matches!(parent.content, PaintContent::Box)
        || matches!(pbs.display, Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid)
    {
        return None;
    }
    // A percentage is definite when its containing block gets both sizes
    // without measuring the picture. Absolute boxes resolve percentages
    // against their containing block's padding box, even for an auto height.
    let definite = |l: &LengthOrAuto| l.resolve_opt(None).is_some();
    let relative_size = !definite(&bs.width) || !definite(&bs.height);
    if relative_size {
        let fixed_parent = if parent.style.is_out_of_flow() {
            matches!(pbs.width, LengthOrAuto::Length(_)) && matches!(pbs.height, LengthOrAuto::Length(_))
        } else {
            definite(&pbs.width) && definite(&pbs.height)
                && parent.parent.is_some_and(|p| !lays_out_items(tree.nodes[p].style.box_style.display))
        };
        if !fixed_parent || !matches!(pbs.display, Display::Block | Display::FlowRoot | Display::InlineBlock)
            || has_sizing_ext(pbs) || conditional_gutter(parent)
            || !matches!(bs.width, LengthOrAuto::Length(_)) || !matches!(bs.height, LengthOrAuto::Length(_))
            || [&pbs.limits.min_width, &pbs.limits.max_width, &pbs.limits.min_height, &pbs.limits.max_height]
                .into_iter().any(LengthOrAuto::is_intrinsic)
        { return None; }
    }
    let no_scroller = |o: Overflow| matches!(o, Overflow::Visible | Overflow::Clip);
    let same_layout = *old.style == *style || ([old.style.box_style.overflow_x, old.style.box_style.overflow_y,
        bs.overflow_x, bs.overflow_y].into_iter().all(no_scroller) && {
        let mut reclipped = (*old.style).clone();
        (reclipped.box_style.overflow_x, reclipped.box_style.overflow_y) = (bs.overflow_x, bs.overflow_y);
        // Revealing a replaced leaf does not reflow it. A clamp or an
        // anchor can have hidden its whole subtree during placement.
        if old.style.inherited.visibility != style.inherited.visibility {
            if [old.style.inherited.visibility, style.inherited.visibility].contains(&makepad_web_css::Visibility::Collapse)
                || has_ancestor_line_clamp(host, i) || crate::style_patch::in_multicol(tree, i)
                || ancestors(tree, i).any(|p| {
                    let s = &tree.nodes[p].style;
                    crate::anchor_used::reads_anchors(s) || s.box_style.ext.as_deref()
                        .is_some_and(|e| e.extra(PropId::PositionVisibility).is_some())
                })
            { return None; }
            Arc::make_mut(&mut reclipped.inherited).visibility = style.inherited.visibility;
        }
        reclipped == *style
    });
    if !same_layout { return None; }
    let (built, _) = subtree_input(host, node, host.dirty.next_pseudo_id.max(PSEUDO_ID_BASE), measurer);
    if !built.owners.is_empty() {
        return None;
    }
    let mut wrapper_style = parent.style.anonymous_block();
    wrapper_style.box_style.width = LengthOrAuto::px(parent.content_box.width);
    if relative_size { wrapper_style.box_style.height = LengthOrAuto::px(parent.content_box.height); }
    let (sub, sub_root) = layout_in_wrapper(host, wrapper_style, built.root?, LocalPlacement::InPlace(old), measurer)?;
    let fresh = &sub.nodes[sub_root];
    let own_overflow = |n: &PaintNode| {
        let o = n.overflow_rect;
        Rect::new(o.x - n.border_box.x, o.y - n.border_box.y, o.width, o.height)
    };
    if fresh.id != Some(id) || !is_picture(&fresh.content) || !fresh.children.is_empty() || fresh.inline_parent_id.is_some()
        || (fresh.border_box.width, fresh.border_box.height) != (old.border_box.width, old.border_box.height)
        || own_overflow(fresh) != own_overflow(old)
    {
        return None;
    }
    Some(Staged { cand: i, sub, sub_root, splice: Splice::Matched(vec![(sub_root, i)]),
        real_style: None, ancestors: AncestorUpdate::None })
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

fn local_height_constraints(bs: &BoxStyle) -> bool {
    [&bs.height, &bs.limits.min_height, &bs.limits.max_height].into_iter().all(is_px_or_auto)
}

fn all_px_padding(bs: &BoxStyle) -> bool {
    [&bs.padding.top, &bs.padding.right, &bs.padding.bottom, &bs.padding.left]
        .iter()
        .all(|p| matches!(p, LengthPercentage::Px(_)))
}

/// False when a box around `c` uses 3D perspective or preserve-3d, or `order` moves one of its
/// flex or grid items.
fn ancestor_order_safe(tree: &PaintableTree, c: usize) -> bool {
    for a in ancestors(tree, c) {
        let an = &tree.nodes[a];
        let abs = &an.style.box_style;
        if abs.has_perspective()
            || abs.transform_style_preserve_3d()
            || (matches!(abs.display, Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid)
                && an.children.iter().any(|&ch| tree.nodes[ch].style.box_style.pos.order != 0))
        {
            return false;
        }
    }
    true
}

/// True when `bs` stores an extended sizing expression (e.g. `calc-size(...)`) or `aspect-ratio`.
fn has_sizing_ext(bs: &BoxStyle) -> bool {
    bs.limits.aspect_ratio.ratio.is_some()
        || bs.has_block_step()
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

fn same_width_constraints(a: &BoxStyle, b: &BoxStyle) -> bool {
    a.width == b.width && a.limits.min_width == b.limits.min_width
        && a.limits.max_width == b.limits.max_width && a.limits.box_sizing == b.limits.box_sizing
}

fn same_flex_sizing(a: &BoxStyle, b: &BoxStyle) -> bool {
    same_width_constraints(a, b) && a.height == b.height
        && a.limits.min_height == b.limits.min_height && a.limits.max_height == b.limits.max_height
        && a.limits.flex_grow == b.limits.flex_grow && a.limits.flex_shrink == b.limits.flex_shrink
        && a.limits.flex_basis == b.limits.flex_basis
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
        || ob.pos.inset != nb.pos.inset
        || ob.float != nb.float
        || ob.clear != nb.clear
        || ob.pos.order != nb.pos.order
        || ob.grid.grid_column_start != nb.grid.grid_column_start
        || ob.grid.grid_column_end != nb.grid.grid_column_end
        || ob.grid.grid_row_start != nb.grid.grid_row_start
        || ob.grid.grid_row_end != nb.grid.grid_row_end
        || ob.grid.justify_self != nb.grid.justify_self
        || ob.align_self != nb.align_self
        || ob.ext.as_deref().and_then(|e| e.extra(PropId::JustifySelf))
            != nb.ext.as_deref().and_then(|e| e.extra(PropId::JustifySelf))
        || ob.ext.as_deref().and_then(|e| e.extra(PropId::AlignSelf))
            != nb.ext.as_deref().and_then(|e| e.extra(PropId::AlignSelf))
        || ob.misc.vertical_align != nb.misc.vertical_align
        || transform_changed(ob, nb)
        || old.inherited.direction != new.inherited.direction
        || old.inherited.writing_mode() != new.inherited.writing_mode()
        || (old.inherited.visibility == makepad_web_css::Visibility::Collapse)
            != (new.inherited.visibility == makepad_web_css::Visibility::Collapse)
}

/// True when `ob` and `nb` differ in transform properties that affect ancestor scrollable overflow or stacking.
fn transform_changed(ob: &BoxStyle, nb: &BoxStyle) -> bool {
    let offset = [PropId::OffsetPath, PropId::OffsetDistance, PropId::OffsetRotate, PropId::OffsetAnchor, PropId::OffsetPosition];
    let differs = |p: PropId| ob.ext.as_deref().and_then(|e| e.extra(p)) != nb.ext.as_deref().and_then(|e| e.extra(p));
    (ob.motion_path().is_some() || nb.motion_path().is_some()) && offset.into_iter().any(differs)
        || ob.fx.transform != nb.fx.transform
        || ob.fx.translate != nb.fx.translate
        || ob.fx.rotate != nb.fx.rotate
        || ob.fx.scale != nb.fx.scale
        || ob.fx.transform_origin != nb.fx.transform_origin
        || ob.ext.as_deref().map_or(0.0, |e| e.transform_origin_z)
            != nb.ext.as_deref().map_or(0.0, |e| e.transform_origin_z)
}

/// A marker whose text does not depend on a counter.
fn plain_marker(style: &ComputedStyle, marker: Option<&ComputedStyle>) -> bool {
    let counters = |s: &ComputedStyle| {
        let bs = &s.box_style;
        bs.misc.counter_reset.iter().chain(&bs.misc.counter_increment).chain(&bs.misc.counter_set).all(|(name, _)| name == "list-item")
    };
    matches!(style.inherited.list_style_type, ListStyleType::None | ListStyleType::Disc | ListStyleType::Circle | ListStyleType::Square)
        && counters(style)
        && marker.is_none_or(|m| matches!(m.box_style.misc.content, Content::Normal | Content::None | Content::Text(_)))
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
        if !bs.paint.text_decoration_line.is_none()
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

/// On a growing flex line the automatic minimum of this item is capped by
/// the same definite width as its base. Its text cannot move the line break.
fn fixed_growing_item(item: &PaintNode) -> bool {
    let b = &item.style.box_style;
    item.growing_flex_row()
        && matches!(b.display, Display::Block | Display::FlowRoot | Display::Flex)
        && matches!(b.width, LengthOrAuto::Length(LengthPercentage::Px(_)))
        && matches!(b.limits.min_width, LengthOrAuto::Auto)
        && matches!(b.limits.max_width, LengthOrAuto::Auto)
        && matches!(b.limits.flex_basis, LengthOrAuto::Auto)
}

/// True when any ancestor above `c` (before reaching horizontal size/inline-size containment)
/// sizes itself shrink-to-fit / intrinsically from descendants, so laying out `c` against its
/// parent's cached width could miss a shrink or growth of that ancestor.
fn has_shrink_to_fit_ancestor(host: &WebHost, c: usize) -> bool {
    let tree = &host.paint_tree;
    if ancestors(tree, c).any(|a| tree.nodes[a].style.inherited.writing_mode() != WritingMode::HorizontalTb) {
        return true;
    }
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
        if abs.width.is_intrinsic()
            || abs.limits.min_width.is_intrinsic()
            || abs.limits.max_width.is_intrinsic()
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
        let fixed_base = is_row_flex_item && fixed_growing_item(an);
        if is_flex_or_grid_item && !fixed_base
            && !matches!(abs.limits.min_width, LengthOrAuto::Length(LengthPercentage::Px(_)))
            && !abs.is_scroll_container()
        {
            return true;
        }
        // In a horizontal row flex container, an in-flow item's main-axis base size comes from
        // `flex-basis` when non-`auto`.
        let eff_w = if is_row_flex_item && !matches!(abs.limits.flex_basis, LengthOrAuto::Auto) {
            &abs.limits.flex_basis
        } else {
            &abs.width
        };
        if eff_w.is_intrinsic() {
            return true;
        }
        if matches!(eff_w, LengthOrAuto::Auto) {
            let justify_stretch =
                matches!(abs.grid.justify_self, JustifySelf::Auto | JustifySelf::Normal | JustifySelf::Stretch);
            let shrink = abs.float != Float::None
                || matches!(abs.display, Display::InlineBlock | Display::InlineFlex | Display::InlineGrid)
                || (!in_flow
                    && (!justify_stretch
                        || matches!(abs.pos.inset.left, LengthOrAuto::Auto)
                        || matches!(abs.pos.inset.right, LengthOrAuto::Auto)))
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
            cbs.misc.vertical_align,
            makepad_web_css::VerticalAlign::Baseline
                | makepad_web_css::VerticalAlign::Sub
                | makepad_web_css::VerticalAlign::Super
                | makepad_web_css::VerticalAlign::Length(_)
        );
        if cur != c && (cn.marker().is_some() || cn.marker_image().is_some()) {
            return true;
        }
        if cbs.display == Display::TableCell && cbs.misc.vertical_align == makepad_web_css::VerticalAlign::Baseline {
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
    while let Some(i) = stack.pop() {
        let u = &tree.nodes[i];
        let bs = &u.style.box_style;
        let pos_ok = match bs.position {
            // Paint ancestry follows containing blocks. In the new layout
            // any escape adds a sibling to the wrapper's only allowed child.
            Position::Absolute => i != c || allow_abs_root,
            Position::Fixed => false,
            Position::Sticky => i == c && !allow_abs_root,
            _ => true,
        };
        let id_ok = u.id.is_none_or(|id| !tree.subframes.contains_key(&id) && (i != c || id.0 < PSEUDO_ID_BASE));
        if !pos_ok || !id_ok || (i == c && u.stacking_parent().is_some()) || bs.float != Float::None || bs.clear != Clear::None
            || u.is_ib_wrapper() || !u.collapsed_edges().is_empty() || bs.is_size_container()
            || u.style.inherited.writing_mode() != WritingMode::HorizontalTb
            || crate::tree_build::style_uses_named_counters_or_quotes(&u.style)
            || has_filter_url_css(bs)
        {
            return None;
        }
        if u.marker().is_some() {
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

fn lays_out_items(display: Display) -> bool {
    matches!(display, Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid)
}

/// True when box `i` is the root of a block formatting context: no float in it reaches what is outside.
fn contains_floats(tree: &PaintableTree, i: usize) -> bool {
    let n = &tree.nodes[i];
    n.style.is_out_of_flow() || makepad_web_layout::style_establishes_bfc(&n.style)
        || n.parent.is_some_and(|p| lays_out_items(tree.nodes[p].style.box_style.display))
}

/// Whether the flex algorithm determines this item's width independently of its content.
fn flex_size_independent(parent: &BoxStyle, nb: &BoxStyle) -> bool {
    match parent.flex_direction {
        FlexDirection::Row | FlexDirection::RowReverse => {
            let baseline = matches!(nb.align_self, AlignSelf::Baseline)
                || (matches!(nb.align_self, AlignSelf::Auto) && matches!(parent.align_items, AlignItems::Baseline));
            !baseline
                && (matches!(nb.limits.flex_basis, LengthOrAuto::Length(LengthPercentage::Px(_)))
                    || (matches!(nb.limits.flex_basis, LengthOrAuto::Auto)
                        && matches!(nb.width, LengthOrAuto::Length(LengthPercentage::Px(_)))))
                && (nb.is_scroll_container() || matches!(nb.limits.min_width, LengthOrAuto::Length(LengthPercentage::Px(_))))
                && is_px_or_auto(&nb.limits.min_width)
                && is_px_or_auto(&nb.limits.max_width)
        }
        FlexDirection::Column | FlexDirection::ColumnReverse => {
            matches!(nb.width, LengthOrAuto::Length(LengthPercentage::Px(_)))
                && matches!(nb.height, LengthOrAuto::Length(LengthPercentage::Px(_)))
                && is_px_or_auto(&nb.limits.min_width)
                && is_px_or_auto(&nb.limits.max_width)
                && matches!(nb.limits.flex_basis, LengthOrAuto::Auto)
                && (nb.is_scroll_container() || matches!(nb.limits.min_height, LengthOrAuto::Length(LengthPercentage::Px(_))))
        }
    }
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
        && [&s.width, &s.limits.min_width, &s.limits.max_width].into_iter().all(auto)
        && !auto(&s.margin.left) && !auto(&s.margin.right)
        && [&p.height, &p.limits.min_height, &p.limits.max_height].into_iter().all(auto)
        && s.limits.flex_grow == 0.0
        && matches!(s.limits.flex_basis, LengthOrAuto::Auto)
        && matches!(s.display, Display::Block | Display::FlowRoot | Display::Flex)
}

/// Percentage heights and relative offsets can use a flex item's definite
/// height, which a layout of the subtree alone does not have.
fn percent_heights(tree: &PaintableTree, c: usize) -> bool {
    let mut stack = vec![c];
    while let Some(i) = stack.pop() {
        let bs = &tree.nodes[i].style.box_style;
        if ![&bs.height, &bs.limits.min_height, &bs.limits.max_height].iter().all(|l| is_px_or_auto(l))
            || i != c && bs.position == Position::Relative && (bs.pos.inset.top.has_percent() || bs.pos.inset.bottom.has_percent())
        {
            return true;
        }
        stack.extend_from_slice(&tree.nodes[i].children);
    }
    false
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.01
}

/// True when an `position: absolute` container has definite width (independent of children)
/// and is top-anchored (`bottom: auto`), so growing/shrinking its height changes no normal-flow boxes.
fn abs_container_ok(tree: &PaintableTree, c: usize, style: &ComputedStyle) -> bool {
    let bs = &style.box_style;
    let is_table = matches!(bs.display, Display::Table | Display::InlineTable | Display::TableCell);
    let justify_stretch = matches!(bs.grid.justify_self, JustifySelf::Auto | JustifySelf::Normal | JustifySelf::Stretch);
    let definite_width = matches!(bs.width, LengthOrAuto::Length(_))
        || (matches!(bs.width, LengthOrAuto::Auto)
            && !is_table
            && justify_stretch
            && !matches!(bs.pos.inset.left, LengthOrAuto::Auto)
            && !matches!(bs.pos.inset.right, LengthOrAuto::Auto));
    bs.position == Position::Absolute
        && definite_width
        && is_px_or_auto(&bs.limits.min_width)
        && is_px_or_auto(&bs.limits.max_width)
        && !has_sizing_ext(bs)
        && !matches!(bs.pos.inset.top, LengthOrAuto::Auto)
        && matches!(bs.pos.inset.bottom, LengthOrAuto::Auto)
        && [&bs.height, &bs.limits.min_height, &bs.limits.max_height].iter().all(|l| is_px_or_auto(l))
        && style.inherited.writing_mode() == WritingMode::HorizontalTb
        && ancestors(tree, c).all(|a| tree.nodes[a].style.inherited.writing_mode() == WritingMode::HorizontalTb)
}

/// Collects all descendant indices of `root` in `tree` (excluding `root`).
fn collect_descendants(tree: &PaintableTree, root: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut stack = tree.nodes[root].children.to_vec();
    while let Some(i) = stack.pop() {
        out.push(i);
        stack.extend_from_slice(&tree.nodes[i].children);
    }
    out
}

/// Validates every box in freshly laid-out `sub` (rooted at `sub_root`) for a dynamic splice
/// into `tree`, returning all preorder sub-node indices (starting with `sub_root`). A root that is
/// `out_of_flow` holds the floats, the absolutely positioned and the transformed boxes in it.
fn validate_dynamic_sub(sub: &PaintableTree, sub_root: usize, out_of_flow: bool) -> Option<Vec<usize>> {
    let mut sub_nodes = Vec::new();
    let mut stack = vec![sub_root];
    while let Some(s) = stack.pop() {
        let sn = &sub.nodes[s];
        // A dynamic splice installs one slot per ID. A continuation
        // also needs its owning box's ordered fragment list.
        if sn.is_ib_wrapper() || !sn.collapsed_edges().is_empty() || sn.fragment_count > 1
            || sn.id.is_some_and(|id| sub.fragments_of(id).len() > 1)
        {
            return None;
        }
        let sbs = &sn.style.box_style;
        if s != sub_root && (matches!(sbs.position, Position::Fixed | Position::Sticky) || !out_of_flow
            && (sbs.float != Float::None || sbs.clear != Clear::None))
        {
            return None;
        }
        if sbs.pos.order != 0
            || sbs.transform_style_preserve_3d()
            || sbs.has_perspective()
            || has_filter_url_css(sbs)
        {
            return None;
        }
        sub_nodes.push(s);
        for &ch in sn.children.iter().rev() {
            stack.push(ch);
        }
    }
    let set: HashSet<usize> = sub_nodes.iter().copied().collect();
    let fonts = sub.font_table.len() as u32;
    let frag_ok = |t: &TextFragment| set.contains(&t.owner) && t.font_id < fonts;
    let ok = sub_nodes.iter().all(|&s| {
        let n = &sub.nodes[s];
        n.stacking_parent().is_none_or(|p| set.contains(&p))
            && n.marker().is_none_or(frag_ok) && n.lines.iter().flat_map(|l| &l.items).all(|item| match item {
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

fn margin_edges_on_grid(bs: &BoxStyle, base: f32) -> bool {
    let px = |lp: &LengthPercentage| matches!(lp, LengthPercentage::Px(v) if on_shift_grid(*v, base));
    let margin = |l: &LengthOrAuto| matches!(l, LengthOrAuto::Auto)
        || matches!(l, LengthOrAuto::Length(LengthPercentage::Px(v)) if *v >= 0.0 && on_shift_grid(*v, base));
    on_shift_grid(bs.border_width.top, base) && on_shift_grid(bs.border_width.bottom, base)
        && px(&bs.padding.top) && px(&bs.padding.bottom) && margin(&bs.margin.top) && margin(&bs.margin.bottom)
}

fn vertical_edges_on_grid(bs: &BoxStyle, base: f32) -> bool {
    let px_or_auto_ok = |la: &LengthOrAuto| {
        matches!(la, LengthOrAuto::Auto) || matches!(la, LengthOrAuto::Length(LengthPercentage::Px(v)) if on_shift_grid(*v, base))
    };
    !has_sizing_ext(bs) && bs.limits.aspect_ratio == Default::default() && margin_edges_on_grid(bs, base)
        && px_or_auto_ok(&bs.height)
        && px_or_auto_ok(&bs.limits.min_height)
        && px_or_auto_ok(&bs.limits.max_height)
        && match bs.position {
            Position::Static => true,
            Position::Relative => px_or_auto_ok(&bs.pos.inset.top) && px_or_auto_ok(&bs.pos.inset.bottom),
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
        if let Some(m) = n.marker() {
            bump_max_rect(max_abs, m.rect, dy);
        }
        if let Some((_, r)) = n.marker_image() {
            bump_max_rect(max_abs, r, dy);
        }
        for s in n.column_rules() {
            bump_max_rect(max_abs, s.rect, dy);
        }
        for r in n.column_boxes() {
            bump_max_rect(max_abs, *r, dy);
        }
        for s in n.collapsed_edges() {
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
    preceding_margins_satisfy(tree, root, |n| {
        rect_y_on_grid(n.border_box, 0.0, base, false) && margin_edges_on_grid(&n.style.box_style, base)
    })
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
                    && matches!(bs.limits.row_gap, LengthPercentage::Px(v) if on_shift_grid(v, base))
                    && bs.ext.as_deref().is_none_or(|e| {
                        e.extra(PropId::AlignItems).is_none() && e.extra(PropId::AlignContent).is_none()
                    })
            }
            _ => false,
        };
        let align_self_ok = matches!(bs.align_self, AlignSelf::Auto | AlignSelf::Normal | AlignSelf::Stretch | AlignSelf::FlexStart)
            && bs.ext.as_deref().is_none_or(|e| e.extra(PropId::AlignSelf).is_none());
        let valign_ok = match bs.misc.vertical_align {
            VerticalAlign::Baseline | VerticalAlign::Top | VerticalAlign::Bottom | VerticalAlign::TextTop | VerticalAlign::TextBottom => true,
            VerticalAlign::Length(v) => on_shift_grid(v, base),
            VerticalAlign::Middle | VerticalAlign::Sub | VerticalAlign::Super => false,
        };
        // Check the node's own strut font whenever it establishes lines or outside markers
        // (including atomic-only lines, `list-style-type: none` with `list-style-image`, and
        // `::before { display: list-item }` pseudo-element list items).
        let block_strut_ok = if !n.lines.is_empty() || n.marker().is_some() || n.marker_image().is_some() {
            style_font_on_grid(&n.style, base, measurer, inherited_cache)
        } else {
            true
        };
        // Also check any `::marker` pseudo-element style when outside text/image markers are present.
        let marker_style = if n.marker().is_some() || n.marker_image().is_some() {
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
            || !shiftable_box(host, i)
            || !vertical_edges_on_grid(bs, base)
            || !rect_y_on_grid(n.border_box, dy, base, true)
            || !rect_y_on_grid(n.padding_box, dy, base, true)
            || !rect_y_on_grid(n.content_box, dy, base, true)
            || !rect_y_on_grid(n.overflow_rect, dy, base, true)
            || n.marker().is_some_and(|m| {
                !rect_y_on_grid(m.rect, dy, base, true)
                    || !check_cached_font_id(tree, m.font_id, &n.style, base, measurer, font_cache)
                    || marker_style.is_some_and(|ms| {
                        !check_cached_font_id(tree, m.font_id, ms, base, measurer, font_cache)
                    })
            })
            || n.marker_image().is_some_and(|(_, r)| !rect_y_on_grid(r, dy, base, true))
            || n.column_rules().iter().any(|s| !rect_y_on_grid(s.rect, dy, base, true))
            || n.column_boxes().iter().any(|r| !rect_y_on_grid(*r, dy, base, true))
            || n.collapsed_edges().iter().any(|s| !rect_y_on_grid(s.rect, dy, base, true))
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

fn moves_with_flow(n: &PaintNode) -> bool {
    let bs = &n.style.box_style;
    matches!(bs.position, Position::Static | Position::Relative) && bs.float == Float::None
        && bs.clear == Clear::None && !n.style.has_transform() && n.stacking_parent().is_none() && !n.is_ib_wrapper()
}

fn shiftable_box(host: &WebHost, i: usize) -> bool {
    let n = &host.paint_tree.nodes[i];
    moves_with_flow(n) && !is_fieldset_or_legend_node(host, i)
        && n.style.inherited.writing_mode() == WritingMode::HorizontalTb && !has_special_container_ext(&n.style.box_style)
}

/// A viewport-fixed box with both axes specified never reads its static
/// position. It stays put even when flow moves past the point of insertion.
fn fixed_in_viewport(tree: &PaintableTree, i: usize) -> bool {
    let inset = &tree.nodes[i].style.box_style.pos.inset;
    tree.is_viewport_fixed(i) && !(inset.left.is_auto() && inset.right.is_auto())
        && !(inset.top.is_auto() && inset.bottom.is_auto())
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
/// floats, and overflowing fixed/max-height boxes, and the root
/// is LTR horizontal-tb, so [`refresh_overflow_up`] matches `paintable_emit` identically.
fn ancestor_overflow_refresh_ok(tree: &PaintableTree, c: usize) -> bool {
    let is_zero_px = |l: &LengthOrAuto| matches!(l, LengthOrAuto::Length(LengthPercentage::Px(v)) if *v == 0.0);
    if let Some(root) = tree.nodes.first() {
        let rbs = &root.style.box_style;
        let root_reversed_flex = matches!(rbs.display, Display::Flex | Display::InlineFlex)
            && (matches!(rbs.flex_direction, FlexDirection::RowReverse | FlexDirection::ColumnReverse)
                || rbs.flex_wrap == makepad_web_css::FlexWrap::WrapReverse);
        if conditional_gutter(root)
            || root.style.inherited.writing_mode() != WritingMode::HorizontalTb
            || root.style.inherited.direction != makepad_web_css::Direction::Ltr
            || root_reversed_flex
            || !matches!(rbs.width, LengthOrAuto::Auto)
            || !matches!(rbs.limits.min_width, LengthOrAuto::Auto)
            || !matches!(rbs.limits.max_width, LengthOrAuto::Auto)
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
                if tree.is_viewport_fixed(ch) { return false; }
                let cn = &tree.nodes[ch];
                cn.style.has_transform()
                    || cn.style.box_style.float != Float::None
                    || cn.style.box_style.position == Position::Fixed
                    || (cn.style.box_style.clip_axes() != (false, false) || cn.style.box_style.has_paint_containment())
                        && !tree.clips_within_border_box(ch) && tree.hands_on_transformed_overflow(ch)
            })
        {
            return false;
        }
        if !matches!(pbs.height, LengthOrAuto::Auto) || !matches!(pbs.limits.max_height, LengthOrAuto::Auto) {
            let mut stack: Vec<usize> = pn.children.to_vec();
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

/// True when any float in the shared BFC of any `step.parent`, or any existing out-of-flow
/// (`absolute`/`fixed`) box in the flat-tree DOM subtree of any `step.parent`, can be affected
/// by shifting siblings or growing ancestors in `steps`.
fn shift_plan_touches_oof(host: &WebHost, c: usize, steps: &[VerticalShiftStep]) -> bool {
    let tree = &host.paint_tree;
    if steps.iter().any(|step| tree.floats_in_bfc(tree.bfc_root_of(step.parent)).len() != 0) {
        return true;
    }
    if tree.out_of_flow_nodes.is_empty() {
        return false;
    }
    let mut preceding = HashMap::new();
    let mut affected_doms: HashSet<NodeId> = HashSet::new();
    for step in steps {
        let Some(pd) = tree.nodes[step.parent].id.and_then(|id| dom_node(id, &host.owners)) else {
            return true;
        };
        affected_doms.insert(pd);
        for &ch in &tree.nodes[step.parent].children[..step.child_pos] {
            if let Some(n) = tree.nodes[ch].id.and_then(|id| dom_node(id, &host.owners)) {
                preceding.insert(ch, n);
            }
        }
    }
    if affected_doms.is_empty() {
        return false;
    }
    let dom = &host.page.dom;
    for &oof_idx in &tree.out_of_flow_nodes {
        // A containing block inside the replacement positions its children
        // again. Only boxes outside it can keep a stale static position.
        if fixed_in_viewport(tree, oof_idx) || ancestors(tree, oof_idx).any(|i| i == c) { continue; }
        let Some(oof) = tree.nodes.get(oof_idx) else { continue };
        let Some(dn) = oof.id.and_then(|id| dom_node(id, &host.owners)) else { return true };
        // Layout ancestry identifies the containing block, flat ancestry
        // the static position. Both must stay in the same sibling.
        if let Some(&prior) = ancestors(tree, oof_idx).find_map(|i| preceding.get(&i)) {
            if flat_ancestors(dom, dn).any(|n| n == prior) { continue; }
        }
        if std::iter::once(dn).chain(flat_ancestors(dom, dn)).any(|a| affected_doms.contains(&a)) { return true; }
    }
    false
}

fn non_negative_margins(bs: &BoxStyle) -> bool {
    [&bs.margin.top, &bs.margin.bottom].into_iter().all(|l| matches!(l, LengthOrAuto::Auto)
        || matches!(l, LengthOrAuto::Length(LengthPercentage::Px(v)) if v.is_finite() && *v >= 0.0))
}

fn fenced_vertical_edges(bs: &BoxStyle) -> bool {
    (bs.border_width.top > 0.0 || matches!(bs.padding.top, LengthPercentage::Px(v) if v > 0.0))
        && (bs.border_width.bottom > 0.0 || matches!(bs.padding.bottom, LengthPercentage::Px(v) if v > 0.0))
}

fn isolates_vertical_margins(bs: &BoxStyle) -> bool {
    bs.is_scroll_container() || fenced_vertical_edges(bs) || matches!(bs.display,
        Display::FlowRoot | Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid | Display::Table | Display::InlineTable)
}

/// Visit only the descendants whose margins can collapse through the preceding sibling.
fn preceding_margins_satisfy(tree: &PaintableTree, root: usize, accepts: impl Fn(&PaintNode) -> bool) -> bool {
    let mut stack = vec![root];
    while let Some(i) = stack.pop() {
        let n = &tree.nodes[i];
        if !accepts(n) { return false; }
        if !isolates_vertical_margins(&n.style.box_style) { stack.extend_from_slice(&n.children); }
    }
    true
}

fn sibling_subtree_structural_ok(host: &WebHost, sub_root: usize) -> bool {
    let tree = &host.paint_tree;
    let mut stack = vec![sub_root];
    while let Some(i) = stack.pop() {
        let n = &tree.nodes[i];
        let bs = &n.style.box_style;
        if !shiftable_box(host, i) || !non_negative_margins(bs) {
            return false;
        }
        if i == sub_root && (has_sizing_ext(bs) || !local_height_constraints(bs)) {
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
        || new_h < 0.0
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
            || pnode.marker().is_some()
            || pnode.marker_image().is_some()
            || !pnode.collapsed_edges().is_empty()
            || pnode.stacking_parent().is_some()
            || !matches!(pbs.position, Position::Static | Position::Relative)
            || pbs.float != Float::None
            || pbs.clear != Clear::None
            || pbs.is_size_container()
            || pbs.is_scroll_container()
            || pbs.clip_axes() != (false, false)
            || pnode.style.has_transform()
            || pbs.limits.aspect_ratio != Default::default()
            || pbs.align_content != AlignContent::Stretch
            || pbs.ext.as_deref().and_then(|e| e.extra(PropId::AlignContent)).is_some()
            || pbs.ext.as_deref().and_then(|e| e.extra(PropId::MarginTrim)).is_some_and(|v| v != "none")
            || has_special_container_ext(pbs)
        {
            return None;
        }
        let child_pos = pnode.children.iter().position(|&ch| ch == cur)?;
        // The shifted edge can carry a descendant's margin through
        // otherwise margin-free blocks. A negative margin can absorb dy.
        if has_sizing_ext(pbs) || tree.nodes[cur].adjoining_margins()
            .is_some_and(|edges| edges.iter().any(|&v| v < 0.0))
        {
            return None;
        }
        let parent_block_fc = pnode.parent.is_none_or(|gp| {
            let gbs = &tree.nodes[gp].style.box_style;
            matches!(gbs.display, Display::Block | Display::FlowRoot | Display::ListItem)
                && !is_fieldset_or_legend_node(host, gp)
        });
        let is_fixed_h = parent_block_fc
            && matches!(pbs.height, LengthOrAuto::Length(LengthPercentage::Px(_)))
            && matches!(pbs.limits.min_height, LengthOrAuto::Auto)
            && matches!(pbs.limits.max_height, LengthOrAuto::Auto);
        let is_auto_h = matches!(pbs.height, LengthOrAuto::Auto)
            && matches!(pbs.limits.min_height, LengthOrAuto::Auto)
            && matches!(pbs.limits.max_height, LengthOrAuto::Auto)
            && pnode.content_box.height > 0.0
            && pnode.content_box.height + dy > 0.0
            && pnode.padding_box.height + dy > 0.0
            && pnode.border_box.height + dy > 0.0;
        // On a fixed box the new flow end can extend the CSSOM scroll
        // area past the ink by the end padding.
        if is_fixed_h && !matches!(pbs.padding.bottom, LengthPercentage::Px(v) if v == 0.)
            || !is_fixed_h && !is_auto_h
        {
            return None;
        }
        bump_max_rect(&mut max_abs, pnode.border_box, dy);
        bump_max_rect(&mut max_abs, pnode.padding_box, dy);
        bump_max_rect(&mut max_abs, pnode.content_box, dy);
        bump_max_rect(&mut max_abs, pnode.overflow_rect, dy);
        for (idx, &ch) in pnode.children.iter().enumerate() {
            if fixed_in_viewport(tree, ch) { continue; }
            let cn = &tree.nodes[ch];
            if !moves_with_flow(cn) {
                return None;
            }
            if idx < child_pos {
                bump_max_rect(&mut max_abs, cn.border_box, 0.0);
                bump_max_rect(&mut max_abs, cn.overflow_rect, 0.0);
            } else if idx > child_pos {
                bump_max_subtree(tree, ch, dy, &mut max_abs);
            }
        }
        steps.push(VerticalShiftStep { parent, child_pos, fixed_height: is_fixed_h });
        if is_fixed_h { break; }
        cur = parent;
    }

    if shift_plan_touches_oof(host, c, &steps) {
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
                let child = &tree.nodes[pnode.children[step.child_pos]];
                if child.adjoining_margins().is_some_and(|edges| edges.iter().any(|&v| !on_shift_grid(v, base)))
                    || !vertical_edges_on_grid(&pnode.style.box_style, base)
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
                    if fixed_in_viewport(tree, ch) { continue; }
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
        let cbs = &tree.nodes[c].style.box_style;
        let structural_ok = non_negative_margins(cbs)
            && steps.iter().all(|step| {
                let pnode = &tree.nodes[step.parent];
                let pbs = &pnode.style.box_style;
                non_negative_margins(pbs)
                    && pnode.children.iter().enumerate().all(|(idx, &ch)| {
                        if fixed_in_viewport(tree, ch) { return true; }
                        if idx < step.child_pos {
                            preceding_margins_satisfy(tree, ch, |n| non_negative_margins(&n.style.box_style))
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
    let intrinsic_size_kw = [
        &nb.width, &nb.limits.min_width, &nb.limits.max_width, &nb.height, &nb.limits.min_height, &nb.limits.max_height, &nb.limits.flex_basis,
    ]
        .into_iter()
        .any(LengthOrAuto::is_intrinsic);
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
    if intrinsic_size_kw
        || !display_ok
        || !local_height_constraints(nb)
        || !eff_scroll
        || baseline_exposed
        || has_filter_url_css(ob)
        || has_filter_url_css(nb)
        || (!blocks_decoration_propagation(old) && has_ancestor_text_decoration(host, c))
        || has_ancestor_line_clamp(host, c)
        || has_sizing_ext(ob)
        || has_sizing_ext(nb)
        || !same_flex_sizing(ob, nb)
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
        || old.stacking_parent().is_some()
        || old.is_ib_wrapper()
        || nb.is_size_container()
        || !ancestor_order_safe(tree, c)
    {
        return None;
    }
    let (mut built, after_pseudo) = subtree_input(host, node, *next_pseudo_id, measurer);
    let mut root = built.root.take()?;
    let LayoutInputNode::Element { style: root_style, .. } = &mut root else { return None };
    fn effective_extra(bs: &BoxStyle, p: PropId) -> Option<&str> {
        bs.ext.as_deref().and_then(|e| e.extra(p))
    }
    if ob.limits.aspect_ratio != root_style.box_style.limits.aspect_ratio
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
    if in_col_flex && !ta_block_contained && !is_px_or_auto(&nb.limits.flex_basis) {
        return None;
    }
    let real_style = Some(root_style.clone());
    let bs = &mut Arc::make_mut(root_style).box_style;
    bs.width = LengthOrAuto::Length(LengthPercentage::Px(old.border_box.width));
    bs.height = LengthOrAuto::Length(LengthPercentage::Px(old.border_box.height));
    bs.limits_mut().box_sizing = BoxSizing::BorderBox;
    bs.limits_mut().min_width = LengthOrAuto::Auto;
    bs.limits_mut().max_width = LengthOrAuto::Auto;
    bs.limits_mut().min_height = LengthOrAuto::Auto;
    bs.limits_mut().max_height = LengthOrAuto::Auto;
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
    let (sub, sub_root) = layout_in_wrapper(host, wrapper_style, root, LocalPlacement::InPlace(old), measurer)?;
    let fresh = &sub.nodes[sub_root];
    if fresh.id != Some(id)
        || !close(fresh.border_box.width, old.border_box.width)
        || !close(fresh.border_box.height, old.border_box.height)
    {
        return None;
    }
    let splice = Splice::replace(tree, c, &sub, sub_root, Generated { owners: built.owners, pseudo_boxes: built.pseudo_boxes })?;
    *next_pseudo_id = after_pseudo;
    Some(Staged { cand: c, sub, sub_root, splice, real_style, ancestors: AncestorUpdate::None })
}

/// A local layout before deciding whether to install it. For a size
/// read we can use this tree without changing any document coordinates.
struct Measured {
    sub: PaintableTree,
    sub_root: usize,
    generated: Generated,
    after_pseudo: u32,
    real_style: Option<Arc<ComputedStyle>>,
    flex: bool,
    is_abs: bool,
    isolated: bool,
}

fn measure_subtree(
    host: &WebHost,
    c: usize,
    measurer: &mut dyn TextMeasurer,
    climbed: bool,
    next_pseudo_id: u32,
) -> Option<Measured> {
    let tree = &host.paint_tree;
    let old = &tree.nodes[c];
    let id = old.id.filter(|id| id.0 < PSEUDO_ID_BASE)?;
    let node = dom_node(id, &host.owners)?;
    let data = host.page.dom.element_data(node)?;
    let new_style = host.styles.elements.get(&node)?;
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
        && same_width_constraints(ob, nb);
    // A flex item whose outer width is independently content-free (definite flex-basis/width
    // with non-auto min-width in a row container, or definite width in a column container)
    // and whose sizing/flex styles did not change can be laid out at its old border width.
    let flex = match pnode.style.box_style.display {
        _ if is_abs => false,
        Display::Block | Display::ListItem | Display::FlowRoot => false,
        Display::Flex => {
            if percent_heights(tree, c) { return None; }
            let stretched = flex_item_ok(&pnode.style, &old.style) && flex_item_ok(&pnode.style, new_style);
            let fixed = same_flex_sizing(ob, nb) && matches!(nb.display, Display::Block | Display::FlowRoot | Display::Flex)
                && flex_size_independent(&pnode.style.box_style, nb);
            if !stretched && !fixed { return None; }
            true
        }
        _ => return None,
    };
    // A block with a fixed content height supplies exactly that basis to
    // its in-flow children. An auto height that currently happens to be
    // the same size would give percentage children an indefinite basis.
    let percent_basis = if !local_height_constraints(nb) {
        let pbs = &pnode.style.box_style;
        let LengthOrAuto::Length(LengthPercentage::Px(h)) = pbs.height else { return None };
        if flex || is_abs || !matches!(nb.height, LengthOrAuto::Length(_))
            || !is_px_or_auto(&nb.limits.min_height) || !is_px_or_auto(&nb.limits.max_height)
            || has_sizing_ext(pbs) || h != pnode.content_box.height
            || pnode.style.inherited.writing_mode() != WritingMode::HorizontalTb
        { return None; }
        Some(h)
    } else { None };
    // The candidate's place among its siblings stays put only with the same box edges, margins,
    // float/clear participation, and transform (transform alters ancestor scrollable overflow).
    if box_placement_changed(&old.style, new_style)
        || ((flex || is_abs) && !all_px_padding(nb))
        || ob.overflow_x != nb.overflow_x || ob.overflow_y != nb.overflow_y
        || (!is_abs && is_baseline_exposed(tree, c, nb, nb.is_scroll_container()))
        || (!is_abs && has_shrink_to_fit_ancestor(host, c))
        || has_sizing_ext(ob) || has_sizing_ext(nb)
        || old.border_box.width <= 0.0
    {
        return None;
    }
    preflight(host, c, is_abs)?;
    // A margin that changed inside can collapse through the candidate's edges unless fenced
    // by a positive border or positive pixel padding (percentage/calc padding depends on
    // `cb_width`, which can suffer `f32` reconstruction rounding in `pnode.content_box.width`).
    let fenced = nb.is_scroll_container() || matches!(nb.display, Display::FlowRoot | Display::Flex)
        || flex || is_abs || fenced_vertical_edges(nb);
    // A nonempty block has two independent adjoining margin sets.
    // Compare the actual layout results, even if an interior child was
    // inserted or a margin changed below the largest adjoining margin.
    let compare_edges = nb.display == Display::Block && old.border_box.height > 0.
        && is_px_or_auto(&nb.margin.top) && is_px_or_auto(&nb.margin.bottom);
    let isolated_before = fenced || compare_edges
        || (nb.display == Display::Block && (zero_child_margins(tree, c) || isolates_vertical_margins(ob)));
    if !isolated_before && (climbed || size_container_above(tree, c).is_none()) && child_boxes_changed(host, c, node) {
        return None;
    }
    let (mut built, after_pseudo) = subtree_input(host, node, next_pseudo_id, measurer);
    let mut root = built.root.take()?;
    let LayoutInputNode::Element { style: root_style, .. } = &mut root else { return None };
    let mut real_style = None;
    let cb_width = if flex || is_abs {
        real_style = Some(root_style.clone());
        let bs = &mut Arc::make_mut(root_style).box_style;
        // Preserve `box_sizing` so authored `content-box` heights keep their border+padding.
        bs.width = if bs.limits.box_sizing == BoxSizing::BorderBox {
            LengthOrAuto::Length(LengthPercentage::Px(old.border_box.width))
        } else {
            LengthOrAuto::Length(LengthPercentage::Px(old.content_box.width))
        };
        bs.limits_mut().min_width = LengthOrAuto::Auto;
        bs.limits_mut().max_width = LengthOrAuto::Auto;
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
    if let Some(h) = percent_basis { wb.height = LengthOrAuto::px(h); }
    wb.margin.left = LengthOrAuto::Length(LengthPercentage::Px(old.border_box.x - mx));
    wb.margin.top = LengthOrAuto::Length(LengthPercentage::Px(old.border_box.y - my));
    let (sub, sub_root) = layout_in_wrapper(host, wrapper_style, root, LocalPlacement::InPlace(old), measurer)?;
    let fresh = &sub.nodes[sub_root];
    if fresh.id != Some(id) || flex && percent_heights(&sub, sub_root)
        // In a shared context descendants can extend back into a float
        // outside the candidate's border, even with unchanged overflow.
        || !is_abs && if contains_floats(tree, c) {
            tree.float_overlaps(c, fresh.border_box.height)
        } else {
            tree.floats_in_bfc(tree.bfc_root_of(parent)).len() != 0
        }
    {
        return None;
    }
    let isolated = fenced || compare_edges && fresh.border_box.height > 0. && old.adjoining_margins() == fresh.adjoining_margins()
        || (nb.display == Display::Block && zero_child_margins(&sub, sub_root) && {
        // An empty block can collapse through. Both sides must then have
        // zero margins all the way to the enclosing formatting boundary.
        let boundary = if old.border_box.height > 0.0 && fresh.border_box.height > 0.0 {
            c
        } else {
            ancestors(tree, c).find(|&i| isolates_vertical_margins(&tree.nodes[i].style.box_style)).unwrap_or(0)
        };
        zero_child_margins(tree, boundary)
    });
    if !isolated && margin_collapse_changed(host, c) { return None; }
    let generated = Generated { owners: built.owners, pseudo_boxes: built.pseudo_boxes };
    Some(Measured { sub, sub_root, generated, after_pseudo, real_style, flex, is_abs, isolated })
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
    let Measured { sub, sub_root, generated, after_pseudo, real_style, flex, is_abs, isolated } =
        measure_subtree(host, c, measurer, climbed, *next_pseudo_id)?;
    let fresh = &sub.nodes[sub_root];
    let (ob, nb) = (&old.style.box_style, &new_style.box_style);
    let width_same = fresh.border_box.width == old.border_box.width;
    let height_same = fresh.border_box.height == old.border_box.height;
    // Equal overflow rectangles alone cannot prove that transformed shapes
    // still contribute the same bounds through another transform or clip.
    let shapes = tree.hands_on_transformed_overflow(c);
    if shapes != sub.hands_on_transformed_overflow(sub_root) || shapes && crate::transform_patch::consumed_above(tree, c) {
        return None;
    }
    let climb = |measurer: &mut dyn TextMeasurer, next_pseudo_id: &mut u32| {
        if climbed { return None; }
        stage(host, size_container_above(tree, c)?, measurer, true, next_pseudo_id)
    };
    // The root keeps its laid-out offset transform, which resolves against its own size.
    if !width_same || (!height_same && nb.motion_path().is_some()) { return climb(measurer, next_pseudo_id); }
    let mut ancestors = AncestorUpdate::None;
    if !height_same {
        if is_abs {
            ancestors = AncestorUpdate::Overflow;
        } else {
            if let Some(enclosing) = climb(measurer, next_pseudo_id) { return Some(enclosing); }
            if !isolated || flex { return None; }
            ancestors = AncestorUpdate::Shift(validate_vertical_shift(host, c, fresh.border_box.height, measurer)?);
        }
    }
    // Unclipped overflow escapes the subtree. Only an absolute box can refresh its
    // ancestors without also moving following siblings.
    let (clip_x, clip_y) = nb.clip_axes();
    let (ov, oo) = (fresh.overflow_rect, old.overflow_rect);
    // A clip margin can expose ink beyond the box even on a clipped axis.
    if (clip_x || clip_y || nb.has_paint_containment() || ob.has_paint_containment())
        && (!tree.clips_within_border_box(c) || !sub.clips_within_border_box(sub_root))
        && (shapes || tree.coverage_under(c, None) != sub.coverage_under(sub_root, None))
    { return None; }
    if !clip_x && (ov.x != oo.x || ov.width != oo.width) { return None; }
    if !clip_y && height_same && (ov.y != oo.y || ov.height != oo.height) {
        if !is_abs { return None; }
        ancestors = AncestorUpdate::Overflow;
    }
    if matches!(ancestors, AncestorUpdate::Overflow) && !ancestor_overflow_refresh_ok(tree, c) {
        return climb(measurer, next_pseudo_id);
    }
    if let Some(remap) = generated.owners.is_empty().then(|| match_topology(tree, &sub, sub_root, c)).flatten() {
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
            return Some(Staged { cand: c, sub, sub_root, splice: Splice::Matched(remap), real_style, ancestors });
        }
    }
    if !isolated || !ancestor_order_safe(tree, c) {
        return None;
    }
    let splice = Splice::replace(tree, c, &sub, sub_root, generated)?;
    *next_pseudo_id = after_pseudo;
    Some(Staged { cand: c, sub, sub_root, splice, real_style, ancestors })
}

/// Whether a flat-tree child of `node` gained a box since `c`, its box, was laid out, or a
/// child box of `c` lost its element from under `node`: O(children).
fn child_boxes_changed(host: &WebHost, c: usize, node: NodeId) -> bool {
    let (tree, dom) = (&host.paint_tree, &host.page.dom);
    let boxed = |n: &NodeId| host.styles.elements.get(n).is_some_and(|s| !matches!(s.box_style.display, Display::None | Display::Contents));
    dom.flat_children(node).iter().any(|n| boxed(n) && tree.index_of(layout_id(*n)).is_none())
        || tree.nodes[c].children.iter().any(|&i| tree.nodes[i].id.filter(|id| id.0 < PSEUDO_ID_BASE)
            .and_then(|id| dom_node(id, &host.owners))
            .is_some_and(|n| !flat_ancestors(dom, n).any(|a| a == node)))
}

fn zero_child_margins(tree: &PaintableTree, c: usize) -> bool {
    tree.nodes[c].children.iter().all(|&child| preceding_margins_satisfy(tree, child, |n| {
        let bs = &n.style.box_style;
        bs.margin.top == LengthOrAuto::px(0.) && bs.margin.bottom == LengthOrAuto::px(0.)
    }))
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
                || ob.limits.min_height != nb.limits.min_height
                || ob.limits.max_height != nb.limits.max_height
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
        if sn.id != on.id || sn.children.len() != on.children.len() || !same_content_kind(&sn.content, &on.content)
            || sn.fragment_count != on.fragment_count || sn.fragment_index != on.fragment_index
            || sn.is_ib_wrapper() != on.is_ib_wrapper() || sn.stacking_parent().is_some() || on.stacking_parent().is_some()
            || sn.style.box_style.position != on.style.box_style.position
            || (s != sub_root && matches!(sn.style.box_style.position, Position::Absolute | Position::Fixed | Position::Sticky))
            || on.style.box_style.float != Float::None || sn.style.box_style.float != Float::None || sn.style.box_style.clear != Clear::None
            || has_filter_url_css(&sn.style.box_style)
            || sn.marker().is_some() != on.marker().is_some()
            || !sn.collapsed_edges().is_empty() || !on.collapsed_edges().is_empty()
            || sn.inline_parent_id != on.inline_parent_id
        {
            return None;
        }
        remap.push((s, o));
        stack.extend(sn.children.iter().copied().zip(on.children.iter().copied()));
    }
    let map: HashMap<usize, usize> = remap.iter().copied().collect();
    let fonts = sub.font_table.len() as u32;
    let frag_ok = |t: &TextFragment| map.contains_key(&t.owner) && t.font_id < fonts;
    let ok = remap.iter().all(|&(s, _)| {
        let n = &sub.nodes[s];
        n.marker().is_none_or(frag_ok) && n.lines.iter().flat_map(|l| &l.items).all(|item| match item {
            LineItem::Text(t) => frag_ok(t),
            LineItem::InlineBox { node, .. } | LineItem::Atomic { node } => map.contains_key(node),
        })
    });
    ok.then_some(remap)
}

/// Whether a box keeps its kind of content: the same kind, or a picture that went from
/// loading to shown or back (the splice copies the content).
fn same_content_kind(a: &PaintContent, b: &PaintContent) -> bool {
    let picture = |c: &PaintContent| matches!(c, PaintContent::Replaced | PaintContent::Image(_) | PaintContent::Svg(_)
        | PaintContent::Canvas(_) | PaintContent::Video(_));
    std::mem::discriminant(a) == std::mem::discriminant(b) || (picture(a) && picture(b))
}

/// The index of `font` in `table`, added when it is not there yet.
fn intern(table: &mut Vec<makepad_web_types::FontSpec>, font: &makepad_web_types::FontSpec) -> u32 {
    let at = table.iter().position(|f| f == font).unwrap_or_else(|| {
        table.push(font.clone());
        table.len() - 1
    });
    at as u32
}

fn remap_fragment(t: &TextFragment, map: &HashMap<usize, usize>, fonts: &[u32]) -> TextFragment {
    TextFragment { owner: map[&t.owner], font_id: fonts[t.font_id as usize], ..t.clone() }
}

fn remap_line(l: &LineBox, map: &HashMap<usize, usize>, fonts: &[u32]) -> LineBox {
    LineBox {
        rect: l.rect,
        baseline: l.baseline,
        local_baseline: l.local_baseline,
        items: l.items.iter().map(|item| match item {
            LineItem::Text(t) => LineItem::Text(remap_fragment(t, map, fonts)),
            LineItem::InlineBox { node, rect } => LineItem::InlineBox { node: map[node], rect: *rect },
            LineItem::Atomic { node } => LineItem::Atomic { node: map[node] },
        }).collect(),
    }
}

fn shift_subtree_y(tree: &mut PaintableTree, root: usize, dy: f32) {
    let mut stack = vec![root];
    while let Some(i) = stack.pop() {
        let n = &mut tree.nodes[i];
        n.border_box.y += dy;
        n.padding_box.y += dy;
        n.content_box.y += dy;
        n.overflow_rect.y += dy;
        for l in &mut n.lines {
            l.rect.y += dy;
            l.baseline = l.local_baseline + n.border_box.y;
            for item in &mut l.items {
                match item {
                    LineItem::Text(t) => t.rect.y = t.local_y + n.border_box.y,
                    LineItem::InlineBox { rect, .. } => rect.y += dy,
                    LineItem::Atomic { .. } => {}
                }
            }
        }
        n.edit_rare_if_some(|rare| {
            if let Some(m) = rare.marker.as_mut() {
                m.rect.y += dy;
            }
            if let Some((_, r)) = rare.marker_image.as_mut() {
                r.y += dy;
            }
            for s in &mut rare.column_rules {
                s.rect.y += dy;
            }
            for r in &mut rare.column_boxes {
                r.y += dy;
            }
            for s in &mut rare.collapsed_edges {
                s.rect.y += dy;
            }
        });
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
        || ab.pos.z_index != bb.pos.z_index
        || ab.pos.order != bb.pos.order
        || ab.position != bb.position
        || ab.fx.mix_blend_mode != bb.fx.mix_blend_mode
        || ab.fx.isolation != bb.fx.isolation
        || ab.opacity_stacks() != bb.opacity_stacks()
        || ab.transform_style_preserve_3d() != bb.transform_style_preserve_3d()
        || ab.has_perspective() != bb.has_perspective()
        || ab.fx.backface_hidden != bb.fx.backface_hidden
        || ab.will_change(true) != bb.will_change(true)
        || transform_changed(ab, bb)
        || ab.is_scroll_container() != bb.is_scroll_container()
        || ab.clip_axes() != bb.clip_axes()
        || ab.fx.filter.is_empty() != bb.fx.filter.is_empty()
        || ab.fx.backdrop_filter.is_empty() != bb.fx.backdrop_filter.is_empty()
        || ab.ext.as_deref().and_then(|e| e.backdrop_filter_css.as_deref())
            != bb.ext.as_deref().and_then(|e| e.backdrop_filter_css.as_deref())
        || ab.ext.as_deref().and_then(|e| e.filter_css.as_deref())
            != bb.ext.as_deref().and_then(|e| e.filter_css.as_deref())
        || ab.fx.clip_path != bb.fx.clip_path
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
            ov = rect_union(ov, tree.coverage_under(ch, None));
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

fn generated_text_owners(node: &PaintNode) -> impl Iterator<Item = LayoutNodeId> + '_ {
    node.lines.iter().flat_map(|line| &line.items).filter_map(|item| match item {
        LineItem::Text(t) => t.node.filter(|id| id.0 >= PSEUDO_ID_BASE),
        _ => None,
    })
}

fn copy_fragment_geometry(dst: &mut PaintNode, src: &PaintNode, slots: &HashMap<usize, usize>, fonts: &[u32]) {
    dst.border_box = src.border_box;
    dst.padding_box = src.padding_box;
    dst.content_box = src.content_box;
    dst.overflow_rect = src.overflow_rect;
    dst.lines = src.lines.iter().map(|line| remap_line(line, slots, fonts)).collect();
    dst.edit_rare(|rare| {
        rare.copy_flow_from(src);
        rare.marker = src.marker().map(|m| remap_fragment(m, slots, fonts));
        rare.marker_image = src.marker_image();
        rare.column_rules = src.column_rules().to_vec();
        rare.column_boxes = src.column_boxes().to_vec();
    });
}

/// Moves the resolved offset transform (`offset-path`) out of `node`.
fn take_motion(node: &mut PaintNode) -> Option<Arc<TransformOp>> {
    let mut motion = None;
    node.edit_rare_if_some(|rare| motion = rare.motion.take());
    motion
}

fn blank_dead_node() -> PaintNode {
    PaintNode::blank()
}

/// Takes the box in slot `idx` out of the owner map, and out of the index when `gone`, keeping its scroll offset.
fn retire(
    tree: &mut PaintableTree,
    owners: &mut HashMap<LayoutNodeId, NodeId>,
    scrolls: &mut HashMap<LayoutNodeId, Point>,
    idx: usize,
    gone: bool,
) {
    let node = &tree.nodes[idx];
    for id in generated_text_owners(node) { owners.remove(&id); }
    let Some(id) = node.id else { return };
    if node.scroll_offset != Point::ZERO { scrolls.insert(id, node.scroll_offset); }
    if gone {
        tree.remove_index_if(id, idx);
        if id.0 >= PSEUDO_ID_BASE { owners.remove(&id); }
    }
}

/// Gives the boxes that are there again the scroll offsets they had. Returns those of them
/// that cannot scroll as far any more.
fn restore_scroll_offsets(tree: &mut PaintableTree, scrolls: HashMap<LayoutNodeId, Point>) -> Vec<LayoutNodeId> {
    scrolls.into_iter().filter(|&(id, offset)| tree.set_scroll_offset(id, offset).is_some_and(|clamped| clamped != offset))
        .map(|(id, _)| id).collect()
}

/// How many tree orders the boxes `nodes` of `tree`, the first of them on top, take.
fn order_span(tree: &PaintableTree, nodes: &[usize]) -> u32 {
    let order = |&i: &usize| tree.nodes[i].tree_order;
    nodes.first().map_or(0, |first| nodes.iter().map(order).max().unwrap_or(0) - order(first) + 1)
}

/// Moves the boxes after the `had` tree orders from `order` on to follow `has` of them.
fn resize_orders(tree: &mut PaintableTree, order: u32, had: u32, has: u32) {
    if had == has { return; }
    for n in tree.nodes.iter_mut().filter(|n| n.tree_order >= order + had) { n.tree_order = n.tree_order - had + has; }
}

/// Empties `slots`, sorted, whose boxes are retired, and drops those at the end of the tree.
/// Returns how many stay behind.
fn free(tree: &mut PaintableTree, mut slots: Vec<usize>) -> usize {
    for &dead in &slots { tree.nodes[dead] = blank_dead_node(); }
    while slots.last().is_some_and(|&last| last + 1 == tree.nodes.len()) {
        slots.pop();
        tree.nodes.pop();
    }
    slots.len()
}

/// Puts the boxes `nodes` of `sub`, parents before children, into `tree` under `parent`,
/// with the tree orders from `order` on. They take the retired `slots`, sorted, then new
/// ones, so a parent keeps a lower index than its children. Returns the first one's slot and how
/// many slots are left without a box.
#[allow(clippy::too_many_arguments)]
fn install(
    tree: &mut PaintableTree,
    owners: &mut HashMap<LayoutNodeId, NodeId>,
    pseudo_boxes: &mut crate::pseudo_element_js::PseudoBoxes,
    sub: &PaintableTree,
    nodes: &[usize],
    generated: Generated,
    slots: Vec<usize>,
    parent: Option<usize>,
    order: u32,
) -> (usize, usize) {
    let fonts: Vec<u32> = sub.font_table.iter().map(|f| intern(&mut tree.font_table, f)).collect();
    let mut free_slots = slots.into_iter();
    let mut map: HashMap<usize, usize> = HashMap::with_capacity(nodes.len());
    for &si in nodes {
        let slot = free_slots.next().unwrap_or_else(|| {
            tree.nodes.push(blank_dead_node());
            tree.nodes.len() - 1
        });
        map.insert(si, slot);
    }
    let mut indexed_ids: HashSet<LayoutNodeId> = HashSet::new();
    let mut used_owner_ids: HashSet<LayoutNodeId> = HashSet::new();
    for &si in nodes {
        let oi = map[&si];
        let sn = &sub.nodes[si];
        let mut node = sn.clone();
        node.parent = if si == nodes[0] { parent } else { sn.parent.and_then(|p| map.get(&p).copied()) };
        if let Some(p) = sn.stacking_parent() { node.set_stacking_parent(Some(map[&p])); }
        node.children = sn.children.iter().map(|c| map[c]).collect();
        node.tree_order = order + (sn.tree_order - sub.nodes[nodes[0]].tree_order);
        copy_fragment_geometry(&mut node, sn, &map, &fonts);
        used_owner_ids.extend(generated_text_owners(&node));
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
    tree.install_float_contexts(sub, &map);
    owners.extend(generated.owners.into_iter().filter(|(id, _)| used_owner_ids.contains(id)));
    pseudo_boxes.extend(generated.pseudo_boxes);
    if !sub.out_of_flow_nodes.is_empty() {
        tree.out_of_flow_nodes.extend(sub.out_of_flow_nodes.iter().filter_map(|i| map.get(i).copied()));
        tree.out_of_flow_nodes.sort_unstable();
    }
    (map[&nodes[0]], free(tree, free_slots.collect()))
}

/// Splices every staged subtree into `tree` (supporting both 1-to-1 and dynamic child splices,
/// plus normal-flow vertical sibling shifts). Returns
/// `(invalidate_index, added_dead, clamped_scrollers)`.
fn commit(
    tree: &mut PaintableTree,
    owners: &mut HashMap<LayoutNodeId, NodeId>,
    pseudo_boxes: &mut crate::pseudo_element_js::PseudoBoxes,
    staged: Vec<Staged>,
) -> (bool, usize, Vec<LayoutNodeId>) {
    let mut invalidate_index = false;
    let mut added_dead = 0usize;

    // Phase 1: capture all non-zero scroll offsets across the ENTIRE batch (so moving a scroller
    // between two spliced containers preserves its scroll position) and remove all old descendant
    // index/owner entries BEFORE inserting new entries.
    let mut all_scrolls: HashMap<LayoutNodeId, Point> = HashMap::new();
    for s in &staged {
        match &s.splice {
            Splice::Matched(pairs) => for &(_, idx) in pairs { retire(tree, owners, &mut all_scrolls, idx, false); },
            Splice::Replace { old_desc, .. } => {
                retire(tree, owners, &mut all_scrolls, s.cand, false);
                for &idx in old_desc { retire(tree, owners, &mut all_scrolls, idx, true); }
            }
        }
    }

    // Phase 2: write each staged subtree into `tree`, updating `index`, `owners`, and vertical shifts.
    for mut s in staged {
        match s.splice {
            Splice::Matched(remap) => {
                let fonts: Vec<u32> = s.sub.font_table.iter().map(|f| intern(&mut tree.font_table, f)).collect();
                let map: HashMap<usize, usize> = remap.iter().copied().collect();
                for &(si, oi) in &remap {
                    let parent_is_fg = tree.nodes[oi].parent.is_some_and(|p| matches!(
                        tree.nodes[p].style.box_style.display,
                        Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
                    ));
                    // A descendant's offset path resolves against its parent in the subtree.
                    let motion = (si != s.sub_root).then(|| take_motion(&mut s.sub.nodes[si]));
                    let (sn, on) = (&s.sub.nodes[si], &mut tree.nodes[oi]);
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
                    if si != s.sub_root {
                        on.set_growing_flex_row(sn.growing_flex_row());
                    }
                    copy_fragment_geometry(on, sn, &map, &fonts);
                    on.edit_rare(|rare| {
                        if let Some(motion) = motion {
                            rare.motion = motion;
                        }
                        if si != s.sub_root {
                            rare.trimmed_margins = sn.trimmed_margins();
                        }
                        rare.intrinsic_size = sn.intrinsic_size();
                        rare.grid_tracks = sn.grid_tracks().cloned();
                        rare.grid_all_tracks = sn.grid_all_tracks().cloned();
                        rare.grid_explicit_range = sn.grid_explicit_range().cloned();
                    });
                    on.content = sn.content.clone();
                    on.inline_parent_id = sn.inline_parent_id;
                }
            }
            Splice::Replace { old_desc, sub_nodes, generated } => {
                let cand = &mut tree.nodes[s.cand];
                // The root's offset path resolves against a containing block outside the subtree.
                let (parent, order, growing, motion) = (cand.parent, cand.tree_order, cand.growing_flex_row(), take_motion(cand));
                let mut slots = old_desc;
                slots.push(s.cand);
                slots.sort_unstable();
                if slots.iter().any(|&i| i != s.cand && tree.nodes[i].style.is_out_of_flow()) {
                    tree.out_of_flow_nodes.retain(|i| *i == s.cand || slots.binary_search(i).is_err());
                }
                let (had, has) = (order_span(tree, &slots), order_span(&s.sub, &sub_nodes));
                resize_orders(tree, order, had, has);
                let (root, dead) = install(tree, owners, pseudo_boxes, &s.sub, &sub_nodes, generated, slots, parent, order);
                tree.nodes[root].set_growing_flex_row(growing);
                tree.nodes[root].edit_rare(|rare| rare.motion = motion);
                added_dead += dead;
                // Dynamic child topology changed `children` vectors; invalidate PaintIndex so BVH & flags stay exact.
                invalidate_index = true;
            }
        }
        if let Some(real) = s.real_style {
            tree.nodes[s.cand].style = real;
        }
        if matches!(s.ancestors, AncestorUpdate::None) { continue; }
        invalidate_index = true;
        if let AncestorUpdate::Shift(plan) = s.ancestors {
            for step in &plan.steps {
                let siblings: Vec<usize> = tree.nodes[step.parent].children[step.child_pos + 1..].to_vec();
                for sib in siblings {
                    if !tree.is_viewport_fixed(sib) { shift_subtree_y(tree, sib, plan.dy); }
                }
                if !step.fixed_height {
                    let pn = &mut tree.nodes[step.parent];
                    pn.border_box.height += plan.dy;
                    pn.padding_box.height += plan.dy;
                    pn.content_box.height += plan.dy;
                }
            }
        }
        refresh_overflow_up(tree, s.cand);
    }
    // Phase 3: restore saved scroll offsets once every destination entry exists in `tree`.
    (invalidate_index, added_dead, restore_scroll_offsets(tree, all_scrolls))
}

#[cfg(test)]
#[path = "relayout_local_tests.rs"]
mod tests;
