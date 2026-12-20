//! Transitions and animation sampling for a few elements, without the
//! whole-document restyle and layout.
//!
//! `WebHost::base_styles` is sparse: it holds the un-animated style of every
//! element an animation sample can change (each effect's element and its
//! descendants, which inherited properties and custom variables reach), and
//! nothing else; an element without an entry shows its base style.
//!
//! [`reconcile_transitions`] starts and retargets the transitions of the
//! elements one incremental restyle changed, exactly as the full reconciliation
//! does for them: of paint-only properties when the restyle only repaints, of any
//! property when it lays the changed elements out.
//! [`sample_animations_incremental`] samples the running effects and patches the
//! laid-out tree in place when every change only repaints or lies in a subtree a
//! pending local layout lays out anew.
//!
//! Cost: O(updated elements × transitionable properties) per reconcile; a sample
//! is O(animated elements × pending local layout roots) plus a patch of their
//! boxes, never a layout.
#![forbid(unsafe_code)]

use crate::anim_extra::{each_matching_transition, is_continuously_interpolable, prop_differs_any};
use crate::anim_runtime::{allows_discrete, transitions_beyond_font_size, AnimationEngine, FrameDemand, Track};
use crate::js_host::WebHost;
use crate::shadow_js::flat_tree_parent;
use crate::style_patch::{is_paint_only_anim_prop, patch_paint_nodes, valid_paint_target, patch_budget, NodeStyleUpdate};
use crate::transform_patch::transform_patch;
use crate::tree_build::{dom_node, flat_kids, layout_id, transform_props_differ, StyleMap, Styles};
use crate::web_anim_engine::AnimTarget;
use makepad_web_css::{AnimProps, ComputedStyle, Display, PropId, StyleEngine, TransitionSpec, ViewportCtx};
use makepad_web_dom::{Dom, Namespace, NodeId};
use makepad_web_types::display_list::CompositorAnimTrack;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Outcome of sampling animations at timestamp `now`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnimSampleOutcome {
    Unchanged,
    /// Every animated change only repaints and is already patched into the laid-out tree.
    PatchedPaintOnly,
    /// An animated change moves geometry or stacking, or shows in an inline SVG.
    NeedsLayout,
}

/// The most previously animated elements a sample snapshots before the full path is cheaper.
const MAX_SAMPLE_SNAPSHOT: usize = 512;

/// The elements the engine's effects target, pseudo-element effects included (by their element).
pub(crate) fn effect_nodes(anim: &AnimationEngine) -> impl Iterator<Item = NodeId> + '_ {
    anim.transitions.iter().flat_map(|t| [Some(t.node), t.shown_on()])
        .chain(anim.animations.iter().flat_map(|a| [Some(a.node), a.shown_on()])).flatten()
        .chain(anim.js_animations.iter().filter(|a| !a.canceled).map(|a| a.node))
}

/// Whether an element under one that transitions `p` takes the shown value by itself.
fn inherits(p: PropId) -> bool {
    matches!(p, PropId::Color | PropId::FontSize | PropId::LineHeight)
}

/// Effects that require restyling more than their target. An unchanged element's
/// opacity or transform is sampled independently of its children. The parent
/// must still be the one that supplied inherited keyframes. Changes to either
/// style are checked by `keyframe_updates`.
pub(crate) fn far_effect_nodes<'a>(anim: &'a AnimationEngine, dom: &'a Dom) -> impl Iterator<Item = NodeId> + 'a {
    let local = move |node, tracks: &[Track]| dom.parent(node).is_some_and(|parent| Track::local_to(tracks, parent));
    anim.transitions.iter().filter(|t| t.target != AnimTarget::Element || t.prop().is_none_or(inherits)).filter_map(|t| t.shown_on())
        .chain(anim.animations.iter().filter(move |a| a.target != AnimTarget::Element || a.shown_on() != Some(a.node)
            || !anim.removed.is_empty() || !a.custom_tracks.is_empty() || !local(a.node, &a.tracks)).filter_map(|a| a.shown_on()))
        .chain(anim.js_animations.iter().filter(move |a| !a.canceled && (!a.custom_tracks.is_empty() || !local(a.node, &a.tracks))).map(|a| a.node))
}

/// The base styles a sample needs: each effect's element, every `inherit_links`
/// child, and descendants of effects that animate an inherited or custom property.
/// The base map shares each style with `styles` (a reference count, never a copy).
pub(crate) fn sparse_base(dom: &Dom, anim: &AnimationEngine, styles: &Styles) -> Styles {
    let mut elements = StyleMap::new();
    let mut walked_subtrees: HashSet<NodeId> = HashSet::new();
    let record = |elements: &mut StyleMap, n: NodeId| {
        if let Some(s) = styles.elements.get_arc(&n).filter(|_| !elements.contains_key(&n)) {
            elements.insert_arc(n, Arc::clone(s));
        }
    };
    let mut record_subtree = |elements: &mut StyleMap, root: NodeId| {
        if !walked_subtrees.insert(root) {
            return;
        }
        record(elements, root);
        let mut stack: Vec<NodeId> = dom.children(root).collect();
        while let Some(n) = stack.pop() {
            if walked_subtrees.contains(&n) {
                continue;
            }
            record(elements, n);
            stack.extend(dom.children(n));
        }
    };
    for t in &anim.transitions {
        let Some(node) = t.shown_on() else { continue };
        if t.prop().is_none_or(inherits) { record_subtree(&mut elements, node); } else { record(&mut elements, node); }
    }
    for a in &anim.animations {
        let Some(node) = a.shown_on() else { continue };
        if !a.custom_tracks.is_empty() || a.tracks.iter().any(|t| t.property.is_inherited()) {
            record_subtree(&mut elements, node);
        } else {
            record(&mut elements, node);
        }
    }
    for a in anim.js_animations.iter().filter(|a| !a.canceled) {
        if !a.custom_tracks.is_empty() || a.tracks.iter().any(|t| t.property.is_inherited()) {
            record_subtree(&mut elements, a.node);
        } else {
            record(&mut elements, a.node);
        }
    }
    for &(child, _, _) in &anim.inherit_links {
        record(&mut elements, child);
    }
    Styles { elements, ..Default::default() }
}

/// Records `n`'s shown style as its base style unless it has one: a shared reference.
fn seed_base(host: &mut WebHost, n: NodeId) {
    if let Some(s) = host.styles.elements.get_arc(&n).filter(|_| !host.base_styles.elements.contains_key(&n)) {
        host.base_styles.elements.insert_arc(n, Arc::clone(s));
    }
}

/// Makes the element a script animation targets, and its descendants when the
/// animation moves an inherited property, restorable by the next sample.
pub(crate) fn seed_base_styles(host: &mut WebHost, anim_id: u64) {
    seed_base_styles_in(&host.page.dom, &host.animations, &mut host.base_styles, &host.styles, anim_id);
}

/// Shared version of [`seed_base_styles`] usable by both the top-level document and child frames.
pub(crate) fn seed_base_styles_in(
    dom: &Dom,
    animations: &AnimationEngine,
    base_styles: &mut Styles,
    styles: &Styles,
    anim_id: u64,
) {
    let script = |custom: bool, tracks: &[crate::anim_runtime::Track]| custom || tracks.iter().any(|t| t.property.is_inherited());
    let found = animations.js_animations.iter().find(|a| a.id == anim_id)
        .map(|a| (Some(a.node), script(!a.custom_tracks.is_empty(), &a.tracks)))
        .or_else(|| animations.animations.iter().find(|a| a.id == anim_id)
            .map(|a| (a.shown_on(), script(!a.custom_tracks.is_empty(), &a.tracks))))
        .or_else(|| animations.transition(anim_id).map(|t| (t.shown_on(), t.prop().is_none_or(inherits))));
    let Some((Some(node), inherited)) = found else { return };
    let subtree: Vec<NodeId> = if inherited { std::iter::once(node).chain(dom.descendants(node)).collect() } else { vec![node] };
    for n in subtree {
        if let Some(s) = styles.elements.get_arc(&n).filter(|_| !base_styles.elements.contains_key(&n)) {
            base_styles.elements.insert_arc(n, Arc::clone(s));
        }
    }
}

/// Reconciles animations and transitions against freshly computed `base` styles, updates
/// sparse `base_styles`, and installs `styles = base`. Shared by root and child documents.
/// `new_change` is false in the container passes, which go on with the style change under way.
#[allow(clippy::too_many_arguments)]
pub(crate) fn reconcile_styles(
    dom: &Dom,
    animations: &mut AnimationEngine,
    base_styles: &mut Styles,
    styles: &mut Styles,
    base: Styles,
    engine: &StyleEngine,
    shadow_engines: &crate::shadow_engines::ShadowEngines,
    vp: ViewportCtx,
    now: f64,
    new_change: bool,
    allow_transitions: bool,
    max_animations: usize,
) {
    if animations.needs_sample(now) {
        animations.sample(dom, base_styles, styles, engine, vp, now);
    }
    if !new_change {
        animations.forget_first_rendered(dom, base_styles, styles, &base, !allow_transitions, now);
    }
    if allow_transitions && !base.containers.is_empty() {
        animations.note_all_rendered(styles, &base);
    }
    let started = crate::anim_runtime::seed_starting_styles(dom, styles, &base, engine, shadow_engines, vp);
    // An element without a base style showed its base style.
    animations.reconcile(
        dom, base_styles, styles, &base, styles, engine,
        shadow_engines, vp, now, allow_transitions || started, max_animations,
    );
    // Static pages use a single style map; an animated one keeps the base styles of
    // the effects' elements and their descendants only. Only element styles receive
    // animation overrides, so pseudo-element maps never need copying.
    if animations.has_effects() {
        *base_styles = sparse_base(dom, animations, &base);
    } else {
        base_styles.clear_and_shrink();
    }
    *styles = base;
}

/// Samples active animations at `now` and releases finished sparse base state.
/// Shared by root and child documents.
pub(crate) fn sample_and_release(
    dom: &Dom,
    animations: &mut AnimationEngine,
    base_styles: &mut Styles,
    styles: &mut Styles,
    engine: &StyleEngine,
    vp: ViewportCtx,
    now: f64,
) -> bool {
    let changed = animations.sample(dom, base_styles, styles, engine, vp, now);
    release_finished_engine(animations, base_styles);
    changed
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
/// those transitions sample from. `lays_out`: the caller lays the changed elements
/// out, so a transition may move geometry. Returns `false`, having changed nothing,
/// when only the full path is exact: changed timing on a running effect,
/// nonlocal keyframes on or under an updated element, custom-property
/// transitions, or (without `lays_out`) a transition of a property that is not
/// paint-only.
pub(crate) fn reconcile_transitions(host: &mut WebHost, updates: &[NodeStyleUpdate], now: f64, lays_out: bool) -> bool {
    // A box leaving `display: none` starts from its `@starting-style`, which these updates do
    // not carry.
    if host.engine.has_starting_styles() && updates.iter().any(|u| u.old_style.box_style.display == Display::None) {
        return false;
    }
    reconcile_started_transitions(host, updates, now, lays_out)
}

/// [`reconcile_transitions`] for updates in which every box that starts being rendered and
/// has an `@starting-style` already carries that style as its old style, and `host.styles`
/// shows it.
pub(crate) fn reconcile_started_transitions(host: &mut WebHost, updates: &[NodeStyleUpdate], now: f64, lays_out: bool) -> bool {
    // What a transition starts from is what the effects show at the times script gave them.
    if !host.has_rendered_once || host.animations.was_seeked() {
        return false;
    }
    host.animations.end_removed(&host.page.dom, now);
    let anim = &host.animations;
    let dom = &host.page.dom;
    let updated: HashMap<_, _> = updates.iter().enumerate().map(|(i, u)| (u.node, i)).collect();
    let Some(refreshed) = keyframe_updates(host, updates, &updated, lays_out) else {
        return false;
    };
    if anim.transitions.iter().any(|t| t.prop().is_none() && updated.contains_key(&t.node)) {
        return false;
    }
    // `em` values below a `font-size` transition are judged against its current size,
    // which the full reconcile does.
    let resized = || updates.iter().filter(|u| u.old_style.inherited.font_size != u.new_style.inherited.font_size);
    let specs = |u: &NodeStyleUpdate| u.new_style.box_style.anim.as_deref().map(AnimProps::resolved_transitions);
    let sizing: HashSet<NodeId> = resized()
        .filter(|u| specs(u).is_some_and(|l| l.iter().any(|s| s.property.matches(PropId::FontSize))))
        .map(|u| u.node).collect();
    if !sizing.is_empty() && resized().any(|u| specs(u).is_some_and(|l| transitions_beyond_font_size(&l))
        && dom.ancestors(u.node).any(|a| sizing.contains(&a)))
    {
        return false;
    }
    let limit = host.config.max_animations;
    let mut plan: Vec<Step> = Vec::new();
    let mut inherited_roots: Vec<NodeId> = Vec::new();
    // (child, parent, property, follows): the inherit links this batch sets or clears.
    let mut links: Vec<(NodeId, NodeId, PropId, bool)> = Vec::new();
    for (ui, u) in updates.iter().enumerate() {
        let (old, base) = (&u.old_style, &u.new_style);
        // An idle transition takes its property, timing and duration from
        // the after-change style. Reconcile a running effect on the full path
        // if its declaration changed: it may need canceling or reversing.
        if old.box_style.anim != base.box_style.anim
            && (old.box_style.anim.as_deref().is_some_and(|p| !p.resolved_animations().is_empty())
                || anim.transitions.iter().any(|t| t.node == u.node)
                || anim.inherit_links.iter().any(|&(child, _, _)| child == u.node))
        {
            return false;
        }
        let Some(props) = base.box_style.anim.as_deref() else {
            if anim.transitions.iter().any(|t| t.node == u.node) { return false; }
            continue;
        };
        let specs = props.resolved_transitions();
        // A box that comes has nothing to leave, and one that goes shows nothing on its way
        // unless `display` itself takes its time.
        if [old, base].iter().any(|s| s.box_style.display == Display::None) {
            let lingers = specs.iter().enumerate()
                .any(|(i, s)| s.property.matches(PropId::Display) && s.duration_ms + s.delay_ms > 0. && allows_discrete(props, i));
            let mut running = anim.transitions.iter().enumerate().filter(|(_, t)| t.node == u.node).peekable();
            if lingers || !props.resolved_animations().is_empty() || running.peek().is_some() && base.box_style.display != Display::None {
                return false;
            }
            // What runs on a box ends when the box goes.
            for (i, t) in running {
                let Some(prop) = t.prop().filter(|&p| p != PropId::Display) else { return false };
                plan.push(Step { update: ui, prop, old: Some(i), start: None });
            }
            links.extend(anim.inherit_links.iter().filter(|l| l.0 == u.node).map(|&(child, parent, prop)| (child, parent, prop, false)));
            continue;
        }
        if !props.resolved_animations().is_empty()
            || old.custom_properties != base.custom_properties
                && crate::anim_custom_interp::custom_transition_changed(u.node, props, old, base, &host.engine)
        {
            return false;
        }
        let Some(shown) = host.styles.elements.get(&u.node) else { return false };
        let mut fail = false;
        // A parent updated earlier in this batch plans its transitions before its children's.
        let parent = dom.parent(u.node).and_then(|p| updated.get(&p).map(|&i| (p, i)));
        let parent_props: Vec<PropId> = parent.map_or_else(Vec::new, |(p, pi)| {
            anim.transitions.iter().filter(|t| t.node == p && t.target == AnimTarget::Element).filter_map(|t| t.prop())
                .chain(plan.iter().filter(|s| s.update == pi && s.start.is_some()).map(|s| s.prop)).collect()
        });
        let declared = std::cell::OnceCell::new();
        let inherits_transitioning_parent = |prop: PropId, child| parent.is_some_and(|(_, pi)| parent_props.contains(&prop)
            && crate::anim_runtime::inherits_value(prop, child, (&updates[pi].old_style, &updates[pi].new_style), || declared
                .get_or_init(|| crate::anim_runtime::declared_inherit(dom, u.node, &host.engine, &host.shadow.shadow_engines, host.media_ctx()))
                .contains(prop.name())));
        let mut starts = plan.iter().filter(|s| s.start.is_some()).count();
        each_matching_transition(&specs, |prop, spec_idx, spec| {
            let old_t = anim.transitions.iter().position(|t| t.node == u.node && t.target == AnimTarget::Element && t.prop() == Some(prop));
            if old_t.is_some_and(|i| !prop_differs_any(prop, &anim.transitions[i].to, base)) {
                return;
            }
            let differs = prop_differs_any(prop, old, base) && !crate::anim_runtime::stays_current_color(prop, old, base);
            let changes = spec.duration_ms + spec.delay_ms > 0.
                && differs
                && prop_differs_any(prop, shown, base)
                && (allows_discrete(props, spec_idx) || is_continuously_interpolable(prop, old, base));
            let follows = changes && inherits_transitioning_parent(prop, (old, base));
            if differs {
                links.push((u.node, parent.map_or(u.node, |(p, _)| p), prop, follows));
            }
            let start = anim.animations.len() + anim.transitions.len() + starts < limit && changes && !follows;
            if !start && old_t.is_none() {
                return;
            }
            fail |= !lays_out && !is_paint_only_anim_prop(prop);
            starts += usize::from(start);
            if start && inherits(prop) && !inherited_roots.contains(&u.node) {
                inherited_roots.push(u.node);
            }
            plan.push(Step { update: ui, prop, old: old_t, start: start.then(|| spec.clone()) });
        });
        if fail {
            return false;
        }
    }
    // The descendants an inherited property's transition reaches need their base style too.
    let mut seeded: Vec<NodeId> = Vec::new();
    for &root in &inherited_roots {
        for n in dom.descendants(root) {
            if host.styles.elements.contains_key(&n) && !updated.contains_key(&n) {
                seeded.push(n);
                if seeded.len() > patch_budget(&host.styles) {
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
    for (child, parent, prop, follows) in links {
        anim.inherit_links.retain(|&(c, _, p)| (c, p) != (child, prop));
        if follows { anim.inherit_links.push((child, parent, prop)); }
    }
    anim.generation += 1;
    for step in plan {
        let u = &updates[step.update];
        let old_t = step.old.and_then(|i| taken.remove(&i));
        let mut old_t = old_t;
        if let Some(t) = &mut old_t {
            t.cancel(&mut anim.pending_events, now);
            anim.retire_canceled(t);
        }
        if let (Some(spec), Some(shown)) = (step.start, styles.elements.get(&u.node)) {
            let t = anim.make_transition(u.node, AnimTarget::Element, step.prop, shown, &u.new_style, old_t, &spec, now);
            anim.transitions.push(t);
        }
    }
    for (i, tracks) in refreshed {
        anim.js_animations[i].tracks = tracks;
    }
    anim.force_resample();
    if anim.has_effects() {
        for u in updates {
            host.base_styles.elements.insert(u.node, u.new_style.clone());
        }
        for n in seeded {
            seed_base(host, n);
        }
    }
    true
}

/// Resolve local script effects against the same batch of new base styles,
/// including finished effects that can be replayed. Keep the old tracks
/// until every update succeeds. O(effects + refreshed stops).
fn keyframe_updates(
    host: &WebHost, updates: &[NodeStyleUpdate], updated: &HashMap<NodeId, usize>, lays_out: bool,
) -> Option<Vec<(usize, Vec<Track>)>> {
    let (anim, dom, shadow) = (&host.animations, &host.page.dom, &host.shadow);
    let style_parent = |n: NodeId| {
        let p = flat_tree_parent(dom, shadow, n)?;
        if dom.element_data(p).is_some() { Some(p) } else { flat_tree_parent(dom, shadow, p) }
    };
    let affected = |n| updated.contains_key(&n) || dom.parent(n).is_some_and(|p| updated.contains_key(&p))
        || style_parent(n).is_some_and(|p| updated.contains_key(&p));
    if anim.animations.iter().filter_map(|a| a.shown_on()).any(affected) { return None; }
    let mut scripts = anim.js_animations.iter().enumerate().filter(|(_, a)| !a.canceled && affected(a.node)).peekable();
    if scripts.peek().is_none() { return Some(Vec::new()); }
    if !anim.inherit_links.is_empty() || far_effect_nodes(anim, dom).next().is_some() { return None; }
    let css_targets: HashSet<_> = anim.animations.iter().map(|a| a.node)
        .chain(anim.transitions.iter().flat_map(|t| [Some(t.node), t.shown_on()]).flatten()).collect();
    let changed = |node| updated.get(&node).map(|&i| &updates[i]);
    let vp = host.media_ctx();
    let mut budget = patch_budget(&host.styles);
    let mut refreshed = Vec::new();
    for (i, a) in scripts {
        let u = changed(a.node)?;
        let parent = dom.parent(u.node)?;
        if crate::shadow_js::flat_parent_element(dom, u.node) != Some(parent)
            || u.old_style.box_style.anim.is_some() || u.new_style.box_style.anim.is_some()
            || !lays_out && (u.paint_idx.is_none() || changed(parent).is_some())
            || css_targets.contains(&u.node)
        {
            return None;
        }
        let parent = changed(parent).map(|p| &p.new_style).or_else(|| host.base_styles.elements.get(&parent))
            .or_else(|| host.styles.elements.get(&parent))?;
        budget = budget.checked_sub(a.keyframes.len())?;
        refreshed.push((i, a.refreshed_tracks(dom, &host.engine, &u.new_style, parent, vp, lays_out && !u.paint_only)?));
    }
    Some(refreshed)
}

/// Clears the sparse base styles and the animated set once no effect remains, and the base of
/// each pseudo-element whose last effect ended: this sample restored it, so it shows its base.
/// O(effects + pseudo-element bases).
pub(crate) fn release_finished(host: &mut WebHost) {
    release_finished_engine(&mut host.animations, &mut host.base_styles);
}

pub(crate) fn release_finished_engine(anim: &mut AnimationEngine, base_styles: &mut Styles) {
    if !anim.has_effects() {
        base_styles.clear_and_shrink();
        anim.animated_nodes.clear();
    }
    if !anim.pseudo_base.is_empty() {
        let live: HashSet<(NodeId, AnimTarget)> = anim.animations.iter().filter_map(|a| Some((a.shown_on()?, a.target)))
            .chain(anim.transitions.iter().filter_map(|t| Some((t.shown_on()?, t.target))))
            .collect();
        anim.pseudo_base.retain(|key, _| live.contains(key));
    }
}

/// True when a changed element shows in an inline SVG, which only layout rebuilds: an element
/// inside one, or an `<svg>` or an element above one whose inherited or custom properties
/// changed. `changed` pairs each element with whether those changed.
fn changes_inline_svg(host: &WebHost, changed: &[(NodeId, bool)]) -> bool {
    let (dom, svgs) = (&host.page.dom, &host.page.inline_svg_nodes);
    !svgs.is_empty() && changed.iter().any(|&(n, inherits)| {
        dom.ancestors(n).any(|a| dom.element_data(a).is_some_and(|e| e.ns == Namespace::Svg))
            || (inherits && svgs.iter().any(|&svg| dom.contains(n, svg)))
    })
}

/// True when `old` and `new` differ in what an inline SVG takes from its element and those
/// above it: an inherited property (`currentColor`, `fill`, `stroke`, ...) or a custom property.
fn svg_inherits_changed(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    (!Arc::ptr_eq(&old.inherited, &new.inherited) && old.inherited != new.inherited)
        || (!Arc::ptr_eq(&old.custom_properties, &new.custom_properties) && old.custom_properties != new.custom_properties)
}

/// The `::before` and `::after` boxes the engine animates, with the styles they showed.
type PseudoShown = Vec<(NodeId, AnimTarget, Arc<ComputedStyle>)>;

pub(crate) fn pseudo_box_id(host: &WebHost, owner: NodeId, target: AnimTarget) -> Option<makepad_web_layout::LayoutNodeId> {
    let slot = match target {
        AnimTarget::Element | AnimTarget::Marker => return None,
        AnimTarget::Before => 0,
        AnimTarget::After => 1,
    };
    host.pseudo_boxes.get(&owner)?[slot].filter(|id| host.owners.get(id) == Some(&owner))
}

/// The first paint box of `owner`'s `::before` or `::after`, as the tree builder recorded it;
/// `None` when it has none (`display: contents`), a local relayout has rebuilt it since, or
/// `target` is not one of those two.
fn pseudo_box(host: &WebHost, owner: NodeId, target: AnimTarget) -> Option<usize> {
    let id = pseudo_box_id(host, owner, target)?;
    let tree = &host.paint_tree;
    tree.index_of(id).filter(|&i| tree.nodes[i].fragment_count <= 1)
}

/// True when an absolutely positioned or fixed element or pseudo-element sits under `node` in
/// the flat tree layout builds (shadow trees and slotted elements included), or the walk passes
/// the patch budget.
pub(crate) fn out_of_flow_below_in(dom: &Dom, shadow: &crate::shadow_js::DocumentShadow, styles: &Styles, node: NodeId) -> bool {
    let out = |m: &StyleMap, n: NodeId| m.get(&n).is_some_and(|s| s.is_out_of_flow());
    let mut stack = vec![node];
    let mut visited = 0;
    while let Some(n) = stack.pop() {
        visited += 1;
        if visited > patch_budget(styles)
            || (n != node && out(&styles.elements, n)) || out(&styles.before, n) || out(&styles.after, n)
        {
            return true;
        }
        if let Some(data) = dom.element_data(n) {
            stack.extend(flat_kids(dom, n, data, shadow));
        }
    }
    false
}

/// Samples the running effects at `now`. When every element and pseudo-element the sample
/// changed differs from what it showed only in paint and has a box a patch may touch, patches
/// the laid-out tree in place and returns [`AnimSampleOutcome::PatchedPaintOnly`]. A change in
/// a subtree the pending local layout lays out (`dirty.local_layout_roots`) is left to it: that
/// layout reads the sampled styles.
pub(crate) fn sample_animations_incremental(host: &mut WebHost, now: f64) -> AnimSampleOutcome {
    let dirty = &host.dirty;
    let only_local_layout = !dirty.layout && dirty.attr_nodes.is_empty() && dirty.tree_parents.is_empty() && dirty.pseudo_nodes.is_empty();
    if only_local_layout && dirty.local_layout_roots.is_empty() && host.animations.advance_held_step(now) {
        return AnimSampleOutcome::Unchanged;
    }
    let vp = host.media_ctx();
    let anim = &host.animations;
    let usable = host.has_rendered_once && only_local_layout && !host.paint_tree.nodes.is_empty()
        && anim.animated_nodes.len() + anim.pseudo_base.len() <= MAX_SAMPLE_SNAPSHOT;
    // What the previously animated elements showed; any other element showed its base style.
    let before: HashMap<NodeId, Arc<ComputedStyle>> = if usable {
        anim.animated_nodes.iter().filter_map(|&n| Some((n, Arc::clone(host.styles.elements.get_arc(&n)?)))).collect()
    } else {
        HashMap::new()
    };
    let before_pseudo: PseudoShown = if usable {
        anim.pseudo_base.keys()
            .filter_map(|&(n, t)| Some((n, t, Arc::clone(t.styles(&host.styles).get_arc(&n)?))))
            .collect()
    } else {
        Vec::new()
    };
    // Track forwarded animated property membership on inline SVG nodes so a finishing
    // transition that lands on its underlying value still drops its inline SVG override.
    let before_svg_props: Vec<(NodeId, Vec<&'static str>)> = if usable && !host.page.inline_svg_nodes.is_empty() {
        let dom = &host.page.dom;
        anim.animated_nodes.iter().copied()
            .filter(|&n| dom.element_data(n).is_some_and(|e| e.ns == Namespace::Svg))
            .map(|n| (n, anim.animated_props_for(n)))
            .collect()
    } else {
        Vec::new()
    };
    let frame = host.paint_cache.sampling_frame;
    let owns_sample = |host: &WebHost| committed_tracks(host, frame)
        .is_some_and(|tracks| presented_demand(host, tracks) != FrameDemand::Frame);
    let was_presented = usable && owns_sample(host);
    let changed = host.animations.sample(&host.page.dom, &host.base_styles, &mut host.styles, &host.engine, vp, now);
    let presented = was_presented && owns_sample(host);
    let outcome = if !changed {
        AnimSampleOutcome::Unchanged
    } else if !usable || host.animations.markers_changed
        || before_svg_props.iter().any(|(n, prev)| host.animations.animated_props_for(*n) != *prev) {
        AnimSampleOutcome::NeedsLayout
    } else {
        let affected: HashSet<NodeId> = before.keys().copied().chain(host.animations.animated_nodes.iter().copied()).collect();
        // A sample under a pending local root skips the paint patch. If
        // splicing fails, its nested independent boxes still need layout.
        if !dirty.local_layout_roots.is_empty() {
            let mut restacked = Vec::new();
            for &node in &affected {
                if !host.dirty.local_layout_roots.iter().any(|&r| host.page.dom.contains(r, node)) { continue; }
                if !before_pseudo.is_empty() || !host.animations.pseudo_base.is_empty()
                    || !host.sample_retained_opacity(node, &mut restacked)
                {
                    host.page.note_layout_changes(std::iter::once(node));
                }
            }
            host.paint_cache.restack_opacity(&host.paint_tree, &restacked);
        }
        match paint_patches(host, &before, &affected, &before_pseudo) {
            None => AnimSampleOutcome::NeedsLayout,
            Some((patches, _)) if patches.is_empty() => AnimSampleOutcome::Unchanged,
            Some((patches, bounds_roots)) if apply_patches(host, &patches, &bounds_roots, presented) => AnimSampleOutcome::PatchedPaintOnly,
            Some(_) => AnimSampleOutcome::NeedsLayout,
        }
    };
    if was_presented && !presented {
        // Retire finished tracks even when the final sample matches the base
        // or could otherwise use an opacity-only patch of the old list.
        host.paint_cache.invalidate_paint();
        host.dirty.paint = true;
    }
    release_finished(host);
    outcome
}

fn committed_tracks(host: &WebHost, frame: Option<u64>) -> Option<&[CompositorAnimTrack]> {
    let cache = &host.paint_cache;
    if frame != Some(cache.structure_gen) { return None; }
    if let Some(scene) = &cache.scene { Some(&scene.tracks) }
    else { Some(&cache.windowed()?.list.compositor_anims) }
}

fn presented_demand(host: &WebHost, tracks: &[CompositorAnimTrack]) -> FrameDemand {
    if tracks.is_empty() || host.intersection_observers.values().any(|o| !o.targets.is_empty() || !o.pending_entries.is_empty()) {
        return FrameDemand::Frame;
    }
    host.animations.compositor_demand(tracks)
}

/// A stepped fade still paints on the site. Between jumps opacity cannot
/// move any intersection. Keep display pacing for short or unmeasured steps.
pub(crate) fn compositor_demand(host: &WebHost, frame: Option<u64>) -> FrameDemand {
    let Some(tracks) = committed_tracks(host, frame) else { return FrameDemand::Frame };
    if !tracks.is_empty() { return presented_demand(host, tracks); }
    let Some((due, period)) = host.animations.next_opacity_step() else { return FrameDemand::Frame };
    let Some(beat) = host.media_playback.display.interval_ms() else { return FrameDemand::Frame };
    let moved = crate::session::geometry_stamp(host) != host.intersection_geometry;
    if period <= beat || host.intersection_pending
        || host.intersection_observers.values().any(|o| !o.pending_entries.is_empty() || moved && !o.targets.is_empty())
    { return FrameDemand::Frame; }
    FrameDemand::Boundary(due)
}

/// Patches the laid-out tree; `false` when only layout is exact. Retain the frame's list for
/// visible fades with stable opacity scopes, or when nothing patched paints in the window
/// before or after (offscreen, or under opacity 0) and no overflow moved.
fn apply_patches(host: &mut WebHost, patches: &[(NodeId, usize, ComputedStyle, bool)], bounds_roots: &[usize], presented: bool) -> bool {
    if presented {
        // Keep hit testing, computed styles and animation events current.
        // Leave the immutable base alone while the display owns the sample.
        let dirty = host.dirty.paint;
        let Some(moved) = patch_paint_nodes(host, patches, bounds_roots) else { return false };
        if !moved && (host.paint_cache.windowed().is_some() || host.paint_cache.scene.is_some()) {
            host.dirty.paint = dirty;
        } else {
            host.paint_cache.drop_window();
        }
        return true;
    }
    let unseen = |host: &WebHost| patches.iter().all(|p| host.paint_cache.paints_nothing_in_window(&host.paint_tree, p.1));
    let unseen_before = unseen(host);
    // At opacity zero the retained list may have skipped changes underneath the box.
    // At one the opacity scope disappears. Between them only its scalar changes.
    let fades = !unseen_before && bounds_roots.is_empty() && patches.iter().all(|(_, i, new, _)| {
        crate::style_patch::stable_opacity(&host.paint_tree.nodes[*i], new)
            && host.paint_cache.queue_opacity(*i, new.box_style.fx.opacity)
    });
    let Some(overflow_moved) = patch_paint_nodes(host, patches, bounds_roots) else { return false };
    if !fades && !(unseen_before && !overflow_moved && unseen(host)) {
        host.paint_cache.drop_window();
    }
    true
}

/// The paint patches (and any indices whose visual bounds changed) for the elements and
/// pseudo-elements a sample changed, or `None` when one of them needs layout.
fn paint_patches(
    host: &WebHost,
    before: &HashMap<NodeId, Arc<ComputedStyle>>,
    affected: &HashSet<NodeId>,
    before_pseudo: &PseudoShown,
) -> Option<(Vec<(NodeId, usize, ComputedStyle, bool)>, Vec<usize>)> {
    let (dom, tree, styles) = (&host.page.dom, &host.paint_tree, &host.styles);
    let mut patches = Vec::new();
    let mut bounds_roots = Vec::new();
    let mut changed_nodes = Vec::new();
    // A transformed sibling keeps its transform through this sample unless the sample animates it.
    let keeps_transform = |c: usize| tree.nodes[c].id.and_then(|id| dom_node(id, &host.owners)).is_some_and(|n| !affected.contains(&n));
    let pseudos = before_pseudo.iter().map(|(n, t, old)| (*n, Some(*t), Some(&**old)));
    let elements = affected.iter().map(|&n| (n, None, before.get(&n).map(|s| &**s)));
    let laid_out = |n: NodeId| host.dirty.local_layout_roots.iter().any(|&r| dom.contains(r, n));
    for (n, pseudo, shown) in elements.chain(pseudos) {
        let new = match pseudo {
            Some(t) => t.styles(styles).get(&n)?,
            None => styles.elements.get(&n)?,
        };
        let old = shown.or_else(|| host.base_styles.elements.get(&n))?;
        if old == new {
            continue;
        }
        // Elements that remain display:none have no paint box and never affect layout.
        if old.box_style.display == Display::None && new.box_style.display == Display::None {
            continue;
        }
        if pseudo.is_none() {
            changed_nodes.push((n, svg_inherits_changed(old, new)));
        }
        if laid_out(n) {
            continue;
        }
        let found = match pseudo {
            Some(t) => pseudo_box(host, n, t).filter(|&i| tree.nodes[i].marker().is_none()),
            None => tree.index_of(layout_id(n)),
        };
        if found.is_none() && crate::style_restyle::under_display_none(host, n) {
            continue;
        }
        let idx = found.filter(|&i| valid_paint_target(tree, i))?;
        if !crate::style_patch::paint_target_preserves_layout(tree, idx, dom.element_data(n)?, old, new) {
            return None;
        }
        if tree.nodes[idx].style.box_style.fx.opacity != old.box_style.fx.opacity
            || (old.box_style.fx.opacity == 0.0
                && new.box_style.fx.opacity > 0.0
                && crate::style_patch::has_ancestor_line_clamp_dom(dom, &host.shadow, styles, n))
        {
            return None;
        }
        if pseudo.is_none() && host.input.focus == Some(n)
            && dom.element_data(n).is_some_and(|e| e.is_html("textarea"))
            && old.inherited.caret_color.unwrap_or(old.inherited.color)
                != new.inherited.caret_color.unwrap_or(new.inherited.color)
        {
            return None;
        }
        let below = || pseudo.is_none() && out_of_flow_below_in(dom, &host.shadow, styles, n);
        if !crate::style_patch::is_paint_only_diff_for_anim(old, new)
            && (pseudo.is_some() || !crate::style_patch::opacity_restack(&tree.nodes[idx], old, new) || below())
        {
            return None;
        }
        if transform_props_differ(&tree.nodes[idx].style.box_style, &new.box_style) {
            transform_patch(tree, idx, new, below, keeps_transform)?;
        }
        // Layout lets a lam and an alef of two owners ligate only while they paint alike
        // (Wave E2), so a sample that could change that needs layout. A transform alone cannot:
        // a transform animation skips the scan.
        if !crate::style_patch::transform_only(old, new) && crate::style_patch::near_cross_owner_arabic(tree, idx) {
            return None;
        }
        if crate::style_patch::paint_bounds_changed(old, new) && !bounds_roots.contains(&idx) {
            bounds_roots.push(idx);
        }
        let text = crate::style_patch::text_or_decoration_changed(old, new);
        if text && crate::style_patch::has_contents_decoration_around(dom, &host.shadow, styles, !host.page.pictures.carousel.scrollers.is_empty(), n) {
            return None;
        }
        patches.push((n, idx, new.clone(), text));
    }
    if changes_inline_svg(host, &changed_nodes) {
        return None;
    }
    Some((patches, bounds_roots))
}

#[cfg(test)]
#[path = "anim_patch_tests.rs"]
mod tests;
