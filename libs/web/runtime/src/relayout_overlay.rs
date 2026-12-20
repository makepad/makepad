//! An absolutely positioned or viewport-fixed box that changes, laid out alone.
//!
//! Its containing block keeps its size and everything in flow its place, so only the box itself
//! and the overflow of the boxes around it change: a menu that opens lays out the menu.
#![forbid(unsafe_code)]

use super::*;
use crate::transform_patch::contains;
use crate::tree_build::flat_kids;
use makepad_web_css::{forms_stacking_context, Direction, FlexWrap};

pub(super) struct Overlay {
    pub node: NodeId,
    /// The box of its containing block.
    pub(super) holder: usize,
    /// Its box so far.
    pub old: Option<usize>,
    fresh: Option<Fresh>,
}

impl Overlay {
    /// An overlay that kept its place and footprint can use the same in-place
    /// geometry update as a normal block, preserving its paint and scene slots.
    pub(super) fn take_matching(&mut self, host: &WebHost) -> Option<Staged> {
        let (tree, i, fresh) = (&host.paint_tree, self.old?, self.fresh.as_ref()?);
        let (sub, root) = (&fresh.sub, fresh.nodes[0]);
        let (old, new) = (&tree.nodes[i], &sub.nodes[root]);
        if !fresh.generated.owners.is_empty() || anchored(&old.style) || anchored(&new.style)
            || old.style.box_style.motion_path().is_some() || tree.is_viewport_fixed(i) != sub.is_viewport_fixed(root)
        { return None; }
        if !tree.is_viewport_fixed(i) {
            let (before, after) = (coverage(tree, i)?, coverage(sub, root)?);
            let pad = tree.nodes[self.holder].padding_box;
            let shapes = hands_on_shapes(tree, i);
            if shapes != hands_on_shapes(sub, root) || shapes && crate::transform_patch::consumed_above(tree, self.holder)
                || before != after && !(contains(pad, before) && contains(pad, after))
            { return None; }
        }
        let remap = match_topology(tree, sub, root, i)?;
        let first = old.tree_order;
        if remap.iter().any(|&(s, o)| sub.nodes[s].tree_order.checked_sub(new.tree_order)
            != tree.nodes[o].tree_order.checked_sub(first))
            || !still_before(tree, first + order_span(sub, &fresh.nodes), order_after(host, self.node))
        { return None; }
        Some(Staged { cand: i, sub: self.fresh.take()?.sub, sub_root: root, splice: Splice::Matched(remap),
            real_style: None, ancestors: AncestorUpdate::None })
    }

    /// A complete tail replacement keeps every other paint slot stable.
    pub(super) fn replaced_tail(&self, tree: &PaintableTree) -> Option<(usize, usize)> {
        let start = self.old.unwrap_or(tree.nodes.len());
        if self.old.is_some() && start + 1 + collect_descendants(tree, start).len() != tree.nodes.len() { return None; }
        Some((self.holder, start))
    }
}

/// The box laid out anew, in document coordinates.
struct Fresh {
    sub: PaintableTree,
    /// Its boxes, the root first, parents before children.
    nodes: Vec<usize>,
    generated: Generated,
}

fn shows(style: &ComputedStyle) -> bool {
    !matches!(style.box_style.display, Display::None | Display::Contents)
}

/// True when the styles the element had and has give it an absolutely positioned box or none.
pub(crate) fn is_overlay(old: Option<&ComputedStyle>, new: Option<&ComputedStyle>) -> bool {
    [old, new].into_iter().flatten().all(|s| {
        s.box_style.display == Display::None || (shows(s) && s.is_out_of_flow())
    })
}

/// Whether `node` comes, goes, moves or takes another width as an absolutely positioned box.
pub(super) fn changes_place(host: &WebHost, node: NodeId) -> bool {
    let old = host.paint_tree.index_of(layout_id(node)).map(|i| &*host.paint_tree.nodes[i].style);
    let new = host.styles.elements.get(&node);
    is_overlay(old, new) && match (old, new.filter(|s| shows(s))) {
        (Some(old), Some(new)) => box_placement_changed(old, new) || !same_width_constraints(&old.box_style, &new.box_style),
        (old, new) => old.is_some() || new.is_some(),
    }
}

/// The nearest absolutely positioned element whose box is or holds the box `i`.
pub(super) fn overlay_around(host: &WebHost, i: usize) -> Option<NodeId> {
    let tree = &host.paint_tree;
    std::iter::once(i).chain(ancestors(tree, i))
        .find(|&k| tree.nodes[k].style.is_out_of_flow() && tree.nodes[k].id.is_some_and(|id| id.0 < PSEUDO_ID_BASE))
        .and_then(|k| dom_node(tree.nodes[k].id?, &host.owners))
}

/// True when the box reads or names an anchor, or is in the top layer.
fn anchored(style: &ComputedStyle) -> bool {
    use PropId::*;
    style.box_style.ext.as_deref().is_some_and(|e| e.anchor.is_some()
        || [AnchorName, AnchorScope, PositionAnchor, PositionArea, PositionTryFallbacks, Overlay].into_iter().any(|p| e.extra(p).is_some()))
}

/// A box whose padding box is the containing block, or the document root for
/// the initial containing block. Nothing on the way may clip or reorder it.
fn holder_of(host: &WebHost, node: NodeId, fixed: bool) -> Option<(usize, bool)> {
    let (dom, tree) = (&host.page.dom, &host.paint_tree);
    for a in flat_ancestors(dom, node).filter(|&a| dom.element_data(a).is_some()) {
        let style = host.styles.elements.get(&a)?;
        let bs = &style.box_style;
        // These show other boxes than their children's, or show those elsewhere.
        if dom.element_data(a).is_some_and(|e| e.ns != Namespace::Html || is_replaced(e) || e.is_html("details")) { return None; }
        if bs.display == Display::Contents { continue; }
        let i = tree.index_of(layout_id(a))?;
        let n = &tree.nodes[i];
        if n.content != PaintContent::Box || n.fragment_count > 1 || n.is_ib_wrapper() || !shows(style)
            || bs.ext.as_deref().is_some_and(|e| e.extra(PropId::ContentVisibility).is_some_and(|v| v != "visible"))
            || n.children.iter().any(|&c| tree.nodes[c].style.box_style.pos.order != 0)
        {
            return None;
        }
        if i == 0 && !bs.establishes_root_cb() && (fixed || !bs.positioned_containing_block()) {
            return (style.inherited.writing_mode() == WritingMode::HorizontalTb
                && n.border_box.x == 0. && n.border_box.y == 0. && !bs.has_perspective()
                && !crate::style_patch::in_multicol(tree, i)).then_some((i, true));
        }
        if bs.positioned_containing_block() || bs.establishes_abs_cb() {
            let fits = matches!(bs.display, Display::Block | Display::FlowRoot | Display::ListItem | Display::InlineBlock | Display::Flex | Display::InlineFlex)
                && style.inherited.writing_mode() == WritingMode::HorizontalTb
                && !bs.has_perspective() && !bs.transform_style_preserve_3d()
                && !crate::style_patch::in_multicol(tree, i) && ancestor_order_safe(tree, i);
            return (fits && !fixed).then_some((i, false));
        }
        let item = n.parent.is_some_and(|p| lays_out_items(tree.nodes[p].style.box_style.display));
        if bs.pos.order != 0 || forms_stacking_context(style, false, item) { return None; }
    }
    None
}

/// Reading one in-flow anchor's insets requires only its border box. A scope,
/// another name, a transformed ancestor, or position tries need the real tree.
fn reads_insets(style: &ComputedStyle) -> bool {
    use PropId::*;
    style.box_style.position == makepad_web_css::Position::Absolute && style.box_style.ext.as_deref().is_some_and(|e| {
        e.extra(PositionAnchor).is_some_and(|s| s.starts_with("--"))
            && [AnchorName, AnchorScope, PositionArea, PositionTryFallbacks, Overlay].iter().all(|&id| e.extra(id).is_none())
            && e.anchor.as_deref().is_some_and(|a| !a.values.is_empty() && a.tries.is_empty()
                && a.values.iter().all(|v| matches!(v.id, Top | Right | Bottom | Left)))
    })
}

fn single_anchor(tree: &PaintableTree) -> Option<&PaintNode> {
    let mut found = None;
    for (i, n) in tree.nodes.iter().enumerate() {
        if !crate::anchor_used::names_anchor(&n.style) { continue; }
        if found.is_some() || n.id.is_none() || i == 0 || n.fragment_count > 1 || n.content == PaintContent::Inline
            || n.style.box_style.ext.as_ref()?.extra(PropId::AnchorScope).is_some()
            || std::iter::once(i).chain(ancestors(tree, i)).any(|k| {
                let b = &tree.nodes[k];
                let bs = &b.style.box_style;
                !matches!(bs.position, Position::Static | Position::Relative) || bs.clips_overflow()
                    || bs.has_perspective() || tree.node_transform(k).is_some()
            })
        { return None; }
        found = Some(n);
    }
    found
}

/// Whether what is in flow around `node` is laid out the same with and without it: it parts no
/// text and no two inline boxes, whose white space and shaping would join around it.
fn parts_no_inline_content(host: &WebHost, node: NodeId) -> bool {
    let dom = &host.page.dom;
    let Some(parent) = flat_parent_element(dom, node) else { return false };
    let (Some(data), Some(style)) = (dom.element_data(parent), host.styles.elements.get(&parent)) else { return false };
    let items = lays_out_items(style.box_style.display);
    if !items && (style.box_style.display == Display::Contents || host.styles.before.contains_key(&parent) || host.styles.after.contains_key(&parent)) {
        return false;
    }
    // What a neighbour puts in flow: `None` when nothing, else whether it is inline content.
    let inline = |n: NodeId| -> Option<bool> {
        if dom.element_data(n).is_none() {
            return dom.node(n).filter(|n| n.is_text()).and_then(|n| n.character_data()).is_some_and(|t| !t.trim_ascii().is_empty()).then_some(true);
        }
        let bs = &host.styles.elements.get(&n)?.box_style;
        match bs.display {
            Display::None => None,
            Display::Contents => Some(true),
            _ if matches!(bs.position, Position::Absolute | Position::Fixed) => None,
            _ if items => Some(false),
            d => Some(d.is_inline_level() || bs.float != Float::None),
        }
    };
    let (mut before, mut at) = (None, false);
    for c in flat_kids(dom, parent, data, &host.shadow) {
        if c == node { at = true; continue; }
        match inline(c) {
            None => {}
            found if !at => before = found,
            // One block beside it is enough to keep the two sides apart.
            found => return before.is_none() || before == Some(false) || found == Some(false),
        }
    }
    true
}

/// The bounds layout propagates to the parent, including nested transforms.
fn coverage(tree: &PaintableTree, i: usize) -> Option<Rect> {
    if tree.node_transform(i).is_some() != tree.nodes[i].style.has_transform() { return None; }
    tree.exact_coverage(i)
}

/// True when the list item `item` in `node` takes its number from the items before it: no list in
/// `node` holds it.
fn numbered_from_outside(host: &WebHost, node: NodeId, item: NodeId) -> bool {
    let dom = &host.page.dom;
    let list = |a: NodeId| dom.element_data(a).is_some_and(|e| ["ul", "ol", "menu"].iter().any(|t| e.is_html(t)));
    item == node || !(list(node) || flat_ancestors(dom, item).take_while(|&a| a != node).any(list))
}

/// Lays out `node` alone for where its containing block is, or finds that it only goes. `None`
/// when the boxes around it, or what its own hold, need more than that.
pub(super) fn stage(host: &WebHost, node: NodeId, measurer: &mut dyn TextMeasurer, next_pseudo_id: &mut u32) -> Option<Overlay> {
    let (dom, tree) = (&host.page.dom, &host.paint_tree);
    if host.styles.has_named_counters_or_quotes
        || crate::style_patch::has_ancestor_line_clamp_dom(dom, &host.shadow, &host.styles, node)
        || !parts_no_inline_content(host, node)
    {
        return None;
    }
    let old = tree.index_of(layout_id(node));
    let shown = host.styles.elements.get(&node).filter(|s| shows(s));
    let fixed = shown.map(|s| s.box_style.position).or_else(|| old.map(|i| tree.nodes[i].style.box_style.position))? == Position::Fixed;
    let (holder, initial) = holder_of(host, node, fixed)?;
    let on_its_own = |n: &PaintNode, owners: &HashMap<LayoutNodeId, NodeId>| {
        (!anchored(&n.style) || n.id == Some(layout_id(node)) && reads_insets(&n.style))
            && n.stacking_parent().is_none() && n.content != PaintContent::Frame
            && (n.style.box_style.display != Display::ListItem
                || n.id.and_then(|id| dom_node(id, owners)).is_some_and(|item| !numbered_from_outside(host, node, item)))
            && n.id.is_none_or(|id| !tree.subframes.contains_key(&id) && !tree.embedded_surfaces.contains_key(&id))
    };
    if let Some(i) = old {
        let fits = tree.nodes[i].parent == Some(holder) && coverage(tree, i).is_some()
            && std::iter::once(i).chain(collect_descendants(tree, i)).all(|k| on_its_own(&tree.nodes[k], &host.owners));
        if !fits { return None; }
    }
    let Some(style) = shown else {
        return Some(Overlay { node, holder, old, fresh: None });
    };
    let bs = &style.box_style;
    let anchor = if anchored(style) {
        if !initial || !reads_insets(style) || tree.nodes[holder].style.box_style.margin.bottom.resolve(tree.viewport.width) != Some(0.)
            || tree.nodes[holder].style.box_style.margin.right.resolve(tree.viewport.width) != Some(0.) { return None; }
        Some(single_anchor(tree)?)
    } else { None };
    let needs_flow = |b: &BoxStyle| {
        let inset = &b.pos.inset;
        (inset.left.is_auto() && inset.right.is_auto()) || (inset.top.is_auto() && inset.bottom.is_auto())
    };
    if !style.is_out_of_flow() || bs.motion_path().is_some() || bs.pos.order != 0
        || anchor.is_none() && needs_flow(bs)
        || (u32::MAX - *next_pseudo_id) as usize <= dom.node_count().saturating_mul(8)
    {
        return None;
    }
    let (built, after_pseudo) = subtree_input(host, node, *next_pseudo_id, measurer);
    let area = if initial { tree.nodes[holder].border_box } else { tree.nodes[holder].padding_box };
    let mut around = tree.nodes[holder].style.anonymous_block();
    let wb = &mut around.box_style;
    wb.position = if initial { Position::Static } else { Position::Relative };
    (wb.width, wb.height) = (LengthOrAuto::px(area.width), LengthOrAuto::px(area.height));
    (wb.margin.left, wb.margin.top) = (LengthOrAuto::px(area.x), LengthOrAuto::px(area.y));
    let (sub, root) = layout_in_wrapper(host, around, built.root?, LocalPlacement::Positioned { anchor }, measurer)?;
    let placed = &sub.nodes[root];
    if sub.nodes[0].padding_box != area || sub.viewport != tree.viewport || placed.id != Some(layout_id(node)) || coverage(&sub, root).is_none()
        || needs_flow(&placed.style.box_style) || placed.anchor_scroll().map(|a| a.anchor) != anchor.and_then(|a| a.id)
        || fixed && !sub.is_viewport_fixed(root)
    {
        return None;
    }
    let nodes = validate_dynamic_sub(&sub, root, true)?;
    let generated = Generated { owners: built.owners, pseudo_boxes: built.pseudo_boxes };
    if !nodes.iter().all(|&i| on_its_own(&sub.nodes[i], &generated.owners)) { return None; }
    *next_pseudo_id = after_pseudo;
    Some(Overlay { node, holder, old, fresh: Some(Fresh { sub, nodes, generated }) })
}

/// The slots `o` leaves without a box, when it has fewer than before.
pub(super) fn dead_slots(tree: &PaintableTree, o: &Overlay) -> usize {
    let had = o.old.map_or(0, |i| 1 + collect_descendants(tree, i).len());
    had.saturating_sub(o.fresh.as_ref().map_or(0, |f| f.nodes.len()))
}

/// The tree order of the first box in or under `node`.
fn first_order(host: &WebHost, node: NodeId) -> Option<u32> {
    let (dom, tree) = (&host.page.dom, &host.paint_tree);
    if let Some(b) = tree.find(layout_id(node)) { return Some(b.tree_order); }
    let data = dom.element_data(node)?;
    if host.styles.elements.get(&node).is_none_or(|s| s.box_style.display != Display::Contents) { return None; }
    generated_order(host, node, 0)
        .or_else(|| flat_kids(dom, node, data, &host.shadow).find_map(|c| first_order(host, c)))
        .or_else(|| generated_order(host, node, 1))
}

/// The tree order of `node`'s `::before` (0) or `::after` (1) box.
fn generated_order(host: &WebHost, node: NodeId, which: usize) -> Option<u32> {
    let id = host.pseudo_boxes.get(&node)?[which]?;
    host.paint_tree.find(id).map(|b| b.tree_order)
}

/// The tree order of the first box of an element after `node` and what is in it.
fn order_after(host: &WebHost, node: NodeId) -> Option<u32> {
    let dom = &host.page.dom;
    let mut cur = node;
    while let Some(parent) = flat_parent_element(dom, cur) {
        let data = dom.element_data(parent)?;
        let after = flat_kids(dom, parent, data, &host.shadow).skip_while(|&c| c != cur).skip(1)
            .find_map(|c| first_order(host, c))
            .or_else(|| generated_order(host, parent, 1));
        if after.is_some() { return after; }
        cur = parent;
    }
    None
}

/// Still before the same box. Anonymous boxes stay on their side of the element.
fn still_before(tree: &PaintableTree, end: u32, after: Option<u32>) -> bool {
    after == Some(end) || after == tree.nodes.iter().filter(|n| n.id.is_some())
        .map(|n| n.tree_order).filter(|&o| o >= end).min()
}

/// Makes room for `has` tree orders at the place of `node`, whose box so far had the `had` from
/// `first` on. Returns the first of them.
fn reorder(host: &mut WebHost, node: NodeId, first: u32, had: u32, has: u32) -> u32 {
    let after = if has > 0 { order_after(host, node) } else { None };
    let tree = &mut host.paint_tree;
    if has == 0 || had > 0 && still_before(tree, first + had, after) {
        resize_orders(tree, first, had, has);
        return first;
    }
    resize_orders(tree, first, had, 0);
    let place = match after {
        Some(a) if a > first => a - had,
        Some(a) => a,
        None => tree.nodes.iter().map(|n| n.tree_order).max().map_or(0, |last| last + 1),
    };
    resize_orders(tree, place, 0, has);
    place
}

/// True when layout hands the exact shape of `i`, or of a box in it, to the box around it.
fn hands_on_shapes(tree: &PaintableTree, i: usize) -> bool {
    tree.node_transform(i).is_some() || tree.hands_on_transformed_overflow(i)
}

/// True when box `b` ends where its in-flow content does, or that end never shows past it.
pub(crate) fn ends_with_its_flow(tree: &PaintableTree, b: usize) -> bool {
    let n = &tree.nodes[b];
    let bs = &n.style.box_style;
    let sized_by_flow = [&bs.height, &bs.limits.min_height, &bs.limits.max_height].into_iter().all(LengthOrAuto::is_auto) && !has_sizing_ext(bs);
    // A box of positioned layers alone has no flow to end.
    let no_flow = n.lines.is_empty() && n.children.iter().all(|&c| tree.nodes[c].style.is_out_of_flow());
    sized_by_flow || !bs.is_scroll_container() && (contains_floats(tree, b) || no_flow)
}

/// Whether a child of `b` that comes to hand on shapes, or no longer does, changes the overflow
/// of `b` or of a box around it. Layout counts the end of the in-flow content only where no child
/// hands on any, and only layout knows that end.
fn shapes_hide_a_flow_end(tree: &PaintableTree, mut b: usize) -> bool {
    let mut from = None;
    loop {
        let n = &tree.nodes[b];
        if n.children.iter().any(|&c| Some(c) != from && hands_on_shapes(tree, c)) { return false; }
        if !ends_with_its_flow(tree, b) { return true; }
        if n.style.box_style.is_scroll_container() || tree.node_transform(b).is_some() { return false; }
        let Some(parent) = n.parent else { return false };
        from = Some(b);
        b = parent;
    }
}

/// Puts the staged box in place of the one before it, and into the overflow of the boxes around
/// it. `None`, having changed the tree, when that takes a layout of them all.
pub(super) fn place(host: &mut WebHost, overlay: Overlay) -> Option<()> {
    let Overlay { node, holder, old, fresh } = overlay;
    let has = fresh.as_ref().map_or(0, |f| order_span(&f.sub, &f.nodes));
    let mut scrolls = HashMap::new();
    let mut slots = Vec::new();
    let tree = &mut host.paint_tree;
    let (mut gone, mut first, mut had, mut had_shapes) = (None, 0, 0, false);
    if let Some(i) = old {
        if !tree.is_viewport_fixed(i) {
            gone = Some(coverage(tree, i)?);
            had_shapes = hands_on_shapes(tree, i);
        }
        slots.push(i);
        slots.extend(collect_descendants(tree, i));
        (first, had) = (tree.nodes[i].tree_order, order_span(tree, &slots));
        slots.sort_unstable();
        if had == has && tree.nodes[i].style.is_out_of_flow() && fresh.as_ref().is_some_and(|f|
            f.nodes.len() == slots.len() && f.sub.nodes[f.nodes[0]].style.is_out_of_flow())
        {
            if let Some(reuse) = &mut host.page.layout_reuse {
                reuse.cache.retire_positioned_slots(tree, &slots);
                reuse.dirty.insert(layout_id(node));
            }
        } else {
            host.page.forget_layout();
        }
        tree.remove_float_contexts(&slots);
        for &s in &slots { retire(tree, &mut host.owners, &mut scrolls, s, true); }
        let children = &mut tree.nodes[holder].children;
        *children = children.iter().copied().filter(|&c| c != i).collect();
        tree.out_of_flow_nodes.retain(|n| slots.binary_search(n).is_err());
    }
    let has_shapes = fresh.as_ref().is_some_and(|f| !f.sub.is_viewport_fixed(f.nodes[0]) && hands_on_shapes(&f.sub, f.nodes[0]));
    if had_shapes != has_shapes && shapes_hide_a_flow_end(tree, holder) { return None; }
    let order = reorder(host, node, first, had, has);
    if old.is_none() || first != order { host.page.forget_layout(); }
    let tree = &mut host.paint_tree;
    let mut come = None;
    let dead = if let Some(Fresh { sub, nodes, generated }) = fresh {
        let (root, dead) = install(tree, &mut host.owners, &mut host.pseudo_boxes, &sub, &nodes, generated, slots, Some(holder), order);
        // Out-of-flow children come after those in flow, in tree order.
        let mut children = std::mem::take(&mut tree.nodes[holder].children).into_vec();
        let at = children.iter().position(|&c| tree.nodes[c].style.is_out_of_flow() && tree.nodes[c].tree_order > order).unwrap_or(children.len());
        children.insert(at, root);
        tree.nodes[holder].children = children.into();
        if !tree.is_viewport_fixed(root) { come = Some(coverage(tree, root)?); }
        dead
    } else {
        free(tree, slots)
    };
    host.dirty.dead_paint_nodes += dead;
    for id in restore_scroll_offsets(&mut host.paint_tree, scrolls) { host.queue_scroll_events(Some(id), true); }
    spread(&mut host.paint_tree, holder, gone, come, had_shapes || has_shapes)
}

/// Takes into the overflow of box `b`, and of those around it, that a child now covers `come`
/// and no longer `gone`; `transformed`: in shapes that a transform above would turn exactly.
fn spread(tree: &mut PaintableTree, mut b: usize, mut gone: Option<Rect>, mut come: Option<Rect>, transformed: bool) -> Option<()> {
    loop {
        let before = coverage(tree, b)?;
        let overflow = folded(tree, b, gone, come)?;
        let n = &tree.nodes[b];
        let bs = &n.style.box_style;
        let (clip_x, clip_y) = bs.clip_axes();
        let scroll = bs.is_scroll_container();
        if transformed && !scroll && (n.style.has_transform() || (clip_x || clip_y) && !tree.clips_within_border_box(b)) { return None; }
        if overflow == n.overflow_rect {
            // The same bounds can hold other shapes.
            return (!transformed || scroll || !crate::transform_patch::consumed_above(tree, b)).then_some(());
        }
        let sticky = |&c: &usize| tree.nodes[c].style.box_style.position == Position::Sticky || tree.nodes[c].id.is_none() || tree.nodes[c].is_ib_wrapper();
        // The page's extent, a scroll offset and sticky boxes follow from a new size.
        let parent = n.parent?;
        if conditional_gutter(n) || n.scroll_offset != Point::ZERO || (scroll && n.children.iter().any(sticky)) { return None; }
        let done = tree.is_viewport_fixed(b) || (scroll && tree.clips_within_border_box(b));
        tree.nodes[b].overflow_rect = overflow;
        if done { return Some(()); }
        (gone, come) = (Some(before), Some(coverage(tree, b)?));
        if gone == come { return Some(()); }
        b = parent;
    }
}

/// The overflow of box `b` with a child that now covers `come` and no longer `gone`.
fn folded(tree: &PaintableTree, b: usize, gone: Option<Rect>, come: Option<Rect>) -> Option<Rect> {
    let n = &tree.nodes[b];
    let (bs, own, pad) = (&n.style.box_style, n.overflow_rect, n.padding_box);
    // Sums of one edge can differ in the last bits.
    const NEAR: f32 = 0.01;
    let set_an_edge = |g: &Rect| (g.x < pad.x && g.x <= own.x + NEAR) || (g.y < pad.y && g.y <= own.y + NEAR)
        || (g.right() > pad.right() && g.right() >= own.right() - NEAR) || (g.bottom() > pad.bottom() && g.bottom() >= own.bottom() - NEAR);
    if gone.filter(set_an_edge).is_some_and(|g| !come.is_some_and(|c| contains(c, g))) {
        return if ends_with_its_flow(tree, b) || tree.scroll_flow_fits(b) { tree.refold_overflow(b, true) } else { None };
    }
    let Some(c) = come.filter(|&c| !contains(own, c)) else { return Some(own) };
    if !bs.is_scroll_container() { return Some(rect_union(own, c)); }
    // Nothing scrolls to what lies before the start edges.
    let reversed = lays_out_items(bs.display)
        && (matches!(bs.flex_direction, FlexDirection::RowReverse | FlexDirection::ColumnReverse) || bs.flex_wrap == FlexWrap::WrapReverse);
    if n.style.inherited.direction != Direction::Ltr || n.style.inherited.writing_mode() != WritingMode::HorizontalTb || reversed { return None; }
    if c.right() <= pad.x || c.bottom() <= pad.y { return Some(own); }
    let (right, bottom) = (own.right().max(c.right()), own.bottom().max(c.bottom()));
    Some(Rect::new(pad.x, pad.y, right - pad.x, bottom - pad.y))
}

#[cfg(test)]
#[path = "relayout_overlay_tests.rs"]
pub(crate) mod tests;
