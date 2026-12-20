#![forbid(unsafe_code)]
//! CSS Overflow 5 carousels, the state half: the active scroll marker of each group
//! (`:target-current`, `:target-before`, `:target-after`, §3.4), the `:disabled` state of each
//! scroll button, the pointer and focus state of the pseudo-elements, the layout ids they keep
//! across relayouts, and what activating one does: a marker scrolls its target into view, a
//! button scrolls its container by 85% of the scrollport.
//!
//! Cost: one emptiness test per frame, scroll and pointer move on a page without carousel
//! boxes. With them, recomputing the states is O(markers + buttons) per scroll or layout, and
//! a state that changed costs one restyle; layout→state→restyle settles in at most two passes.

use crate::cssom_runtime::{physical_scroll_align, ScrollAlign};
use crate::js_host::WebHost;
use crate::session::{Events, PageSession};
use crate::tree_build::carousel::{column_boxes_of, CarouselStyles, CarouselTarget, ScrollerBoxes};
use crate::tree_build::layout_id;
use makepad_web_css::{ComputedStyle, FastSet, PhysicalEdge, PseudoElemState, PseudoElement, ScrollMarkerGroupMode, ScrollMarkerGroupPos};
use makepad_web_dom::{NodeId, PseudoState};
use makepad_web_layout::{LayoutNodeId, PaintableTree};
use makepad_web_types::{Point, Rect};
use std::collections::{HashMap, HashSet};

/// Carousel layout ids: above the builder's generated ids, below `0xF000_0000`.
const ID_BASE: u32 = 0xC000_0000;
const ID_COUNT: u32 = 0x3000_0000;
/// What a scroll button scrolls, as part of the scrollport (CSS Overflow 5 §4.1).
const BUTTON_STEP: f32 = 0.85;

/// The carousel half of a document's input state.
#[derive(Default)]
pub(crate) struct CarouselState {
    /// Scroll container to the index of its active marker.
    pub active_by_group: HashMap<NodeId, usize>,
    /// A marker the user activated, or whose target was asked to show, kept active while it is
    /// still generated and its container heads for or stays where it scrolled to.
    pub pinned_by_group: HashMap<NodeId, (CarouselTarget, Point)>,
    pub focused_pseudo: Option<CarouselTarget>,
    pub hovered_pseudo: Option<CarouselTarget>,
    /// The pseudo-element the primary button went down on.
    pub pressed_pseudo: Option<CarouselTarget>,
    /// The pseudo-element under the pointer at its last hit test.
    pub pointer_pseudo: Option<CarouselTarget>,
    pub hit_map: HashMap<LayoutNodeId, CarouselTarget>,
    pub id_by_target: HashMap<CarouselTarget, LayoutNodeId>,
    next_id: u32,
    /// The `:disabled` state each scroll button was styled with.
    pub disabled: HashMap<(NodeId, PseudoElement), bool>,
    /// `scroll-target-group` element to the index of its current link.
    pub anchors: HashMap<NodeId, usize>,
    pub anchor_bits: HashSet<NodeId>,
    pub last_reconciled_layout_gen: u64,
    pub needs_reconcile: bool,
}

impl CarouselState {
    pub(crate) fn has_groups(&self) -> bool {
        !self.hit_map.is_empty() || !self.anchors.is_empty() || !self.anchor_bits.is_empty()
    }

    /// Forgets every box (the page no longer has carousel CSS).
    pub(crate) fn drop_boxes(&mut self) {
        let next_id = self.next_id;
        *self = Self { next_id, ..Self::default() };
    }

    /// The persistent layout id of `target`: the same across restyles and relayouts, so a
    /// scrollable `::scroll-marker-group` keeps its scroll offset.
    pub(crate) fn id_for(&mut self, target: CarouselTarget) -> LayoutNodeId {
        if let Some(&id) = self.id_by_target.get(&target) {
            return id;
        }
        let id = LayoutNodeId(ID_BASE + self.next_id % ID_COUNT);
        self.next_id = self.next_id.wrapping_add(1);
        self.id_by_target.insert(target, id);
        id
    }

    /// The user-action state of `target`; a group is hovered and focus-within through its markers.
    pub(crate) fn pseudo_state(&self, target: CarouselTarget) -> PseudoElemState {
        let within = |t: Option<CarouselTarget>| match (target, t) {
            (CarouselTarget::Group { scroller }, Some(t)) => t == target || (t.is_marker() && t.scroller() == scroller),
            (_, t) => t == Some(target),
        };
        PseudoElemState {
            hover: within(self.hovered_pseudo),
            active: self.pressed_pseudo == Some(target),
            focus: self.focused_pseudo == Some(target),
            focus_within: within(self.focused_pseudo),
            ..PseudoElemState::default()
        }
    }

    /// The state of the marker at `index` of a group whose active marker is `active`.
    pub(crate) fn marker_state(&self, target: CarouselTarget, index: usize, active: usize) -> PseudoElemState {
        PseudoElemState {
            target_current: index == active,
            target_before: index < active,
            target_after: index > active,
            ..self.pseudo_state(target)
        }
    }

    /// Keeps only the state of boxes `out` still generates.
    pub(crate) fn retain_for(&mut self, out: &CarouselStyles) {
        let live = |t: &CarouselTarget| out.find(*t).is_some();
        self.id_by_target.retain(|t, _| out.scrollers.contains_key(&t.scroller()));
        self.active_by_group.retain(|s, _| out.scrollers.get(s).is_some_and(|b| !b.markers.is_empty()));
        self.pinned_by_group.retain(|s, (t, _)| out.scrollers.contains_key(s) && live(t));
        self.disabled.retain(|(s, _), _| out.scrollers.contains_key(s));
        self.anchors.retain(|g, _| out.target_groups.contains(g));
        for slot in [&mut self.focused_pseudo, &mut self.hovered_pseudo, &mut self.pressed_pseudo, &mut self.pointer_pseudo] {
            *slot = slot.filter(live);
        }
    }

    /// Forgets the state of nodes that left the document.
    pub(crate) fn forget(&mut self, freed: &FastSet<NodeId>) {
        let gone = |t: &CarouselTarget| freed.contains(&t.scroller()) || freed.contains(&t.owner());
        self.id_by_target.retain(|t, _| !gone(t));
        self.hit_map.retain(|_, t| !gone(t));
        self.active_by_group.retain(|s, _| !freed.contains(s));
        self.pinned_by_group.retain(|s, (t, _)| !freed.contains(s) && !gone(t));
        self.disabled.retain(|(s, _), _| !freed.contains(s));
        self.anchors.retain(|g, _| !freed.contains(g));
        self.anchor_bits.retain(|a| !freed.contains(a));
        for slot in [&mut self.focused_pseudo, &mut self.hovered_pseudo, &mut self.pressed_pseudo, &mut self.pointer_pseudo] {
            *slot = slot.filter(|t| !gone(t));
        }
    }
}

/// A scroll container's scrollport in document coordinates, its scroll offset and the range of
/// that offset (negative where its content starts at the right or bottom).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Port {
    pub rect: Rect,
    pub offset: Point,
    pub min: Point,
    pub max: Point,
    writing_space: makepad_web_css::WritingSpace,
}

/// Whether the scroll range of each physical axis runs negative, as layout ranges it (CSS
/// Overflow 3 §2.2): from the end of a reversed writing-mode axis, and in a flex container
/// from the end of a reversed main axis (`*-reverse`) or cross axis (`wrap-reverse`).
fn reversed_axes(style: &ComputedStyle) -> (bool, bool) {
    let ws = style.inherited.writing_space();
    let at_max = |x: bool| if x == ws.inline_is_y() { ws.mode.is_block_rtl() } else { ws.mode.is_inline_reversed(ws.dir) };
    let bs = &style.box_style;
    if !matches!(bs.display, makepad_web_css::Display::Flex | makepad_web_css::Display::InlineFlex) {
        return (at_max(true), at_max(false));
    }
    let main_x = bs.flex_direction.is_row() ^ ws.inline_is_y();
    let main = bs.flex_direction.is_reverse() ^ at_max(main_x);
    let cross = (bs.flex_wrap == makepad_web_css::FlexWrap::WrapReverse) ^ at_max(!main_x);
    if main_x { (main, cross) } else { (cross, main) }
}

/// The scrollport of `scroller`: the viewport for the root.
pub(crate) fn port(tree: &PaintableTree, scroller: NodeId, is_root: bool) -> Option<Port> {
    let (rect, offset, extent, style) = if is_root {
        let extent = Point::new((tree.content_size.width - tree.viewport.width).max(0.), (tree.content_size.height - tree.viewport.height).max(0.));
        let style = &tree.nodes.first()?.style;
        (Rect::new(0., 0., tree.viewport.width, tree.viewport.height), tree.viewport_scroll, extent, style)
    } else {
        let n = tree.find(layout_id(scroller))?;
        (n.padding_box, n.scroll_offset, n.max_scroll(), &n.style)
    };
    let (rx, ry) = reversed_axes(style);
    let range = |rev: bool, e: f32| if rev { (-e, 0.) } else { (0., e) };
    let ((min_x, max_x), (min_y, max_y)) = (range(rx, extent.x), range(ry, extent.y));
    Some(Port { rect, offset, min: Point::new(min_x, min_y), max: Point::new(max_x, max_y), writing_space: style.inherited.writing_space() })
}

/// Whether scroll button `dir` of `scroller` (styled `style`) can scroll no further.
pub(crate) fn button_disabled(tree: &PaintableTree, scroller: NodeId, is_root: bool, style: &ComputedStyle, dir: PseudoElement) -> bool {
    let Some(edge) = dir.scroll_button_edge(style.inherited.writing_mode(), style.inherited.direction) else { return true };
    let Some(p) = port(tree, scroller, is_root) else { return true };
    const EPS: f32 = 0.5;
    match edge {
        PhysicalEdge::Left => p.offset.x <= p.min.x + EPS,
        PhysicalEdge::Right => p.offset.x >= p.max.x - EPS,
        PhysicalEdge::Top => p.offset.y <= p.min.y + EPS,
        PhysicalEdge::Bottom => p.offset.y >= p.max.y - EPS,
    }
}

/// The scroll offset that brings `rect` to the start of `port` on each axis (its right or
/// bottom edge where that axis scrolls from the end), clamped.
fn aligned_offset(p: &Port, rect: Rect, (block, inline): (ScrollAlign, ScrollAlign)) -> Point {
    let [(ax, rx), (ay, ry)] = physical_scroll_align(block, inline, p.writing_space);
    let x = ax.delta(rect.x, rect.right(), p.rect.x, p.rect.right(), rx);
    let y = ay.delta(rect.y, rect.bottom(), p.rect.y, p.rect.bottom(), ry);
    Point::new(x.clamp(p.min.x, p.max.x), y.clamp(p.min.y, p.max.y))
}

/// CSS Overflow 5 §3.4: the active target is the one whose aligned scroll position is nearest
/// the current one; among equals the first at the scroll start, else the last (so the targets
/// that can never reach the start become active at the end). One that is still more than half a
/// scrollport ahead only counts while no other does. A target the user activated stays
/// active while its container rests where the activation scrolled it.
fn select_active(p: &Port, targets: &[Option<Rect>], pinned: Option<usize>, align: impl Fn(usize) -> (ScrollAlign, ScrollAlign)) -> Option<usize> {
    if let Some(index) = pinned.filter(|&i| i < targets.len()) {
        return Some(index);
    }
    let at_start = (p.offset.x - p.min.x).abs() < 0.5 && (p.offset.y - p.min.y).abs() < 0.5;
    let mut best: Option<(f32, usize)> = None;
    for (i, rect) in targets.iter().enumerate() {
        let Some(rect) = rect else { continue };
        let a = aligned_offset(p, *rect, align(i));
        let ahead = |by: f32, min: f32, port: f32| (if min < 0.0 { -by } else { by }) > port / 2.0;
        let far = ahead(a.x - p.offset.x, p.min.x, p.rect.width) || ahead(a.y - p.offset.y, p.min.y, p.rect.height);
        let d = (a.x - p.offset.x).hypot(a.y - p.offset.y) + if far { p.max.x - p.min.x + p.max.y - p.min.y } else { 0.0 };
        let better = match best {
            None => true,
            Some((bd, _)) => d < bd - 0.01 || (!at_start && (d - bd).abs() <= 0.01),
        };
        if better {
            best = Some((d, i));
        }
    }
    best.map(|(_, i)| i)
}

/// The rectangles the markers of `boxes` scroll to: their originating elements' border
/// boxes, or their columns.
fn marker_rects(tree: &PaintableTree, boxes: &ScrollerBoxes) -> Vec<Option<Rect>> {
    boxes.markers.iter().map(|b| match b.target {
        CarouselTarget::ElementMarker { target, .. } => tree.find(layout_id(target)).map(|n| n.border_box),
        CarouselTarget::ColumnMarker { multicol, column_idx, .. } =>
            tree.find(layout_id(multicol)).and_then(|n| column_boxes_of(tree, n).get(column_idx).copied()),
        _ => None,
    }).collect()
}

/// The links of `scroll-target-group: auto` element `group` whose fragment names an element of
/// its document, in tree order, as carousel targets (CSS Overflow 5 §3.3).
pub(crate) fn anchor_targets(h: &WebHost, group: NodeId) -> Vec<CarouselTarget> {
    let dom = &h.page.dom;
    let root = dom.subtree_root(group);
    dom.descendants(group).filter_map(|anchor| {
        let data = dom.element_data(anchor).filter(|e| crate::dom_adapter::is_link(e))?;
        let fragment = data.attr("href")?.trim().strip_prefix('#').filter(|f| !f.is_empty())?;
        let target = dom.get_element_by_id(root, &crate::session::percent_decoded(fragment))?;
        Some(CarouselTarget::AnchorTarget { group, anchor, target })
    }).collect()
}

/// The link of `group` whose target is current: the one `:target-current` matches.
#[cfg(test)]
pub(crate) fn current_anchor(h: &WebHost, group: NodeId) -> Option<CarouselTarget> {
    let index = *h.input.carousel.anchors.get(&group)?;
    anchor_targets(h, group).into_iter().nth(index)
}

/// The scroll container of `node`'s box: its nearest scrolling ancestor box, else the
/// viewport (`None`).
fn nearest_port(tree: &PaintableTree, node: NodeId) -> Option<Option<NodeId>> {
    let mut at = tree.nodes[tree.index_of(layout_id(node))?].parent;
    while let Some(i) = at.filter(|&i| i != 0) {
        let n = &tree.nodes[i];
        if n.style.box_style.is_scroll_container() {
            let id = n.id?;
            return Some(crate::tree_build::dom_node(id, &HashMap::new()));
        }
        at = n.parent;
    }
    Some(None)
}

/// The current link of each `scroll-target-group`: the one whose target the targets' scroll
/// container selects, as for scroll markers. True when one moved.
pub(crate) fn update_anchors(h: &mut WebHost) -> bool {
    use PseudoState as S;
    let mut want = HashMap::new();
    let groups = h.page.pictures.carousel.target_groups.clone();
    let mut changed = false;
    for group in groups {
        let anchors = anchor_targets(h, group);
        let tree = &h.paint_tree;
        let Some(CarouselTarget::AnchorTarget { target: first, .. }) = anchors.first().copied() else {
            changed |= h.input.carousel.anchors.remove(&group).is_some();
            continue;
        };
        let root = h.page.dom.document_element(h.page.doc);
        let p = nearest_port(tree, first).and_then(|scroller| port(tree, scroller.or(root).unwrap_or(first), scroller.is_none()));
        let rects: Vec<Option<Rect>> = anchors.iter().map(|t| match t {
            CarouselTarget::AnchorTarget { target, .. } => tree.find(layout_id(*target)).map(|n| n.border_box),
            _ => None,
        }).collect();
        if let Some(index) = p.and_then(|p| select_active(&p, &rects, None, |_| Default::default())) {
            changed |= h.input.carousel.anchors.insert(group, index) != Some(index);
            for (i, link) in anchors.iter().enumerate() {
                let bit = match i.cmp(&index) {
                    std::cmp::Ordering::Less => S::TARGET_BEFORE,
                    std::cmp::Ordering::Equal => S::TARGET_CURRENT,
                    std::cmp::Ordering::Greater => S::TARGET_AFTER,
                };
                want.insert(link.owner(), bit);
            }
        } else {
            changed |= h.input.carousel.anchors.remove(&group).is_some();
        }
    }
    let dom = &mut h.page.dom;
    let generation = dom.generation();
    let old = &mut h.input.carousel.anchor_bits;
    for (anchor, wanted) in want.iter().map(|(&a, &b)| (a, Some(b)))
        .chain(old.iter().filter(|a| !want.contains_key(a)).map(|&a| (a, None))) {
        for flag in [S::TARGET_CURRENT, S::TARGET_BEFORE, S::TARGET_AFTER] {
            dom.set_pseudo_state(anchor, flag, wanted == Some(flag));
        }
    }
    old.clear();
    old.extend(want.into_keys());
    changed || dom.generation() != generation
}

/// Recomputes every group's active marker and every button's `:disabled` from the laid-out
/// tree. True when one differs from what the boxes were styled with.
pub(crate) fn update_states(h: &mut WebHost) -> bool {
    let anchors_changed = (!h.page.pictures.carousel.target_groups.is_empty() || !h.input.carousel.anchor_bits.is_empty()) && update_anchors(h);
    let carousel = &h.page.pictures.carousel;
    let (tree, state, scrolls) = (&h.paint_tree, &mut h.input.carousel, &h.smooth_scrolls);
    let mut changed = false;
    for &scroller in &carousel.order {
        let Some(boxes) = carousel.scrollers.get(&scroller) else { continue };
        // The first layout that fragments a scroller into columns (or changes their count)
        // restyles, so its column markers follow.
        for &(origin, seen) in &boxes.columns_seen {
            changed |= tree.find(layout_id(origin)).map_or(0, |n| column_boxes_of(tree, n).len()) != seen;
        }
        if let Some(mut p) = port(tree, scroller, boxes.is_root) {
            // A smooth scroll selects by where it ends, not by what it passes.
            if let Some(end) = scrolls.destination((!boxes.is_root).then(|| layout_id(scroller))) { p.offset = end; }
            if !boxes.markers.is_empty() {
                // A pin holds while its marker is still generated and the offset is the one
                // its activation scrolled to; otherwise it is dropped.
                let pinned = state.pinned_by_group.get(&scroller).and_then(|&(t, at)| {
                    let holds = (at.x - p.offset.x).abs() < 0.5 && (at.y - p.offset.y).abs() < 0.5;
                    boxes.markers.iter().position(|b| b.target == t).filter(|_| holds)
                });
                if pinned.is_none() {
                    state.pinned_by_group.remove(&scroller);
                }
                if let Some(active) = select_active(&p, &marker_rects(tree, boxes), pinned, |i| boxes.markers[i].snap) {
                    let before = state.active_by_group.insert(scroller, active);
                    changed |= before != Some(active);
                    // The focus of a tab goes to the one that is active now.
                    let focused = before.and_then(|i| boxes.markers.get(i)).map(|b| b.target);
                    if before != Some(active) && boxes.mode == ScrollMarkerGroupMode::Tabs && focused.is_some() && state.focused_pseudo == focused {
                        state.focused_pseudo = Some(boxes.markers[active].target);
                    }
                }
            }
        }
        let Some(style) = h.styles.elements.get(&scroller) else { continue };
        for b in &boxes.buttons {
            let CarouselTarget::ScrollButton { dir, .. } = b.target else { continue };
            let disabled = !boxes.scrolls || button_disabled(tree, scroller, boxes.is_root, style, dir);
            changed |= state.disabled.insert((scroller, dir), disabled) != Some(disabled);
        }
    }
    changed || anchors_changed
}

/// The marker that stands for `node`, which may have none of its own: of the elements with a
/// marker around or before it the last, unless `node` is in a column that has a marker and
/// starts after that element.
fn marker_for(h: &WebHost, boxes: &ScrollerBoxes, node: NodeId) -> Option<usize> {
    let (dom, tree) = (&h.page.dom, &h.paint_tree);
    let middle = |n: NodeId| tree.find(layout_id(n)).map(|n| Point::new(n.border_box.x + n.border_box.width / 2.0, n.border_box.y + n.border_box.height / 2.0));
    let column = middle(node).and_then(|at| boxes.markers.iter().zip(marker_rects(tree, boxes))
        .position(|(b, rect)| matches!(b.target, CarouselTarget::ColumnMarker { .. }) && rect.is_some_and(|r| r.contains(at))));
    let element = boxes.markers.iter().rposition(|b| matches!(b.target, CarouselTarget::ElementMarker { target, .. } if target == node || dom.precedes(target, node)));
    let (Some(c), Some(e)) = (column, element) else { return column.or(element) };
    let starts_in = marker_rects(tree, boxes)[c].zip(middle(boxes.markers[e].target.owner())).is_some_and(|(r, at)| r.contains(at));
    Some(if starts_in { e } else { c })
}

/// After a scroll that was asked to show `node`: the marker that stands for it is the active
/// one of every group whose container is around it.
pub(crate) fn pin_shown(h: &mut WebHost, node: NodeId) {
    let carousel = &h.page.pictures.carousel;
    if carousel.is_empty() || h.frame_view.is_some() { return; }
    let pins: Vec<_> = carousel.scrollers.iter().filter(|(&s, _)| s != node && h.page.dom.contains(s, node)).filter_map(|(&s, boxes)| {
        let end = h.smooth_scrolls.destination((!boxes.is_root).then(|| layout_id(s)));
        let offset = end.or_else(|| port(&h.paint_tree, s, boxes.is_root).map(|p| p.offset))?;
        Some((s, (boxes.markers[marker_for(h, boxes, node)?].target, offset)))
    }).collect();
    if pins.is_empty() { return; }
    h.input.carousel.pinned_by_group.extend(pins);
    on_scroll(h);
}

/// After a scroll of `_port`: the states the new offset selects; a change restyles.
pub(crate) fn on_scroll(h: &mut WebHost) {
    if h.page.pictures.carousel.is_empty() {
        return;
    }
    if update_states(h) {
        h.dirty.style = true;
    }
}

/// Brings the active marker of each scrollable `::scroll-marker-group` into the group's view.
fn keep_active_in_view(h: &mut WebHost) {
    let carousel = &h.page.pictures.carousel;
    let mut moves = Vec::new();
    for (scroller, boxes) in &carousel.scrollers {
        let (Some(group), Some(&active)) = (boxes.group.as_ref(), h.input.carousel.active_by_group.get(scroller)) else { continue };
        let Some(marker) = boxes.markers.get(active) else { continue };
        let tree = &h.paint_tree;
        let (Some(g), Some(m)) = (tree.find(group.id), tree.find(marker.id)) else { continue };
        if !g.style.box_style.is_scroll_container() {
            continue;
        }
        let (port, at, r) = (g.padding_box, g.scroll_offset, m.border_box);
        let near = |s: f32, e: f32, ps: f32, pe: f32| if s < ps { s - ps } else if e > pe { (e - pe).min(s - ps) } else { 0. };
        let d = Point::new(near(r.x, r.right(), port.x + at.x, port.right() + at.x), near(r.y, r.bottom(), port.y + at.y, port.bottom() + at.y));
        if d != Point::ZERO {
            moves.push((group.id, Point::new(at.x + d.x, at.y + d.y)));
        }
    }
    for (id, to) in moves {
        if h.paint_tree.find(id).map(|n| n.scroll_offset) != h.paint_tree.set_scroll_offset(id, to) {
            h.paint_cache.invalidate_inner_scroll();
        }
    }
}

/// The frame hook (`build_frame_display_list`): settles the carousel states against the layout
/// about to be shown in one budget of at most two restyle-and-layout passes (a stale DOM's
/// refresh included; what still moves after them restyles on the next frame), then scrolls
/// each group to its active marker. One emptiness test on a page without carousel boxes.
pub(crate) fn frame_reconcile(h: &mut WebHost) {
    let carousel = &h.page.pictures.carousel;
    let stale = h.page.traits.carousel && carousel.dom_gen != h.page.dom.generation();
    if carousel.is_empty() && !h.input.carousel.has_groups() && !stale {
        return;
    }
    let st = &h.input.carousel;
    if !stale && !st.needs_reconcile && st.last_reconciled_layout_gen == h.paint_cache.layout_gen {
        return;
    }
    let mut passes = 0;
    if stale {
        h.dirty.style = true;
        h.ensure_layout_for_js();
        passes += 1;
    }
    while update_states(h) {
        h.dirty.style = true;
        if passes == 2 {
            break;
        }
        h.ensure_layout_for_js();
        passes += 1;
    }
    // The session already took this frame's paint flag; the passes above belong to this frame.
    h.dirty.paint = false;
    keep_active_in_view(h);
    h.input.carousel.last_reconciled_layout_gen = h.paint_cache.layout_gen;
    h.input.carousel.needs_reconcile = false;
}

/// The carousel pseudo-element whose box (or a box inside it) is `layout`.
pub(crate) fn pseudo_at(h: &WebHost, layout: LayoutNodeId) -> Option<CarouselTarget> {
    let st = &h.input.carousel;
    if st.hit_map.is_empty() {
        return None;
    }
    if let Some(&t) = st.hit_map.get(&layout) {
        return Some(t);
    }
    let tree = &h.paint_tree;
    let mut at = tree.index_of(layout);
    while let Some(i) = at {
        if let Some(t) = tree.nodes[i].id.and_then(|id| st.hit_map.get(&id)) {
            return Some(*t);
        }
        at = tree.nodes[i].parent;
    }
    None
}

/// Records the pseudo-element under the pointer; a hover that moved restyles.
pub(crate) fn set_pointer(h: &mut WebHost, target: Option<CarouselTarget>) {
    let st = &mut h.input.carousel;
    st.pointer_pseudo = target;
    if st.hovered_pseudo != target {
        st.hovered_pseudo = target;
        h.dirty.style = true;
    }
}

/// The index of `target` among its group's markers.
fn marker_index(carousel: &CarouselStyles, target: CarouselTarget) -> Option<usize> {
    carousel.scrollers.get(&target.scroller())?.markers.iter().position(|b| b.target == target)
}

#[path = "carousel_input.rs"]
mod input;

