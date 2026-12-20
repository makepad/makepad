#![forbid(unsafe_code)]
//! Reading the last layout: positions summed from parent-relative fragments, scroll ranges,
//! sizes for resize observers, sticky clamps, and a borrowed view for paint. Everything here
//! is as of the last [`LayoutTree::layout`]; [`LayoutTree::needs_layout`] says whether edits
//! have happened since.

use super::bridge::engine_id;
use super::node::{flag, BoxKind, NONE};
use super::{union, LayoutTree, Output};
use crate::anchor_scroll::AnchorScroll;
use crate::paintable::PaintableTree;
use crate::sticky::{sticky_axis_offset, Port};
use makepad_web_types::{DomNodeKey, LayoutBoxId, Point, Rect, ScrollRangeAndOffset, Size, StickyInsets};

/// What a resize observer reads of a box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResizeBoxes {
    pub border_box: Size,
    pub padding_box: Size,
    pub content_box: Size,
}

/// A sticky box's clamp, for a compositor that re-evaluates it as scrollports move
/// (CSS Position 3 §3.4). Rectangles are in document coordinates before scrolling; the box's
/// space already carries `sticky_parent`'s displacement and that box's own ancestors'.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StickyLayout {
    /// The nearest scrollport on each axis (x, y): [`LayoutTree::VIEWPORT`] for the
    /// document's. `None` leaves the axis at `const_offset`: it has no inset, or a
    /// viewport-fixed ancestor pins it.
    pub scrollports: [Option<LayoutBoxId>; 2],
    /// The border box at its natural position.
    pub natural_rect: Rect,
    /// Where the box stays on each axis, `[start, end]`, its margins already off.
    pub containing: [[f32; 2]; 2],
    pub insets: StickyInsets,
    /// The nearest sticky ancestor below the scrollports, whose displacement moves this box.
    pub sticky_parent: Option<LayoutBoxId>,
    pub const_offset: Point,
    /// When the clamp reads more than its scrollports and its ancestors' displacement (an
    /// outer sticky box moving inside the same containing block, or an anchored ancestor
    /// following another scroller): the offset to keep until the next layout.
    pub held: Option<Point>,
}

impl StickyLayout {
    /// The rectangle the box stays inside.
    pub fn containing_rect(&self) -> Rect {
        let [[x0, x1], [y0, y1]] = self.containing;
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }

    /// The box's displacement within its parent's space while each axis's scrollport sits at
    /// `ports` (document coordinates, scrolled) and sticky ancestors have moved the box's
    /// space by `carried`.
    pub fn offset_at(&self, ports: [Rect; 2], carried: Point) -> Point {
        if let Some(held) = self.held { return held }
        let (n, c, i) = (self.natural_rect, self.containing, self.insets);
        let x = match self.scrollports[0] {
            Some(_) => sticky_axis_offset([n.x, n.width], [ports[0].x - carried.x, ports[0].width], c[0], [i.left, i.right], i.end_wins_x),
            None => self.const_offset.x,
        };
        let y = match self.scrollports[1] {
            Some(_) => sticky_axis_offset([n.y, n.height], [ports[1].y - carried.y, ports[1].height], c[1], [i.top, i.bottom], i.end_wins_y),
            None => self.const_offset.y,
        };
        Point::new(x, y)
    }
}

/// The last layout's output with each fragment's box, borrowed for paint.
#[derive(Clone, Copy)]
pub struct LayoutPaintView<'a> {
    tree: &'a LayoutTree,
    out: &'a Output,
}

impl<'a> LayoutPaintView<'a> {
    /// The engine's output, in paint-tree order.
    pub fn paintable(&self) -> &'a PaintableTree {
        &self.out.tree
    }

    /// The box a fragment belongs to. A removed box's id stays here until the next layout.
    pub fn owner(&self, index: usize) -> Option<LayoutBoxId> {
        self.out.owners.get(index).copied()
    }

    /// A live box's first fragment.
    pub fn index_of(&self, id: LayoutBoxId) -> Option<usize> {
        let b = self.tree.arena.get(id)?;
        (b.paint != NONE).then_some(b.paint as usize)
    }

    /// A live box's fragments, first to last.
    pub fn fragments(&self, id: LayoutBoxId) -> Vec<usize> {
        let Some(b) = self.tree.arena.get(id).filter(|b| b.paint != NONE) else { return Vec::new() };
        std::iter::once(b.paint as usize)
            .chain(b.rare().into_iter().flat_map(|r| r.continuations.iter().map(|f| f.paint as usize)))
            .collect()
    }

    pub fn dom_key(&self, index: usize) -> Option<DomNodeKey> {
        self.tree.arena.get(self.owner(index)?)?.dom_key()
    }

    pub fn kind(&self, index: usize) -> Option<BoxKind> {
        Some(self.tree.arena.get(self.owner(index)?)?.kind)
    }

    /// A fragment's border box, summed exactly from parent-relative offsets.
    pub fn fragment_rect(&self, index: usize) -> Option<Rect> {
        let node = self.out.tree.nodes.get(index)?;
        let at = self.tree.absolute(self.out, index)?;
        Some(Rect::new(at[0] as f32, at[1] as f32, node.border_box.width, node.border_box.height))
    }
}

impl LayoutTree {
    pub fn paint_view(&self) -> Option<LayoutPaintView<'_>> {
        Some(LayoutPaintView { tree: self, out: self.out.as_ref()? })
    }

    /// A box's first border box in document coordinates, before scrolling.
    pub fn box_rect(&self, id: LayoutBoxId) -> Option<Rect> {
        self.paint_view()?.fragment_rect(self.paint_view()?.index_of(id)?)
    }

    /// Every fragment's border box, first to last.
    pub fn fragment_rects(&self, id: LayoutBoxId) -> Vec<Rect> {
        let Some(view) = self.paint_view() else { return Vec::new() };
        view.fragments(id).into_iter().filter_map(|i| view.fragment_rect(i)).collect()
    }

    pub(crate) fn fragment_rect_of(&self, slot: u32) -> Option<Rect> {
        self.fragment_rects(self.arena.id_at(slot)?).into_iter().reduce(union)
    }

    /// The document position of fragment `index`: the exact sum of the offsets on its
    /// parent chain, each relative to its parent fragment's border-box origin.
    fn absolute(&self, out: &Output, mut index: usize) -> Option<[f64; 2]> {
        let mut at = [0.0f64; 2];
        loop {
            let b = self.arena.get(*out.owners.get(index)?)?;
            let offset = if b.paint == index as u32 {
                b.offset
            } else {
                b.rare()?.continuations.iter().find(|f| f.paint == index as u32)?.offset
            };
            at[0] += offset[0];
            at[1] += offset[1];
            match out.tree.nodes[index].parent {
                Some(parent) => index = parent,
                None => return Some(at),
            }
        }
    }

    pub fn resize_boxes(&self, id: LayoutBoxId) -> Option<ResizeBoxes> {
        let view = self.paint_view()?;
        let n = &view.paintable().nodes[view.index_of(id)?];
        let size = |r: Rect| Size::new(r.width, r.height);
        Some(ResizeBoxes { border_box: size(n.border_box), padding_box: size(n.padding_box), content_box: size(n.content_box) })
    }

    /// A scroll container's legal offsets and current offset; [`Self::VIEWPORT`] gives the
    /// document's. A minimum is negative on an axis whose overflow grows left or up.
    pub fn scroll_range(&self, id: LayoutBoxId) -> Option<ScrollRangeAndOffset> {
        let view = self.paint_view()?;
        let tree = view.paintable();
        if id == Self::VIEWPORT {
            let (min, max) = tree.viewport_scroll_range();
            return Some(ScrollRangeAndOffset { min, max, offset: tree.viewport_scroll });
        }
        let n = &tree.nodes[view.index_of(id)?];
        if !n.style.box_style.is_scroll_container() { return None }
        let (min, max) = n.scroll_range();
        Some(ScrollRangeAndOffset { min, max, offset: n.scroll_offset })
    }

    /// The scrollport of a scroll container in document coordinates, moved by its scroll
    /// offset (what a sticky box inside it is clamped against).
    pub fn scrollport_rect(&self, id: LayoutBoxId) -> Option<Rect> {
        let view = self.paint_view()?;
        let tree = view.paintable();
        if id == Self::VIEWPORT {
            return Some(Rect::new(tree.viewport_scroll.x, tree.viewport_scroll.y, tree.viewport.width, tree.viewport.height));
        }
        let n = &tree.nodes[view.index_of(id)?];
        let c = n.content_box;
        Some(Rect::new(c.x + n.scroll_offset.x, c.y + n.scroll_offset.y, c.width, c.height))
    }

    /// Scrolls a scroll container (or the document, for [`Self::VIEWPORT`]). The offset is
    /// kept across layouts, clamped to the range each one gives.
    pub fn set_scroll_offset(&mut self, id: LayoutBoxId, offset: Point) -> Option<ScrollRangeAndOffset> {
        if id == Self::VIEWPORT {
            self.viewport_scroll = match self.out.as_mut() {
                Some(out) => out.tree.set_viewport_scroll(offset),
                None => offset,
            };
            return self.scroll_range(id);
        }
        let b = self.arena.get_mut(id)?;
        if b.kind.is_generated_by_layout() { return None }
        let engine = engine_id(id.slot, b);
        let clamped = self.out.as_mut().and_then(|out| out.tree.set_scroll_offset(engine, offset)).unwrap_or(offset);
        b.edit_rare(|r| r.scroll = Some(clamped));
        if b.flags & flag::SCROLL_LISTED == 0 {
            b.flags |= flag::SCROLL_LISTED;
            self.scrolled.push(id.slot);
        }
        self.scroll_range(id)
    }

    /// A sticky box's clamp; `None` for a box that is not sticky or has no fragment.
    pub fn sticky(&self, id: LayoutBoxId) -> Option<StickyLayout> {
        let view = self.paint_view()?;
        let index = view.index_of(id)?;
        let tree = view.paintable();
        let axes = crate::sticky::sticky_axes(tree, index)?;
        let port = |p: Option<Port>| match p? {
            Port::Viewport => Some(Self::VIEWPORT),
            Port::Scroller(i) => view.owner(i),
            Port::Pinned => None,
        };
        let i = axes.insets;
        Some(StickyLayout {
            scrollports: [port(axes.ports[0]), port(axes.ports[1])],
            natural_rect: axes.natural_rect,
            containing: axes.containing,
            insets: StickyInsets { top: i.top, right: i.right, bottom: i.bottom, left: i.left, end_wins_x: i.end_wins_x, end_wins_y: i.end_wins_y },
            sticky_parent: axes.sticky_parent.and_then(|p| view.owner(p)),
            const_offset: axes.const_offset,
            held: axes.held.then(|| tree.sticky_offset(index)),
        })
    }

    /// What an anchored box follows as scroll containers move.
    pub fn anchor_scroll(&self, id: LayoutBoxId) -> Option<AnchorScroll> {
        let view = self.paint_view()?;
        view.paintable().nodes[view.index_of(id)?].anchor_scroll()
    }
}
