#![forbid(unsafe_code)]
//! What a compositor needs to scroll a windowed display list by itself, without the page's
//! thread: which items follow the root scroll ([`ScrollShiftPlan`]), a pure patch of a list
//! to another root scroll ([`shift_display_list_root_scroll`]), and the inner scroll
//! containers whose wheel belongs to the page ([`NestedScrollRect`]).
//!
//! Cost: a shift is O(1 + N_fixed + N_sticky) and allocates nothing. Collecting the nested
//! scroll containers walks every node once plus each container's ancestors, so callers keep
//! the result until the paint tree changes.

use crate::effects::{node_paint_transform, sticky_offset, sticky_scroll_dep};
use crate::painter::effective_scroll_offset;
use crate::stacking::is_viewport_fixed;
use crate::windowed::StickyTransformSlot;
use makepad_web_css::{ComputedStyle, Display, FlexWrap, Overflow, PropId};
pub use makepad_web_layout::LayoutNodeId;
use makepad_web_layout::{PaintNode, PaintableTree, StickyClamp, StickyScrollDep};
use makepad_web_types::{DisplayItem, DisplayList, Point, Rect, ScrollId, ScrollRangeAndOffset, WheelAxis};

pub use makepad_web_types::display_list::{CompositorLayerProp as LayerProperty, ScrollLayer};
pub type LayerSlot = makepad_web_types::display_list::CompositorLayerSlot<LayoutNodeId>;

/// Containment takes effect at a scroll boundary, even when both ends coincide.
pub(crate) fn needs_scroll_state(n: &PaintNode, offset: Point) -> bool {
    if !n.style.box_style.is_scroll_container() { return false; }
    let max = n.max_scroll();
    max.x > 0. || max.y > 0. || offset != Point::ZERO || wheel_policy(n, None).iter().any(|a| !a.chains())
}

pub(crate) fn scroll_layer(n: &PaintNode, overscan: makepad_web_types::Size) -> Option<ScrollLayer> {
    let bs = &n.style.box_style;
    let wheel = wheel_policy(n, None);
    if !wheel.iter().any(|a| a.scrolls() || !a.chains()) { return None; }
    let offset = effective_scroll_offset(n);
    let (min, max) = wheel_bounds(n, offset, wheel);
    // An author-styled thumb is part of the list and must be repainted when it moves.
    let pad = if crate::painter_box::styled_scrollbar(n) || bs.has_perspective() { makepad_web_types::Size::ZERO } else { overscan };
    Some(ScrollLayer { min, max,
        covered_min: Point::new(min.x.max(offset.x - pad.width), min.y.max(offset.y - pad.height)),
        covered_max: Point::new(max.x.min(offset.x + pad.width), max.y.min(offset.y + pad.height)),
        chain: wheel.map(WheelAxis::chains),
    })
}

/// How a scrollport responds to a wheel on each axis. The viewport can
/// inherit locks from the body but takes overscroll behavior from the root.
pub fn wheel_policy(n: &PaintNode, viewport_locks: Option<[bool; 2]>) -> [WheelAxis; 2] {
    let bs = &n.style.box_style;
    let axis = |i: usize, overflow, id| {
        let open = viewport_locks.map_or_else(|| user_scrolls(overflow), |locks| !locks[i]);
        let contains = (viewport_locks.is_some() || overflow != Overflow::Clip)
            && matches!(bs.ext.as_ref().and_then(|e| e.extra(id)), Some("contain" | "none"));
        WheelAxis::new(open, !contains)
    };
    [axis(0, bs.overflow_x, PropId::OverscrollBehaviorX), axis(1, bs.overflow_y, PropId::OverscrollBehaviorY)]
}

pub(crate) fn root_wheel_policy(tree: &PaintableTree) -> [WheelAxis; 2] {
    let Some(root) = tree.root() else { return [WheelAxis::Scroll; 2] };
    let b = &root.style.box_style;
    let (x, y) = tree.body_overflow.unwrap_or((b.overflow_x, b.overflow_y));
    wheel_policy(root, Some([x, y].map(|o| matches!(o, Overflow::Hidden | Overflow::Clip))))
}

fn wheel_bounds(n: &PaintNode, offset: Point, wheel: [WheelAxis; 2]) -> (Point, Point) {
    let (min, max) = scroll_bounds(&n.style, n.max_scroll());
    let range = ScrollRangeAndOffset { min, max, offset }.for_wheel(wheel);
    (range.min, range.max)
}

/// The items of a windowed list that move with the root scroll: indices into the list as the
/// page built it (`list.items[0]` is the root `PushScroll`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScrollShiftPlan {
    /// The `PushTransform` of every viewport-fixed box.
    pub fixed_indices: Vec<usize>,
    /// The `PushTransform` of every root-viewport sticky box.
    pub sticky_slots: Vec<StickyTransformSlot>,
}

/// An inner scroll container (or a scrollable iframe) a wheel over which the page has to see.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NestedScrollRect {
    /// Its border box as painted: in document coordinates, or in viewport coordinates when
    /// `is_fixed` (inside a viewport-fixed box, so it does not move with the root scroll).
    pub rect: Rect,
    pub is_fixed: bool,
    pub scroll_offset: Point,
    /// The scroll range: `min_scroll` is negative on an axis whose overflow grows to the left
    /// or up (right-to-left, `vertical-rl`, reversed flex), where `max_scroll` is then 0.
    pub min_scroll: Point,
    pub max_scroll: Point,
    /// An axis that cannot chain needs the site's decision even at its limit.
    pub contained: [bool; 2],
    /// A CSS transform or child document may turn a partial handoff.
    pub projected: bool,
    /// The clamp of the root-viewport sticky box the container sits in: `rect` leaves its
    /// offset out, which moves with the root scroll.
    pub sticky: Option<StickyClamp>,
}

impl NestedScrollRect {
    /// Where the container is in the viewport while the root is scrolled to `root_scroll`.
    pub fn viewport_rect(&self, root_scroll: Point) -> Rect {
        let shift = if self.is_fixed { Point::ZERO } else { root_scroll };
        let d = self.sticky.map_or(Point::ZERO, |clamp| clamp.offset_at(root_scroll));
        Rect::new(self.rect.x + d.x - shift.x, self.rect.y + d.y - shift.y, self.rect.width, self.rect.height)
    }

    /// Whether `viewport_pt` (viewport coordinates, the root scrolled to `root_scroll`) is over
    /// the container, wherever its own scroll is.
    pub fn hit(&self, viewport_pt: Point, root_scroll: Point) -> bool {
        let r = self.viewport_rect(root_scroll);
        viewport_pt.x >= r.x && viewport_pt.x < r.right() && viewport_pt.y >= r.y && viewport_pt.y < r.bottom()
    }

    /// Whether a wheel of `(dx, dy)` at `viewport_pt` (viewport coordinates, the root scrolled
    /// to `root_scroll`) lands on this container and can still move it.
    pub fn contains_for_wheel(&self, viewport_pt: Point, root_scroll: Point, dx: f32, dy: f32) -> bool {
        let (s, min, max) = (self.scroll_offset, self.min_scroll, self.max_scroll);
        self.hit(viewport_pt, root_scroll)
            && ((dx != 0. && self.contained[0]) || (dy != 0. && self.contained[1])
                || (dx > 0.0 && s.x < max.x) || (dx < 0.0 && s.x > min.x) || (dy > 0.0 && s.y < max.y) || (dy < 0.0 && s.y > min.y))
    }

    /// Whether a wheel of `(dx, dy)` at `viewport_pt` lands on this container along an axis
    /// it scrolls at all, wherever its own scroll is (a wheel the page has not taken in yet
    /// may have moved it). A container that scrolls one way only never takes the other.
    pub fn may_take_wheel(&self, viewport_pt: Point, root_scroll: Point, dx: f32, dy: f32) -> bool {
        let (min, max) = (self.min_scroll, self.max_scroll);
        self.hit(viewport_pt, root_scroll) && ((dx != 0.0 && (self.contained[0] || max.x > min.x))
            || (dy != 0.0 && (self.contained[1] || max.y > min.y)))
    }
}

/// The scroll range `(min, max)` of a box styled `style` whose scrollable overflow reaches
/// `extent` past its scrollport: `[-extent, 0]` on an axis whose overflow grows to the left
/// or up (CSS Overflow 3 §2.2, Flexbox §9.4), `[0, extent]` otherwise. Layout's own rule.
pub fn scroll_bounds(style: &ComputedStyle, extent: Point) -> (Point, Point) {
    let ws = style.inherited.writing_space();
    let start_at_max = |x: bool| if x == ws.inline_is_y() { ws.mode.is_block_rtl() } else { ws.mode.is_inline_reversed(ws.dir) };
    let bs = &style.box_style;
    let (neg_x, neg_y) = if matches!(bs.display, Display::Flex | Display::InlineFlex) {
        let main_x = bs.flex_direction.is_row() ^ ws.inline_is_y();
        let main = bs.flex_direction.is_reverse() ^ start_at_max(main_x);
        let cross = (bs.flex_wrap == FlexWrap::WrapReverse) ^ start_at_max(!main_x);
        if main_x { (main, cross) } else { (cross, main) }
    } else {
        (start_at_max(true), start_at_max(false))
    };
    let axis = |neg: bool, e: f32| if neg { (-e, 0.0) } else { (0.0, e) };
    let ((x0, x1), (y0, y1)) = (axis(neg_x, extent.x), axis(neg_y, extent.y));
    (Point::new(x0, y0), Point::new(x1, y1))
}

/// The root viewport's scroll range `(min, max)` (see [`scroll_bounds`]).
pub fn root_scroll_bounds(tree: &PaintableTree) -> (Point, Point) {
    let extent = Point::new((tree.content_size.width - tree.viewport.width).max(0.0),
        (tree.content_size.height - tree.viewport.height).max(0.0));
    tree.nodes.first().map_or((Point::ZERO, extent), |root| scroll_bounds(&root.style, extent))
}

/// The bounding box of `r` under the affine `m` (`x' = a x + c y + e`, `y' = b x + d y + f`).
fn map_rect(m: [f32; 6], r: Rect) -> Rect {
    let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for (x, y) in [(r.x, r.y), (r.right(), r.y), (r.x, r.bottom()), (r.right(), r.bottom())] {
        let (px, py) = (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5]);
        (x0, y0, x1, y1) = (x0.min(px), y0.min(py), x1.max(px), y1.max(py));
    }
    if x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite() { Rect::new(x0, y0, x1 - x0, y1 - y0) } else { r }
}

/// `r` moved by box `b`'s sticky offset as the painter applies it (outside the box's own
/// transform). The first root-viewport sticky box on the way goes into `live` instead, its
/// constant part applied; any other takes its offset at the tree's scroll.
fn sticky_moved(tree: &PaintableTree, b: usize, r: Rect, live: &mut Option<StickyClamp>) -> Rect {
    let d = match sticky_scroll_dep(tree, b) {
        StickyScrollDep::Constant(d) => d,
        StickyScrollDep::RootAxis { clamp, const_offset } if live.is_none() => {
            *live = Some(clamp);
            const_offset
        }
        _ => sticky_offset(tree, b),
    };
    Rect::new(r.x + d.x, r.y + d.y, r.width, r.height)
}

/// Where node `i`'s border box is painted, through its own and its ancestors' transforms,
/// sticky offsets and inner scroll offsets, up to the root (document coordinates) or a
/// viewport-fixed box (viewport coordinates, `true`). A root-viewport sticky box on the way
/// is returned as its clamp, its live offset left out of the rect (see [`NestedScrollRect`]);
/// inside a fixed box, which does not move with the root, it takes its offset now.
fn painted_rect(tree: &PaintableTree, i: usize, projected: &mut bool) -> (Rect, bool, Option<StickyClamp>) {
    let fixed = |r: Rect, live: Option<StickyClamp>| {
        let d = live.map_or(Point::ZERO, |clamp| clamp.offset_at(tree.viewport_scroll));
        (Rect::new(r.x + d.x, r.y + d.y, r.width, r.height), true, None)
    };
    let n = &tree.nodes[i];
    let turns = |n: &PaintNode| n.style.box_style.has_transform() || n.style.box_style.has_perspective();
    *projected |= turns(n);
    let mut live = None;
    let mut r = node_paint_transform(n).map_or(n.border_box, |m| map_rect(m, n.border_box));
    r = sticky_moved(tree, i, r, &mut live);
    if is_viewport_fixed(tree, i) {
        return fixed(r, live);
    }
    let mut at = n.parent;
    while let Some(a) = at {
        let an = &tree.nodes[a];
        *projected |= turns(an);
        if a != 0 && an.style.box_style.is_scroll_container() {
            let s = effective_scroll_offset(an);
            r = Rect::new(r.x - s.x, r.y - s.y, r.width, r.height);
        }
        if let Some(m) = node_paint_transform(an) {
            r = map_rect(m, r);
        }
        r = sticky_moved(tree, a, r, &mut live);
        if a != 0 && is_viewport_fixed(tree, a) {
            return fixed(r, live);
        }
        at = an.parent;
    }
    (r, false, live)
}

/// Every inner scroll container of `tree` that a wheel can scroll (by more than half a pixel,
/// along an `auto` or `scroll` axis), and every iframe whose document can scroll or holds
/// scroll containers of its own. An iframe holding scroll containers takes every wheel over
/// it, also where its own viewport is at an end: its inner scrollers decide, which this list
/// does not follow into the iframe.
pub fn collect_nested_scroll_rects(tree: &PaintableTree) -> Vec<NestedScrollRect> {
    let mut out = Vec::new();
    for (i, n) in tree.nodes.iter().enumerate().skip(1) {
        let frame = n.id.and_then(|id| tree.subframes.get(&id)).and_then(|sub| frame_wheel_range(sub));
        if !wheel_scrolls(n) && frame.is_none() {
            continue;
        }
        let mut projected = frame.is_some();
        let (rect, is_fixed, sticky) = painted_rect(tree, i, &mut projected);
        let (range, contained) = frame.unwrap_or_else(|| {
            let offset = effective_scroll_offset(n);
            let wheel = wheel_policy(n, None);
            let (min, max) = wheel_bounds(n, offset, wheel);
            (ScrollRangeAndOffset { min, max, offset }, wheel.map(|a| !a.chains()))
        });
        out.push(NestedScrollRect { rect, is_fixed, scroll_offset: range.offset, min_scroll: range.min,
            max_scroll: range.max, contained, projected, sticky });
    }
    out
}

/// Whether a wheel can move this box or stop at its boundary.
pub(crate) fn wheel_scrolls(n: &PaintNode) -> bool {
    if !n.style.box_style.is_scroll_container() { return false; }
    let max = n.max_scroll();
    let [x, y] = wheel_policy(n, None);
    !x.chains() || !y.chains() || (x.scrolls() && max.x > 0.) || (y.scrolls() && max.y > 0.)
}

/// The child must resolve both axes itself whenever it has nested scrollports.
pub(crate) fn frame_wheel_range(sub: &PaintableTree) -> Option<(ScrollRangeAndOffset, [bool; 2])> {
    let wheel = root_wheel_policy(sub);
    let contained = if collect_nested_scroll_rects(sub).is_empty() { wheel.map(|a| !a.chains()) } else { [true; 2] };
    let (min, max) = root_scroll_bounds(sub);
    let r = ScrollRangeAndOffset { min, max, offset: sub.viewport_scroll }.for_wheel(wheel);
    (r.max != r.min || contained != [false; 2]).then_some((r, contained))
}

/// Whether a wheel may scroll an axis with this `overflow` (CSS Overflow 3 §3.1: `hidden`
/// offers no scrolling user interface).
fn user_scrolls(o: Overflow) -> bool {
    matches!(o, Overflow::Auto | Overflow::Scroll)
}

/// Moves the root scroll of `items` to `new_scroll` (CSS px), with its fixed and sticky
/// transforms: `index_offset` is added to every planned index, and the root `PushScroll`
/// offset is scaled by `zoom` (a zoomed copy wraps the page's items in one scale transform,
/// leaving them in CSS px). Checks every planned item first (in range, a plain translation),
/// so a list of another shape is left untouched and `false` returned.
pub(crate) fn shift_items(
    items: &mut [DisplayItem],
    fixed: &[usize],
    sticky: &[StickyTransformSlot],
    index_offset: usize,
    new_scroll: Point,
    zoom: f32,
) -> bool {
    // Every planned item is the plain translation the painter emitted (a CSS transform at a
    // planned index means the plan belongs to another list).
    let at = |i: usize| i.checked_add(index_offset);
    let translation_at = |i: usize, linear: &[f32]| at(i).and_then(|i| items.get(i))
        .is_some_and(|item| matches!(item, DisplayItem::PushTransform(m) if m[..4] == *linear));
    if !matches!(items.first(), Some(DisplayItem::PushScroll { id: ScrollId(0), .. }))
        || !fixed.iter().all(|&i| translation_at(i, &[1.0, 0.0, 0.0, 1.0]))
        || !sticky.iter().all(|slot| translation_at(slot.item_index, &slot.base_transform[..4]))
    {
        return false;
    }
    if let Some(DisplayItem::PushScroll { offset, .. }) = items.first_mut() {
        *offset = Point::new(new_scroll.x * zoom, new_scroll.y * zoom);
    }
    for &i in fixed {
        if let Some(DisplayItem::PushTransform(m)) = at(i).and_then(|i| items.get_mut(i)) {
            m[4] = new_scroll.x;
            m[5] = new_scroll.y;
        }
    }
    for slot in sticky {
        let d = slot.compute_offset(new_scroll);
        if let Some(DisplayItem::PushTransform(m)) = at(slot.item_index).and_then(|i| items.get_mut(i)) {
            m[4] = slot.base_transform[4] + d.x;
            m[5] = slot.base_transform[5] + d.y;
        }
    }
    true
}

/// [`shift_items`] on a whole list by its [`ScrollShiftPlan`]: what a compositor does to the
/// list it shows when it scrolls without the page. At 100% zoom `index_offset` is 0 and
/// `zoom` 1.0; a list zoomed by the browser (one scale transform at index 1) takes 1 and `z`.
pub fn shift_display_list_root_scroll(
    list: &mut DisplayList,
    plan: &ScrollShiftPlan,
    index_offset: usize,
    new_scroll_css: Point,
    zoom: f32,
) -> bool {
    shift_items(&mut list.items, &plan.fixed_indices, &plan.sticky_slots, index_offset, new_scroll_css, zoom)
}
