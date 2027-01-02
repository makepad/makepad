#![forbid(unsafe_code)]
//! Restyling a few small subtrees in place of the whole document.
//!
//! [`recompute_subtrees`] resolves the styles of the given roots and of what they hold in
//! the flat tree, shadow trees and slotted nodes included, element by element with the full
//! pass's own code (`style_parallel.rs`). It says whether nothing changed, only paint changed, or layout must
//! run ([`crate::style_patch`] patches the paint-only changes in place).
//! [`recompute_structural_subtrees`] does the same for DOM edits and for roots whose boxes come
//! or go, starts their transitions and commits them.
//!
//! Cost: O(restyled elements). A child-list edit or an attribute change
//! reaching an ancestor can reuse unaffected sibling interiors.

use crate::js_host::WebHost;
use crate::relayout_local::{flat_ancestors, flat_parent_element};
use crate::style_parallel::{resolve_element, SharedStyles, Siblings, StyleScope, StyleWorker, Walk};
use crate::style_patch::{
    has_ancestor_line_clamp_dom, has_contents_decoration_around, in_multicol, is_paint_only_diff,
    near_cross_owner_arabic, paint_bounds_changed, paint_target_preserves_layout, text_or_decoration_changed, valid_paint_target,
    patch_budget, NodeStyleUpdate,
};
use crate::transform_patch::{transform_patch, transform_props_differ};
use crate::tree_build::{flat_kids, is_replaced, is_replaced_box, layout_id, Styles, TableHints};
use crate::web_anim_engine::AnimTarget;
use makepad_web_css::{ComputedStyle, Display, RuleSet, StyleEngine};
use makepad_web_dom::{Dom, Namespace, NodeId, MAX_TREE_DEPTH};
use makepad_web_layout::{PaintContent, PaintableTree};
use std::collections::HashSet;
use std::sync::Arc;

pub(crate) enum SubtreeRestyleResult {
    NoChange,
    PaintOnly(Vec<NodeStyleUpdate>),
    NeedsLayout { updates: Vec<NodeStyleUpdate>, layout_roots: Vec<NodeId> },
}

pub(crate) struct Restyled {
    pub result: SubtreeRestyleResult,
    /// The inline `<svg>`s the restyle reached, whose sources may change.
    pub svgs: Vec<NodeId>,
    /// The roots it could not restyle.
    pub rest: Vec<NodeId>,
}

/// New unit bases staged until every query in a measured subtree agrees.
type SizeUpdates = Vec<(NodeId, AnimTarget, Arc<ComputedStyle>)>;

struct Restyle<'a> {
    scope: &'a StyleScope<'a>,
    worker: StyleWorker<'a, 'a>,
    styles: &'a Styles,
    base: &'a Styles,
    tree: &'a PaintableTree,
    focus: Option<NodeId>,
    has_carousel: bool,
    child_list: Option<NodeId>,
    sizes: Option<&'a mut SizeUpdates>,
    updates: Vec<NodeStyleUpdate>,
    /// (style update, paint box) pairs awaiting the sibling check.
    pending_transforms: Vec<(usize, usize)>,
    layout_roots: Vec<NodeId>,
    svgs: Vec<NodeId>,
}

/// Gives up on the root: the pass does not model what changes there.
struct Fallback;

/// A pass over parts of the document in view, under `hints`.
fn document_scope<'a>(host: &'a WebHost, hints: &'a RuleSet) -> StyleScope<'a> {
    StyleScope::new(&host.page.dom, &host.engine, &host.shadow, host.media_ctx(), &host.styles.containers, hints,
        host.media.top_layer_set(), true)
}

/// The style an element shows without animations: its base style when it has one.
fn shown_style<'a>(base: &'a Styles, styles: &'a Styles, node: NodeId) -> Option<&'a Arc<ComputedStyle>> {
    base.elements.get_arc(&node).or_else(|| styles.elements.get_arc(&node))
}

/// The box around what `display: contents` (a slot) leaves without one: `node` itself when it has one.
fn boxed(dom: &Dom, styles: &Styles, node: NodeId) -> NodeId {
    let contents = |n: &NodeId| styles.elements.get(n).is_some_and(|s| s.box_style.display == Display::Contents);
    std::iter::successors(Some(node), |&n| flat_parent_element(dom, n)).find(|n| !contents(n)).unwrap_or(node)
}

/// Recheck the child and its pseudos. With no selector crossing the
/// boundary, identical style inputs shield its clean descendants.
fn reuse_descendants(dom: &Dom, parent: Option<NodeId>, node: NodeId, walk: Walk, changed: bool) -> bool {
    walk.depth == 1 && parent.is_some() && parent == dom.parent(node) && !changed && dom.dirty_bits(node) == 0
}

impl<'a> Restyle<'a> {
    fn shown(&self, node: NodeId) -> Option<&'a Arc<ComputedStyle>> {
        shown_style(self.base, self.styles, node)
    }

    fn visit(&mut self, node: NodeId, engine: &'a StyleEngine, parent: Option<&Arc<ComputedStyle>>, walk: Walk) -> Result<(), Fallback> {
        let scope = self.scope;
        let dom = scope.dom;
        let Some(data) = dom.element_data(node) else { return Ok(()) };
        if walk.depth >= MAX_TREE_DEPTH {
            return Err(Fallback);
        }
        // The HTML of a `<foreignObject>` takes a walk this pass does not model.
        let is_svg = data.ns == Namespace::Svg;
        if is_svg && data.tag.eq_ignore_ascii_case("foreignobject") {
            return Err(Fallback);
        }
        // An inline `<svg>` is one box; what it draws inside is its picture's source.
        let outer_svg = is_svg && data.tag == "svg" && !dom.parent(node).and_then(|p| dom.element_data(p)).is_some_and(|p| p.ns == Namespace::Svg);
        if outer_svg && !self.svgs.contains(&node) {
            self.svgs.push(node);
        }
        let Some(old) = self.shown(node) else { return Err(Fallback) };
        let SharedStyles { style: resolved, marker, before, after } =
            resolve_element(scope, engine, node, data, parent, &mut self.worker, walk);
        let maps = self.styles;
        let style: &ComputedStyle = &resolved;
        let old: &ComputedStyle = old;
        let style_changed = if let Some(sizes) = &mut self.sizes {
            // A nested container or pseudo may inherit a new unit basis
            // without any change to its used properties. Still visit all
            // descendants, including those querying a more distant ancestor.
            for (target, previous, next) in [
                (AnimTarget::Element, Some(old), Some(&resolved)),
                (AnimTarget::Marker, maps.marker.get(&node), marker.as_ref()),
                (AnimTarget::Before, maps.before.get(&node), before.as_ref()),
                (AnimTarget::After, maps.after.get(&node), after.as_ref()),
            ] {
                if previous == next.map(Arc::as_ref) { continue; }
                let (Some(previous), Some(next)) = (previous, next) else { return Err(Fallback) };
                let Some(ext) = &next.inherited.ext else { return Err(Fallback) };
                let mut adjusted = previous.clone();
                let inherited = Arc::make_mut(&mut adjusted.inherited).ext.get_or_insert_with(Default::default);
                Arc::make_mut(inherited).container_sizes = ext.container_sizes;
                if adjusted != **next { return Err(Fallback); }
                sizes.push((node, target, next.clone()));
            }
            false
        } else {
            if [(&marker, &maps.marker), (&before, &maps.before), (&after, &maps.after)].iter().any(|(new, map)| new.as_deref() != map.get(&node)) {
                return Err(Fallback);
            }
            style != old
        };
        let has_children = style.box_style.display != Display::None && !is_replaced_box(data, style);
        // A broad selector may match only a handful of elements. Bound
        // the paint patch itself, not the number of candidates checked.
        if self.updates.len() >= patch_budget(self.styles) && style_changed {
            return Err(Fallback);
        }
        let is_container = crate::style_patch::holds_container(&style.box_style, scope.named_containers);
        let renamed = old.box_style.fx.container_names != style.box_style.fx.container_names;
        // Hidden descendants can inherit a hovered link's color. They need a new
        // computed style but have no paint box, just like elements inside an SVG.
        // Neither has one that stays `display: contents` (a slot), unless text right in it shows the change.
        let stays = |display| old.box_style.display == display && style.box_style.display == display;
        let boxless = stays(Display::None) || stays(Display::Contents) && old.box_style == style.box_style
            && flat_kids(dom, node, data, scope.shadow).all(|c| dom.element_data(c).is_some());
        // A hidden element has no descendant styles or boxes to update.
        // Keep its variables current for script and for a later reveal.
        let hidden_vars = stays(Display::None) && data.ns == Namespace::Html
            && old.inherited == style.inherited && old.box_style == style.box_style;
        if (is_svg && !outer_svg || hidden_vars || boxless && is_paint_only_diff(old, style)) && style_changed {
            if old.box_style.display != style.box_style.display || is_container || old.box_style.is_query_container() || renamed
                || old.box_style.anim.is_some() || style.box_style.anim.is_some()
            {
                return Err(Fallback);
            }
            self.updates.push(NodeStyleUpdate {
                node, paint_idx: None, old_style: old.clone(), new_style: style.clone(), paint_only: true,
                text_or_deco_changed: false, bounds_changed: false,
            });
        } else if style_changed {
            if old.box_style.display == Display::None || style.box_style.display == Display::None
                || is_container || old.box_style.is_query_container() || renamed
                || old.box_style.misc.counter_reset != style.box_style.misc.counter_reset
                || old.box_style.misc.counter_increment != style.box_style.misc.counter_increment
                || old.box_style.misc.counter_set != style.box_style.misc.counter_set
                || old.inherited.list_style_type != style.inherited.list_style_type
                || old.inherited.quotes != style.inherited.quotes
                || (old.box_style.display != style.box_style.display
                    && (matches!(old.box_style.display, Display::Contents | Display::ListItem)
                        || matches!(style.box_style.display, Display::Contents | Display::ListItem)))
            {
                return Err(Fallback);
            }
            let paint_idx = self.tree.index_of(layout_id(node));
            let target_ok = paint_idx.is_some_and(|i| {
                let n = &self.tree.nodes[i];
                // Under an effect the box shows the sampled style, not its base.
                let old = self.styles.elements.get(&node).unwrap_or(old);
                // Layout can multiply a box's painted opacity (e.g. abspos under a clamped-out
                // translucent ancestor); avoid overwriting that layout-adjusted opacity in place,
                // including when fading in from 0 (where 0 * mul == 0 hides the multiplier).
                if n.style.box_style.fx.opacity != old.box_style.fx.opacity
                    || (old.box_style.fx.opacity == 0.0
                        && style.box_style.fx.opacity > 0.0
                        && has_ancestor_line_clamp_dom(dom, scope.shadow, self.styles, node))
                {
                    return false;
                }
                if !paint_target_preserves_layout(self.tree, i, data, old, style) {
                    return false;
                }
                if matches!(n.content, PaintContent::Form(_)) {
                    self.tree.canvas_background_node != Some(i)
                        && !n.is_ib_wrapper()
                        && !n.parent.is_some_and(|p| self.tree.nodes[p].is_ib_wrapper())
                        && !in_multicol(self.tree, i)
                        && old.box_style.paint.author_face == style.box_style.paint.author_face
                } else {
                    valid_paint_target(self.tree, i)
                }
            });
            let focused_textarea_caret = self.focus == Some(node)
                && data.is_html("textarea")
                && old.inherited.caret_color.unwrap_or(old.inherited.color)
                    != style.inherited.caret_color.unwrap_or(style.inherited.color);
            let text_or_deco_changed = text_or_decoration_changed(old, style);
            let contents_deco = text_or_deco_changed
                && has_contents_decoration_around(dom, scope.shadow, self.styles, self.has_carousel, node);
            // Descendant styles are still pending. Check an in-flow
            // transform with its descendants after the complete walk.
            let empty = |i: usize| {
                let n = &self.tree.nodes[i];
                n.children.is_empty() && n.lines.is_empty() && dom.first_child(node).is_none()
                    && dom.shadow_root(node).is_none() && !self.styles.before.contains_key(&node)
                    && !self.styles.after.contains_key(&node)
            };
            // Layout worklets can use paint properties as sizing inputs.
            let custom = |s: &ComputedStyle| s.box_style.ext.as_ref().is_some_and(|e| e.layout_name.is_some());
            let paint_only = target_ok && !focused_textarea_caret && !contents_deco
                && !custom(style) && !parent.is_some_and(|s| custom(s))
                && (is_paint_only_diff(old, style)
                    || paint_idx.is_some_and(|i| crate::style_patch::opacity_restack(&self.tree.nodes[i], old, style) && empty(i)))
                && !paint_idx.is_some_and(|i| near_cross_owner_arabic(self.tree, i))
                && (!transform_props_differ(&old.box_style, &style.box_style) || paint_idx.is_some_and(|i| {
                    if self.tree.nodes[i].style.has_transform() == style.has_transform() {
                        return transform_patch(self.tree, i, style, || true, |_| false).is_some();
                    }
                    if old.is_out_of_flow() && !empty(i) { return false; }
                    self.pending_transforms.push((self.updates.len(), i));
                    true
                }));
            let bounds_changed = paint_only && paint_bounds_changed(old, style);
            if !paint_only {
                self.layout_roots.push(boxed(dom, self.styles, node));
            }
            self.updates.push(NodeStyleUpdate {
                node, paint_idx, old_style: old.clone(), new_style: style.clone(), paint_only, text_or_deco_changed, bounds_changed,
            });
        }
        let style_label = data.is_html("button") && style.box_style.display != Display::None;
        let style_svg = is_svg && style.box_style.display != Display::None;
        // Visibility transitions must add or prune all cached descendant styles.
        if scope.defer(node, old) != scope.defer(node, style) { return Err(Fallback); }
        if reuse_descendants(dom, self.child_list, node, walk, style_changed) { return Ok(()); }
        if (has_children || style_label || style_svg) && !scope.defer(node, style) {
            if is_container { self.worker.push_container(scope.shared_container_entry(node, &resolved)); }
            let siblings = Siblings::of(scope, node, data, engine, walk);
            for child in flat_kids(dom, node, data, scope.shadow).filter(|&c| dom.element_data(c).is_some()) {
                let (engine, walk) = siblings.enter(scope, child);
                self.visit(child, engine, Some(&resolved), walk)?;
            }
            if is_container { self.worker.pop_container(); }
        }
        Ok(())
    }
}

/// True when an element sits under a `display: none` ancestor.
pub(crate) fn under_display_none(host: &WebHost, node: NodeId) -> bool {
    flat_ancestors(&host.page.dom, node).any(|a| {
        host.styles.elements.get(&a).is_some_and(|s| s.box_style.display == Display::None)
    })
}

/// True when an element sits under a replaced ancestor whose children full restyle skips
/// (such as `<select>`), other than `<button>` / SVG.
fn under_replaced_ancestor(host: &WebHost, node: NodeId) -> bool {
    flat_ancestors(&host.page.dom, node).any(|a| {
        host.page.dom.element_data(a).is_some_and(|d| is_replaced(d) && !d.is_html("button") && d.ns != Namespace::Svg
            && host.styles.elements.get(&a).is_none_or(|s| is_replaced_box(d, s)))
    })
}

/// True when the flat tree leaves out an element or what it is in.
fn outside_flat_tree(dom: &Dom, node: NodeId) -> bool {
    let mut at = node;
    while let Some(parent) = flat_parent_element(dom, at) { at = parent; }
    dom.parent(at).is_some_and(|p| dom.element_data(p).is_some())
}

/// A structural edit below a skipped boundary must wait for the same reveal as a full cascade.
fn under_hidden_or_deferred(host: &WebHost, node: NodeId) -> bool {
    flat_ancestors(&host.page.dom, node).any(|a| host.styles.elements.get(&a)
        .is_some_and(|s| s.box_style.display == Display::None || host.styles.containers.defer(a, s)))
}

/// True when an element sits under any ancestor skipped by full restyle, or in none.
fn under_unwalked_ancestor(host: &WebHost, node: NodeId) -> bool {
    under_hidden_or_deferred(host, node) || under_replaced_ancestor(host, node) || outside_flat_tree(&host.page.dom, node)
}

/// Checks the results of queries against newly measured containers, including
/// the containers' own pseudos. Each descendant also inherits a unit basis for
/// future keyframes. Updating just that metadata leaves every used value intact
/// unless an effect is already reading it.
pub(crate) fn update_container_sizes(host: &mut WebHost, roots: &[NodeId]) -> bool {
    // A measured condition may change only the before-change style. The
    // ordinary cascade below cannot see a new transition from @starting-style.
    if (host.engine.has_starting_styles() || host.shadow.shadow_engines.values().any(StyleEngine::has_starting_styles))
        && (!host.has_rendered_once || host.animations.first_rendered.iter().any(|&(n, target)|
            target.styles(&host.styles).get(&n).is_some_and(|s| s.box_style.anim.is_some())))
    { return false; }
    let mut updates = Vec::new();
    if !walk_subtrees(host, roots, None, Some(&mut updates)).rest.is_empty() { return false; }
    if updates.is_empty() { return true; }
    if host.animations.has_effects() {
        // Keyframes may read the new unit basis even when no ordinary
        // declaration does. Unrelated running effects keep their samples.
        let changed: HashSet<_> = roots.iter().copied().collect();
        if crate::anim_patch::effect_nodes(&host.animations).any(|n| changed.contains(&n)
            || flat_ancestors(&host.page.dom, n).any(|a| changed.contains(&a)))
            || updates.iter().any(|(n, _, _)| host.base_styles.elements.contains_key(n)
                || host.animations.animated_nodes.contains(n))
        { return false; }
    }
    for (node, target, style) in updates {
        let id = if target == AnimTarget::Element { Some(layout_id(node)) }
            else { crate::anim_patch::pseudo_box_id(host, node, target) };
        if let Some(id) = id {
            // Fragments can have their own layout-adjusted style. Update
            // just the unit basis in that case, preserving those adjustments.
            let previous = target.styles(&host.styles).get_arc(&node).unwrap();
            let tree = &mut host.paint_tree;
            for k in 0..tree.fragments_of(id).len() {
                let i = tree.fragments_of(id)[k];
                let paint = &mut tree.nodes[i].style;
                if Arc::ptr_eq(previous, paint) {
                    *paint = style.clone();
                } else {
                    let inherited = Arc::make_mut(&mut Arc::make_mut(paint).inherited);
                    let ext = Arc::make_mut(inherited.ext.get_or_insert_with(Default::default));
                    ext.container_sizes = style.inherited.ext.as_ref().unwrap().container_sizes;
                }
            }
        }
        if target == AnimTarget::Element {
            crate::hover_fast::set_base_style(host, node, style);
        } else {
            target.styles_mut(&mut host.styles).insert_arc(node, style);
        }
    }
    true
}

/// Restyles `roots` and their flat-tree descendants. The old style of an element under an animation is its base (un-animated) style.
pub(crate) fn recompute_subtrees(host: &mut WebHost, roots: &[NodeId], child_list: Option<NodeId>) -> Restyled {
    walk_subtrees(host, roots, child_list, None)
}

fn walk_subtrees(host: &mut WebHost, roots: &[NodeId], child_list: Option<NodeId>, sizes: Option<&mut SizeUpdates>) -> Restyled {
    if crate::hover_fast::focus_within_is_stale(host) {
        return Restyled { result: SubtreeRestyleResult::NoChange, svgs: Vec::new(), rest: roots.to_vec() };
    }
    if host.page.table_hints.is_none() {
        host.page.table_hints = Some(TableHints::of(&host.page.dom, host.page.doc));
    }
    let host = &*host;
    let hints = &host.page.table_hints.as_ref().expect("table hints computed above").rules;
    let scope = document_scope(host, hints);
    let dom = scope.dom;
    let mut rest = Vec::new();
    let mut cx = Restyle {
        scope: &scope, worker: StyleWorker::within(&scope),
        styles: &host.styles, base: &host.base_styles, tree: &host.paint_tree, focus: host.input.focus,
        has_carousel: !host.page.pictures.carousel.scrollers.is_empty(),
        child_list: child_list.filter(|_| !scope.dynamic_containers), sizes,
        updates: Vec::new(), pending_transforms: Vec::new(), layout_roots: Vec::new(), svgs: Vec::new(),
    };
    for &root in roots {
        // A size check stages one atomic batch. A single changed query
        // sends all roots through the cascade, including those still ahead.
        if cx.sizes.is_some() && !rest.is_empty() { break; }
        // Gone, or taken out of the document since it was queued.
        if dom.element_data(root).is_none() || dom.composed_root(root) != host.page.doc {
            continue;
        }
        if cx.shown(root).is_none() {
            if !under_unwalked_ancestor(host, root) { rest.push(root); }
            continue;
        }
        if outside_flat_tree(dom, root) { continue; }
        let parent = flat_parent_element(dom, root);
        let parent_style = parent.and_then(|p| cx.shown(p));
        if parent.is_some() && parent_style.is_none() {
            rest.push(root);
            continue;
        }
        let (engine, walk) = scope.enter(root, parent);
        cx.worker.start_in(&scope, host, root);
        let before = (cx.updates.len(), cx.pending_transforms.len(), cx.layout_roots.len(), cx.svgs.len());
        if cx.visit(root, engine, parent_style, walk).is_err() {
            cx.updates.truncate(before.0);
            cx.pending_transforms.truncate(before.1);
            cx.layout_roots.truncate(before.2);
            cx.svgs.truncate(before.3);
            rest.push(root);
            continue;
        }
        // A root inside an `<svg>` changes that picture.
        let in_svg = |n: &NodeId| dom.element_data(*n).is_some_and(|d| d.ns == Namespace::Svg);
        if let Some(svg) = std::iter::once(root).chain(dom.ancestors(root)).take_while(in_svg).last()
            .filter(|&n| dom.element_data(n).is_some_and(|d| d.tag == "svg") && !cx.svgs.contains(&n))
        {
            cx.svgs.push(svg);
        }
    }
    // Wait for the whole batch before checking containing blocks and counting
    // any transformed siblings whose effect must remain in place.
    if !cx.pending_transforms.is_empty() {
        let touched: HashSet<_> = cx.updates.iter().filter_map(|u| u.paint_idx).collect();
        let safe = host.dirty.local_layout_roots.is_empty() && cx.layout_roots.is_empty() && rest.is_empty()
            && cx.pending_transforms.iter().all(|&(index, i)| {
                let u = &cx.updates[index];
                let below = || crate::anim_patch::out_of_flow_below_in(dom, &host.shadow, cx.styles, u.node);
                transform_patch(cx.tree, i, &u.new_style, below, |s| !touched.contains(&s)).is_some()
            });
        if !safe {
            for (index, _) in cx.pending_transforms {
                let u = &mut cx.updates[index];
                u.paint_only = false;
                cx.layout_roots.push(u.node);
            }
        }
    }
    let Restyle { updates, layout_roots, svgs, .. } = cx;
    let result = if updates.is_empty() {
        SubtreeRestyleResult::NoChange
    } else if layout_roots.is_empty() {
        SubtreeRestyleResult::PaintOnly(updates)
    } else {
        SubtreeRestyleResult::NeedsLayout { updates, layout_roots }
    };
    Restyled { result, svgs, rest }
}

#[derive(Clone, Copy)]
pub(crate) struct ChildListChange<'a> {
    pub parent: NodeId,
    /// Actual child-list edits, empty when only attributes changed below the parent.
    pub edits: &'a [NodeId],
    pub only_structure: bool,
}

/// Restyles `roots` and their descendants for structural DOM tree/text/visibility edits
/// (including newly inserted elements, `display: none <-> visible` changes, updated
/// `::before`/`::after`/`::marker` pseudos, and inline `<svg>` elements), committing the
/// changed styles with the transitions they start and syncing touched inline `<svg>`s without
/// restyling the rest of the document. Returns `false`, leaving `host` unchanged, when only a
/// full restyle is exact.
pub(crate) fn recompute_structural_subtrees(host: &mut WebHost, roots: &[NodeId], change: Option<ChildListChange<'_>>) -> bool {
    let child_list = change.as_ref().map(|c| c.parent);
    if !host.has_rendered_once
        || host.paint_tree.nodes.is_empty()
        || crate::hover_fast::focus_within_is_stale(host)
    {
        return false;
    }
    if host.page.table_hints.is_none() {
        host.page.table_hints = Some(TableHints::of(&host.page.dom, host.page.doc));
    }
    let effects: HashSet<NodeId> = crate::anim_patch::effect_nodes(&host.animations).collect();
    let far_effects: HashSet<NodeId> = crate::anim_patch::far_effect_nodes(&host.animations, &host.page.dom).collect();
    // A clean child can still need new keyframe stops after a sibling edit,
    // including when it renders under a slot instead of its DOM parent.
    if child_list.is_some() && far_effects.iter().any(|&n| host.page.dom.parent(n) == child_list) {
        return false;
    }
    // If any previously animated or base-styled element was detached OR moved under an
    // existing `display: none` ancestor, fall back to full restyle so `AnimationEngine::reconcile`
    // removes its effect cleanly.
    if host.animations.animated_nodes.iter().copied()
        .chain(effects.iter().copied())
        .chain(host.base_styles.elements.keys())
        .any(|n| host.page.dom.composed_root(n) != host.page.doc || under_unwalked_ancestor(host, n))
    {
        return false;
    }

    /// An element whose style, or the style of a pseudo-element of it, changed.
    struct StructEntry<'a> {
        node: NodeId,
        old: Option<&'a Arc<ComputedStyle>>,
        styles: SharedStyles,
    }

    fn prune_cached_styles_under(host: &mut WebHost, root: NodeId, include_root: bool) {
        crate::style_patch::prune_cached_styles(host, root, include_root, false);
    }

    struct StructRestyle<'a> {
        scope: &'a StyleScope<'a>,
        worker: StyleWorker<'a, 'a>,
        styles: &'a Styles,
        base: &'a Styles,
        effects: &'a HashSet<NodeId>,
        far_effects: &'a HashSet<NodeId>,
        /// Whether a rule may give a box that comes a style to start its transitions from.
        starting_styles: bool,
        tree: &'a PaintableTree,
        doc_engine: &'a StyleEngine,
        vp: makepad_web_css::ViewportCtx,
        /// Boxes that start being rendered with a transition, and the `@starting-style` style
        /// each starts it from.
        starting: Vec<(NodeId, ComputedStyle)>,
        child_list: Option<NodeId>,
        /// No selector reads the edit of `child_list` from a sibling of the inserted or removed
        /// node: its other children keep their styles while it keeps its own.
        siblings_kept: bool,
        entries: Vec<StructEntry<'a>>,
        /// First measurement will supply the size for these containers.
        new_containers: Vec<(NodeId, usize)>,
        /// Local effects keep their sample when only the sibling position changed.
        positions: Vec<(NodeId, (u32, u32))>,
        /// The list items seen: their numbers follow from the items before them.
        items: Vec<NodeId>,
        /// Children the flat tree leaves out: no slot takes them, or the slot they are in has others.
        left_out: Vec<NodeId>,
        /// What shows no children (`display: none`, a replaced element) and may have shown or been given some.
        childless: Vec<NodeId>,
        touched_svgs: Vec<NodeId>,
    }

    fn is_table_display(d: Display) -> bool {
        matches!(
            d,
            Display::Table | Display::InlineTable | Display::TableRowGroup | Display::TableHeaderGroup
                | Display::TableFooterGroup | Display::TableRow | Display::TableColumnGroup
                | Display::TableColumn | Display::TableCell
        )
    }

    impl<'a> StructRestyle<'a> {
        /// `fresh`: the parent starts being rendered in this pass.
        fn visit(&mut self, node: NodeId, engine: &'a StyleEngine, parent: Option<&Arc<ComputedStyle>>, walk: Walk, inside_svg: bool, fresh: bool) -> Result<(), Fallback> {
            let scope = self.scope;
            let dom = scope.dom;
            let Some(data) = dom.element_data(node) else { return Ok(()) };
            if walk.depth >= MAX_TREE_DEPTH {
                return Err(Fallback);
            }
            // Media and canvas are replaced leaves in both walks. Their picture
            // and intrinsic dimensions are inputs to layout, independent of style.
            if data.is_html("frame") || data.is_html("base") || data.is_html("object") {
                return Err(Fallback);
            }
            let old = shown_style(self.base, self.styles, node);
            let uses_counters = crate::tree_build::style_uses_named_counters_or_quotes;
            if self.far_effects.contains(&node) || old.is_some_and(|o| uses_counters(o)) {
                return Err(Fallback);
            }
            let resolved = resolve_element(scope, engine, node, data, parent, &mut self.worker, walk);
            let style = &resolved.style;
            // Its descendants' name-only queries must be asked again.
            if old.is_some_and(|o| o.box_style.fx.container_names != style.box_style.fx.container_names) {
                return Err(Fallback);
            }
            let mut style_changed = old != Some(style);
            // The cascade stores the sibling position for every CSS animation,
            // even when none of its tracks read it. Keep both style maps current
            // for future keyframes without replacing the sampled values.
            if style_changed && self.effects.contains(&node) {
                if let (Some(base), Some(position)) = (old, style.box_style.ext.as_ref().and_then(|e| e.sibling_info)) {
                    let mut updated = (**base).clone();
                    updated.box_style.ext.get_or_insert_with(Default::default).sibling_info = Some(position);
                    if updated == **style {
                        self.positions.push((node, position));
                        style_changed = false;
                    }
                }
            }
            // An unchanged local frame already has a holder. Layout checks
            // subframes before splicing a subtree that contains one.
            if data.is_html("iframe") && (fresh || style_changed || dom.dirty_bits(node) != 0
                || style.box_style.display != Display::None && !self.tree.subframes.contains_key(&layout_id(node)))
            {
                return Err(Fallback);
            }
            let is_container = style.box_style.holds_query_container(scope.named_containers);
            if is_container {
                let depth = self.worker.containers().len() + 1;
                if style.box_style.fx.scroll_state_container || style.box_style.fx.anchored_container {
                    return Err(Fallback);
                }
                if old.is_none() && !self.styles.containers.contains_key(&node) {
                    self.new_containers.push((node, depth));
                } else if !self.styles.containers.contains_key(&node) || depth > self.styles.max_container_depth
                    || style_changed && old.is_none_or(|o| o.inherited != style.inherited || o.box_style != style.box_style)
                {
                    return Err(Fallback);
                }
                // A custom property alone keeps the measured box. Descendant
                // style queries read the new values from the entry pushed below.
            } else if old.is_some_and(|o| o.box_style.holds_query_container(scope.named_containers)) {
                return Err(Fallback);
            }
            // The viewport and the canvas take properties from these two.
            if style_changed && (data.is_html("body") || data.is_html("html")) { return Err(Fallback); }
            // Keyframes start with the box they are on.
            let starts = |s: &ComputedStyle| s.box_style.anim.as_deref()
                .is_some_and(|anim| self.starting_styles || !anim.resolved_animations().is_empty());
            let keyframes = |s: &ComputedStyle| s.box_style.anim.as_deref().is_some_and(|anim| !anim.resolved_animations().is_empty());
            // A box that starts being rendered transitions from its `@starting-style`; one
            // that was rendered transitions from what it showed (`reconcile_transitions`).
            let fresh = fresh || old.is_none_or(|o| o.box_style.display == Display::None);
            if style_changed && keyframes(style) {
                return Err(Fallback);
            }
            if style_changed && fresh && self.starting_styles && style.box_style.display != Display::None
                && style.box_style.anim.as_deref().is_some_and(|a| !a.resolved_transitions().is_empty())
            {
                let engine = crate::anim_runtime::starting_engine(dom, node, self.doc_engine, &scope.shadow.shadow_engines);
                if engine.has_starting_styles() {
                    let start = crate::anim_runtime::starting_style(dom, node, crate::web_anim_engine::AnimTarget::Element, style,
                        style, parent.map(|p| &**p), engine, self.worker.containers(), self.vp)
                        .ok_or(Fallback)?;
                    // A starting style that hides the box is the full reconciliation's to judge.
                    if start.box_style.display == Display::None {
                        return Err(Fallback);
                    }
                    if start != **style {
                        self.starting.push((node, start));
                    }
                }
            }
            if uses_counters(style)
                || is_table_display(style.box_style.display)
                || old.is_some_and(|o| is_table_display(o.box_style.display))
            {
                return Err(Fallback);
            }
            let maps = self.styles;
            let mut changed = style_changed;
            for (map, new) in [(&maps.before, &resolved.before), (&maps.after, &resolved.after), (&maps.marker, &resolved.marker)] {
                let (shown, new) = (map.get(&node), new.as_deref());
                let pseudo_changed = shown != new;
                changed |= pseudo_changed;
                // Nothing a new element shows has a value to leave.
                let moves = |s: &ComputedStyle| if old.is_some() { s.box_style.anim.is_some() } else { starts(s) };
                // A pseudo can inherit a new variable without changing a
                // single transition endpoint. Keep its computed variables,
                // but leave running effects and custom transitions to the
                // document's animation reconciliation.
                let vars_only = || shown.zip(new).is_some_and(|(a, b)| {
                    !fresh && !self.effects.contains(&node) && style.box_style.display != Display::None
                        && a.inherited == b.inherited && a.box_style == b.box_style
                        && b.box_style.anim.as_deref().is_some_and(|anim| {
                            let changed = |e| crate::anim_custom_interp::custom_transition_changed(node, anim, a, b, e);
                            anim.animation_name.iter().all(Option::is_none)
                                && !changed(self.doc_engine) && (std::ptr::eq(engine, self.doc_engine) || !changed(engine))
                        })
                });
                if [shown, new].into_iter().flatten().any(uses_counters)
                    || pseudo_changed && [shown, new].into_iter().flatten().any(moves) && !vars_only()
                {
                    return Err(Fallback);
                }
            }
            // Committing a new pseudo also writes its owner's base style.
            // A running effect must keep the sampled style on that owner.
            if changed && !style_changed && self.effects.contains(&node) { return Err(Fallback); }
            if resolved.marker.is_some() || style.box_style.display == Display::ListItem { self.items.push(node); }
            let is_outer_svg = !inside_svg && data.ns == Namespace::Svg && data.tag == "svg";
            if is_outer_svg {
                self.touched_svgs.push(node);
            }
            let is_none = style.box_style.display == Display::None;
            let has_children = !is_none && !is_replaced_box(data, style);
            let style_label = data.is_html("button") && !is_none;
            let style_svg = data.ns == Namespace::Svg && !is_none;
            let walk_children = (has_children || style_label || style_svg) && !scope.defer(node, style);
            if !walk_children && !self.effects.is_empty() {
                // Reconcile effects on the same flat descendants that lose their
                // styles, including assigned children beneath a hidden slot.
                let mut stack = dom.flat_children(node);
                while let Some(n) = stack.pop() {
                    if self.effects.contains(&n) { return Err(Fallback); }
                    if let Some(data) = dom.element_data(n) {
                        stack.extend(flat_kids(dom, n, data, scope.shadow));
                    }
                }
            }
            let reuse = reuse_descendants(dom, self.child_list, node, walk, style_changed);
            if walk_children && !reuse {
                if data.shadow_root.is_some() || data.is_html("slot") {
                    self.left_out.extend(dom.children(node).filter(|&c| dom.element_data(c).is_some() && flat_parent_element(dom, c).is_none()));
                }
                let siblings = Siblings::of(scope, node, data, engine, walk);
                let keep = self.siblings_kept && self.child_list == Some(node) && !style_changed
                    && data.shadow_root.is_none() && !data.is_html("slot");
                if is_container { self.worker.push_container(scope.shared_container_entry(node, style)); }
                for child in flat_kids(dom, node, data, scope.shadow).filter(|&c| dom.element_data(c).is_some()) {
                    if let Some(kept) = self.styles.elements.get(&child).filter(|s| keep && dom.dirty_bits(child) == 0
                        && !SharedStyles::records_position(s, [self.styles.marker.get(&child),
                            self.styles.before.get(&child), self.styles.after.get(&child)]))
                    {
                        if kept.box_style.display == Display::ListItem || self.styles.marker.contains_key(&child) { self.items.push(child); }
                        continue;
                    }
                    let (engine, walk) = siblings.enter(scope, child);
                    self.visit(child, engine, Some(style), walk, inside_svg || is_outer_svg, fresh)?;
                }
                if is_container { self.worker.pop_container(); }
            }
            if !walk_children && (changed || dom.dirty_bits(node) != 0) { self.childless.push(node); }
            if changed { self.entries.push(StructEntry { node, old, styles: resolved }); }
            Ok(())
        }
    }

    let mut layout_roots: Vec<NodeId> = Vec::new();
    let mut hidden_roots_to_prune: Vec<NodeId> = Vec::new();
    let restyle = {
        let host_ref = &*host;
        let Some(hints) = host_ref.page.table_hints.as_ref().map(|h| &h.rules) else { return false };
        let scope = document_scope(host_ref, hints);
        let dom = scope.dom;
        // A container condition can read its position in a changed child list.
        let child_list = child_list.filter(|_| !scope.dynamic_containers);
        let mut cx = StructRestyle {
            scope: &scope,
            worker: StyleWorker::within(&scope),
            styles: &host_ref.styles,
            base: &host_ref.base_styles,
            effects: &effects,
            far_effects: &far_effects,
            starting_styles: std::iter::once(&host_ref.engine).chain(host_ref.shadow.shadow_engines.values()).any(|e| e.has_starting_styles()),
            tree: &host_ref.paint_tree,
            doc_engine: &host_ref.engine,
            vp: host_ref.media_ctx(),
            starting: Vec::new(),
            child_list,
            siblings_kept: child_list.is_some() && change.is_some_and(|c| c.only_structure) && std::iter::once(&host_ref.engine)
                .chain(host_ref.shadow.shadow_engines.values()).chain([crate::style_parallel::ua_engine()]).all(|e| {
                    use makepad_web_css::Reach;
                    let edit = e.invalidation().child_list();
                    edit.anchors().is_empty() && !edit.reach().intersects(Reach::NEXT_SIBLING | Reach::FOLLOWING_SIBLINGS
                        | Reach::PRECEDING_SIBLINGS | Reach::SIBLING_SUBTREES | Reach::ANCESTOR_SIBLINGS)
                }),
            entries: Vec::new(),
            new_containers: Vec::new(),
            positions: Vec::new(),
            items: Vec::new(),
            left_out: Vec::new(),
            childless: Vec::new(),
            touched_svgs: Vec::new(),
        };
        // Counters and quotes run on through the document. Only what is not
        // rendered, before or after the edit, leaves the ones that follow alone.
        let counted = host_ref.styles.has_named_counters_or_quotes;
        for &root in roots {
            if dom.element_data(root).is_none() || dom.composed_root(root) != host_ref.page.doc {
                continue;
            }
            if outside_flat_tree(dom, root) {
                if counted { return false; }
                cx.left_out.push(root);
                continue;
            }
            if !far_effects.is_empty() && flat_ancestors(dom, root).any(|a| far_effects.contains(&a)) {
                return false;
            }
            if under_hidden_or_deferred(host_ref, root) {
                if std::iter::once(root)
                    .chain(flat_ancestors(dom, root))
                    .any(|a| dom.element_data(a).is_some_and(|d| d.ns == Namespace::Svg))
                {
                    return false;
                }
                hidden_roots_to_prune.push(root);
                continue;
            }
            if under_replaced_ancestor(host_ref, root) {
                // Mutations inside replaced controls (e.g. `<option>` text or `<optgroup>` inside
                // `<select>`) can alter the control's label and intrinsic width; take the full pass.
                return false;
            }
            let Some(parent) = flat_parent_element(dom, root) else {
                return false;
            };
            let Some(parent_style) = shown_style(cx.base, cx.styles, parent) else {
                return false;
            };
            let old_display = cx.styles.elements.get(&root).map(|s| s.box_style.display);
            if counted && old_display.is_some_and(|d| d != Display::None) { return false; }
            let (engine, walk) = scope.enter(root, Some(parent));
            cx.worker.start_in(&scope, host_ref, root);
            if cx.visit(root, engine, Some(parent_style), walk, false, false).is_err() {
                return false;
            }
            let new_display = cx.entries.last().filter(|e| e.node == root).map_or(old_display, |e| Some(e.styles.style.box_style.display));
            // If `root` flipped `display: none <-> visible` (so it had or now has no paint box),
            // climb its layout root to `parent` so `parent` splices `root` in/out cleanly.
            let was_none = old_display.is_none_or(|d| d == Display::None);
            let now_none = new_display.is_none_or(|d| d == Display::None);
            if was_none && now_none {
                // `cx.visit` already queued `root` with `is_none: true`, so the loop below
                // prunes stale descendant styles while committing `root`'s updated style.
                continue;
            }
            if counted { return false; }
            // What has no box of its own (`display: contents`, a slot) shows in the box around it.
            let boxless = now_none || was_none || [old_display, new_display].contains(&Some(Display::Contents));
            let shown = cx.entries.last().filter(|e| e.node == root).map(|e| &*e.styles.style);
            let overlay = shown.is_some_and(|new| crate::relayout_local::overlay::is_overlay(cx.styles.elements.get(&root), Some(new)));
            layout_roots.push(if boxless && !overlay { boxed(dom, cx.styles, parent) } else { root });
        }
        // The selector search may have reached well above the changed
        // boxes. If it found no new styles, lay out the actual edits.
        if let Some(change) = change.filter(|c| child_list.is_some() && layout_roots.as_slice() == [c.parent]
            && !c.edits.is_empty() && !c.edits.contains(&c.parent) && cx.entries.is_empty() && cx.left_out.is_empty()
            && cx.items.is_empty() && cx.touched_svgs.is_empty()
            && c.edits.iter().all(|&n| !under_replaced_ancestor(host_ref, n)
                && (under_hidden_or_deferred(host_ref, n) || cx.styles.elements.contains_key(&n))))
        {
            layout_roots.clear();
            for &n in change.edits {
                if !under_hidden_or_deferred(host_ref, n) && cx.styles.elements.get(&n).is_some_and(|s| s.box_style.display != Display::None) {
                    layout_roots.push(boxed(dom, cx.styles, n));
                }
            }
        }
        // What was there and has another style may start a transition, or turn one that runs; a
        // box that starts being rendered transitions from its `@starting-style`.
        let starting: std::collections::HashMap<NodeId, ComputedStyle> = cx.starting.drain(..).collect();
        let restyled = || cx.entries.iter().filter_map(|e| {
            let old = starting.get(&e.node).or_else(|| e.old.map(|o| &**o))?;
            Some((e, old))
        });
        // A variable on an ancestor can change thousands of styles. Only
        // stage copies for transition candidates, effects and the parents
        // they resolve against. Inherited effects also need their base rows.
        let parents: HashSet<_> = effects.iter().flat_map(|&node| {
            [dom.parent(node), flat_ancestors(dom, node).find(|&n| dom.element_data(n).is_some())]
        }).flatten().collect();
        let updates: Vec<NodeStyleUpdate> = restyled().filter(|(e, old)| {
            (old.box_style.anim.is_some() || e.styles.style.box_style.anim.is_some()
                || effects.contains(&e.node) || parents.contains(&e.node)
                || host_ref.base_styles.elements.contains_key(&e.node)) && **old != *e.styles.style
        }).map(|(e, old)| NodeStyleUpdate {
            node: e.node, paint_idx: None, old_style: old.clone(), new_style: (*e.styles.style).clone(), paint_only: false,
            text_or_deco_changed: false, bounds_changed: false,
        }).collect();
        let entries: Vec<_> = cx.entries.into_iter().map(|e| (e.node, e.styles)).collect();
        (entries, updates, starting, cx.items, cx.left_out, cx.childless, cx.touched_svgs, cx.positions, cx.new_containers)
    };
    let (entries, updates, starting, items, left_out, childless, touched_svgs, positions, new_containers) = restyle;
    if !updates.is_empty() {
        // The starting style is what such a box showed when its transitions start.
        let shown: Vec<(NodeId, Option<Arc<ComputedStyle>>)> = starting.into_iter()
            .map(|(node, start)| {
                let prev = host.styles.elements.get_arc(&node).cloned();
                host.styles.elements.insert_arc(node, Arc::new(start));
                (node, prev)
            })
            .collect();
        let reconciled = crate::anim_patch::reconcile_started_transitions(host, &updates, host.clock.anim_now(), true);
        for (node, prev) in shown {
            match prev {
                Some(prev) => { host.styles.elements.insert_arc(node, prev); }
                None => { host.styles.elements.remove(&node); }
            }
        }
        if !reconciled {
            return false;
        }
    }

    // A new container starts without a measured size, just as on a full
    // cascade. Include it in the document's query convergence loop before
    // committing descendants that may start transitions in a later pass.
    for (node, depth) in new_containers {
        host.styles.containers.insert(node, Default::default());
        host.styles.max_container_depth = host.styles.max_container_depth.max(depth);
    }
    for (node, position) in positions {
        for map in [&mut host.base_styles.elements, &mut host.styles.elements] {
            if let Some(style) = map.get_mut(&node) {
                style.box_style.ext.get_or_insert_with(Default::default).sibling_info = Some(position);
            }
        }
    }
    for hr in hidden_roots_to_prune.into_iter().chain(left_out) {
        // Clear any stale cached styles on previously visible nodes (including shadow descendants)
        // moved under an existing `display: none` ancestor, or out of the flat tree, so
        // `getComputedStyle` recomputes on demand.
        prune_cached_styles_under(host, hr, true);
    }
    for node in childless { prune_cached_styles_under(host, node, false); }
    let old = &host.styles.elements;
    host.page.scroll_state.anchoring.note_flow(entries.iter().filter_map(|(n, new)| Some((*n, old.get(n)?, &*new.style))));
    let mut styled_nodes = Vec::with_capacity(entries.len());
    for (node, SharedStyles { style, marker, before, after }) in entries {
        if !host.styles.containers.is_empty() {
            let boxes = [(AnimTarget::Element, Some(&style)), (AnimTarget::Marker, marker.as_ref()),
                (AnimTarget::Before, before.as_ref()), (AnimTarget::After, after.as_ref())];
            for (target, style) in boxes {
                if let Some(style) = style { host.animations.note_rendered(node, target, &host.styles, style); }
            }
        }
        if let Some(reuse) = &mut host.page.layout_reuse {
            // Inherited custom properties are observable even when no
            // declaration consumes them. Refresh an unchanged box in place
            // and let any descendant that used the value invalidate it.
            let id = layout_id(node);
            let retained = match host.paint_tree.fragments_of(id) {
                &[i] if before.is_none() && after.is_none() && marker.is_none()
                    && !host.styles.before.contains_key(&node) && !host.styles.after.contains_key(&node)
                    && !host.styles.marker.contains_key(&node) && !host.base_styles.elements.contains_key(&node)
                    && host.page.dom.dirty_bits(node) == 0 && !crate::paint_worklet_css::shown_by(&style.box_style)
                    && host.page.dom.element_data(node).is_some_and(|e| e.ns == Namespace::Html) =>
                {
                    let paint = &host.paint_tree.nodes[i].style;
                    host.styles.elements.get_arc(&node).is_some_and(|old| Arc::ptr_eq(old, paint)
                        && old.inherited == style.inherited && old.box_style == style.box_style).then_some(i)
                }
                _ => None,
            };
            if let Some(i) = retained {
                host.paint_tree.nodes[i].style = style.clone();
            } else {
                reuse.dirty.insert(id);
            }
        }
        crate::hover_fast::set_base_style(host, node, style);
        for pseudo in [&before, &after, &marker].into_iter().flatten() {
            host.styles.note_counters_or_quotes(pseudo);
        }
        let maps = &mut host.styles;
        for (map, pseudo) in [(&mut maps.before, before), (&mut maps.after, after), (&mut maps.marker, marker)] {
            match pseudo {
                Some(s) => map.insert_arc(node, s),
                None => map.remove(&node),
            };
        }
        styled_nodes.push(node);
    }
    host.page.note_layout_changes(items.into_iter());
    if !styled_nodes.is_empty() {
        host.sub.devtools.frame_accum.style_dirty_count =
            host.sub.devtools.frame_accum.style_dirty_count.saturating_add(styled_nodes.len() as u32);
        host.register_background_images_for(&styled_nodes);
        crate::tree_build::carousel::request_list_style_images_for(host, &styled_nodes);
        host.sync_fonts_of_styles(&styled_nodes);
    }
    crate::svg_embed::sync_inline_svgs_incremental(host, &touched_svgs);
    if !host.dirty.layout {
        crate::style_inval::push_unique(&mut host.dirty.local_layout_roots, layout_roots);
    }
    true
}

#[cfg(test)]
#[path = "style_restyle_tests.rs"]
mod tests;
