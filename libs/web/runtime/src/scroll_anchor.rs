#![forbid(unsafe_code)]
//! CSS Scroll Anchoring 1: a scroll container somebody scrolled keeps what it shows in place
//! when a layout moves it.
//!
//! Cost: nothing while every scroll container is at its start. Before the first layout after
//! a scroll the container picks an anchor, a walk down one path of its boxes; from then on
//! each layout costs O(depth of the anchor).

use crate::js_host::WebHost;
use crate::shadow_js::flat_ancestors;
use crate::scroll::{offset, scroll_range, set_offset, ScrollPort};
use crate::scroll_snap::placed;
use crate::tree_build::{dom_node, layout_id, transform_props_differ};
use makepad_web_css::{ComputedStyle, Display, Position, PropId};
use makepad_web_dom::NodeId;
use makepad_web_layout::{LayoutNodeId, LineItem, PaintContent, PaintNode, PaintableTree};
use makepad_web_types::{Point, Rect};
use std::collections::BTreeMap;
use std::sync::Arc;

/// What a scroll container holds on to.
struct Anchor {
    /// A box, or the text node whose first line it is.
    id: LayoutNodeId,
    text: bool,
    /// How far its block-start edge lies from the container's, before scrolling.
    edge: f32,
    /// The styles of the boxes from it up to the container.
    path: Vec<(LayoutNodeId, Arc<ComputedStyle>)>,
}

#[derive(Default)]
struct Held {
    /// The offset before the layout, which may cut it short.
    from: Point,
    anchor: Option<Anchor>,
}

/// The scroll containers of a document that are away from their start, and their anchors.
#[derive(Default)]
pub(crate) struct Anchoring {
    ports: BTreeMap<ScrollPort, Held>,
    /// Elements that went in or out of flow since the last layout.
    flow_changed: Vec<NodeId>,
}

impl Anchoring {
    /// `port` was scrolled: what it shows is new, and where its boxes are in those around it.
    pub(crate) fn scrolled(&mut self, port: ScrollPort) {
        for held in self.ports.values_mut() { held.anchor = None; }
        self.ports.entry(port).or_default();
    }

    /// Notes elements `(node, old style, new style)` that a restyle puts in or out of flow.
    pub(crate) fn note_flow<'a>(&mut self, restyled: impl Iterator<Item = (NodeId, &'a ComputedStyle, &'a ComputedStyle)>) {
        if self.ports.values().all(|held| held.anchor.is_none()) { return; }
        self.flow_changed.extend(restyled.filter(|(_, old, new)| {
            out_of_flow(old) != out_of_flow(new) && old.box_style.display != Display::None && new.box_style.display != Display::None
        }).map(|(node, ..)| node));
    }
}

fn out_of_flow(style: &ComputedStyle) -> bool {
    matches!(style.box_style.position, Position::Absolute | Position::Fixed)
}

fn opted_out(style: &ComputedStyle) -> bool {
    style.box_style.ext.as_ref().and_then(|e| e.extra(PropId::OverflowAnchor)) == Some("none")
}

/// Whether a property changed that moves a box on purpose (§2.2.1, "suppression triggers").
fn moved_by_style(old: &ComputedStyle, new: &ComputedStyle) -> bool {
    let (a, b) = (&old.box_style, &new.box_style);
    let (l, m) = (&*a.limits, &*b.limits);
    a.position != b.position || a.width != b.width || a.height != b.height || a.margin != b.margin || a.padding != b.padding
        || l.min_width != m.min_width || l.min_height != m.min_height || l.max_width != m.max_width || l.max_height != m.max_height
        || a.pos.inset != b.pos.inset || transform_props_differ(a, b)
}

/// The scrollport of `port` in document coordinates, and the side its block axis starts at.
fn frame_of(tree: &PaintableTree, port: ScrollPort) -> Option<(Rect, usize)> {
    let (node, rect) = match port {
        Some(id) => tree.find(id).map(|n| (n, n.padding_box))?,
        None => (tree.nodes.first()?, Rect::new(0.0, 0.0, tree.viewport.width, tree.viewport.height)),
    };
    let [block_start, ..] = node.style.inherited.writing_space().logical_to_physical_edges();
    Some((rect, block_start))
}

/// The side of `r` named `top`, `right`, `bottom`, `left` by 0 to 3.
fn side(r: Rect, edge: usize) -> f32 {
    [r.y, r.right(), r.bottom(), r.x][edge]
}

/// Whether `id` is the box of a text control.
fn is_control(host: &WebHost, id: LayoutNodeId) -> bool {
    dom_node(id, &host.owners).and_then(|n| host.page.dom.element_data(n)).is_some_and(crate::tree_build::is_text_control)
}

fn joined(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

enum Choice {
    Box(usize),
    Text(LayoutNodeId),
}

/// The candidate examination algorithm of §2.1 over laid-out boxes.
struct Search<'a> {
    host: &'a WebHost,
    tree: &'a PaintableTree,
    port: ScrollPort,
    /// What the container shows inside its `scroll-padding`.
    view: Rect,
    /// Out-of-flow boxes of the containing blocks passed so far: in the document they may be
    /// inside a box further down.
    apart: Vec<usize>,
}

impl Search<'_> {
    fn placed(&self, index: usize, r: Rect) -> Rect {
        placed(self.tree, index, r, self.port)
    }

    fn fragments(&self, index: usize) -> Vec<usize> {
        let mut all = Vec::new();
        if self.tree.nodes[index].fragment_count > 1 {
            crate::elem_bindings::each_continuation(self.tree, index, |i| all.push(i));
        }
        if all.is_empty() { all.push(index); }
        all
    }

    /// The border box, and with what overflows it in sight, over all fragments.
    fn bounds(&self, index: usize) -> (Rect, Rect) {
        self.fragments(index).into_iter().map(|i| {
            let n = &self.tree.nodes[i];
            let (b, over) = (n.border_box, n.overflow_rect);
            let clips = n.style.box_style.clips_overflow() || n.style.box_style.has_paint_containment();
            let own = self.placed(i, b);
            (own, if clips || (over.width <= 0.0 && over.height <= 0.0) { own } else { self.placed(i, joined(b, over)) })
        }).reduce(|a, b| (joined(a.0, b.0), joined(a.1, b.1))).unwrap_or_default()
    }

    /// The first box or text in document order to hold on to, in the box at `index` or itself.
    /// `end` is the place in the document where its descendants end.
    fn examine(&mut self, index: usize, view: Rect, end: u32) -> Option<Choice> {
        let n = &self.tree.nodes[index];
        if matches!(n.style.box_style.position, Position::Fixed | Position::Sticky) || opted_out(&n.style) { return None; }
        // An anonymous box is no node of the document, and an inline box only holds others.
        let mut passes = n.id.is_none() || n.content == PaintContent::Inline;
        if !passes {
            let (own, b) = self.bounds(index);
            if b.width <= 0.0 || b.height <= 0.0 || !b.intersects(view) { return None; }
            if b.x >= view.x && b.y >= view.y && b.right() <= view.right() && b.bottom() <= view.bottom() { return Some(Choice::Box(index)); }
            // Space its contents were moved out of overflows it too, and is nothing to hold on to.
            passes = !own.intersects(view);
        }
        // A box that scrolls holds its contents in place itself, and those of a text control are
        // no part of the document.
        let inside = if n.id.is_some_and(|id| self.scrolls(n) || is_control(self.host, id)) { None } else { self.examine_contents(index, view, end) };
        inside.or((!passes).then_some(Choice::Box(index)))
    }

    fn scrolls(&self, n: &PaintNode) -> bool {
        n.style.box_style.is_scroll_container() && scroll_range(self.tree, n.id).is_some_and(|(min, max)| min != max)
    }

    fn examine_contents(&mut self, index: usize, view: Rect, end: u32) -> Option<Choice> {
        let tree = self.tree;
        let fragments = self.fragments(index);
        let mut inner = view;
        if let ([_], b) = (&fragments[..], &tree.nodes[index].style.box_style) {
            let (clip_x, clip_y) = if b.has_paint_containment() { (true, true) } else { b.clip_axes() };
            if index != 0 && tree.nodes[index].id != self.port && (clip_x || clip_y) {
                let b = self.placed(index, tree.nodes[index].padding_box);
                let (x, right) = if clip_x { (view.x.max(b.x), view.right().min(b.right())) } else { (view.x, view.right()) };
                let (y, bottom) = if clip_y { (view.y.max(b.y), view.bottom().min(b.bottom())) } else { (view.y, view.bottom()) };
                inner = Rect::new(x, y, (right - x).max(0.0), (bottom - y).max(0.0));
            }
        }
        for &f in &fragments {
            for line in &tree.nodes[f].lines {
                if !self.placed(f, line.rect).intersects(inner) { continue; }
                for item in &line.items {
                    match item {
                        LineItem::Text(run) => {
                            let Some(id) = run.node.filter(|_| run.rect.width > 0.0 && run.rect.height > 0.0) else { continue };
                            let excluded = dom_node(id, &self.host.owners).is_some_and(|text| self.excluded_in_document(text, f));
                            if !excluded { return Some(Choice::Text(id)); }
                        }
                        LineItem::Atomic { node } => {
                            let end = tree.nodes[*node].tree_order + 1;
                            if let Some(found) = self.examine(*node, inner, end) { return Some(found); }
                        }
                        LineItem::InlineBox { .. } => {}
                    }
                }
            }
        }
        let passed = self.apart.len();
        let mut boxes = Vec::new();
        for &c in fragments.iter().flat_map(|&f| tree.nodes[f].children.iter()) {
            let n = &tree.nodes[c];
            if n.fragment_index > 0 || n.content == PaintContent::Inline { continue; }
            if out_of_flow(&n.style) { self.apart.push(c); } else { boxes.push(c); }
        }
        let order = |i: usize| tree.nodes[i].tree_order;
        let start = order(index);
        boxes.extend(self.apart.iter().copied().filter(|&a| a != index && (start..end).contains(&order(a))));
        boxes.sort_by_key(|&c| order(c));
        let mut found = None;
        for (k, &c) in boxes.iter().enumerate() {
            let apart = out_of_flow(&tree.nodes[c].style);
            let node = tree.nodes[c].id.filter(|_| apart).and_then(|id| dom_node(id, &self.host.owners));
            if node.is_some_and(|node| self.excluded_in_document(node, index)) { continue; }
            let end = boxes[k + 1..].iter().find(|&&next| !out_of_flow(&tree.nodes[next].style)).map_or(end, |&next| order(next));
            found = self.examine(c, if apart { self.view } else { inner }, end);
            if found.is_some() { break; }
        }
        self.apart.truncate(passed);
        found
    }

    /// Whether an element `node` is in, inside the box `around`, is excluded: an inline box may
    /// paint nothing, and an out-of-flow one tells of its containing blocks alone.
    fn excluded_in_document(&self, node: NodeId, around: usize) -> bool {
        let (dom, host) = (&self.host.page.dom, self.host);
        let around = std::iter::successors(Some(around), |&i| self.tree.nodes[i].parent)
            .find_map(|i| self.tree.nodes[i].id).and_then(|id| dom_node(id, &host.owners));
        flat_ancestors(dom, node)
            .take_while(|&n| Some(n) != around)
            .any(|n| host.styles.elements.get(&n).is_some_and(|s| opted_out(s)))
    }

    /// The focused element while the user edits in it, which goes before anything else in view.
    fn edited(&mut self) -> Option<Choice> {
        let (tree, dom) = (self.tree, &self.host.page.dom);
        let focus = self.host.input.focus?;
        if !crate::editable::is_editable(dom, focus) && !dom.element_data(focus).is_some_and(crate::tree_build::is_text_control) { return None; }
        let index = tree.index_of(layout_id(focus))?;
        let mut at = tree.nodes[index].parent;
        while let Some(i) = at.filter(|&i| if self.port.is_none() { i != 0 } else { tree.nodes[i].id != self.port }) {
            let n = &tree.nodes[i];
            if matches!(n.style.box_style.position, Position::Fixed | Position::Sticky) || opted_out(&n.style) || self.scrolls(n) { return None; }
            at = n.parent;
        }
        at?;
        self.examine(index, self.view, tree.nodes[index].tree_order + 1)
    }
}

impl WebHost {
    /// Notes where every scrolled container is before a layout, and picks its anchor when it
    /// has none yet.
    pub(crate) fn hold_anchors(&mut self) {
        if self.page.scroll_state.anchoring.ports.is_empty() { return; }
        let mut ports = std::mem::take(&mut self.page.scroll_state.anchoring.ports);
        for (&port, held) in &mut ports {
            held.from = offset(&self.paint_tree, port).unwrap_or(Point::ZERO);
            if held.anchor.is_none() && self.smooth_scrolls.destination(port).is_none() {
                held.anchor = self.pick_anchor(port, held.from);
            }
        }
        self.page.scroll_state.anchoring.ports = ports;
    }

    /// [`Self::hold_anchors`] ahead of a restyle that may lead to a layout: it already puts new
    /// styles into the boxes.
    pub(crate) fn hold_anchors_for_restyle(&mut self) {
        if self.page.scroll_state.anchoring.ports.is_empty() { return; }
        let d = &self.dirty;
        if d.style || d.layout || d.engine || !d.attr_nodes.is_empty() || !d.tree_parents.is_empty() || !d.local_layout_roots.is_empty()
            || self.page.generation != Some(self.page.dom.generation()) { self.hold_anchors(); }
    }

    /// §2.1: what `port`, scrolled to `from`, holds on to. Nothing at the start of its block axis.
    fn pick_anchor(&self, port: ScrollPort, from: Point) -> Option<Anchor> {
        let tree = &self.paint_tree;
        let (rect, start) = frame_of(tree, port)?;
        if (if start % 2 == 0 { from.y } else { from.x }) == 0.0 { return None; }
        let index = match port { Some(id) => tree.index_of(id)?, None => 0 };
        let style = &tree.nodes[index].style;
        if opted_out(style) { return None; }
        let [top, right, bottom, left] = crate::cssom_runtime::scroll_insets(style, makepad_web_types::Size::new(rect.width, rect.height),
            [PropId::ScrollPaddingTop, PropId::ScrollPaddingRight, PropId::ScrollPaddingBottom, PropId::ScrollPaddingLeft]);
        let view = Rect::new(rect.x + from.x + left, rect.y + from.y + top, rect.width - left - right, rect.height - top - bottom);
        let mut search = Search { host: self, tree, port, view, apart: Vec::new() };
        let (id, text) = match search.edited().or_else(|| search.examine_contents(index, view, u32::MAX))? {
            Choice::Box(i) => (tree.nodes[i].id?, false),
            Choice::Text(id) => (id, true),
        };
        self.anchor(port, id, text)
    }

    /// `id` as an anchor of `port`, where it is now. `None` when it is not in there.
    fn anchor(&self, port: ScrollPort, id: LayoutNodeId, text: bool) -> Option<Anchor> {
        let tree = &self.paint_tree;
        let (index, rect) = if text { self.first_line_of(id)? } else { tree.index_of(id).map(|i| (i, tree.nodes[i].border_box))? };
        let (frame, start) = frame_of(tree, port)?;
        let mut path = Vec::new();
        let mut inside = port.is_none();
        for i in std::iter::successors(Some(index), |&i| tree.nodes[i].parent) {
            let n = &tree.nodes[i];
            path.extend(n.id.map(|id| (id, n.style.clone())));
            if port.is_some() && n.id == port { inside = true; break; }
        }
        let edge = side(placed(tree, index, rect, port), start) - side(frame, start);
        inside.then_some(Anchor { id, text, edge, path })
    }

    /// The first line with the text node `id` on it, and the box that has the line.
    fn first_line_of(&self, id: LayoutNodeId) -> Option<(usize, Rect)> {
        let (tree, dom) = (&self.paint_tree, &self.page.dom);
        let text = dom_node(id, &self.owners)?;
        let index = flat_ancestors(dom, text).find_map(|n| tree.index_of(layout_id(n)))?;
        let mut block = index;
        while tree.nodes[block].content == PaintContent::Inline { block = tree.nodes[block].parent?; }
        let line_in = |i: usize| tree.nodes[i].lines.iter()
            .find(|l| l.items.iter().any(|item| matches!(item, LineItem::Text(run) if run.node == Some(id)))).map(|l| (i, l.rect));
        // Beside block boxes the lines are in anonymous ones.
        let around = if tree.nodes[block].id.is_none() { tree.nodes[block].parent? } else { block };
        line_in(block).or_else(|| {
            let mut holder = None;
            crate::elem_bindings::each_continuation(tree, around, |i| if holder.is_none() {
                holder = line_in(i).or_else(|| tree.nodes[i].children.iter().filter(|&&c| tree.nodes[c].id.is_none()).find_map(|&c| line_in(c)));
            });
            holder
        })
    }

    /// Takes every scrolled container along with its anchor after a layout (§2.2).
    pub(crate) fn follow_anchors(&mut self) {
        let anchoring = &mut self.page.scroll_state.anchoring;
        if anchoring.ports.is_empty() { return; }
        let (mut ports, flow_changed) = (std::mem::take(&mut anchoring.ports), std::mem::take(&mut anchoring.flow_changed));
        ports.retain(|&port, held| {
            let Some(at) = offset(&self.paint_tree, port) else { return false };
            // A box that stopped scrolling shows its start.
            if port.is_some_and(|id| !self.box_scrolls(id)) {
                set_offset(&mut self.paint_tree, port, Point::ZERO);
                return false;
            }
            let old = held.anchor.take();
            // Snapping follows what it is snapped to, and a smooth scroll is on its way elsewhere.
            if self.smooth_scrolls.destination(port).is_some() || self.page.scroll_state.snapping.is_snapped(port) { return true; }
            let new = old.and_then(|old| {
                let new = self.anchor(port, old.id, old.text)?;
                let restyled = new.path.iter().any(|(id, style)| opted_out(style)
                    || old.path.iter().any(|(old_id, old)| old_id == id && !Arc::ptr_eq(old, style) && moved_by_style(old, style)));
                if restyled || flow_changed.iter().any(|&n| self.holds(port, n)) { return None; }
                Some((old.edge, new))
            });
            if let Some((edge, new)) = new {
                let by = new.edge - edge;
                let to = match frame_of(&self.paint_tree, port) {
                    Some((_, start)) if start % 2 == 0 => Point::new(held.from.x, held.from.y + by),
                    _ => Point::new(held.from.x + by, held.from.y),
                };
                held.anchor = Some(new);
                if by != 0.0 && set_offset(&mut self.paint_tree, port, to).is_some_and(|to| to != at) { self.layout_moved(port, held.from); }
            }
            offset(&self.paint_tree, port) != Some(Point::ZERO)
        });
        self.page.scroll_state.anchoring.ports = ports;
    }

    /// Whether the box `id` can be scrolled at all: a scroll container, or a text control.
    fn box_scrolls(&self, id: LayoutNodeId) -> bool {
        self.paint_tree.find(id).is_some_and(|n| n.style.box_style.is_scroll_container()) || is_control(self, id)
    }

    /// Whether `node` is inside what `port` scrolls.
    fn holds(&self, port: ScrollPort, node: NodeId) -> bool {
        let Some(scroller) = port.map(|id| dom_node(id, &self.owners)) else { return true };
        flat_ancestors(&self.page.dom, node).any(|n| Some(n) == scroller)
    }
}
