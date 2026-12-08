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
#![forbid(unsafe_code)]

use crate::anim_patch::reconcile_paint_only_transitions;
use crate::js_host::WebHost;
use crate::style_inval::{next_element_sibling, HoverFilter, HoverImpact};
use crate::style_patch::{commit_paint_only_updates, recompute_subtrees, NodeStyleUpdate, SubtreeRestyleResult, MAX_PATCH_SUBTREE_NODES};
use makepad_web_dom::{Dom, NodeId};
use std::collections::HashSet;

/// `roots` without duplicates and without a root inside another one.
pub(crate) fn minimal_roots(dom: &Dom, mut roots: Vec<NodeId>) -> Vec<NodeId> {
    let mut seen = HashSet::new();
    roots.retain(|&r| seen.insert(r));
    roots.retain(|&r| !dom.ancestors(r).any(|a| seen.contains(&a)));
    roots
}

/// Restyles `roots` and their subtrees and applies the result when it only
/// repaints: the styles, the transitions it starts and the laid-out tree.
/// Returns `false`, having changed nothing, when a full restyle is needed.
pub(crate) fn apply_paint_only_restyle(host: &mut WebHost, roots: &[NodeId]) -> bool {
    match recompute_subtrees(host, roots) {
        SubtreeRestyleResult::NoChange => true,
        SubtreeRestyleResult::PaintOnly(updates) => commit_paint_only(host, updates),
        SubtreeRestyleResult::NeedsLayout { .. } | SubtreeRestyleResult::FallbackFullRestyle => false,
    }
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
    for u in updates {
        match u.paint_idx {
            Some(idx) => patches.push((u.node, idx, u.new_style, u.text_or_deco_changed)),
            // No box (`display: contents`): its style still reaches its children's next restyle.
            None => {
                if let Some(base) = host.base_styles.elements.get_mut(&u.node) {
                    *base = u.new_style.clone();
                }
                host.styles.elements.insert(u.node, u.new_style);
            }
        }
    }
    commit_paint_only_updates(host, &patches);
    true
}

/// Attempts to handle a hover chain change without a full-document restyle/relayout.
/// Returns `true` if completely handled, or `false` to fall back to `host.dirty.style = true`.
pub(crate) fn try_fast_hover_update(host: &mut WebHost, changed: &[NodeId]) -> bool {
    if !host.page.traits.hover || changed.is_empty() {
        return true;
    }
    if host.paint_cache.hover_filter.is_none() {
        host.paint_cache.hover_filter = Some(HoverFilter::build(&host.page.sheets, &host.shadow));
    }
    let filter = host.paint_cache.hover_filter.as_ref().expect("filter built");
    let dom = &host.page.dom;
    if !filter.may_affect_any(dom, changed) {
        return true;
    }
    if filter.has_nonlocal_hover
        || host.dirty.style
        || host.dirty.layout_pending()
        || host.dirty.engine
        || host.dirty.hints
        || !host.has_rendered_once
        || host.paint_tree.nodes.is_empty()
        || host.page.generation != Some(dom.generation())
    {
        return false;
    }
    let mut candidates = Vec::new();
    for &n in changed {
        let impact = filter.impact_of(dom, n);
        if impact == HoverImpact::None {
            continue;
        }
        candidates.push(n);
        match impact {
            HoverImpact::NextSibling => candidates.extend(next_element_sibling(dom, n)),
            HoverImpact::SubsequentSiblings => {
                let mut at = next_element_sibling(dom, n);
                while let Some(sib) = at {
                    candidates.push(sib);
                    if candidates.len() > MAX_PATCH_SUBTREE_NODES {
                        return false;
                    }
                    at = next_element_sibling(dom, sib);
                }
            }
            HoverImpact::FullDocument => return false,
            HoverImpact::None | HoverImpact::Subtree => {}
        }
    }
    if candidates.is_empty() {
        return true;
    }
    let roots = minimal_roots(dom, candidates);
    apply_paint_only_restyle(host, &roots)
}

#[cfg(test)]
#[path = "hover_fast_tests.rs"]
pub(crate) mod tests;
