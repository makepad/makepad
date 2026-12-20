#![forbid(unsafe_code)]
//! What a laid-out tree says about scrolling: the state of scroll-state
//! containers (CSS Conditional 5 §6) and where a snap container comes to rest
//! (CSS Scroll Snap 1 §6).

use crate::paintable::{scroll_overflow_neg, PaintNode, PaintableTree};
use crate::LayoutNodeId;
use makepad_web_css::{
    ComputedStyle, LengthOrAuto, Overflow, Position, PropId, ScrollState, WritingSpace, AXIS_X, AXIS_Y,
    EDGE_BOTTOM, EDGE_LEFT, EDGE_RIGHT, EDGE_TOP,
};
use makepad_web_types::{Point, Rect};

/// A scroll port: a scroll container, or `None` for the viewport.
type Port = Option<LayoutNodeId>;

/// The boxes of a tree whose state follows scrolling, found once per layout.
#[derive(Clone, Debug, Default)]
pub struct ScrollWatch {
    /// The scroll-state containers.
    pub containers: Vec<LayoutNodeId>,
    /// The snap targets, each with a snap container it aligns in and the axes
    /// (`AXIS_X`, `AXIS_Y`) that container scrolls it on.
    pub targets: Vec<(LayoutNodeId, Port, u8)>,
}

impl ScrollWatch {
    pub fn is_empty(&self) -> bool {
        self.containers.is_empty() && self.targets.is_empty()
    }

    /// The ports with a snap target, each once.
    pub fn ports(&self) -> Vec<Port> {
        let mut ports: Vec<Port> = self.targets.iter().map(|t| t.1).collect();
        ports.sort_unstable();
        ports.dedup();
        ports
    }
}

fn extra(style: &ComputedStyle, id: PropId) -> Option<&str> {
    style.box_style.ext.as_ref()?.extra(id)
}

fn is_scroll_port(style: &ComputedStyle) -> bool {
    let scrolls = |o| matches!(o, Overflow::Hidden | Overflow::Scroll | Overflow::Auto);
    scrolls(style.box_style.overflow_x) || scrolls(style.box_style.overflow_y)
}

/// A port's snapport origin and size, its writing space, and its farthest offsets.
struct PortBox {
    rect: Rect,
    space: WritingSpace,
    min: Point,
    max: Point,
    offset: Point,
}

/// One snap area in the offsets of its snap container, per axis x and y.
struct SnapArea {
    /// The offset that aligns it, `None` on an axis it does not snap on.
    position: [Option<f32>; 2],
    /// The offsets between which some of it is in the snapport.
    seen: [(f32, f32); 2],
    /// Where it covers the snapport, when it is the larger of the two.
    covering: [Option<(f32, f32)>; 2],
}

impl SnapArea {
    fn visible(&self, axis: usize, at: f32) -> bool {
        self.seen[axis].0 < at + SAME_OFFSET && self.seen[axis].1 > at - SAME_OFFSET
    }

    /// The offset on `axis` this area offers a scroll that ended `at`: any that
    /// keeps a large area over the snapport, else where it aligns (§5.2).
    fn offer(&self, axis: usize, at: f32) -> Option<f32> {
        let position = self.position[axis]?;
        match self.covering[axis] {
            Some((lo, hi)) if lo <= at && at <= hi => Some(at),
            _ => Some(position),
        }
    }
}

/// Offsets this close are the same position.
const SAME_OFFSET: f32 = 0.5;

impl PaintableTree {
    /// CSS Scroll Snap 2: the first initial target in tree order aligns in
    /// its nearest scroll container, even without mandatory snapping.
    pub(crate) fn apply_initial_scroll_targets(&mut self, targets: &[LayoutNodeId]) {
        let mut positioned = makepad_web_css::FastSet::default();
        for &id in targets {
            let Some(target) = self.find(id) else { continue };
            let port = std::iter::successors(target.parent, |&i| self.nodes[i].parent)
                .filter(|&i| i != 0 && is_scroll_port(&self.nodes[i].style))
                .find_map(|i| self.nodes[i].id);
            if !positioned.insert(port) { continue }
            let Some(area) = self.aligned_area(target, port, AXIS_X | AXIS_Y, "both", true) else { continue };
            let [x, y] = area.position;
            let offset = Point::new(x.unwrap_or_default(), y.unwrap_or_default());
            if let Some(port) = port {
                self.set_scroll_offset(port, offset);
            } else {
                self.set_viewport_scroll(offset);
            }
        }
    }

    pub fn scroll_watch(&self) -> ScrollWatch {
        let mut watch = ScrollWatch::default();
        for n in &self.nodes {
            let Some(id) = n.id else { continue };
            if n.style.box_style.fx.scroll_state_container {
                watch.containers.push(id);
            }
            if extra(&n.style, PropId::ScrollSnapAlign).is_some_and(|v| v != "none") {
                let ports = [self.port_of(n, true), self.port_of(n, false)];
                for (axis, mask) in [(0, AXIS_X), (1, AXIS_Y)] {
                    let port = ports[axis];
                    if self.snap_style(port).is_none() { continue }
                    match watch.targets.iter_mut().rev().take(1).find(|t| t.0 == id && t.1 == port) {
                        Some(target) => target.2 |= mask,
                        None => watch.targets.push((id, port, mask)),
                    }
                }
            }
        }
        watch
    }

    /// The scroll container that scrolls `n` along x (`horizontal`) or y: a
    /// box that clips that axis leaves it to the one outside.
    fn port_of(&self, n: &PaintNode, horizontal: bool) -> Port {
        std::iter::successors(n.parent, |&p| self.nodes[p].parent)
            .filter(|&p| p != 0)
            .find(|&p| {
                let node = &self.nodes[p];
                let bs = &node.style.box_style;
                node.id.is_some() && is_scroll_port(&node.style)
                    && (if horizontal { bs.overflow_x } else { bs.overflow_y }) != Overflow::Clip
            })
            .and_then(|p| self.nodes[p].id)
    }

    /// The box around the fragments of `n`, each transformed on its own.
    /// Cost: one pass over the target's fragments.
    fn snap_area_box(&self, n: &PaintNode, port: Port) -> Rect {
        let first = self.snap_box(n, port);
        let Some(id) = n.id.filter(|_| n.fragment_count > 1) else { return first };
        self.fragments_of(id).iter().fold(first, |all, &index| {
            let b = self.snap_box(&self.nodes[index], port);
            let (x, y) = (all.x.min(b.x), all.y.min(b.y));
            Rect::new(x, y, all.right().max(b.right()) - x, all.bottom().max(b.bottom()) - y)
        })
    }

    /// The border box of `n` as the transforms up to `port` leave it (§5.1).
    fn snap_box(&self, n: &PaintNode, port: Port) -> Rect {
        let mut rect = n.border_box;
        let mut at = Some(n);
        while let Some(node) = at.filter(|node| port.is_none() || node.id != port) {
            let own = node.border_box;
            if let Some(t) = node.style.box_style.transform_matrix(Rect::new(0.0, 0.0, own.width, own.height)) {
                let to = [1.0, 0.0, 0.0, 1.0, own.x, own.y];
                let back = [1.0, 0.0, 0.0, 1.0, -own.x, -own.y];
                rect = crate::anchor_pos::bounds(crate::anchor_pos::compose(crate::anchor_pos::compose(to, t), back), rect);
            }
            at = node.parent.map(|p| &self.nodes[p]);
        }
        rect
    }

    /// `scroll-snap-type` of a port, `None` when it does not snap.
    fn snap_style(&self, port: Port) -> Option<&str> {
        let style = match port {
            Some(id) => &self.find(id)?.style,
            None => &self.nodes.first()?.style,
        };
        extra(style, PropId::ScrollSnapType).filter(|v| *v != "none")
    }

    fn port_box(&self, port: Port) -> Option<PortBox> {
        let (rect, style, max, offset) = match port {
            Some(id) => {
                let n = self.find(id)?;
                (n.padding_box, &n.style, n.max_scroll(), n.scroll_offset)
            }
            None => {
                let max = Point::new((self.content_size.width - self.viewport.width).max(0.0),
                    (self.content_size.height - self.viewport.height).max(0.0));
                (Rect::new(0.0, 0.0, self.viewport.width, self.viewport.height), &self.nodes.first()?.style, max,
                    self.viewport_scroll)
            }
        };
        let (neg_x, neg_y) = scroll_overflow_neg(style);
        let range = |neg: bool, max: f32| if neg { (-max, 0.0) } else { (0.0, max) };
        let ((min_x, max_x), (min_y, max_y)) = (range(neg_x, max.x), range(neg_y, max.y));
        let space = WritingSpace::new(style.inherited.writing_mode(), style.inherited.direction);
        Some(PortBox { rect, space, min: Point::new(min_x, min_y), max: Point::new(max_x, max_y), offset })
    }

    /// `target` as a snap area of `port`, on the axes `mask` of those the
    /// pair snaps.
    fn snap_area(&self, target: &PaintNode, port: Port, mask: u8) -> Option<SnapArea> {
        let axis = self.snap_style(port)?.split_whitespace().next()?;
        self.aligned_area(target, port, mask, axis, false)
    }

    fn aligned_area(&self, target: &PaintNode, port: Port, mask: u8, axis: &str, initial: bool) -> Option<SnapArea> {
        let p = self.port_box(port)?;
        let vertical = p.space.inline_is_y();
        let (snaps_x, snaps_y) = match axis {
            "x" => (true, false),
            "y" => (false, true),
            "block" => (vertical, !vertical),
            "inline" => (!vertical, vertical),
            _ => (true, true),
        };
        let mut align = extra(&target.style, PropId::ScrollSnapAlign).unwrap_or("none").split_whitespace();
        let block = align.next()?;
        let inline = align.next().unwrap_or(block);
        let [block, inline] = [block, inline].map(|a| if initial && a == "none" { "start" } else { a });
        let (align_x, align_y) = if vertical { (block, inline) } else { (inline, block) };
        // `pair` takes only areas that align on both axes.
        if axis == "pair" && (block == "none" || inline == "none") {
            return None;
        }
        let [block_start, _, _, inline_start] = p.space.logical_to_physical_edges();
        let starts = [block_start, inline_start];
        let px = |style: &ComputedStyle, id, basis: f32| -> f32 {
            let value = extra(style, id).unwrap_or("0px").trim();
            if let Some(v) = value.strip_suffix('%') {
                return v.parse::<f32>().map_or(0.0, |v| v * basis / 100.0);
            }
            value.strip_suffix("px").and_then(|v| v.parse().ok()).unwrap_or(0.0)
        };
        let port_style = match port {
            Some(id) => &self.find(id)?.style,
            None => &self.nodes.first()?.style,
        };
        let margin = |id| px(&target.style, id, 0.0);
        let b = self.snap_area_box(target, port);
        let along = |align: &str, horizontal: bool| {
            // The side `start` names on this axis; `true` when it is the far one.
            let flipped = starts.contains(&if horizontal { 1 } else { 2 });
            let (lo, hi, port_lo, port_hi) = if horizontal {
                (b.x - margin(PropId::ScrollMarginLeft), b.right() + margin(PropId::ScrollMarginRight),
                    p.rect.x + px(port_style, PropId::ScrollPaddingLeft, p.rect.width),
                    p.rect.right() - px(port_style, PropId::ScrollPaddingRight, p.rect.width))
            } else {
                (b.y - margin(PropId::ScrollMarginTop), b.bottom() + margin(PropId::ScrollMarginBottom),
                    p.rect.y + px(port_style, PropId::ScrollPaddingTop, p.rect.height),
                    p.rect.bottom() - px(port_style, PropId::ScrollPaddingBottom, p.rect.height))
            };
            let offset = match (align, flipped) {
                ("center", _) => (lo + hi - port_lo - port_hi) / 2.0,
                ("start", false) | ("end", true) => lo - port_lo,
                _ => hi - port_hi,
            };
            let (min, max) = if horizontal { (p.min.x, p.max.x) } else { (p.min.y, p.max.y) };
            let position = (align != "none").then(|| offset.clamp(min, max));
            let covering = (hi - lo > port_hi - port_lo + SAME_OFFSET)
                .then(|| ((lo - port_lo).clamp(min, max), (hi - port_hi).clamp(min, max)));
            (position, (lo - port_hi, hi - port_lo), covering)
        };
        let (x, y) = (along(align_x, true), along(align_y, false));
        Some(SnapArea {
            position: [x.0.filter(|_| snaps_x && mask & AXIS_X != 0), y.0.filter(|_| snaps_y && mask & AXIS_Y != 0)],
            seen: [x.1, y.1],
            covering: [x.2, y.2],
        })
    }

    /// Where `port` comes to rest from its current offset; `last` is where it
    /// rested before, so a scroll too short to reach the next position in its
    /// direction still gets there instead of falling back. Only areas in the
    /// snapport count, so the nearer axis is settled first and the other one
    /// chooses among what is then visible.
    pub fn snap_offset(&self, watch: &ScrollWatch, port: Port, last: Option<Point>) -> Option<Point> {
        let p = self.port_box(port)?;
        let mandatory = self.snap_style(port)?.split_whitespace().nth(1) == Some("mandatory");
        let areas: Vec<SnapArea> = watch.targets.iter()
            .filter(|t| t.1 == port)
            .filter_map(|t| self.snap_area(self.find(t.0)?, port, t.2))
            .collect();
        let mut at = [p.offset.x, p.offset.y];
        let size = [p.rect.width, p.rect.height];
        let last = [last.map(|l| l.x), last.map(|l| l.y)];
        // The position nearest `at` on `axis`, among areas visible across it at `other`.
        let nearest = |axis: usize, at: f32, other: Option<f32>| -> Option<f32> {
            let candidates = || areas.iter()
                .filter(|a| other.is_none_or(|o| a.visible(1 - axis, o)))
                .filter_map(|a| a.offer(axis, at));
            let closest = |of: &mut dyn Iterator<Item = f32>| of.min_by(|a, b| (a - at).abs().total_cmp(&(b - at).abs()));
            let mut best = closest(&mut candidates())?;
            if let Some(last) = last[axis].filter(|&l| (at - l).abs() > SAME_OFFSET && (best - l).abs() <= SAME_OFFSET) {
                let ahead = |v: f32| if at > last { v > last + SAME_OFFSET } else { v < last - SAME_OFFSET };
                best = closest(&mut candidates().filter(|&c| ahead(c))).unwrap_or(best);
            }
            // `proximity` leaves a scroll that ends far from every position alone.
            (mandatory || (best - at).abs() <= size[axis] * 0.3).then_some(best)
        };
        let snaps = |axis: usize| areas.iter().any(|a| a.position[axis].is_some());
        let (x, y) = (nearest(0, at[0], None), nearest(1, at[1], None));
        let first = match (x, y) {
            (Some(x), Some(y)) if (y - at[1]).abs() < (x - at[0]).abs() => 1,
            (None, _) => 1,
            _ => 0,
        };
        let second = 1 - first;
        // An axis that does not snap stays put and hides what is off to its side.
        let across = (!snaps(second)).then_some(at[second]);
        if let Some(best) = nearest(first, at[first], across) {
            at[first] = best;
        }
        if let Some(best) = nearest(second, at[second], Some(at[first])) {
            at[second] = best;
        }
        Some(Point::new(at[0], at[1]))
    }

    /// The `stuck`, `scrollable` and `snapped` state of the box `id`; `scrolled`
    /// is history and is the caller's.
    pub fn scroll_state(&self, watch: &ScrollWatch, id: LayoutNodeId) -> ScrollState {
        let mut state = ScrollState::default();
        let Some(index) = self.index_of(id) else { return state };
        let n = &self.nodes[index];
        let b = &n.style.box_style;
        if b.position == Position::Sticky {
            let offset = crate::sticky::sticky_offset(self, index);
            let set = |v: &LengthOrAuto| !v.is_auto();
            let held = [
                (offset.y > 0.01 && set(&b.pos.inset.top), EDGE_TOP),
                (offset.x < -0.01 && set(&b.pos.inset.right), EDGE_RIGHT),
                (offset.y < -0.01 && set(&b.pos.inset.bottom), EDGE_BOTTOM),
                (offset.x > 0.01 && set(&b.pos.inset.left), EDGE_LEFT),
            ];
            state.stuck = held.iter().filter(|h| h.0).fold(0, |all, h| all | h.1);
        }
        // The root element's scroll container is the viewport.
        let port = if index == 0 { None } else { Some(id) };
        if index == 0 || is_scroll_port(&n.style) {
            if let Some(p) = self.port_box(port) {
                let user = |o| if index == 0 {
                    !matches!(o, Overflow::Hidden | Overflow::Clip)
                } else {
                    matches!(o, Overflow::Scroll | Overflow::Auto)
                };
                let (x, y) = (user(b.overflow_x), user(b.overflow_y));
                let open = [
                    (y && p.offset.y > p.min.y + 0.5, EDGE_TOP),
                    (x && p.offset.x < p.max.x - 0.5, EDGE_RIGHT),
                    (y && p.offset.y < p.max.y - 0.5, EDGE_BOTTOM),
                    (x && p.offset.x > p.min.x + 0.5, EDGE_LEFT),
                ];
                state.scrollable = open.iter().filter(|o| o.0).fold(0, |all, o| all | o.1);
            }
        }
        for &(_, port, mask) in watch.targets.iter().filter(|t| t.0 == id) {
            if let (Some(area), Some(p)) = (self.snap_area(n, port, mask), self.port_box(port)) {
                let on = |axis: Option<f32>, at: f32| axis.is_some_and(|a| (a - at).abs() <= 1.0);
                state.snapped |= if on(area.position[0], p.offset.x) { AXIS_X } else { 0 }
                    | if on(area.position[1], p.offset.y) { AXIS_Y } else { 0 };
            }
        }
        state
    }
}
