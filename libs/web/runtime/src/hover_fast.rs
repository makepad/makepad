#![forbid(unsafe_code)]
//! Targeted `:hover` invalidation and paint-only incremental hover style patching.
//!
//! Avoids full-document `compute_styles` + `compute_layout` storms when hovering
//! elements during wheel scrolling or mouse movement:
//! 1. [`HoverFilter`] keys the compounds that carry `:hover` (also inside
//!    `:is()`/`:where()`/`:not()`, by attribute, and split by how far a sibling
//!    combinator carries them). Hovering elements that cannot match any `:hover`
//!    selector does 0 style and 0 layout work.
//! 2. When one *can* match, [`crate::interaction::state_changed`] restyles only the hovered elements'
//!    subtrees and the siblings their rules reach, in the page, a frame or a shadow
//!    tree alike; `:active`, `:focus` and `:focus-within` too. Paint-only changes, and paint-only transitions they
//!    start, patch `WebHost::styles` and the `PaintableTree` in place: no layout.
//!    Geometry changes lay out only their subtrees, in place, with the transitions
//!    they start (of any property) sampled into the styles that layout reads.

use crate::anim_patch::reconcile_transitions;
use crate::js_host::WebHost;
pub(crate) use crate::interaction::{clear_focus, focus_within_is_stale, give_focus, refresh_focus_within, unhover_subtree};
use crate::interaction::TrackedPseudo;
use crate::style_inval::{next_element_sibling, prev_element_sibling, HoverFilter, HoverImpact, PseudoFilters, TRACKED};
use crate::style_patch::{commit_paint_only_updates, patch_budget, NodeStyleUpdate};
use crate::style_restyle::{recompute_structural_subtrees, recompute_subtrees, ChildListChange, Restyled, SubtreeRestyleResult};
use makepad_web_css::ComputedStyle;
use makepad_web_dom::{Dom, NodeId};
use std::collections::HashSet;
use std::sync::Arc;

/// `roots` without duplicates and without a root inside another one.
pub(crate) fn minimal_roots(dom: &Dom, mut roots: Vec<NodeId>) -> Vec<NodeId> {
    let mut seen = HashSet::new();
    roots.retain(|&r| seen.insert(r));
    PseudoCandidates { budget: roots.len(), nodes: roots, seen }.into_roots(dom)
}

/// Restyles `roots` and their subtrees and applies the result when it only
/// repaints: the styles, the transitions it starts and the laid-out tree.
/// Returns `false`, having changed nothing, when a full restyle is needed.
#[cfg(test)]
pub(crate) fn apply_paint_only_restyle(host: &mut WebHost, roots: &[NodeId]) -> bool {
    let Restyled { result, svgs, rest } = recompute_subtrees(host, roots, None);
    let applied = rest.is_empty() && match result {
        SubtreeRestyleResult::NoChange => true,
        SubtreeRestyleResult::PaintOnly(updates) => {
            let n = updates.len() as u32;
            if commit_paint_only(host, updates) {
                host.sub.devtools.frame_accum.style_dirty_count =
                    host.sub.devtools.frame_accum.style_dirty_count.saturating_add(n);
                true
            } else {
                false
            }
        }
        SubtreeRestyleResult::NeedsLayout { .. } => false,
    };
    if applied {
        sync_restyled_svgs(host, &svgs);
    }
    applied
}

/// A relational selector can extend an attribute change to an ancestor and
/// to siblings beside it. Only reuse clean interiors if all the edits are
/// below one untouched root. Direct interactive states bypass the DOM marks.
pub(crate) fn apply_incremental_restyle(host: &mut WebHost, roots: &[NodeId]) -> bool {
    let dom = &host.page.dom;
    let mut dirty = roots.iter().copied().filter(|&n| dom.dirty_bits(n) != 0);
    let parent = dirty.next().filter(|&n| dom.dirty_bits(n) == makepad_web_dom::DIRTY_DESCENDANTS
        && dirty.next().is_none() && host.dirty.pseudo_nodes.is_empty()
        && !host.engine.has_style_queries() && host.shadow.shadow_engines.values().next().is_none()
        && dom.element_data(n).is_some_and(|e| e.ns == makepad_web_dom::Namespace::Html
            && !e.is_html("html") && !e.is_html("body") && !e.is_html("slot") && e.shadow_root.is_none())
        && host.paint_cache.attr_invalidator.as_ref().is_some_and(|inv| !inv.structural_descendants.crosses(dom, n)));
    apply_restyle(host, roots, parent)
}

/// Applies an incremental restyle for `roots`, handling `NoChange`, `PaintOnly`, and
/// `NeedsLayout` (stashing local layout roots or applying styles when full layout is
/// already pending), and rebuilds the inline `<svg>`s it reached. Returns `false`
/// when only a full restyle is exact.
fn apply_restyle(host: &mut WebHost, roots: &[NodeId], parent: Option<NodeId>) -> bool {
    let Restyled { result, svgs, rest } = recompute_subtrees(host, roots, parent);
    if !commit_restyle(host, result) { return false; }
    sync_restyled_svgs(host, &svgs);
    let change = parent.filter(|p| rest.contains(p)).map(|parent| ChildListChange { parent, edits: &[], only_structure: false });
    rest.is_empty() || recompute_structural_subtrees(host, &rest, change)
}

/// Rebuilds the sources of the inline `<svg>`s a committed restyle reached; one whose
/// picture came or went lays out again, as its box names the picture.
fn sync_restyled_svgs(host: &mut WebHost, svgs: &[NodeId]) {
    if svgs.is_empty() {
        return;
    }
    let handles: Vec<_> = svgs.iter().map(|n| host.page.pictures.svgs.get(n).map(|&(h, _)| h)).collect();
    crate::svg_embed::sync_inline_svgs_incremental(host, svgs);
    for (&n, old) in svgs.iter().zip(handles) {
        if host.page.pictures.svgs.get(&n).map(|&(h, _)| h) != old && !host.dirty.layout && !host.dirty.local_layout_roots.contains(&n) {
            host.dirty.local_layout_roots.push(n);
        }
    }
}

fn commit_restyle(host: &mut WebHost, result: SubtreeRestyleResult) -> bool {
    match result {
        SubtreeRestyleResult::NoChange => true,
        SubtreeRestyleResult::PaintOnly(updates) => {
            let n = updates.len() as u32;
            let ok = if host.dirty.layout {
                apply_styles_without_paint_patch(host, updates)
            } else {
                commit_paint_only(host, updates)
            };
            if ok {
                host.sub.devtools.frame_accum.style_dirty_count =
                    host.sub.devtools.frame_accum.style_dirty_count.saturating_add(n);
            }
            ok
        }
        SubtreeRestyleResult::NeedsLayout { updates, layout_roots } => {
            // Layout runs for the changed elements: their transitions may move geometry, and
            // the next sample puts them into the styles it reads (`sample_animations_incremental`).
            if animates(host, &updates) && !reconcile_transitions(host, &updates, host.clock.anim_now(), true) {
                return false;
            }
            host.page.note_layout_changes(updates.iter().map(|u| u.node));
            host.page.scroll_state.anchoring.note_flow(updates.iter().map(|u| (u.node, &u.old_style, &u.new_style)));
            let n = updates.len() as u32;
            if host.dirty.layout {
                let nodes: Vec<NodeId> = updates.iter().map(|u| u.node).collect();
                for u in updates {
                    set_base_style(host, u.node, Arc::new(u.new_style));
                }
                host.register_background_images_for(&nodes);
                crate::tree_build::carousel::request_list_style_images_for(host, &nodes);
                host.sync_fonts_of_styles(&nodes);
                host.sub.devtools.frame_accum.style_dirty_count =
                    host.sub.devtools.frame_accum.style_dirty_count.saturating_add(n);
                return true;
            }
            let (paint, layout): (Vec<NodeStyleUpdate>, Vec<NodeStyleUpdate>) = updates.into_iter().partition(|u| u.paint_only);
            patch_paint_only(host, paint);
            let nodes: Vec<NodeId> = layout.iter().map(|u| u.node).collect();
            for u in layout {
                set_base_style(host, u.node, Arc::new(u.new_style));
            }
            host.register_background_images_for(&nodes);
            crate::tree_build::carousel::request_list_style_images_for(host, &nodes);
            host.sync_fonts_of_styles(&nodes);
            crate::style_inval::push_unique(&mut host.dirty.local_layout_roots, layout_roots);
            host.sub.devtools.frame_accum.style_dirty_count =
                host.sub.devtools.frame_accum.style_dirty_count.saturating_add(n);
            true
        }
    }
}

/// Whether `updates` may start or retarget a transition, or show under an effect: their
/// transitions need reconciling and their base styles keeping. With no effect running,
/// an element that declares none starts none.
fn animates(host: &WebHost, updates: &[NodeStyleUpdate]) -> bool {
    host.animations.has_effects() || updates.iter().any(|u| u.new_style.box_style.anim.is_some())
}

/// Takes `style` as the element's base style: the shown one, and its base when it has one
/// (an animation sample restores from it). One allocation for both maps.
pub(crate) fn set_base_style(host: &mut WebHost, node: NodeId, style: Arc<ComputedStyle>) {
    if let Some(base) = host.base_styles.elements.get_arc_mut(&node) {
        *base = Arc::clone(&style);
    }
    host.styles.insert_element_arc(node, style);
}

fn apply_styles_without_paint_patch(host: &mut WebHost, updates: Vec<NodeStyleUpdate>) -> bool {
    if animates(host, &updates) && !reconcile_transitions(host, &updates, host.clock.anim_now(), false) {
        return false;
    }
    for u in updates {
        set_base_style(host, u.node, Arc::new(u.new_style));
    }
    true
}

/// Applies paint-only style updates: the transitions they start, the computed
/// styles and the laid-out tree. `false`, having changed nothing, when a
/// transition needs the full restyle.
pub(crate) fn commit_paint_only(host: &mut WebHost, updates: Vec<NodeStyleUpdate>) -> bool {
    if animates(host, &updates) && !reconcile_transitions(host, &updates, host.clock.anim_now(), false) {
        return false;
    }
    patch_paint_only(host, updates);
    true
}

/// Patches paint-only style updates whose transitions are reconciled into the computed
/// styles and the laid-out tree.
fn patch_paint_only(host: &mut WebHost, updates: Vec<NodeStyleUpdate>) {
    if updates.is_empty() {
        return;
    }
    let mut patches = Vec::with_capacity(updates.len());
    let mut bounds_roots = Vec::new();
    for u in updates {
        match u.paint_idx {
            Some(idx) => {
                if u.bounds_changed && !bounds_roots.contains(&idx) {
                    bounds_roots.push(idx);
                }
                patches.push((u.node, idx, u.new_style, u.text_or_deco_changed));
            }
            // No paint box (hidden element or SVG interior).
            None => {
                if let Some(base) = host.base_styles.elements.get_mut(&u.node) {
                    *base = u.new_style.clone();
                }
                host.styles.insert_element(u.node, u.new_style);
            }
        }
    }
    commit_paint_only_updates(host, &patches, &bounds_roots);
}

fn ensure_filters(host: &mut WebHost) -> &PseudoFilters {
    if host.paint_cache.pseudo_filters.is_none() {
        host.paint_cache.pseudo_filters = Some(PseudoFilters::build(&host.page.sheets, &host.shadow));
    }
    host.paint_cache.pseudo_filters.as_ref().expect("filters built")
}

struct PseudoCandidates {
    budget: usize,
    nodes: Vec<NodeId>,
    seen: HashSet<NodeId>,
}

impl PseudoCandidates {
    fn new(host: &WebHost) -> Self {
        Self { budget: patch_budget(&host.styles), nodes: Vec::new(), seen: HashSet::new() }
    }

    fn into_roots(mut self, dom: &Dom) -> Vec<NodeId> {
        self.nodes.retain(|&n| !crate::relayout_local::flat_ancestors(dom, n).any(|a| self.seen.contains(&a)));
        self.nodes
    }

    fn push(&mut self, node: NodeId) -> bool {
        if self.seen.insert(node) {
            self.nodes.push(node);
        }
        self.nodes.len() <= self.budget
    }

    fn push_impact(&mut self, dom: &Dom, node: NodeId, impact: HoverImpact) -> bool {
        match impact {
            HoverImpact::None => true,
            HoverImpact::FullDocument => false,
            HoverImpact::Subtree => self.push(node),
            HoverImpact::NextSibling => self.push(node) && next_element_sibling(dom, node).is_none_or(|s| self.push(s)),
            HoverImpact::SubsequentSiblings => std::iter::successors(Some(node), |&s| next_element_sibling(dom, s))
                .all(|s| self.push(s)),
        }
    }

    fn push_anchor_and_siblings(&mut self, dom: &Dom, filter: &HoverFilter, anc: NodeId) -> bool {
        let e = dom.element_data(anc).expect("matched an element anchor");
        let impact = if filter.has_anchor_subseq_sibling_keys.matches(e) {
            HoverImpact::SubsequentSiblings
        } else if filter.has_anchor_next_sibling_keys.matches(e) {
            HoverImpact::NextSibling
        } else {
            HoverImpact::Subtree
        };
        self.push_impact(dom, anc, impact)
    }
}

fn collect_filter_candidates(dom: &Dom, filter: &HoverFilter, changed: &[NodeId], out: &mut PseudoCandidates) -> bool {
    if filter.has_nonlocal_hover {
        return false;
    }
    // Each walk ends when it joins a chain already scanned for the same kind of anchor.
    let mut scanned_ancestors = HashSet::new();
    let mut scanned_sibling_origins = HashSet::new();
    for &n in changed {
        if !out.push_impact(dom, n, filter.impact_of(dom, n)) {
            return false;
        }
        if !filter.has_parent_keys.is_empty() {
            if let Some(parent) = dom.parent(n) {
                if dom.element_data(parent).is_some_and(|e| filter.has_parent_keys.matches(e))
                    && !out.push_anchor_and_siblings(dom, filter, parent)
                {
                    return false;
                }
            }
        }
        if !filter.has_ancestor_keys.is_empty() {
            for anc in dom.ancestors(n) {
                if !scanned_ancestors.insert(anc) {
                    break;
                }
                if dom.element_data(anc).is_some_and(|e| filter.has_ancestor_keys.matches(e))
                    && !out.push_anchor_and_siblings(dom, filter, anc)
                {
                    return false;
                }
            }
        }
        if !filter.has_prev_sibling_keys.is_empty() {
            for anc in std::iter::once(n).chain(dom.ancestors(n)) {
                if !scanned_sibling_origins.insert(anc) {
                    break;
                }
                let mut prev = prev_element_sibling(dom, anc);
                while let Some(sib) = prev {
                    if dom.element_data(sib).is_some_and(|e| filter.has_prev_sibling_keys.matches(e))
                        && !out.push_anchor_and_siblings(dom, filter, sib)
                    {
                        return false;
                    }
                    prev = prev_element_sibling(dom, sib);
                }
            }
        }
    }
    true
}

/// Adds what the rules that reach into other trees restyle for a state change of `changed`: such
/// an element with all in it. `false` when their reach is not that.
fn collect_outer_candidates(dom: &Dom, filters: &PseudoFilters, kind: TrackedPseudo, changed: &[NodeId], out: &mut PseudoCandidates) -> bool {
    let i = kind as usize;
    !filters.part_nonlocal[i] && !filters.shadow_nonlocal[i] && changed.iter().all(|&n| {
        let is_host = dom.shadow_root(n).is_some();
        let read = filters.shadow_outer[i] && (is_host || dom.parent(n).is_some_and(|p| dom.shadow_root(p).is_some()))
            || is_host && dom.element_data(n).is_some_and(|e| filters.part_host_keys[i].matches(e));
        !read || out.push(n)
    })
}

/// Restyles the candidates' subtrees, laying out locally what changed geometry. With
/// `queue_while_layout_pending`, roots wait in `pseudo_nodes` for the pending layout.
fn dispatch_pseudo_candidates(host: &mut WebHost, candidates: PseudoCandidates, queue_while_layout_pending: bool) -> bool {
    if candidates.nodes.is_empty() {
        return true;
    }
    if host.dirty.style || !host.has_rendered_once || host.paint_tree.nodes.is_empty() {
        return false;
    }
    // If DOM mutations or engine/hint updates are pending, queue the affected roots
    // so `update_animated_styles` restyles them incrementally after `reconcile_dom`
    // instead of forcing a full document restyle.
    if host.dirty.engine
        || host.dirty.hints
        || host.page.generation != Some(host.page.dom.generation())
        || !host.dirty.attr_nodes.is_empty()
    {
        crate::style_inval::push_unique(&mut host.dirty.pseudo_nodes, candidates.nodes);
        return host.dirty.pseudo_nodes.len() <= patch_budget(&host.styles);
    }
    let roots = candidates.into_roots(&host.page.dom);
    if queue_while_layout_pending && host.dirty.layout_pending() {
        crate::style_inval::push_unique(&mut host.dirty.pseudo_nodes, roots);
        return host.dirty.pseudo_nodes.len() <= patch_budget(&host.styles);
    }
    apply_restyle(host, &roots, None)
}

/// Handles state changes of elements in the document in view, by [`TrackedPseudo`], without a
/// full restyle. `false`, having done nothing, when only that is exact.
pub(crate) fn try_fast_state_update(host: &mut WebHost, changed: &[Vec<NodeId>; 4]) -> bool {
    let hovered = !changed[TrackedPseudo::Hover as usize].is_empty();
    let read = [host.page.traits.hover, host.page.traits.active, true, true];
    let kinds: Vec<TrackedPseudo> = TRACKED.into_iter()
        .filter(|&kind| read[kind as usize] && !changed[kind as usize].is_empty()).collect();
    if kinds.is_empty() {
        return true;
    }
    if !host.page.pictures.carousel.is_empty() || host.input.carousel.has_groups() {
        return false;
    }
    let _ = ensure_filters(host);
    let filters = host.paint_cache.pseudo_filters.as_ref().expect("filters built");
    let mut candidates = PseudoCandidates::new(host);
    let dom = &host.page.dom;
    for kind in kinds {
        let nodes = &changed[kind as usize];
        if !collect_outer_candidates(dom, filters, kind, nodes, &mut candidates)
            || !collect_filter_candidates(dom, &filters.own_tree[kind as usize], nodes, &mut candidates)
        {
            return false;
        }
    }
    dispatch_pseudo_candidates(host, candidates, hovered)
}

/// Restyles any queued interactive pseudo-state roots after `reconcile_dom`,
/// falling back to `host.dirty.style = true` if needed.
pub(crate) fn drain_pseudo_nodes(host: &mut WebHost) {
    let nodes = std::mem::take(&mut host.dirty.pseudo_nodes);
    if nodes.is_empty() {
        return;
    }
    let roots = minimal_roots(&host.page.dom, nodes);
    if !apply_restyle(host, &roots, None) {
        host.dirty.style = true;
    }
}

/// [`try_fast_state_update`] for a change of `kind` on `nodes` of the page.
#[cfg(test)]
fn try_fast_update(host: &mut WebHost, kind: TrackedPseudo, nodes: &[NodeId]) -> bool {
    let mut changed: [Vec<NodeId>; 4] = Default::default();
    changed[kind as usize] = nodes.to_vec();
    try_fast_state_update(host, &changed)
}

#[cfg(test)]
pub(crate) fn try_fast_hover_update(host: &mut WebHost, nodes: &[NodeId]) -> bool {
    try_fast_update(host, TrackedPseudo::Hover, nodes)
}

#[cfg(test)]
#[path = "hover_fast_tests.rs"]
pub(crate) mod tests;
