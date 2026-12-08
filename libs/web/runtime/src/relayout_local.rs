//! Attribute and class changes without the whole-document restyle and layout.
//!
//! [`try_fast_attr_restyle`] takes the elements whose attributes, classes or
//! inline styles changed (the DOM's bounded dirty set), widens them to the
//! siblings a sibling rule reaches ([`AttrInvalidator`]) and restyles only those
//! subtrees. Paint-only results patch the laid-out tree in place; the others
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

use crate::anim_patch::effect_nodes;
use crate::hover_fast::commit_paint_only;
use crate::js_host::WebHost;
use crate::style_inval::AttrInvalidator;
use crate::style_patch::{blocks_decoration_propagation, recompute_subtrees, NodeStyleUpdate, SubtreeRestyleResult};
use crate::tree_build::{build_subtree_input, dom_node, is_replaced, layout_id, BuildContext, PSEUDO_ID_BASE};
use makepad_web_css::{
    AlignItems, AlignSelf, BoxSizing, Clear, ComputedStyle, Content, Display, FlexDirection, Float, LengthOrAuto,
    LengthPercentage, ListStyleType, Position, PropId, WritingMode,
};
use makepad_web_dom::{Dom, Namespace, NodeId, MAX_DIRTY_ATTR_NODES};
use makepad_web_layout::{compute_layout, LayoutInputNode, LineBox, LineItem, PaintContent, PaintableTree, TextFragment};
use makepad_web_types::{Point, Rect, TextMeasurer};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Max boxes in one locally relaid-out subtree.
pub(crate) const MAX_LOCAL_RELAYOUT_NODES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LocalRelayoutResult {
    /// Every subtree was relaid out and spliced in place; `exact_bounds_preserved`
    /// says every spliced box kept its border box and `spliced_roots` are the
    /// `PaintableTree` indices to refresh incrementally in `PaintIndex`.
    Spliced { exact_bounds_preserved: bool, spliced_roots: Vec<usize> },
    /// Only a full layout is exact; nothing was changed.
    FallbackFullLayout,
}

/// Elements whose attributes feed the layout input beyond their computed style
/// (spans, sources, values, list numbering, slots, foreign content).
fn feeds_layout_input(dom: &Dom, node: NodeId) -> bool {
    dom.element_data(node).is_some_and(|e| {
        e.ns != Namespace::Html || is_replaced(e) || e.shadow_root.is_some() || matches!(e.tag.as_str(),
            "td" | "th" | "col" | "colgroup" | "ol" | "option" | "optgroup" | "slot" | "object" | "picture" | "source"
                | "details" | "summary" | "dialog" | "frame" | "frameset" | "template" | "body" | "html")
    })
}

/// Appends the elements of a DOM dirty set to the pending ones; `false` when
/// together they are more than one incremental restyle takes.
pub(crate) fn queue_attr_nodes(host: &mut WebHost, nodes: Vec<NodeId>) -> bool {
    for n in nodes {
        if !host.dirty.attr_nodes.contains(&n) {
            host.dirty.attr_nodes.push(n);
        }
    }
    host.dirty.attr_nodes.len() <= MAX_DIRTY_ATTR_NODES
}

/// Restyles the pending attribute-changed elements incrementally, or asks for
/// a full restyle (`dirty.style`) when that is not exact.
pub(crate) fn try_fast_attr_restyle(host: &mut WebHost) {
    let nodes = std::mem::take(&mut host.dirty.attr_nodes);
    if !nodes.is_empty() && !restyle_attr_nodes(host, &nodes) {
        host.dirty.style = true;
    }
}

fn restyle_attr_nodes(host: &mut WebHost, nodes: &[NodeId]) -> bool {
    let dom = &host.page.dom;
    if host.dirty.layout || !host.has_rendered_once || nodes.iter().any(|&n| feeds_layout_input(dom, n)) {
        return false;
    }
    if host.paint_cache.attr_invalidator.is_none() {
        host.paint_cache.attr_invalidator = Some(AttrInvalidator::build(&host.page.sheets, &host.shadow));
    }
    let inv = host.paint_cache.attr_invalidator.as_ref().expect("invalidator built");
    let Some(roots) = inv.expand_roots(&host.page.dom, host.page.doc, nodes) else { return false };
    if roots.is_empty() {
        return true;
    }
    let (updates, layout_roots) = match recompute_subtrees(host, &roots) {
        SubtreeRestyleResult::NoChange => return true,
        SubtreeRestyleResult::PaintOnly(updates) => return commit_paint_only(host, updates),
        SubtreeRestyleResult::NeedsLayout { updates, layout_roots } => (updates, layout_roots),
        SubtreeRestyleResult::FallbackFullRestyle => return false,
    };
    // Transitions or animations in reach of a layout change take the full path.
    let anim = &host.animations;
    let effects: HashSet<NodeId> = effect_nodes(anim).collect();
    let dom = &host.page.dom;
    let animated = updates.iter().any(|u| {
        u.old_style.box_style.anim.is_some() || u.new_style.box_style.anim.is_some()
            || anim.animated_nodes.contains(&u.node) || host.base_styles.elements.contains_key(&u.node)
            || (!effects.is_empty() && std::iter::once(u.node).chain(dom.ancestors(u.node)).any(|a| effects.contains(&a)))
    });
    if animated {
        return false;
    }
    let (paint, layout): (Vec<NodeStyleUpdate>, Vec<NodeStyleUpdate>) = updates.into_iter().partition(|u| u.paint_only);
    if !paint.is_empty() && !commit_paint_only(host, paint) {
        return false;
    }
    let nodes: Vec<NodeId> = layout.iter().map(|u| u.node).collect();
    for u in layout {
        host.styles.elements.insert(u.node, u.new_style);
    }
    host.register_background_images_for(&nodes);
    for r in layout_roots {
        if !host.dirty.local_layout_roots.contains(&r) {
            host.dirty.local_layout_roots.push(r);
        }
    }
    true
}

impl WebHost {
    /// Lays out the subtrees an incremental restyle stashed, in place. `false`
    /// when only a full layout is exact, which the caller then runs.
    pub(crate) fn layout_stashed_roots(&mut self, measurer: &mut dyn TextMeasurer) -> bool {
        let roots = std::mem::take(&mut self.dirty.local_layout_roots);
        match try_local_subtree_relayout(self, &roots, measurer) {
            LocalRelayoutResult::Spliced { spliced_roots, .. } => {
                self.paint_cache.refresh_index_subtrees(&self.paint_tree, &spliced_roots);
                self.dirty.paint = true;
                true
            }
            LocalRelayoutResult::FallbackFullLayout => false,
        }
    }
}

/// One validated subtree layout, ready to splice.
struct Staged {
    cand: usize,
    sub: PaintableTree,
    /// `(sub index, old index)` for every box, in preorder.
    remap: Vec<(usize, usize)>,
    delta: Point,
    /// The candidate's real style, where the layout ran with a substitute.
    real_style: Option<ComputedStyle>,
}

pub(crate) fn try_local_subtree_relayout(host: &mut WebHost, layout_roots: &[NodeId], measurer: &mut dyn TextMeasurer) -> LocalRelayoutResult {
    let fallback = LocalRelayoutResult::FallbackFullLayout;
    let tree = &host.paint_tree;
    if tree.nodes.is_empty() || layout_roots.is_empty() {
        return fallback;
    }
    let mut cands: Vec<usize> = Vec::new();
    for &n in layout_roots {
        let Some(c) = tree.index_of(layout_id(n)).and_then(|i| block_around(tree, i)) else { return fallback };
        if !cands.contains(&c) {
            cands.push(c);
        }
    }
    let mut staged: Vec<Staged> = Vec::new();
    for c in minimal(tree, cands) {
        let Some(s) = stage(host, c, measurer, false) else { return fallback };
        staged.push(s);
    }
    // A climb can reach a box that already contains another candidate (or match
    // another climbed candidate); keep only the minimal enclosing spliced roots.
    let keep: HashSet<usize> = minimal(&host.paint_tree, staged.iter().map(|s| s.cand).collect()).into_iter().collect();
    let mut seen = HashSet::new();
    staged.retain(|s| keep.contains(&s.cand) && seen.insert(s.cand));
    let spliced_roots: Vec<usize> = staged.iter().map(|s| s.cand).collect();
    LocalRelayoutResult::Spliced { exact_bounds_preserved: commit(&mut host.paint_tree, staged), spliced_roots }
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

/// The nearest block container box of an element at or above `i`.
fn block_around(tree: &PaintableTree, i: usize) -> Option<usize> {
    std::iter::once(i).chain(ancestors(tree, i)).find(|&k| {
        let n = &tree.nodes[k];
        matches!(n.content, PaintContent::Box) && n.id.is_some_and(|id| id.0 < PSEUDO_ID_BASE)
            && matches!(n.style.box_style.display, Display::Block | Display::ListItem | Display::FlowRoot)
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

/// Checks every box under `c` for a layout that depends on more than the subtree.
fn preflight(host: &WebHost, c: usize) -> Option<()> {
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
            Position::Absolute | Position::Fixed => false,
            Position::Sticky => i == c,
            _ => true,
        };
        let id_ok = u.id.is_none_or(|id| id.0 < PSEUDO_ID_BASE && !tree.subframes.contains_key(&id));
        if !pos_ok || !id_ok || u.stacking_parent.is_some() || bs.float != Float::None || bs.clear != Clear::None
            || u.is_ib_wrapper() || !u.collapsed_edges.is_empty() || bs.is_query_container()
            || matches!(u.content, PaintContent::Form(_)) || u.style.inherited.writing_mode() != WritingMode::HorizontalTb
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
        stack.extend_from_slice(&u.children);
    }
    // A decoration from above reaches the text inside but not a layout of the subtree alone.
    for a in ancestors(tree, c) {
        let n = &tree.nodes[a];
        if !n.style.box_style.text_decoration_line.is_none() {
            return None;
        }
        if blocks_decoration_propagation(n) {
            break;
        }
    }
    Some(())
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
        && [&s.width, &s.min_width, &s.max_width].into_iter().all(auto)
        && !auto(&s.margin.left) && !auto(&s.margin.right)
        && [&p.height, &p.min_height, &p.max_height].into_iter().all(auto)
        && s.flex_grow == 0.0
        && matches!(s.flex_basis, LengthOrAuto::Auto)
        && matches!(s.display, Display::Block | Display::FlowRoot)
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

/// Lays out the subtree of candidate `c` on its own and validates it against
/// the old one; at a size change, once, the nearest size container above instead.
fn stage(host: &WebHost, c: usize, measurer: &mut dyn TextMeasurer, climbed: bool) -> Option<Staged> {
    let tree = &host.paint_tree;
    let old = &tree.nodes[c];
    let id = old.id.filter(|id| id.0 < PSEUDO_ID_BASE)?;
    let node = dom_node(id, &host.owners)?;
    let data = host.page.dom.element_data(node)?;
    let parent = old.parent?;
    let pnode = &tree.nodes[parent];
    let new_style = host.styles.elements.get(&node)?;
    if tree.canvas_background_node == Some(c) || data.is_html("body") || data.is_html("html")
        || pnode.is_ib_wrapper() || !matches!(pnode.content, PaintContent::Box)
    {
        return None;
    }
    let flex = match pnode.style.box_style.display {
        Display::Block | Display::ListItem | Display::FlowRoot => false,
        Display::Flex if flex_item_ok(&pnode.style, new_style) && !percent_heights(tree, c) => true,
        _ => return None,
    };
    // The candidate's place among its siblings stays put only with the same box edges and margins.
    let (ob, nb) = (&old.style.box_style, &new_style.box_style);
    if ob.margin != nb.margin || ob.padding != nb.padding || ob.border_width != nb.border_width || ob.display != nb.display
        || ob.position != nb.position || ob.inset != nb.inset || ob.overflow_x != nb.overflow_x || ob.overflow_y != nb.overflow_y
        || old.border_box.height <= 0.0 || ![&nb.height, &nb.min_height, &nb.max_height].iter().all(|l| is_px_or_auto(l))
    {
        return None;
    }
    preflight(host, c)?;
    // A margin that changed inside can collapse through the candidate's edges.
    let fenced = |border: f32, pad: &LengthPercentage| border > 0.0 || !matches!(pad, LengthPercentage::Px(v) if *v == 0.0);
    let isolated = nb.is_scroll_container() || matches!(nb.display, Display::FlowRoot) || flex
        || (fenced(nb.border_width.top, &nb.padding.top) && fenced(nb.border_width.bottom, &nb.padding.bottom));
    if !isolated && margins_changed(host, c) {
        return None;
    }
    if float_overlaps(tree, c) {
        return None;
    }
    let built = build_subtree_input(node, BuildContext {
        dom: &host.page.dom, styles: &host.styles, pictures: &host.page.pictures, shadow: &host.shadow,
        focus: host.input.focus, caret: host.input.caret, measurer: &mut *measurer,
    });
    let mut root = built.root.filter(|_| built.owners.is_empty())?;
    let LayoutInputNode::Element { style: root_style, .. } = &mut root else { return None };
    let mut real_style = None;
    let cb_width = if flex {
        real_style = Some(root_style.clone());
        let bs = &mut root_style.box_style;
        bs.width = LengthOrAuto::Length(LengthPercentage::Px(old.border_box.width));
        bs.box_sizing = BoxSizing::BorderBox;
        bs.min_width = LengthOrAuto::Auto;
        bs.max_width = LengthOrAuto::Auto;
        bs.margin.left = LengthOrAuto::Length(LengthPercentage::Px(0.0));
        bs.margin.right = LengthOrAuto::Length(LengthPercentage::Px(0.0));
        // A flex item is an independent formatting context.
        bs.display = Display::FlowRoot;
        old.border_box.width
    } else {
        pnode.content_box.width
    };
    // The wrapper sits where the candidate's margins put the candidate at its old place:
    // layout adds each box's offset to its parent's origin, so the subtree then comes
    // out with the very coordinates a full layout gives it.
    let px = |l: &LengthOrAuto| if let LengthOrAuto::Length(LengthPercentage::Px(v)) = l { *v } else { 0.0 };
    let mx = if flex { 0.0 } else { px(&nb.margin.left) };
    let mut wrapper_style = pnode.style.anonymous_block();
    let wb = &mut wrapper_style.box_style;
    wb.width = LengthOrAuto::Length(LengthPercentage::Px(cb_width));
    wb.margin.left = LengthOrAuto::Length(LengthPercentage::Px(old.border_box.x - mx));
    wb.margin.top = LengthOrAuto::Length(LengthPercentage::Px(old.border_box.y - px(&nb.margin.top)));
    let wrapper = LayoutInputNode::element(u32::MAX, "div", wrapper_style, vec![root]);
    let sub = compute_layout(&wrapper, host.viewport, measurer);
    let &[sub_root] = sub.nodes.first()?.children.as_slice() else { return None };
    let fresh = &sub.nodes[sub_root];
    if fresh.id != Some(id) {
        return None;
    }
    if !close(fresh.border_box.width, old.border_box.width) || !close(fresh.border_box.height, old.border_box.height) {
        return if climbed { None } else { stage(host, size_container_above(tree, c)?, measurer, true) };
    }
    let delta = Point::new(old.border_box.x - fresh.border_box.x, old.border_box.y - fresh.border_box.y);
    // What overflows on an axis the candidate does not clip reaches its ancestors' overflow.
    let (clip_x, clip_y) = nb.clip_axes();
    let (ov, oo) = (shift(fresh.overflow_rect, delta), old.overflow_rect);
    if (!clip_x && !(close(ov.x, oo.x) && close(ov.width, oo.width))) || (!clip_y && !(close(ov.y, oo.y) && close(ov.height, oo.height))) {
        return None;
    }
    let remap = match_topology(tree, &sub, sub_root, c)?;
    Some(Staged { cand: c, sub, remap, delta, real_style })
}

/// True when a box under `c` (or `c`) now has other margins than it was laid out with.
fn margins_changed(host: &WebHost, c: usize) -> bool {
    let tree = &host.paint_tree;
    let mut stack = vec![c];
    while let Some(i) = stack.pop() {
        let u = &tree.nodes[i];
        let new = u.id.and_then(|id| dom_node(id, &host.owners)).and_then(|n| host.styles.elements.get(&n));
        if new.is_some_and(|s| s.box_style.margin != u.style.box_style.margin) {
            return true;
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
            || sn.marker.is_some() != on.marker.is_some() || !sn.collapsed_edges.is_empty()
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

/// Splices every staged subtree into `tree`: geometry shifted to the old place,
/// indices and fonts remapped, scroll offsets kept and clamped again. Returns
/// whether every box kept its border box.
fn commit(tree: &mut PaintableTree, staged: Vec<Staged>) -> bool {
    let mut exact = true;
    for s in staged {
        let fonts: Vec<u32> = s.sub.font_table.iter().map(|f| intern(&mut tree.font_table, f)).collect();
        let map: HashMap<usize, usize> = s.remap.iter().copied().collect();
        let mut scrolled = Vec::new();
        for &(si, oi) in &s.remap {
            let (sn, on) = (&s.sub.nodes[si], &mut tree.nodes[oi]);
            let border_box = shift(sn.border_box, s.delta);
            exact &= border_box == on.border_box;
            on.style = sn.style.clone();
            on.border_box = border_box;
            on.padding_box = shift(sn.padding_box, s.delta);
            on.content_box = shift(sn.content_box, s.delta);
            on.overflow_rect = shift(sn.overflow_rect, s.delta);
            on.lines = sn.lines.iter().map(|l| remap_line(l, &map, &fonts, s.delta)).collect();
            on.marker = sn.marker.as_ref().map(|m| remap_fragment(m, &map, &fonts, s.delta));
            on.intrinsic_size = sn.intrinsic_size;
            on.grid_tracks = sn.grid_tracks.clone();
            if on.scroll_offset != Point::ZERO {
                scrolled.extend(on.id.map(|id| (id, on.scroll_offset)));
            }
        }
        for (id, offset) in scrolled {
            tree.set_scroll_offset(id, offset);
        }
        if let Some(real) = s.real_style {
            tree.nodes[s.cand].style = Arc::new(real);
        }
    }
    exact
}

#[cfg(test)]
#[path = "relayout_local_tests.rs"]
mod tests;
