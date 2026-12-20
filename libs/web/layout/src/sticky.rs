#![forbid(unsafe_code)]
//! Sticky positioning offset computation (CSS Positioned Layout 3 §3.4).
//!
//! Resolves each axis independently against its nearest scrollport ancestor
//! (skipping axes that are `visible` or `clip`), constraining each sticky box
//! to its nearest real block container (or table for table parts).

use crate::paintable::{PaintContent, PaintNode, PaintableTree};
use crate::writing_flex_pos::start_at_max;
use makepad_web_css::{Display, Overflow, Position};
use makepad_web_types::{Point, Rect, Size};

/// A sticky box's insets, resolved against its scrollport, and per axis whether the
/// flow-relative end inset wins when the box cannot fit (CSS Position 3 §3.4).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StickyInsets {
    pub top: Option<f32>,
    pub right: Option<f32>,
    pub bottom: Option<f32>,
    pub left: Option<f32>,
    pub end_wins_x: bool,
    pub end_wins_y: bool,
}

/// Everything a sticky box's offset depends on besides its scrollport's position:
/// `offset_at(port_origin)` is pure, so a painter can re-clamp the box after a scroll
/// with no access to the tree.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StickyClamp {
    /// The border box's natural (unshifted) origin, in document coordinates.
    pub natural_pos: Point,
    pub box_size: Size,
    /// The containing-block rectangle the box stays inside, its margins taken off.
    pub cb_rect: Rect,
    /// The scrollport's size.
    pub port_size: Size,
    pub insets: StickyInsets,
}

/// How a sticky box's offset depends on the root viewport scroll.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StickyScrollDep {
    /// The offset stays fixed while the root scrolls.
    Constant(Point),
    /// At root scroll `s`, the offset is `const_offset + clamp.offset_at(s)`.
    RootAxis { clamp: StickyClamp, const_offset: Point },
    /// A sticky ancestor carries the box on a root-dependent axis.
    Complex,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AxisDep {
    Constant,
    RootViewport,
    Complex,
}

impl StickyClamp {
    /// The sticky offset while the scrollport's top-left corner sits at `port_origin`.
    pub fn offset_at(&self, port_origin: Point) -> Point {
        let port = Rect::new(port_origin.x, port_origin.y, self.port_size.width, self.port_size.height);
        clamp_sticky_offset(self.natural_pos, self.box_size, self.cb_rect, port, self.insets)
    }
}

/// The single pure sticky clamp (CSS Position 3 §3.4): shifts a box at `natural_pos` so
/// it keeps its insets inside `viewport` (the scrollport) without leaving `cb_rect`.
pub fn clamp_sticky_offset(natural_pos: Point, box_size: Size, cb_rect: Rect, viewport: Rect, insets: StickyInsets) -> Point {
    Point::new(
        clamp_axis(natural_pos.x, box_size.width, viewport.x, viewport.width, cb_rect.x, cb_rect.right(),
                   insets.left, insets.right, insets.end_wins_x),
        clamp_axis(natural_pos.y, box_size.height, viewport.y, viewport.height, cb_rect.y, cb_rect.bottom(),
                   insets.top, insets.bottom, insets.end_wins_y),
    )
}

fn axis_is_scrollport(overflow: Overflow) -> bool {
    matches!(overflow, Overflow::Hidden | Overflow::Scroll | Overflow::Auto)
}

fn union(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

fn shift(r: Rect, by: Point) -> Rect {
    Rect::new(r.x + by.x, r.y + by.y, r.width, r.height)
}

fn clamp_axis(
    pos: f32,
    size: f32,
    start: f32,
    extent: f32,
    lo: f32,
    hi: f32,
    before: Option<f32>,
    after: Option<f32>,
    after_wins: bool,
) -> f32 {
    // Auto contributes zero to the sticky view rectangle, but only a
    // specified inset may actually shift the box. If the box cannot fit,
    // reduce the flow-relative end inset (CSS Position 3 §3.4).
    let deficit = (size + before.unwrap_or(0.0) + after.unwrap_or(0.0) - extent).max(0.0);
    let (before, after) = if after_wins {
        (before.map(|i| i - deficit), after)
    } else {
        (before, after.map(|i| i - deficit))
    };
    let after_fn = |d: f32| {
        after.map_or(d, |ins| d.min(start + extent - ins - pos - size).max((lo - pos).min(0.0)))
    };
    let before_fn = |d: f32| {
        before.map_or(d, |ins| d.max(start + ins - pos).min((hi - pos - size).max(0.0)))
    };
    if after_wins {
        after_fn(before_fn(0.0))
    } else {
        before_fn(after_fn(0.0))
    }
}

fn find_sticky_cb(tree: &PaintableTree, mut parent: usize) -> usize {
    // CSS Position 3 §3.4: a sticky element's containing block is its nearest
    // real block container ancestor, never an inline box or anonymous ib wrapper.
    loop {
        let p = &tree.nodes[parent];
        let skip_inline = p.content == PaintContent::Inline;
        let skip_anon_wrapper = (p.id.is_none() || p.is_ib_wrapper())
            && p.content == PaintContent::Box
            && p.style.box_style.display == Display::Block
            && matches!(
                p.style.box_style.position,
                Position::Static | Position::Relative | Position::Sticky
            );
        if !skip_inline && !skip_anon_wrapper {
            return parent;
        }
        let Some(up) = p.parent else { return parent };
        parent = up;
    }
}

/// The table a sticky table part (`n`, under containing block `parent`) stays inside.
fn sticky_table(tree: &PaintableTree, n: &PaintNode, parent: usize) -> Option<usize> {
    match n.style.box_style.display {
        Display::TableCell
        | Display::TableRow
        | Display::TableRowGroup
        | Display::TableHeaderGroup
        | Display::TableFooterGroup => std::iter::successors(Some(parent), |&a| tree.nodes[a].parent)
            .find(|&a| matches!(tree.nodes[a].style.box_style.display, Display::Table | Display::InlineTable)),
        _ => None,
    }
}

/// A sticky box's used margin on one side: `auto` and negative margins count as zero.
fn sticky_margin(v: &makepad_web_css::LengthOrAuto, cb_w: f32) -> f32 {
    v.resolve(cb_w).unwrap_or(0.0).max(0.0)
}

fn sticky_margin_basis(cb: &PaintNode) -> f32 {
    if cb.style.inherited.writing_space().inline_is_y() { cb.content_box.height } else { cb.content_box.width }
}

/// The clamp of the sticky box `index` when the root viewport is its scrollport on both
/// axes and no viewport-fixed or sticky ancestor carries it; `None` otherwise.
pub(crate) fn root_sticky_clamp(tree: &PaintableTree, index: usize) -> Option<StickyClamp> {
    let n = &tree.nodes[index];
    let parent = n.parent?;
    if n.style.box_style.position != Position::Sticky {
        return None;
    }
    let mut ancestor = Some(parent);
    while let Some(i) = ancestor {
        let a = &tree.nodes[i];
        let bs = &a.style.box_style;
        if (i != 0 && (axis_is_scrollport(bs.overflow_x) || axis_is_scrollport(bs.overflow_y)))
            || tree.is_viewport_fixed(i)
            || (bs.position == Position::Sticky && a.parent.is_some())
        {
            return None;
        }
        ancestor = a.parent;
    }
    Some(build_root_clamp(tree, index, parent))
}

fn build_root_clamp(tree: &PaintableTree, index: usize, parent: usize) -> StickyClamp {
    let n = &tree.nodes[index];
    let cbi = find_sticky_cb(tree, parent);
    let cb = &tree.nodes[cbi];
    let raw = sticky_table(tree, n, cbi).map_or(cb.content_box, |t| tree.nodes[t].border_box);
    let (bm, cb_w) = (&n.style.box_style.margin, sticky_margin_basis(cb));
    let (x0, y0) = (raw.x + sticky_margin(&bm.left, cb_w), raw.y + sticky_margin(&bm.top, cb_w));
    let (x1, y1) = (raw.right() - sticky_margin(&bm.right, cb_w), raw.bottom() - sticky_margin(&bm.bottom, cb_w));
    let port_size = tree.viewport;
    let inset = &n.style.box_style.pos.inset;
    let ws = cb.style.inherited.writing_space();
    let b = n.border_box;
    StickyClamp {
        natural_pos: Point::new(b.x, b.y),
        box_size: Size::new(b.width, b.height),
        cb_rect: Rect::new(x0, y0, x1 - x0, y1 - y0),
        port_size,
        insets: StickyInsets {
            top: inset.top.resolve(port_size.height),
            right: inset.right.resolve(port_size.width),
            bottom: inset.bottom.resolve(port_size.height),
            left: inset.left.resolve(port_size.width),
            end_wins_x: start_at_max(ws, true),
            end_wins_y: start_at_max(ws, false),
        },
    }
}

/// What scrolls a sticky box on one axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Port {
    /// The root viewport.
    Viewport,
    /// A nested scroll container, by output index.
    Scroller(usize),
    /// A viewport-fixed ancestor: the box sticks within the viewport, which it does not scroll with.
    Pinned,
}

/// Walks up from `parent` to the nearest scrollport on one axis. Returns that port and the
/// sticky ancestors met on the way, nearest first.
fn axis_chain(tree: &PaintableTree, parent: usize, vertical: bool) -> (Port, Vec<usize>) {
    let mut ancestors = Vec::new();
    let mut ancestor = Some(parent);
    while let Some(i) = ancestor {
        let a = &tree.nodes[i];
        let bs = &a.style.box_style;
        let ov = if vertical { bs.overflow_y } else { bs.overflow_x };
        if i != 0 && axis_is_scrollport(ov) {
            return (Port::Scroller(i), ancestors);
        }
        if tree.is_viewport_fixed(i) {
            return (Port::Pinned, ancestors);
        }
        if bs.position == Position::Sticky && a.parent.is_some() {
            ancestors.push(i);
        }
        ancestor = a.parent;
    }
    (Port::Viewport, ancestors)
}

/// The scrollport's start and extent on one axis, at its current scroll position.
fn port_span(tree: &PaintableTree, port: Port, vertical: bool) -> (f32, f32) {
    let pick = |r: Rect| if vertical { (r.y, r.height) } else { (r.x, r.width) };
    match port {
        Port::Viewport => pick(Rect::new(tree.viewport_scroll.x, tree.viewport_scroll.y, tree.viewport.width, tree.viewport.height)),
        Port::Pinned => pick(Rect::new(0.0, 0.0, tree.viewport.width, tree.viewport.height)),
        Port::Scroller(i) => pick(shift(tree.nodes[i].content_box, tree.nodes[i].scroll_offset)),
    }
}

fn has_axis_inset(n: &PaintNode, vertical: bool) -> bool {
    let inset = &n.style.box_style.pos.inset;
    let (before, after) = if vertical { (&inset.top, &inset.bottom) } else { (&inset.left, &inset.right) };
    before.resolve(0.0).is_some() || after.resolve(0.0).is_some()
}

fn axis_dep(tree: &PaintableTree, index: usize, parent: usize, vertical: bool) -> AxisDep {
    if !has_axis_inset(&tree.nodes[index], vertical) {
        return AxisDep::Constant;
    }
    match axis_chain(tree, parent, vertical) {
        (Port::Viewport, ancestors) if ancestors.is_empty() => AxisDep::RootViewport,
        (Port::Viewport, _) => AxisDep::Complex,
        _ => AxisDep::Constant,
    }
}

pub(crate) fn sticky_scroll_dep(tree: &PaintableTree, index: usize) -> StickyScrollDep {
    let n = &tree.nodes[index];
    let Some(parent) = n.parent else { return StickyScrollDep::Constant(Point::ZERO) };
    if n.style.box_style.position != Position::Sticky {
        return StickyScrollDep::Constant(Point::ZERO);
    }
    let x = axis_dep(tree, index, parent, false);
    let y = axis_dep(tree, index, parent, true);
    if x == AxisDep::Complex || y == AxisDep::Complex {
        return StickyScrollDep::Complex;
    }
    let mut const_offset = Point::ZERO;
    if x == AxisDep::Constant {
        const_offset.x = sticky_offset_axis(tree, index, false);
    }
    if y == AxisDep::Constant {
        const_offset.y = sticky_offset_axis(tree, index, true);
    }
    if x == AxisDep::Constant && y == AxisDep::Constant {
        return StickyScrollDep::Constant(const_offset);
    }
    let mut clamp = build_root_clamp(tree, index, parent);
    if x == AxisDep::Constant {
        clamp.insets.left = None;
        clamp.insets.right = None;
    }
    if y == AxisDep::Constant {
        clamp.insets.top = None;
        clamp.insets.bottom = None;
    }
    StickyScrollDep::RootAxis { clamp, const_offset }
}

fn scrollport_containing(cb: &crate::paintable::PaintNode) -> Rect {
    let u = union(cb.content_box, cb.overflow_rect);
    let pad_l = (cb.content_box.x - cb.padding_box.x).max(0.0);
    let pad_t = (cb.content_box.y - cb.padding_box.y).max(0.0);
    let x = (u.x + pad_l).min(cb.content_box.x);
    let y = (u.y + pad_t).min(cb.content_box.y);
    let pad_r = (cb.padding_box.right() - cb.content_box.right()).max(0.0);
    let pad_b = (cb.padding_box.bottom() - cb.content_box.bottom()).max(0.0);
    let r = (u.right() - pad_r).max(cb.content_box.right());
    let bot = (u.bottom() - pad_b).max(cb.content_box.bottom());
    Rect::new(x, y, (r - x).max(0.0), (bot - y).max(0.0))
}

/// The rectangle sticky box `index` stays inside, in document coordinates, before its
/// margins come off: its table for a table part, else its containing block's content box,
/// or the scrolled content of the scrollport when that is the containing block.
fn raw_containing(tree: &PaintableTree, index: usize, cbi: usize, scrollport: Option<usize>) -> (Rect, Option<usize>) {
    let table = sticky_table(tree, &tree.nodes[index], cbi);
    let rect = match table {
        Some(t) => tree.nodes[t].border_box,
        None if Some(cbi) == scrollport => scrollport_containing(&tree.nodes[cbi]),
        None => tree.nodes[cbi].content_box,
    };
    (rect, table)
}

fn sticky_offset_axis(tree: &PaintableTree, index: usize, vertical: bool) -> f32 {
    let n = &tree.nodes[index];
    let Some(parent) = n.parent else { return 0.0 };
    let (port, ancestors) = axis_chain(tree, parent, vertical);
    let (port_start, port_extent) = port_span(tree, port, vertical);
    let scrollport = match port { Port::Scroller(i) => Some(i), _ => None };

    let mut carried = 0.0f32;
    let mut offset = 0.0f32;
    let mut previous_cb = None;
    let mut cb_origin = 0.0f32;
    for i in ancestors.into_iter().rev().chain(std::iter::once(index)) {
        let n = &tree.nodes[i];
        let parent = find_sticky_cb(tree, n.parent.unwrap());
        let cb = &tree.nodes[parent];
        let (raw, table) = raw_containing(tree, i, parent, scrollport);
        let shared_cb = table.or(Some(parent));
        if previous_cb != shared_cb {
            cb_origin = carried;
        }
        previous_cb = shared_cb;
        // A containing block shared with an outer sticky box stays put while that box moves.
        let delta = cb_origin - carried;
        let containing = if vertical { (raw.y + delta, raw.bottom() + delta) } else { (raw.x + delta, raw.right() + delta) };
        let (b, bm, cb_w) = (n.border_box, &n.style.box_style.margin, sticky_margin_basis(cb));
        let m = |v: &makepad_web_css::LengthOrAuto| sticky_margin(v, cb_w);
        let inset = &n.style.box_style.pos.inset;
        let reversed = start_at_max(cb.style.inherited.writing_space(), !vertical);
        offset = if vertical {
            let (mt, mb) = (m(&bm.top), m(&bm.bottom));
            clamp_axis(
                b.y,
                b.height,
                port_start - carried,
                port_extent,
                containing.0 + mt,
                containing.1 - mb,
                inset.top.resolve(port_extent),
                inset.bottom.resolve(port_extent),
                reversed,
            )
        } else {
            let (ml, mr) = (m(&bm.left), m(&bm.right));
            clamp_axis(
                b.x,
                b.width,
                port_start - carried,
                port_extent,
                containing.0 + ml,
                containing.1 - mr,
                inset.left.resolve(port_extent),
                inset.right.resolve(port_extent),
                reversed,
            )
        };
        carried += offset;
    }
    offset
}

/// A sticky box's clamp as a compositor evaluates it while its scrollports move, in
/// document coordinates. The box's space already carries the displacement of `sticky_parent`
/// and of that box's own sticky ancestors.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StickyAxes {
    /// What scrolls the box on each axis (x, y); `None` leaves the axis at `const_offset`.
    pub ports: [Option<Port>; 2],
    pub natural_rect: Rect,
    /// Where the box stays on each axis, `[start, end]`, margins already off.
    pub containing: [[f32; 2]; 2],
    pub insets: StickyInsets,
    pub sticky_parent: Option<usize>,
    /// The offset of an axis no port moves.
    pub const_offset: Point,
    /// The clamp depends on more than the ports and the parent's displacement: an outer
    /// sticky box moves inside the same containing block, or an anchored ancestor follows
    /// another scroller. Such a box keeps its current offset until the next layout.
    pub held: bool,
}

/// The compositor's view of sticky box `index`; `None` when it is not sticky.
pub(crate) fn sticky_axes(tree: &PaintableTree, index: usize) -> Option<StickyAxes> {
    let n = &tree.nodes[index];
    let parent = n.parent?;
    if n.style.box_style.position != Position::Sticky {
        return None;
    }
    let cbi = find_sticky_cb(tree, parent);
    let cb = &tree.nodes[cbi];
    let ws = cb.style.inherited.writing_space();
    let (bm, cb_w) = (&n.style.box_style.margin, sticky_margin_basis(cb));
    let m = |v: &makepad_web_css::LengthOrAuto| sticky_margin(v, cb_w);
    let inset = &n.style.box_style.pos.inset;
    let mut axes = StickyAxes {
        ports: [None; 2],
        natural_rect: n.border_box,
        containing: [[n.border_box.x, n.border_box.right()], [n.border_box.y, n.border_box.bottom()]],
        insets: StickyInsets { end_wins_x: start_at_max(ws, true), end_wins_y: start_at_max(ws, false), ..Default::default() },
        sticky_parent: None,
        const_offset: Point::ZERO,
        held: false,
    };
    let mut parents = [None; 2];
    for vertical in [false, true] {
        let axis = usize::from(vertical);
        if !has_axis_inset(n, vertical) {
            continue;
        }
        let (port, ancestors) = axis_chain(tree, parent, vertical);
        let scrollport = match port {
            Port::Pinned => {
                let offset = sticky_offset_axis(tree, index, vertical);
                if vertical { axes.const_offset.y = offset } else { axes.const_offset.x = offset }
                continue;
            }
            Port::Scroller(i) => Some(i),
            Port::Viewport => None,
        };
        let (_, extent) = port_span(tree, port, vertical);
        let (raw, _) = raw_containing(tree, index, cbi, scrollport);
        axes.ports[axis] = Some(port);
        if vertical {
            axes.containing[1] = [raw.y + m(&bm.top), raw.bottom() - m(&bm.bottom)];
            axes.insets.top = inset.top.resolve(extent);
            axes.insets.bottom = inset.bottom.resolve(extent);
        } else {
            axes.containing[0] = [raw.x + m(&bm.left), raw.right() - m(&bm.right)];
            axes.insets.left = inset.left.resolve(extent);
            axes.insets.right = inset.right.resolve(extent);
        }
        if let Some(&nearest) = ancestors.first() {
            parents[axis] = Some(nearest);
            // The containing block must move with the outer sticky box, and that box must
            // itself be compositional.
            let moves_with = std::iter::successors(Some(cbi), |&a| tree.nodes[a].parent)
                .take_while(|&a| Some(a) != scrollport)
                .any(|a| a == nearest);
            let outer_held = sticky_axes(tree, nearest).is_none_or(|outer| outer.held);
            axes.held |= !moves_with || outer_held;
        }
        // An anchored ancestor that follows another scroller moves this box's space too.
        axes.held |= std::iter::successors(Some(parent), |&a| tree.nodes[a].parent)
            .take_while(|&a| Some(a) != scrollport)
            .any(|a| tree.nodes[a].anchor_scroll().is_some_and(|s| s.reads.iter().any(|r| *r != crate::AnchorReads::No)));
    }
    match parents {
        [Some(x), Some(y)] if x != y => axes.held = true,
        [x, y] => axes.sticky_parent = x.or(y),
    }
    Some(axes)
}

/// One axis of a sticky clamp: the box spans `natural` (start, size), its scrollport
/// `port` (start, extent) moved back by what outer sticky boxes carry, and it stays within
/// `containing`.
pub(crate) fn sticky_axis_offset(natural: [f32; 2], port: [f32; 2], containing: [f32; 2], insets: [Option<f32>; 2], end_wins: bool) -> f32 {
    clamp_axis(natural[0], natural[1], port[0], port[1], containing[0], containing[1], insets[0], insets[1], end_wins)
}

pub(crate) fn sticky_offset(tree: &PaintableTree, index: usize) -> Point {
    let n = &tree.nodes[index];
    if n.parent.is_none() || n.style.box_style.position != Position::Sticky {
        return Point::ZERO;
    }
    if let Some(clamp) = root_sticky_clamp(tree, index) {
        return clamp.offset_at(tree.viewport_scroll);
    }
    Point::new(
        sticky_offset_axis(tree, index, false),
        sticky_offset_axis(tree, index, true),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
    use makepad_web_css::{ComputedStyle, Direction, LengthOrAuto, LengthPercentage, PropId};
    use makepad_web_types::FixedTextMeasurer;
    use std::sync::Arc;

    fn element(id: u32, tag: &str, display: Display, height: f32, children: Vec<LayoutInputNode>) -> LayoutInputNode {
        let mut style = ComputedStyle::default();
        style.box_style.display = display;
        style.box_style.height = LengthOrAuto::px(height);
        LayoutInputNode::element(id, tag, style, children)
    }

    fn sticky(id: u32, top: f32, children: Vec<LayoutInputNode>) -> LayoutInputNode {
        let mut node = element(id, "div", Display::Block, 100.0, children);
        if let LayoutInputNode::Element { style, .. } = &mut node {
            let style = Arc::make_mut(style);
            style.box_style.position = Position::Sticky;
            style.box_style.pos_mut().inset.top = LengthOrAuto::px(top);
            style.box_style.width = LengthOrAuto::px(80.0);
        }
        node
    }

    #[test]
    fn sticky_inside_overflow_x_hidden_classifies_constant_or_root_axis() {
        let port = |id, x, y, children| {
            let mut node = element(id, "div", Display::Block, 800.0, children);
            if let LayoutInputNode::Element { style, .. } = &mut node {
                let style = Arc::make_mut(style);
                style.box_style.overflow_x = x;
                style.box_style.overflow_y = y;
            }
            node
        };
        let mut th = element(13, "th", Display::TableCell, 60.0, vec![]);
        if let LayoutInputNode::Element { style, .. } = &mut th {
            let style = Arc::make_mut(style);
            style.box_style.position = Position::Sticky;
            style.box_style.pos_mut().inset.top = LengthOrAuto::px(50.0);
        }
        let row = element(12, "tr", Display::TableRow, 60.0, vec![th]);
        let head = element(11, "thead", Display::TableHeaderGroup, 60.0, vec![row]);
        let table = element(10, "table", Display::Table, 300.0, vec![head]);
        let mut mixed = sticky(21, 20.0, vec![]);
        if let LayoutInputNode::Element { style, .. } = &mut mixed {
            let style = Arc::make_mut(style);
            style.box_style.pos_mut().inset.left = LengthOrAuto::px(10.0);
        }
        let root = element(1, "div", Display::Block, 12000.0, vec![
            port(2, Overflow::Hidden, Overflow::Auto, vec![sticky(3, 62.0, vec![sticky(4, 8.0, vec![])])]),
            port(9, Overflow::Auto, Overflow::Auto, vec![table]),
            port(20, Overflow::Hidden, Overflow::Clip, vec![mixed]),
        ]);
        let mut tree = compute_layout(&root, Size::new(300.0, 200.0), &mut FixedTextMeasurer);
        let inner = tree.index_of(LayoutNodeId(20)).unwrap();
        tree.nodes[inner].overflow_rect.width = tree.nodes[inner].padding_box.width + 35.0;
        assert_eq!(tree.set_scroll_offset(LayoutNodeId(20), Point::new(35., 0.)), Some(Point::new(35., 0.)));
        for id in [3, 4, 13, 21] {
            let i = tree.index_of(LayoutNodeId(id)).unwrap();
            let dep = tree.sticky_scroll_dep(i);
            for y in [0.0, 500.0, 2000.0, 10000.0] {
                let scroll = tree.set_viewport_scroll(Point::new(0.0, y));
                let expected = match dep {
                    StickyScrollDep::Constant(offset) if id != 21 => offset,
                    StickyScrollDep::RootAxis { clamp, const_offset } if id == 21 => {
                        assert_eq!((clamp.insets.left, clamp.insets.right, clamp.insets.top), (None, None, Some(20.0)));
                        assert_eq!(const_offset.x, 45.0);
                        let d = clamp.offset_at(scroll);
                        Point::new(const_offset.x + d.x, const_offset.y + d.y)
                    }
                    _ => panic!("unexpected dependency for {id}: {dep:?}"),
                };
                assert_eq!(expected, tree.sticky_offset(i), "node {id} at {scroll:?}");
            }
        }
    }

    #[test]
    fn nested_root_sticky_still_classifies_complex() {
        let root = element(1, "div", Display::Block, 1000.0, vec![sticky(2, 10.0, vec![sticky(3, 5.0, vec![])])]);
        let tree = compute_layout(&root, Size::new(300.0, 200.0), &mut FixedTextMeasurer);
        let child = tree.index_of(LayoutNodeId(3)).unwrap();
        assert_eq!(tree.sticky_scroll_dep(child), StickyScrollDep::Complex);
    }

    #[test]
    fn sticky_rtl_and_vertical_rl_clamps_negative_scroll_offsets() {
        use crate::paintable::{flatten, Frag};
        for (mode, rtl, negative_y) in [("horizontal-tb", true, false), ("vertical-rl", false, false), ("vertical-rl", true, true)] {
            let mut style = ComputedStyle::default();
            style.box_style.display = Display::Block;
            let inherited = Arc::make_mut(&mut style.inherited);
            inherited.direction = if rtl { Direction::Rtl } else { Direction::Ltr };
            Arc::make_mut(inherited.ext.get_or_insert_with(Default::default)).set_extra(PropId::WritingMode, Some(mode.into()));
            let mut root = Frag::bare(None, 0, Arc::new(style.clone()));
            root.size = Size::new(100., 80.);
            let mut cb = Frag::bare(Some(LayoutNodeId(1)), 1, Arc::new(style.clone()));
            cb.pos = Point::new(-200., if negative_y { -120. } else { 0. });
            cb.size = Size::new(300., 200.);
            style.box_style.position = Position::Sticky;
            style.box_style.pos_mut().inset.right = LengthOrAuto::px(0.);
            style.box_style.pos_mut().inset.bottom = LengthOrAuto::px(0.);
            let mut item = Frag::bare(Some(LayoutNodeId(2)), 2, Arc::new(style));
            item.pos = Point::new(280., if negative_y { 180. } else { 60. });
            item.size = Size::new(20., 20.);
            cb.children.push(item);
            root.children.push(cb);
            let mut tree = flatten(root, Size::new(100., 80.), vec![]);
            let clamp = tree.root_sticky_clamp(2).unwrap();
            let StickyScrollDep::RootAxis { clamp: dep, const_offset } = tree.sticky_scroll_dep(2) else { panic!("root axes") };
            for distance in [0., 40., 500.] {
                let scroll = tree.set_viewport_scroll(Point::new(-distance, -distance));
                assert_eq!(scroll, Point::new(-distance.min(200.), if negative_y { -distance.min(120.) } else { 0. }));
                assert_eq!(sticky_offset(&tree, 2), scroll);
                assert_eq!(clamp.offset_at(scroll), scroll);
                assert_eq!(dep.offset_at(scroll), scroll);
                assert_eq!(const_offset, Point::ZERO);
                assert_eq!(sticky_offset_axis(&tree, 2, false), scroll.x);
                assert_eq!(sticky_offset_axis(&tree, 2, true), scroll.y);
            }
        }
    }

    #[test]
    fn sticky_scrollport_containing_insets_start_padding_in_rtl_and_vertical_rl() {
        for (mode, rtl) in [("horizontal-tb", false), ("horizontal-tb", true), ("vertical-rl", true)] {
            let mut root = ComputedStyle::default();
            root.box_style.display = Display::Block;
            let mut port = root.clone();
            let inherited = Arc::make_mut(&mut port.inherited);
            inherited.direction = if rtl { Direction::Rtl } else { Direction::Ltr };
            Arc::make_mut(inherited.ext.get_or_insert_with(Default::default))
                .set_extra(PropId::WritingMode, Some(mode.to_owned()));
            let bs = &mut port.box_style;
            bs.width = LengthOrAuto::px(80.0);
            bs.height = LengthOrAuto::px(80.0);
            bs.overflow_x = Overflow::Hidden;
            bs.overflow_y = Overflow::Hidden;
            if rtl && mode == "horizontal-tb" {
                // Both physical axes must allow negative scrolling to reach the padded start corner.
                bs.display = Display::Flex;
                bs.flex_direction = makepad_web_css::FlexDirection::ColumnReverse;
            }
            bs.padding.left = LengthPercentage::Px(12.0);
            bs.padding.top = LengthPercentage::Px(20.0);
            let mut child = root.clone();
            let bs = &mut child.box_style;
            bs.position = Position::Sticky;
            bs.width = LengthOrAuto::px(10.0);
            bs.height = LengthOrAuto::px(10.0);
            if rtl {
                bs.width = LengthOrAuto::px(80.);
                bs.height = LengthOrAuto::px(80.);
                bs.pos_mut().inset.right = LengthOrAuto::px(0.0);
                bs.pos_mut().inset.bottom = LengthOrAuto::px(0.0);
            } else {
                bs.pos_mut().inset.top = LengthOrAuto::px(10.0);
            }
            let child = LayoutInputNode::element(2, "div", child, vec![]);
            let port = LayoutInputNode::element(1, "div", port, vec![child]);
            let mut tree = compute_layout(&LayoutInputNode::element(0, "div", root, vec![port]),
                Size::new(300.0, 300.0), &mut FixedTextMeasurer);
            let port = tree.index_of(LayoutNodeId(1)).unwrap();
            let child = tree.index_of(LayoutNodeId(2)).unwrap();
            let node = &mut tree.nodes[port];
            let content = node.content_box;
            node.overflow_rect = Rect::new(content.x - 100.0, content.y - 120.0, 400.0, 420.0);
            let request = if rtl { Point::new(-300.0, -300.0) } else { Point::new(0.0, 50.0) };
            tree.set_scroll_offset(LayoutNodeId(1), request).unwrap();
            let pos = tree.nodes[child].border_box;
            let off = tree.sticky_offset(child);
            if rtl {
                assert_eq!((pos.x + off.x, pos.y + off.y), (content.x - 88.0, content.y - 100.0), "{mode}");
            } else {
                assert_eq!(pos.y + off.y, content.y + 60.0);
            }
        }
    }
}
