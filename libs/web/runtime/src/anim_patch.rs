//! Transitions and animation sampling for a few elements, without the
//! whole-document restyle and layout.
//!
//! `WebHost::base_styles` is sparse: it holds the un-animated style of every
//! element an animation sample can change (each effect's element and its
//! descendants, which inherited properties and custom variables reach), and
//! nothing else; an element without an entry shows its base style.
//!
//! [`reconcile_paint_only_transitions`] starts and retargets the transitions of
//! the elements one incremental restyle changed, exactly as the full
//! reconciliation does for them, when every one of them animates paint only.
//! [`sample_animations_incremental`] samples the running effects and patches the
//! laid-out tree in place when every change only repaints.
//!
//! Cost: O(updated elements × transitionable properties) per reconcile; a sample
//! is O(animated elements) plus a patch of their boxes, never a layout.
#![forbid(unsafe_code)]

use crate::anim_extra::{each_transition_prop, is_continuously_interpolable, prop_differs_any};
use crate::anim_runtime::{allows_discrete, AnimationEngine};
use crate::js_host::WebHost;
use crate::style_patch::{is_paint_only_anim_prop, patch_paint_nodes, valid_paint_target, NodeStyleUpdate, MAX_PATCH_SUBTREE_NODES};
use crate::tree_build::{layout_id, Styles};
use crate::web_anim_engine::AnimTarget;
use makepad_web_css::{ComputedStyle, PropId, TransitionSpec};
use makepad_web_dom::{Dom, NodeId};
use std::collections::{HashMap, HashSet};

/// Outcome of sampling animations at timestamp `now`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnimSampleOutcome {
    Unchanged,
    /// Every animated change only repaints and is already patched into the laid-out tree.
    PatchedPaintOnly,
    /// An animated change moves geometry, stacking, an inline SVG or a pseudo-element.
    NeedsLayout,
}

/// The most previously animated elements a sample snapshots before the full path is cheaper.
const MAX_SAMPLE_SNAPSHOT: usize = 512;

/// The elements the engine's effects target, pseudo-element effects included (by their element).
pub(crate) fn effect_nodes(anim: &AnimationEngine) -> impl Iterator<Item = NodeId> + '_ {
    anim.transitions.iter().map(|t| t.node)
        .chain(anim.custom_transitions.iter().map(|t| t.node))
        .chain(anim.animations.iter().map(|a| a.node))
        .chain(anim.js_animations.iter().filter(|a| !a.canceled).map(|a| a.node))
}

/// The base styles a sample needs: those of every effect's element and its
/// descendants, taken from the freshly computed `styles`.
pub(crate) fn sparse_base(dom: &Dom, anim: &AnimationEngine, styles: &Styles) -> Styles {
    let mut elements = HashMap::new();
    for node in effect_nodes(anim) {
        // A subtree already in the map came in whole.
        if elements.contains_key(&node) {
            continue;
        }
        for n in std::iter::once(node).chain(dom.descendants(node)) {
            if let Some(s) = styles.elements.get(&n) {
                elements.entry(n).or_insert_with(|| s.clone());
            }
        }
    }
    Styles { elements, ..Default::default() }
}

/// Makes the element a script animation targets, and its descendants when the
/// animation moves an inherited property, restorable by the next sample.
pub(crate) fn seed_base_styles(host: &mut WebHost, anim_id: u64) {
    let Some(a) = host.animations.js_animations.iter().find(|a| a.id == anim_id) else { return };
    let inherited = !a.custom_tracks.is_empty()
        || a.tracks.iter().any(|t| matches!(t.property, PropId::Color | PropId::FontSize | PropId::LineHeight));
    let node = a.node;
    let dom = &host.page.dom;
    let subtree: Vec<NodeId> = if inherited { std::iter::once(node).chain(dom.descendants(node)).collect() } else { vec![node] };
    for n in subtree {
        if let Some(s) = host.styles.elements.get(&n) {
            host.base_styles.elements.entry(n).or_insert_with(|| s.clone());
        }
    }
}

/// One property of one updated element whose transition changes: the running
/// transition it cancels (an index into the engine's list) and the spec it starts.
struct Step {
    update: usize,
    prop: PropId,
    old: Option<usize>,
    start: Option<TransitionSpec>,
}

/// Reconciles the CSS transitions of the elements in `updates` (O(|updates|)),
/// mirroring the full reconciliation for them, and keeps the sparse base styles
/// those transitions sample from. Returns `false`, having changed nothing, when
/// only the full path is exact: a changed `transition`/`animation` declaration,
/// keyframe or script animations on or under an updated element, custom-property
/// transitions, or a transition of a property that is not paint-only.
pub(crate) fn reconcile_paint_only_transitions(host: &mut WebHost, updates: &[NodeStyleUpdate], now: f64) -> bool {
    if !host.has_rendered_once {
        return false;
    }
    let anim = &host.animations;
    let dom = &host.page.dom;
    let updated: HashSet<NodeId> = updates.iter().map(|u| u.node).collect();
    // Keyframe tracks resolve against the base style and its parent's; a full reconcile rebuilds them.
    let keyframed = anim.animations.iter().map(|a| a.node).chain(anim.js_animations.iter().filter(|a| !a.canceled).map(|a| a.node))
        .any(|n| updated.contains(&n) || dom.parent(n).is_some_and(|p| updated.contains(&p)));
    if keyframed || anim.custom_transitions.iter().any(|t| updated.contains(&t.node)) {
        return false;
    }
    let limit = host.config.max_animations;
    let mut plan: Vec<Step> = Vec::new();
    let mut inherited_roots: Vec<NodeId> = Vec::new();
    for (ui, u) in updates.iter().enumerate() {
        let (old, base) = (&u.old_style, &u.new_style);
        let Some(props) = base.box_style.anim.as_deref() else {
            if old.box_style.anim.is_some() || anim.transitions.iter().any(|t| t.node == u.node) {
                return false;
            }
            continue;
        };
        if old.box_style.anim != base.box_style.anim || !props.resolved_animations().is_empty()
            || (old.custom_properties != base.custom_properties && !props.resolved_custom_transitions().is_empty())
        {
            return false;
        }
        let Some(shown) = host.styles.elements.get(&u.node) else { return false };
        let specs = props.resolved_transitions();
        let mut fail = false;
        let mut starts = plan.iter().filter(|s| s.start.is_some()).count();
        each_transition_prop(|prop| {
            let Some((spec_idx, spec)) = specs.iter().enumerate().rev().find(|(_, s)| s.property.matches(prop)) else { return };
            let old_t = anim.transitions.iter().position(|t| t.node == u.node && t.target == AnimTarget::Element && t.prop == prop);
            if old_t.is_some_and(|i| !prop_differs_any(prop, &anim.transitions[i].to, base)) {
                return;
            }
            let start = anim.animations.len() + anim.transitions.len() + starts < limit
                && spec.duration_ms + spec.delay_ms > 0.
                && prop_differs_any(prop, old, base)
                && prop_differs_any(prop, shown, base)
                && (allows_discrete(props, spec_idx) || is_continuously_interpolable(prop, old, base));
            if !start && old_t.is_none() {
                return;
            }
            fail |= !is_paint_only_anim_prop(prop);
            starts += usize::from(start);
            if start && prop == PropId::Color {
                inherited_roots.push(u.node);
            }
            plan.push(Step { update: ui, prop, old: old_t, start: start.then(|| spec.clone()) });
        });
        if fail {
            return false;
        }
    }
    // The descendants a colour transition reaches need their base style too.
    let mut seeded: Vec<NodeId> = Vec::new();
    for &root in &inherited_roots {
        for n in dom.descendants(root) {
            if host.styles.elements.contains_key(&n) && !updated.contains(&n) {
                seeded.push(n);
                if seeded.len() > MAX_PATCH_SUBTREE_NODES {
                    return false;
                }
            }
        }
    }
    // Take out the transitions the plan cancels or replaces, last first so the others keep their index.
    let (anim, styles) = (&mut host.animations, &host.styles);
    let mut olds: Vec<usize> = plan.iter().filter_map(|s| s.old).collect();
    olds.sort_unstable();
    let mut taken: HashMap<usize, _> = HashMap::new();
    for i in olds.into_iter().rev() {
        taken.insert(i, anim.transitions.remove(i));
    }
    for step in plan {
        let u = &updates[step.update];
        let old_t = step.old.and_then(|i| taken.remove(&i));
        if let Some(t) = &old_t {
            t.cancel(&mut anim.pending_events, now);
        }
        if let (Some(spec), Some(shown)) = (step.start, styles.elements.get(&u.node)) {
            let t = anim.make_transition(u.node, AnimTarget::Element, step.prop, shown, &u.new_style, old_t, &spec, now);
            anim.transitions.push(t);
        }
    }
    anim.force_resample();
    if anim.has_effects() {
        for u in updates {
            host.base_styles.elements.insert(u.node, u.new_style.clone());
        }
        for n in seeded {
            if let Some(s) = host.styles.elements.get(&n) {
                host.base_styles.elements.entry(n).or_insert_with(|| s.clone());
            }
        }
    }
    true
}

/// Clears the sparse base styles and the animated set once no effect remains.
pub(crate) fn release_finished(host: &mut WebHost) {
    if !host.animations.has_effects() {
        host.base_styles = Default::default();
        host.animations.animated_nodes.clear();
    }
}

/// True when an inline SVG sits in, under or above an affected element (its
/// `currentColor` and presentation are rebuilt only by layout).
fn touches_inline_svg(host: &WebHost, affected: &HashSet<NodeId>) -> bool {
    let dom = &host.page.dom;
    host.page.inline_svg_nodes.iter().any(|&svg| {
        std::iter::once(svg).chain(dom.ancestors(svg)).any(|a| affected.contains(&a))
            || affected.iter().any(|&n| dom.contains(svg, n))
    })
}

/// Samples the running effects at `now`. When every element the sample changed
/// differs from what it showed only in paint and has a box a patch may touch,
/// patches the laid-out tree in place and returns [`AnimSampleOutcome::PatchedPaintOnly`].
pub(crate) fn sample_animations_incremental(host: &mut WebHost, now: f64) -> AnimSampleOutcome {
    let vp = host.media_ctx();
    let anim = &host.animations;
    let pseudo = anim.transitions.iter().any(|t| !t.canceled && t.target != AnimTarget::Element)
        || anim.animations.iter().any(|a| !a.canceled && !a.finished && a.target != AnimTarget::Element);
    let usable = host.has_rendered_once && !host.dirty.layout_pending() && !host.paint_tree.nodes.is_empty() && !pseudo
        && anim.animated_nodes.len() <= MAX_SAMPLE_SNAPSHOT;
    // What the previously animated elements showed; any other element showed its base style.
    let before: HashMap<NodeId, ComputedStyle> = if usable {
        anim.animated_nodes.iter().filter_map(|&n| Some((n, host.styles.elements.get(&n)?.clone()))).collect()
    } else {
        HashMap::new()
    };
    // Track forwarded animated property membership on inline SVG nodes so a finishing
    // transition that lands on its underlying value still drops its inline SVG override.
    let before_svg_props: Vec<(NodeId, Vec<&'static str>)> = if usable && !host.page.inline_svg_nodes.is_empty() {
        let dom = &host.page.dom;
        anim.animated_nodes.iter().copied()
            .filter(|&n| dom.element_data(n).is_some_and(|e| e.ns == makepad_web_dom::Namespace::Svg))
            .map(|n| (n, anim.animated_props_for(n)))
            .collect()
    } else {
        Vec::new()
    };
    let changed = host.animations.sample(&host.page.dom, &host.base_styles, &mut host.styles, &host.engine, vp, now);
    let outcome = if !changed {
        AnimSampleOutcome::Unchanged
    } else if !usable {
        AnimSampleOutcome::NeedsLayout
    } else {
        let svg_props_changed = before_svg_props.iter().any(|(n, prev)| host.animations.animated_props_for(*n) != *prev);
        let affected: HashSet<NodeId> = before.keys().copied().chain(host.animations.animated_nodes.iter().copied()).collect();
        if svg_props_changed {
            AnimSampleOutcome::NeedsLayout
        } else {
            paint_patches(host, &before, &affected)
                .map_or(AnimSampleOutcome::NeedsLayout, |(patches, bounds_roots)| {
                    if patches.is_empty() {
                        AnimSampleOutcome::Unchanged
                    } else {
                        patch_paint_nodes(host, &patches);
                        if !bounds_roots.is_empty() {
                            host.paint_cache.refresh_index_subtrees(&host.paint_tree, &bounds_roots);
                        }
                        AnimSampleOutcome::PatchedPaintOnly
                    }
                })
        }
    };
    release_finished(host);
    outcome
}

/// The paint patches (and any indices whose visual bounds changed) for the elements a sample
/// changed, or `None` when one of them needs layout.
fn paint_patches(host: &WebHost, before: &HashMap<NodeId, ComputedStyle>, affected: &HashSet<NodeId>)
    -> Option<(Vec<(NodeId, usize, ComputedStyle, bool)>, Vec<usize>)> {
    let mut patches = Vec::new();
    let mut bounds_roots = Vec::new();
    let mut changed_nodes = HashSet::new();
    for &n in affected {
        let old = before.get(&n).or_else(|| host.base_styles.elements.get(&n))?;
        let new = host.styles.elements.get(&n)?;
        if old == new {
            continue;
        }
        // Elements that remain display:none have no paint box and never affect layout.
        if old.box_style.display == makepad_web_css::Display::None && new.box_style.display == makepad_web_css::Display::None {
            continue;
        }
        changed_nodes.insert(n);
        let idx = host.paint_tree.index_of(layout_id(n)).filter(|&i| valid_paint_target(&host.paint_tree, i))?;
        if host.paint_tree.nodes[idx].style.box_style.opacity != old.box_style.opacity
            || (old.box_style.opacity == 0.0
                && new.box_style.opacity > 0.0
                && crate::style_patch::has_ancestor_line_clamp_dom(&host.page.dom, &host.shadow, &host.styles, n))
        {
            return None;
        }
        if host.input.focus == Some(n)
            && host.page.dom.element_data(n).is_some_and(|e| e.is_html("textarea"))
            && old.inherited.caret_color.unwrap_or(old.inherited.color)
                != new.inherited.caret_color.unwrap_or(new.inherited.color)
        {
            return None;
        }
        if !crate::style_patch::is_paint_only_diff_for_anim(old, new)
            || (old.box_style.transform != new.box_style.transform
                && crate::style_patch::can_patch_transform_paint_only(&host.paint_tree, idx, new).is_none())
        {
            return None;
        }
        // Layout lets a lam and an alef of two owners ligate only while they paint alike
        // (Wave E2), so a sample that could change that needs layout. A transform alone cannot:
        // a transform animation skips the scan.
        if !transform_only(old, new) && crate::style_patch::near_cross_owner_arabic(&host.paint_tree, idx) {
            return None;
        }
        if crate::style_patch::paint_bounds_changed(old, new) && !bounds_roots.contains(&idx) {
            bounds_roots.push(idx);
        }
        let text = old.inherited.color != new.inherited.color
            || old.box_style.text_decoration_line != new.box_style.text_decoration_line
            || old.box_style.text_decoration_color != new.box_style.text_decoration_color
            || old.box_style.text_decoration_style != new.box_style.text_decoration_style;
        if text && crate::style_patch::has_contents_decoration_around(&host.page.dom, &host.shadow, &host.styles, !host.page.pictures.carousel.scrollers.is_empty(), n) {
            return None;
        }
        patches.push((n, idx, new.clone(), text));
    }
    if !changed_nodes.is_empty() && !host.page.inline_svg_nodes.is_empty() && touches_inline_svg(host, &changed_nodes) {
        return None;
    }
    Some((patches, bounds_roots))
}

/// Whether `old` and `new` differ in their transforms and in nothing else that paints.
fn transform_only(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    old.box_style.transform != new.box_style.transform && old.inherited == new.inherited && {
        let mut b = new.box_style.clone();
        b.transform = old.box_style.transform.clone();
        b == old.box_style
    }
}

#[cfg(test)]
#[path = "anim_patch_tests.rs"]
mod tests;
