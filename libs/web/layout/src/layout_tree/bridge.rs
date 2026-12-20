#![forbid(unsafe_code)]
//! Running a layout: the formatting engine's input is brought up to date with the tree, the
//! engine lays it out with the queued boxes as the changed set, and its output is read back
//! into fragments, damage and observed sizes.
//!
//! The input of the last layout is kept. A layout rebuilds the input of each box whose own
//! inputs changed, rebuilds the child lists on the paths down to them, projects new and moved
//! subtrees, and keeps every other subtree as it was, so its cost follows the edits, not the
//! size of the tree.
//!
//! The engine reuses a subtree of the last layout at a block-level box reached through
//! ordinary block flow none of whose inputs changed, under the same constraints: an
//! independent formatting root, or (for this tree) a block in a formatting context no
//! float reaches. It never reuses across floats, out-of-flow or sticky boxes, vertical
//! writing modes, multicol, containment queries, counters or generated content it cannot
//! compare, nor the items of a flex or grid container (see `frag_cache`). The tree supplies
//! the complete changed set that reuse requires: every edit queues the boxes whose inputs
//! it changed, and the parents whose child lists it changed. A font change or a new
//! viewport reuses nothing.

use super::node::{dirty, flag, BoxKind, Fragment, LayoutBox, NONE};
use super::{BoxDamage, DamageKind, LayoutPass, LayoutTree, Output, GENERATED_ID_BASE};
use crate::frag_cache::Reuse;
use crate::input::{LayoutInputNode, LayoutNodeId, TableSpan};
use crate::paintable::{LineBox, LineItem, PaintNode, PaintNodeRare, PaintableTree};
use crate::PrevLayout;
use makepad_web_css::FastMap;
use makepad_web_types::{LayoutBoxId, Rect, Size, TextMeasurer};
use std::collections::HashSet;
use std::sync::Arc;

/// The id the engine knows a box by: its document key, or the generated range plus its slot.
pub(crate) fn engine_id(slot: u32, b: &LayoutBox) -> LayoutNodeId {
    if b.dom != NONE { LayoutNodeId(b.dom) } else { LayoutNodeId(GENERATED_ID_BASE + slot) }
}

impl LayoutTree {
    /// Lays out what changed since the last call and updates fragments, damage and observed
    /// sizes. With nothing changed it returns at once.
    pub fn layout(&mut self, measurer: &mut dyn TextMeasurer) -> LayoutPass {
        if !self.needs_layout() {
            return LayoutPass { skipped: true, ..Default::default() };
        }
        let full = self.take_full();
        let mut projected = 0;
        // The dirty bits say what to rebuild, so this runs before the queue drains.
        let input = match self.input.take() {
            Some(input) => self.refresh_input(input, &mut projected),
            None => self.project_counted(self.root, &mut projected),
        };
        let queued = self.drain_queue();
        let old = self.out.take();
        let Some(input) = input else {
            // No root: whatever the last layout showed went with its removal.
            return LayoutPass::default();
        };
        let changed: HashSet<LayoutNodeId> = queued.iter().filter_map(|&s| Some(engine_id(s, self.arena.at(s)?))).collect();
        let prev = old.as_ref().filter(|_| !full).map(|o| PrevLayout { tree: &o.tree, cache: &o.cache, dirty_nodes: &changed });
        let incremental = prev.is_some();
        let (mut tree, cache, work) = crate::compute_layout_reusing(&input, self.viewport, measurer, prev, Reuse::Blocks, None);
        self.input = Some(input);
        self.restore_scroll(&mut tree);
        let mut pass = LayoutPass {
            incremental, reused_subtrees: work.reused_subtrees, full_layouts: work.full_passes, boxes_laid_out: work.laid_out,
            in_flow_boxes_laid_out: work.in_flow_laid_out, boxes_projected: projected, fragments: tree.nodes.len(),
            ..Default::default()
        };
        let damaged = self.damage.len();
        let mut own = vec![0u64; (self.arena.slot_bound() as usize).div_ceil(64)];
        for &slot in &queued { set_bit(&mut own, slot) }
        let owners = self.ingest(old.as_ref(), &tree, &own, &mut pass);
        self.observe_sizes(&tree);
        pass.damaged = self.damage.len() - damaged;
        self.out = Some(Output { tree, cache, owners });
        pass
    }

    /// The engine's input for the whole tree, built afresh.
    #[cfg(test)]
    pub(crate) fn project(&self) -> Option<LayoutInputNode> {
        self.project_counted(self.root, &mut 0)
    }

    /// The engine's input for the subtree at `top`, built without recursion. Adds the boxes
    /// it built to `projected`.
    fn project_counted(&self, top: u32, projected: &mut usize) -> Option<LayoutInputNode> {
        struct Frame {
            slot: u32,
            next: u32,
            children: Vec<LayoutInputNode>,
        }
        let first = self.arena.at(top)?.first_child;
        let mut stack = vec![Frame { slot: top, next: first, children: Vec::new() }];
        loop {
            let top = stack.last_mut().expect("frame");
            if top.next != NONE {
                let slot = top.next;
                let b = self.arena.at(slot).expect("live child");
                top.next = b.next;
                stack.push(Frame { slot, next: b.first_child, children: Vec::new() });
                continue;
            }
            let Frame { slot, children, .. } = stack.pop().expect("frame");
            let node = self.input_node(slot, children);
            *projected += 1;
            match stack.last_mut() {
                Some(parent) => parent.children.push(node),
                None => return Some(node),
            }
        }
    }

    /// Brings the last layout's input up to date with the tree, without recursion. A box with
    /// no dirty bit and no dirty descendant keeps its input subtree untouched: its inputs and
    /// its child list are as they were (every edit marks the boxes whose inputs it changes and
    /// the parents whose child lists it changes). A box whose own inputs changed gets a new
    /// node; on the path down to it the child lists are rebuilt from the kept nodes, matched
    /// in order, or by engine id under a parent whose child list changed. A child without a
    /// kept node (new, or moved here) is projected. Adds the boxes it built to `projected`.
    fn refresh_input(&self, input: LayoutInputNode, projected: &mut usize) -> Option<LayoutInputNode> {
        enum Kept {
            InOrder(std::vec::IntoIter<LayoutInputNode>),
            ById(FastMap<LayoutNodeId, LayoutInputNode>),
        }
        struct Frame {
            slot: u32,
            node: LayoutInputNode,
            kept: Kept,
            next: u32,
            children: Vec<LayoutInputNode>,
        }
        let open = |slot: u32, mut node: LayoutInputNode| {
            let b = self.arena.at(slot).expect("live box");
            let old = match &mut node {
                LayoutInputNode::Element { children, .. } => std::mem::take(children),
                LayoutInputNode::Text { .. } => Vec::new(),
            };
            let kept = if b.dirty & dirty::STRUCTURE != 0 {
                Kept::ById(old.into_iter().map(|n| (n.id(), n)).collect())
            } else {
                Kept::InOrder(old.into_iter())
            };
            Frame { slot, node, kept, next: b.first_child, children: Vec::new() }
        };
        let root = self.arena.at(self.root)?;
        debug_assert_eq!(input.id(), engine_id(self.root, root), "a new root drops the kept input");
        if !root.needs_layout() { return Some(input) }
        let mut stack = vec![open(self.root, input)];
        loop {
            let top = stack.last_mut().expect("frame");
            if top.next != NONE {
                let slot = top.next;
                let b = self.arena.at(slot).expect("live child");
                top.next = b.next;
                let id = engine_id(slot, b);
                let kept = match &mut top.kept {
                    Kept::InOrder(old) => old.next().filter(|n| n.id() == id),
                    Kept::ById(old) => old.remove(&id),
                };
                debug_assert!(kept.is_some() || b.dirty & dirty::OWN != 0, "a clean box keeps its input");
                match kept {
                    Some(node) if !b.needs_layout() => top.children.push(node),
                    Some(node) => {
                        let frame = open(slot, node);
                        stack.push(frame);
                    }
                    None => top.children.extend(self.project_counted(slot, projected)),
                }
                continue;
            }
            let Frame { slot, mut node, children, .. } = stack.pop().expect("frame");
            if self.arena.at(slot).is_some_and(|b| b.dirty & dirty::OWN != 0) {
                node = self.input_node(slot, children);
                *projected += 1;
            } else if let LayoutInputNode::Element { children: kept, .. } = &mut node {
                *kept = children;
            }
            match stack.last_mut() {
                Some(parent) => parent.children.push(node),
                None => return Some(node),
            }
        }
    }

    fn input_node(&self, slot: u32, children: Vec<LayoutInputNode>) -> LayoutInputNode {
        let b = self.arena.at(slot).expect("live box");
        let id = engine_id(slot, b);
        if b.kind == BoxKind::Text {
            return LayoutInputNode::Text { id, text: b.label.as_deref().unwrap_or_default().to_owned() };
        }
        let style = b.style.clone().expect("an element box has a style");
        let rare = b.rare();
        LayoutInputNode::Element {
            id,
            tag: b.tag().unwrap_or_default().to_owned(),
            style,
            children,
            table_span: rare.map_or(TableSpan::ONE, |r| r.table_span),
            replaced: rare.and_then(|r| r.replaced.clone()).unwrap_or_default(),
            marker: rare.and_then(|r| r.marker.clone()).map(Box::new),
        }
    }

    /// The box an engine id names, if the caller made it.
    fn slot_of(&self, id: LayoutNodeId) -> Option<u32> {
        let slot = if id.0 >= GENERATED_ID_BASE {
            let slot = id.0 - GENERATED_ID_BASE;
            self.arena.at(slot).filter(|b| b.dom == NONE && !b.kind.is_generated_by_layout())?;
            slot
        } else {
            *self.keys.get(id.0 as usize)?
        };
        self.arena.at(slot).map(|_| slot)
    }

    /// Reapplies the scroll offsets the tree keeps, clamped to the new ranges.
    fn restore_scroll(&mut self, tree: &mut PaintableTree) {
        self.viewport_scroll = tree.set_viewport_scroll(self.viewport_scroll);
        let mut kept = Vec::with_capacity(self.scrolled.len());
        for slot in std::mem::take(&mut self.scrolled) {
            let Some(b) = self.arena.at_mut(slot) else { continue };
            if b.flags & flag::SCROLL_LISTED == 0 { continue }
            b.flags &= !flag::SCROLL_LISTED;
            let Some(offset) = b.rare().and_then(|r| r.scroll) else { continue };
            let id = engine_id(slot, b);
            if let Some(clamped) = tree.set_scroll_offset(id, offset) {
                b.edit_rare(|r| r.scroll = Some(clamped));
            }
            kept.push(slot);
        }
        for &slot in &kept {
            if let Some(b) = self.arena.at_mut(slot) { b.flags |= flag::SCROLL_LISTED }
        }
        self.scrolled = kept;
    }

    /// The anonymous box for the `ordinal`th anonymous fragment under `owner`'s fragments:
    /// the one the last layout had there, or a new one.
    fn anonymous_box(&mut self, owner: u32, ordinal: usize, kind: BoxKind) -> Option<u32> {
        let existing = self.arena.at(owner)?.rare().and_then(|r| r.anonymous.get(ordinal).copied());
        if let Some(slot) = existing.filter(|&s| self.arena.at(s).is_some_and(|b| b.kind == kind)) {
            return Some(slot);
        }
        let id = self.arena.alloc(|gen| {
            let mut b = LayoutBox::new(gen, kind, NONE, None, None);
            b.parent = owner;
            b
        })?;
        self.arena.at_mut(owner)?.edit_rare(|r| {
            if ordinal < r.anonymous.len() { r.anonymous[ordinal] = id.slot } else { r.anonymous.push(id.slot) }
        });
        Some(id.slot)
    }

    /// Reads the engine's output into fragments and damage. Returns each fragment's box.
    fn ingest(&mut self, old: Option<&Output>, tree: &PaintableTree, own: &[u64], pass: &mut LayoutPass) -> Vec<LayoutBoxId> {
        let mut owners = Vec::with_capacity(tree.nodes.len());
        let mut slots: Vec<u32> = Vec::with_capacity(tree.nodes.len());
        let mut seen = vec![0u64; (self.arena.slot_bound() as usize).div_ceil(64)];
        let mut anonymous: FastMap<u32, usize> = FastMap::default();
        let mut continued: FastMap<u32, usize> = FastMap::default();
        let mut damaged = vec![0u64; seen.len()];
        for (i, node) in tree.nodes.iter().enumerate() {
            let parent = node.parent.map(|p| slots[p]);
            let named = node.id.and_then(|id| self.slot_of(id));
            let slot = match named {
                Some(slot) => slot,
                None => {
                    let owner = parent.unwrap_or(self.root);
                    let ordinal = anonymous.entry(owner).or_insert(0);
                    let kind = if node.is_ib_wrapper() { BoxKind::IbSplit } else { BoxKind::Anonymous };
                    let slot = self.anonymous_box(owner, *ordinal, kind).unwrap_or(owner);
                    *ordinal += 1;
                    slot
                }
            };
            slots.push(slot);
            owners.push(self.arena.id_at(slot).expect("live owner"));
            let origin = node.parent.map_or([0.0; 2], |p| origin_of(&tree.nodes[p]));
            let at = origin_of(node);
            let offset = [at[0] - origin[0], at[1] - origin[1]];
            let size = [node.border_box.width, node.border_box.height];
            if get_bit(&seen, slot) {
                let k = continued.entry(slot).or_insert(0);
                let fragment = Fragment { paint: i as u32, offset, size };
                let b = self.arena.at_mut(slot).expect("live box");
                if b.rare().and_then(|r| r.continuations.get(*k)).is_none_or(|f| f.offset != offset || f.size != size) {
                    pass.geometry_writes += 1;
                    if !get_bit(&damaged, slot) {
                        set_bit(&mut damaged, slot);
                        self.damage.push(BoxDamage { id: owners[i], kind: DamageKind::Changed, old: None, new: Some(node.border_box) });
                    }
                }
                let at = *k;
                b.edit_rare(|r| if at < r.continuations.len() { r.continuations[at] = fragment } else { r.continuations.push(fragment) });
                *k += 1;
                continue;
            }
            set_bit(&mut seen, slot);
            let parent_id = node.parent.map(|p| owners[p]);
            let b = self.arena.at(slot).expect("live box");
            let kind = match old.filter(|_| b.paint != NONE).and_then(|o| Some((o, o.tree.nodes.get(b.paint as usize)?))) {
                None => Some(DamageKind::Added),
                Some((o, before)) => {
                    let same_parent = before.parent.map(|p| o.owners[p]) == parent_id;
                    let resized = size != b.size;
                    let rel = Rel::new(before, node);
                    if !same_parent || resized || get_bit(own, slot) || !same_content(&rel, o, before, tree, node) {
                        Some(DamageKind::Changed)
                    } else if !rel.same_offset(offset, b.offset) {
                        Some(DamageKind::Moved)
                    } else {
                        None
                    }
                }
            };
            if offset != b.offset || size != b.size || b.paint == NONE {
                pass.geometry_writes += 1;
            }
            if let Some(kind) = kind {
                set_bit(&mut damaged, slot);
                let old_rect = (kind != DamageKind::Added).then(|| old.map(|o| o.tree.nodes[b.paint as usize].border_box)).flatten();
                self.damage.push(BoxDamage { id: owners[i], kind, old: old_rect, new: Some(node.border_box) });
            }
            let b = self.arena.at_mut(slot).expect("live box");
            b.paint = i as u32;
            b.offset = offset;
            b.size = size;
        }
        // Drop continuations past the ones this layout made.
        if let Some(old) = old {
            for (i, &id) in old.owners.iter().enumerate() {
                let wanted = continued.get(&id.slot).copied().unwrap_or(0);
                let Some(b) = self.arena.get_mut(id) else { continue };
                if b.paint == NONE || !b.rare().is_some_and(|r| r.continuations.len() > wanted) { continue }
                b.edit_rare(|r| r.continuations.truncate(wanted));
                if !get_bit(&damaged, id.slot) {
                    set_bit(&mut damaged, id.slot);
                    let new = tree.nodes.get(b.paint as usize).map(|n| n.border_box);
                    self.damage.push(BoxDamage { id, kind: DamageKind::Changed, old: Some(old.tree.nodes[i].border_box), new });
                }
            }
        }
        // Boxes the last layout showed and this one did not: hidden, or layout's own boxes
        // it no longer makes.
        if let Some(old) = old {
            for (i, &id) in old.owners.iter().enumerate() {
                let Some(b) = self.arena.get(id) else { continue };
                if get_bit(&seen, id.slot) || b.paint != i as u32 { continue }
                self.damage.push(BoxDamage { id, kind: DamageKind::Removed, old: Some(old.tree.nodes[i].border_box), new: None });
                if b.kind.is_generated_by_layout() {
                    let owner = b.parent;
                    self.arena.free(id);
                    if let Some(o) = self.arena.at_mut(owner) {
                        o.edit_rare(|r| r.anonymous.retain(|&s| s != id.slot));
                    }
                } else {
                    self.arena.get_mut(id).expect("live box").clear_fragment();
                }
            }
        }
        owners
    }

    /// Reports observed boxes whose border-box or content-box size changed, or that
    /// appeared or disappeared.
    fn observe_sizes(&mut self, tree: &PaintableTree) {
        let mut kept = Vec::with_capacity(self.observed.len());
        for slot in std::mem::take(&mut self.observed) {
            let Some(b) = self.arena.at_mut(slot) else { continue };
            if b.flags & flag::OBSERVED_LISTED == 0 { continue }
            b.flags &= !flag::OBSERVED_LISTED;
            if b.flags & flag::OBSERVED == 0 { continue }
            kept.push(slot);
            let sizes = tree.nodes.get(b.paint as usize).filter(|_| b.paint != NONE).map_or([Size::ZERO; 2], |n| {
                [Size::new(n.border_box.width, n.border_box.height), Size::new(n.content_box.width, n.content_box.height)]
            });
            if b.rare().and_then(|r| r.observed) != Some(sizes) {
                b.edit_rare(|r| r.observed = Some(sizes));
                let id = LayoutBoxId { slot, gen: b.gen };
                self.resized.push(id);
            }
        }
        for &slot in &kept {
            if let Some(b) = self.arena.at_mut(slot) { b.flags |= flag::OBSERVED_LISTED }
        }
        self.observed = kept;
    }
}

fn origin_of(n: &PaintNode) -> [f64; 2] {
    [f64::from(n.border_box.x), f64::from(n.border_box.y)]
}

fn set_bit(bits: &mut Vec<u64>, slot: u32) {
    let word = slot as usize / 64;
    if word >= bits.len() { bits.resize(word + 1, 0) }
    bits[word] |= 1 << (slot % 64);
}

fn get_bit(bits: &[u64], slot: u32) -> bool {
    bits.get(slot as usize / 64).is_some_and(|w| w & (1 << (slot % 64)) != 0)
}

/// Compares two fragments of one box, each relative to its own border box. The engine
/// keeps absolute `f32` positions and derives some extents (overflow) from them, so a
/// subtree it moved unchanged carries a few roundings at the new magnitude: offsets and
/// extents within that noise count as equal.
struct Rel {
    oa: [f64; 2],
    ob: [f64; 2],
    tolerance: f64,
}

impl Rel {
    fn new(a: &PaintNode, b: &PaintNode) -> Self {
        let reach = |n: &PaintNode| {
            [n.border_box, n.overflow_rect].iter().fold(1.0f32, |m, r| m.max(r.x.abs().max(r.y.abs()) + r.width.abs().max(r.height.abs())))
        };
        let magnitude = f64::from(reach(a).max(reach(b)));
        Self { oa: origin_of(a), ob: origin_of(b), tolerance: 4.0 * f64::from(f32::EPSILON) * magnitude }
    }

    fn near(&self, p: f32, op: f64, q: f32, oq: f64) -> bool {
        ((f64::from(p) - op) - (f64::from(q) - oq)).abs() <= self.tolerance
    }

    /// Whether two parent-relative offsets differ only by that rounding.
    fn same_offset(&self, p: [f64; 2], q: [f64; 2]) -> bool {
        (p[0] - q[0]).abs() <= self.tolerance && (p[1] - q[1]).abs() <= self.tolerance
    }

    fn rect(&self, p: Rect, q: Rect) -> bool {
        self.near(p.x, self.oa[0], q.x, self.ob[0])
            && self.near(p.y, self.oa[1], q.y, self.ob[1])
            && self.near(p.width, 0.0, q.width, 0.0)
            && self.near(p.height, 0.0, q.height, 0.0)
    }

    fn rects(&self, p: &[Rect], q: &[Rect]) -> bool {
        p.len() == q.len() && p.iter().zip(q).all(|(p, q)| self.rect(*p, *q))
    }
}

/// Whether two fragments of one box paint the same, each relative to its own border box.
fn same_content(rel: &Rel, old: &Output, a: &PaintNode, tree: &PaintableTree, b: &PaintNode) -> bool {
    rel.rects(&[a.padding_box, a.content_box, a.overflow_rect], &[b.padding_box, b.content_box, b.overflow_rect])
        && Arc::ptr_eq(&a.style, &b.style)
        && a.content == b.content
        && a.inline_parent_id == b.inline_parent_id
        && (a.fragment_index, a.fragment_count) == (b.fragment_index, b.fragment_count)
        && (a.is_ib_wrapper(), a.non_viewport_fixed(), a.growing_flex_row()) == (b.is_ib_wrapper(), b.non_viewport_fixed(), b.growing_flex_row())
        && same_lines(rel, &old.tree, &a.lines, tree, &b.lines)
        && match (a.rare.as_deref(), b.rare.as_deref()) {
            (None, None) => true,
            (Some(x), Some(y)) => same_rare(rel, &old.tree, x, tree, y),
            _ => false,
        }
}

fn same_lines(rel: &Rel, ta: &PaintableTree, a: &[LineBox], tb: &PaintableTree, b: &[LineBox]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| {
        rel.rect(x.rect, y.rect)
            && rel.near(x.baseline, rel.oa[1], y.baseline, rel.ob[1])
            && x.items.len() == y.items.len()
            && x.items.iter().zip(&y.items).all(|pair| match pair {
                (LineItem::Text(p), LineItem::Text(q)) => {
                    rel.rect(p.rect, q.rect)
                        && p.local_y.to_bits() == q.local_y.to_bits()
                        && p.text == q.text
                        && p.node == q.node
                        && ta.font_table.get(p.font_id as usize) == tb.font_table.get(q.font_id as usize)
                        && p.color == q.color
                        && p.decoration == q.decoration
                        && p.shaping_text == q.shaping_text
                        && p.projected_mode == q.projected_mode
                        && (p.combined, p.trimmed) == (q.combined, q.trimmed)
                        && [p.baseline_from_over, p.natural_horizontal_advance, p.shaping_offset, p.shaping_advance].map(f32::to_bits)
                            == [q.baseline_from_over, q.natural_horizontal_advance, q.shaping_offset, q.shaping_advance].map(f32::to_bits)
                }
                (LineItem::InlineBox { rect: p, .. }, LineItem::InlineBox { rect: q, .. }) => rel.rect(*p, *q),
                (LineItem::Atomic { .. }, LineItem::Atomic { .. }) => true,
                _ => false,
            })
    })
}

/// Rare parts compared relative to each border box; parts holding output indices compare
/// by presence, and any other difference counts as a change.
fn same_rare(rel: &Rel, ta: &PaintableTree, a: &PaintNodeRare, tb: &PaintableTree, b: &PaintNodeRare) -> bool {
    let segs = |p: &[crate::CollapsedSeg], q: &[crate::CollapsedSeg]| {
        p.len() == q.len() && p.iter().zip(q).all(|(p, q)| rel.rect(p.rect, q.rect) && (p.horizontal, p.style, p.color) == (q.horizontal, q.style, q.color))
    };
    let markers = match (a.marker.as_ref(), b.marker.as_ref()) {
        (None, None) => true,
        (Some(p), Some(q)) => {
            rel.rect(p.rect, q.rect) && p.text == q.text && ta.font_table.get(p.font_id as usize) == tb.font_table.get(q.font_id as usize) && p.color == q.color
        }
        _ => false,
    };
    let marker_images = match (a.marker_image.as_ref(), b.marker_image.as_ref()) {
        (None, None) => true,
        (Some((p, r)), Some((q, s))) => p == q && rel.rect(*r, *s),
        _ => false,
    };
    a.padded_inflow == b.padded_inflow
        && a.adjoining == b.adjoining
        && a.motion == b.motion
        && a.context_children == b.context_children
        && a.trimmed_margins == b.trimmed_margins
        && marker_images
        && segs(&a.column_rules, &b.column_rules)
        && rel.rects(&a.column_boxes, &b.column_boxes)
        && markers
        && a.marker_leading == b.marker_leading
        && a.stacking_parent.is_some() == b.stacking_parent.is_some()
        && a.intrinsic_size == b.intrinsic_size
        && a.grid_tracks == b.grid_tracks
        && a.grid_all_tracks == b.grid_all_tracks
        && a.grid_explicit_range == b.grid_explicit_range
        && segs(&a.collapsed_edges, &b.collapsed_edges)
        && a.fieldset_legend == b.fieldset_legend
        && a.anchor_scroll == b.anchor_scroll
        && a.scroll_tries == b.scroll_tries
}
