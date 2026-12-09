#![forbid(unsafe_code)]
//! Targeted `:hover` invalidation and paint-only incremental hover style patching.
//!
//! Avoids full-document `compute_styles` + `compute_layout` storms when hovering
//! elements during wheel scrolling or mouse movement:
//! 1. [`HoverFilter`] keys the compounds that carry `:hover` (also inside
//!    `:is()`/`:where()`/`:not()`, by attribute, and split by how far a sibling
//!    combinator carries them). Hovering elements that cannot match any `:hover`
//!    selector does 0 style and 0 layout work.
//! 2. When one *can* match, [`try_fast_hover_update`] restyles only the hovered
//!    elements' subtrees and the siblings their rules reach (table and list hints,
//!    container queries and the ancestor bloom filter included, on pages with shadow
//!    trees elsewhere too). Paint-only changes, and paint-only transitions they
//!    start, patch `WebHost::styles` and the `PaintableTree` in place: no layout.

use crate::anim_patch::{effect_nodes, reconcile_paint_only_transitions};
use crate::js_host::WebHost;
use crate::style_inval::{next_element_sibling, prev_element_sibling, HoverFilter, HoverImpact, PseudoFilters, TrackedPseudo};
use crate::style_patch::{commit_paint_only_updates, recompute_subtrees, NodeStyleUpdate, SubtreeRestyleResult, MAX_PATCH_SUBTREE_NODES};
use makepad_web_dom::{Dom, NodeData, NodeId, PseudoState};
use std::collections::HashSet;

/// `roots` without duplicates and without a root inside another one.
pub(crate) fn minimal_roots(dom: &Dom, mut roots: Vec<NodeId>) -> Vec<NodeId> {
    let mut seen = HashSet::new();
    roots.retain(|&r| seen.insert(r));
    PseudoCandidates { nodes: roots, seen }.into_roots(dom)
}

/// Restyles `roots` and their subtrees and applies the result when it only
/// repaints: the styles, the transitions it starts and the laid-out tree.
/// Returns `false`, having changed nothing, when a full restyle is needed.
pub(crate) fn apply_paint_only_restyle(host: &mut WebHost, roots: &[NodeId]) -> bool {
    let _lang = host.page.lang_scope();
    match recompute_subtrees(host, roots) {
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
        SubtreeRestyleResult::NeedsLayout { .. } | SubtreeRestyleResult::FallbackFullRestyle => false,
    }
}

/// Applies an incremental restyle for `roots`, handling `NoChange`, `PaintOnly`, and
/// `NeedsLayout` (stashing local layout roots or applying styles when full layout is
/// already pending). Returns `false` when only a full restyle is exact.
pub(crate) fn apply_incremental_restyle(host: &mut WebHost, roots: &[NodeId]) -> bool {
    let _lang = host.page.lang_scope();
    match recompute_subtrees(host, roots) {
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
            let anim = &host.animations;
            let effects: HashSet<NodeId> = effect_nodes(anim).collect();
            let dom = &host.page.dom;
            let animated = updates.iter().any(|u| {
                u.old_style.box_style.anim.is_some()
                    || u.new_style.box_style.anim.is_some()
                    || anim.animated_nodes.contains(&u.node)
                    || host.base_styles.elements.contains_key(&u.node)
                    || (!effects.is_empty() && std::iter::once(u.node).chain(dom.ancestors(u.node)).any(|a| effects.contains(&a)))
            });
            if animated {
                return false;
            }
            let n = updates.len() as u32;
            if host.dirty.layout {
                let nodes: Vec<NodeId> = updates.iter().map(|u| u.node).collect();
                for u in updates {
                    host.styles.insert_element(u.node, u.new_style);
                }
                host.register_background_images_for(&nodes);
                crate::tree_build::carousel::request_list_style_images_for(host, &nodes);
                host.sync_document_fonts_if_unloaded();
                host.sub.devtools.frame_accum.style_dirty_count =
                    host.sub.devtools.frame_accum.style_dirty_count.saturating_add(n);
                return true;
            }
            let (paint, layout): (Vec<NodeStyleUpdate>, Vec<NodeStyleUpdate>) = updates.into_iter().partition(|u| u.paint_only);
            if !paint.is_empty() && !commit_paint_only(host, paint) {
                return false;
            }
            let nodes: Vec<NodeId> = layout.iter().map(|u| u.node).collect();
            for u in layout {
                host.styles.insert_element(u.node, u.new_style);
            }
            host.register_background_images_for(&nodes);
            crate::tree_build::carousel::request_list_style_images_for(host, &nodes);
            host.sync_document_fonts_if_unloaded();
            for r in layout_roots {
                if !host.dirty.local_layout_roots.contains(&r) {
                    host.dirty.local_layout_roots.push(r);
                }
            }
            host.sub.devtools.frame_accum.style_dirty_count =
                host.sub.devtools.frame_accum.style_dirty_count.saturating_add(n);
            true
        }
        SubtreeRestyleResult::FallbackFullRestyle => false,
    }
}

fn apply_styles_without_paint_patch(host: &mut WebHost, updates: Vec<NodeStyleUpdate>) -> bool {
    let animated = host.animations.has_effects() || updates.iter().any(|u| u.new_style.box_style.anim.is_some());
    if animated && !reconcile_paint_only_transitions(host, &updates, host.clock.anim_now()) {
        return false;
    }
    for u in updates {
        if let Some(base) = host.base_styles.elements.get_mut(&u.node) {
            *base = u.new_style.clone();
        }
        host.styles.insert_element(u.node, u.new_style);
    }
    true
}

/// Applies paint-only style updates: the transitions they start, the computed
/// styles and the laid-out tree. `false`, having changed nothing, when a
/// transition needs the full restyle.
pub(crate) fn commit_paint_only(host: &mut WebHost, updates: Vec<NodeStyleUpdate>) -> bool {
    let animated = host.animations.has_effects() || updates.iter().any(|u| u.new_style.box_style.anim.is_some());
    if animated && !reconcile_paint_only_transitions(host, &updates, host.clock.anim_now()) {
        return false;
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
            // No box (`display: contents`): its style still reaches its children's next restyle.
            None => {
                if let Some(base) = host.base_styles.elements.get_mut(&u.node) {
                    *base = u.new_style.clone();
                }
                host.styles.insert_element(u.node, u.new_style);
            }
        }
    }
    commit_paint_only_updates(host, &patches, &bounds_roots);
    true
}

/// Updates an interactive pseudo-state bit on `node`: skips bumping `Dom::generation()`
/// for main-document nodes, but bumps generation for child-frame documents so `frame_render`
/// detects the change and restyles the iframe.
pub(crate) fn set_pseudo_for_doc(dom: &mut Dom, main_doc: NodeId, node: NodeId, bit: PseudoState, on: bool) {
    if dom.subtree_root(node) == main_doc {
        dom.set_pseudo_state_direct(node, bit, on);
    } else {
        dom.set_pseudo_state(node, bit, on);
    }
}

/// All element nodes in `node`'s ancestor chain, crossing assigned `<slot>`s and shadow
/// host boundaries, matching `:focus-within` membership.
pub(crate) fn focus_within_chain(dom: &Dom, shadow: &crate::shadow_js::DocumentShadow, node: NodeId) -> Vec<NodeId> {
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if !visited.insert(n) {
            continue;
        }
        if dom.element_data(n).is_some() {
            chain.push(n);
        }
        let parent_sr = dom.parent(n).and_then(|p| dom.shadow_root(p));
        let assigned_slot = match parent_sr {
            Some(sr) if shadow.manual_roots.contains(&sr) => shadow.manual_assigned_slot(dom, n),
            Some(_) => dom.assigned_slot(n),
            None => None,
        };
        if let Some(slot) = assigned_slot {
            stack.push(slot);
        }
        if let Some(p) = dom.parent(n).or_else(|| dom.shadow_host(n)) {
            stack.push(p);
        }
    }
    chain
}

/// Clears `FOCUS` on `old` and `FOCUS_WITHIN` on every node previously marked in
/// `host.input.focus_within`. Returns the nodes whose `FOCUS_WITHIN` bit was cleared.
pub(crate) fn clear_focus_pseudo(host: &mut WebHost, old: NodeId) -> Vec<NodeId> {
    let main_doc = host.page.doc;
    host.page.dom.set_focus_within_tracked(true);
    set_pseudo_for_doc(&mut host.page.dom, main_doc, old, PseudoState::FOCUS, false);
    let prev = std::mem::take(&mut host.input.focus_within);
    for &n in &prev {
        set_pseudo_for_doc(&mut host.page.dom, main_doc, n, PseudoState::FOCUS_WITHIN, false);
    }
    prev
}

/// Sets `FOCUS` on `new` and `FOCUS_WITHIN` on its ancestor chain (crossing slots and shadow
/// boundaries). Returns the marked chain.
pub(crate) fn set_focus_pseudo(host: &mut WebHost, new: NodeId) -> Vec<NodeId> {
    let main_doc = host.page.doc;
    host.page.dom.set_focus_within_tracked(true);
    set_pseudo_for_doc(&mut host.page.dom, main_doc, new, PseudoState::FOCUS, true);
    let chain = focus_within_chain(&host.page.dom, &host.shadow, new);
    for &n in &chain {
        set_pseudo_for_doc(&mut host.page.dom, main_doc, n, PseudoState::FOCUS_WITHIN, true);
    }
    host.input.focus_within = chain.clone();
    chain
}

/// Recomputes cached `FOCUS_WITHIN` bits for the currently focused element (if any) after a
/// DOM/shadow tree or slot-assignment change. No-op when the live chain already matches,
/// preventing repeated DOM generation bumps for shadow/iframe focus on full restyles.
pub(crate) fn refresh_focus_within(host: &mut WebHost) {
    let new_chain = match host.input.focus {
        Some(focused) if host.is_in_active_doc(focused) => {
            focus_within_chain(&host.page.dom, &host.shadow, focused)
        }
        _ => Vec::new(),
    };
    if new_chain == host.input.focus_within {
        return;
    }
    let main_doc = host.page.doc;
    let prev = std::mem::replace(&mut host.input.focus_within, new_chain);
    for &n in prev.iter().filter(|n| !host.input.focus_within.contains(n)) {
        set_pseudo_for_doc(&mut host.page.dom, main_doc, n, PseudoState::FOCUS_WITHIN, false);
    }
    for &n in host.input.focus_within.iter().filter(|n| !prev.contains(n)) {
        set_pseudo_for_doc(&mut host.page.dom, main_doc, n, PseudoState::FOCUS_WITHIN, true);
    }
}

/// True when the cached `FOCUS_WITHIN` chain no longer matches the focused node's live ancestry
/// (e.g. after detaching the focused element, moving a shadow host, or changing slot assignment).
pub(crate) fn focus_within_is_stale(host: &WebHost) -> bool {
    let Some(focused) = host.input.focus else {
        return !host.input.focus_within.is_empty();
    };
    if !host.is_in_active_doc(focused) {
        return true;
    }
    focus_within_chain(&host.page.dom, &host.shadow, focused) != host.input.focus_within
}

fn ensure_filters(host: &mut WebHost) -> &PseudoFilters {
    if host.paint_cache.pseudo_filters.is_none() {
        host.paint_cache.pseudo_filters = Some(PseudoFilters::build(&host.page.sheets, &host.shadow));
    }
    host.paint_cache.pseudo_filters.as_ref().expect("filters built")
}

/// Returns `false` if any node in `nodes` belongs to another document (iframe) or a shadow tree.
fn all_in_main_doc(dom: &Dom, doc: NodeId, nodes: &[NodeId]) -> bool {
    for &n in nodes {
        if dom.element_data(n).is_none() {
            continue;
        }
        let root = dom.subtree_root(n);
        if root != doc {
            let other_doc = matches!(dom.node(root).map(|r| &r.data), Some(NodeData::Document { .. }));
            if dom.shadow_host(root).is_some() || other_doc {
                return false;
            }
        }
    }
    true
}

fn blocks_shadow_pseudo_fast_path(dom: &Dom, filters: &PseudoFilters, kind: TrackedPseudo, changed: &[NodeId]) -> bool {
    let keys = &filters.part_host_keys[kind as usize];
    filters.part_nonlocal[kind as usize] || filters.has_shadow_nonlocal_pseudo
        || (!keys.is_empty() && changed.iter().any(|&n|
            dom.shadow_root(n).is_some() && dom.element_data(n).is_some_and(|e| keys.matches(e))
        ))
        || (filters.has_shadow_host_or_slotted_pseudo && changed.iter().any(|&n|
            dom.shadow_root(n).is_some() || dom.parent(n).and_then(|p| dom.shadow_root(p)).is_some()
        ))
}

#[derive(Default)]
struct PseudoCandidates {
    nodes: Vec<NodeId>,
    seen: HashSet<NodeId>,
}

impl PseudoCandidates {
    fn into_roots(mut self, dom: &Dom) -> Vec<NodeId> {
        self.nodes.retain(|&n| !dom.ancestors(n).any(|a| self.seen.contains(&a)));
        self.nodes
    }

    fn push(&mut self, node: NodeId) -> bool {
        if self.seen.insert(node) {
            self.nodes.push(node);
        }
        self.nodes.len() <= MAX_PATCH_SUBTREE_NODES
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

fn dispatch_pseudo_candidates(host: &mut WebHost, candidates: PseudoCandidates, allow_local_layout: bool) -> bool {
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
        for n in candidates.nodes {
            if !host.dirty.pseudo_nodes.contains(&n) {
                host.dirty.pseudo_nodes.push(n);
            }
        }
        return host.dirty.pseudo_nodes.len() <= MAX_PATCH_SUBTREE_NODES;
    }
    let roots = candidates.into_roots(&host.page.dom);
    if allow_local_layout {
        apply_incremental_restyle(host, &roots)
    } else if host.dirty.layout_pending() {
        for n in roots {
            if !host.dirty.pseudo_nodes.contains(&n) {
                host.dirty.pseudo_nodes.push(n);
            }
        }
        host.dirty.pseudo_nodes.len() <= MAX_PATCH_SUBTREE_NODES
    } else {
        apply_paint_only_restyle(host, &roots)
    }
}

/// Attempts to handle a hover chain change without a full-document restyle/relayout.
/// Returns `true` if completely handled, or `false` to fall back to `host.dirty.style = true`.
pub(crate) fn try_fast_hover_update(host: &mut WebHost, changed: &[NodeId]) -> bool {
    if !host.page.traits.hover || changed.is_empty() {
        return true;
    }
    if !host.page.pictures.carousel.is_empty() || host.input.carousel.has_groups() {
        return false;
    }
    if !all_in_main_doc(&host.page.dom, host.page.doc, changed) {
        return false;
    }
    let _ = ensure_filters(host);
    let filters = host.paint_cache.pseudo_filters.as_ref().expect("filters built");
    if blocks_shadow_pseudo_fast_path(&host.page.dom, filters, TrackedPseudo::Hover, changed) {
        return false;
    }
    let mut candidates = PseudoCandidates::default();
    if !collect_filter_candidates(&host.page.dom, &filters.hover, changed, &mut candidates) {
        return false;
    }
    dispatch_pseudo_candidates(host, candidates, false)
}

/// Attempts to handle an `:active` chain change without a full-document restyle/relayout.
pub(crate) fn try_fast_active_update(host: &mut WebHost, changed: &[NodeId]) -> bool {
    if !host.page.traits.active || changed.is_empty() {
        return true;
    }
    if !host.page.pictures.carousel.is_empty() || host.input.carousel.has_groups() {
        return false;
    }
    if !all_in_main_doc(&host.page.dom, host.page.doc, changed) {
        return false;
    }
    let _ = ensure_filters(host);
    let filters = host.paint_cache.pseudo_filters.as_ref().expect("filters built");
    if blocks_shadow_pseudo_fast_path(&host.page.dom, filters, TrackedPseudo::Active, changed) {
        return false;
    }
    let mut candidates = PseudoCandidates::default();
    if !collect_filter_candidates(&host.page.dom, &filters.active, changed, &mut candidates) {
        return false;
    }
    dispatch_pseudo_candidates(host, candidates, true)
}

/// Attempts to handle a `:focus` / `:focus-within` change without a full-document restyle/relayout.
pub(crate) fn try_fast_focus_update(host: &mut WebHost, focus_changed: &[NodeId], within_changed: &[NodeId]) -> bool {
    if focus_changed.is_empty() && within_changed.is_empty() {
        return true;
    }
    if !host.page.pictures.carousel.is_empty() || host.input.carousel.has_groups() {
        return false;
    }
    if !all_in_main_doc(&host.page.dom, host.page.doc, focus_changed)
        || !all_in_main_doc(&host.page.dom, host.page.doc, within_changed)
    {
        return false;
    }
    let _ = ensure_filters(host);
    let filters = host.paint_cache.pseudo_filters.as_ref().expect("filters built");
    if blocks_shadow_pseudo_fast_path(&host.page.dom, filters, TrackedPseudo::Focus, focus_changed)
        || blocks_shadow_pseudo_fast_path(&host.page.dom, filters, TrackedPseudo::FocusWithin, within_changed)
    {
        return false;
    }
    let mut candidates = PseudoCandidates::default();
    if !collect_filter_candidates(&host.page.dom, &filters.focus, focus_changed, &mut candidates) {
        return false;
    }
    if !collect_filter_candidates(&host.page.dom, &filters.focus_within, within_changed, &mut candidates) {
        return false;
    }
    dispatch_pseudo_candidates(host, candidates, true)
}

/// Restyles any queued interactive pseudo-state roots after `reconcile_dom`,
/// falling back to `host.dirty.style = true` if needed.
pub(crate) fn drain_pseudo_nodes(host: &mut WebHost) {
    let nodes = std::mem::take(&mut host.dirty.pseudo_nodes);
    if nodes.is_empty() {
        return;
    }
    let roots = minimal_roots(&host.page.dom, nodes);
    if !apply_incremental_restyle(host, &roots) {
        host.dirty.style = true;
    }
}

#[cfg(test)]
#[path = "hover_fast_tests.rs"]
pub(crate) mod tests;
