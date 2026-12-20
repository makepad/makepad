#![forbid(unsafe_code)]
//! CSS Scroll Snap: where a scroll comes to rest (§5), the elements a snap container is
//! snapped to and follows through later layouts (§6), `scroll-initial-target`, and what the
//! snap events report.
//!
//! Cost: one pass over the laid-out boxes per layout; after that nothing on a page without
//! snap areas, else a few passes over the areas of each snap container that scrolled or was
//! laid out again.

use crate::cssom_runtime::scroll_insets;
use crate::js_host::WebHost;
use crate::shadow_js::flat_tree_parent;
use crate::scroll::{offset, scroll_range, ScrollMove, ScrollPort};
use crate::tree_build::{carousel::column_boxes_of, dom_node, PSEUDO_ID_BASE};
use makepad_web_css::{ComputedStyle, Overflow, PropId, PseudoElement, WritingSpace, AXIS_X, AXIS_Y};
use makepad_web_dom::NodeId;
use makepad_web_layout::{LayoutNodeId, PaintableTree, ScrollWatch};
use makepad_web_types::{Point, Rect, Size};
use std::collections::HashMap;

/// Offsets this close are the same position.
const SAME: f32 = 0.5;
/// How far from a position, as part of the snapport, a `proximity` container still snaps.
const PROXIMITY: f32 = 1.0 / 3.0;
/// What an arrow key scrolls, in CSS px; a wheel tick this long is meant to get somewhere.
pub(crate) const LINE_STEP: f32 = 40.0;

/// What a scroll was meant to do, which decides the positions open to it (§5.3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Intent {
    /// Go to a place, as `scrollTo()` and the end of a drag do.
    End,
    /// Go some distance in a direction, as `scrollBy()` does.
    By,
    /// Go to what is next in a direction, as an arrow key does.
    Line,
    /// Go as far as a page reaches, but past nothing that was not in view yet.
    Page,
    /// A wheel tick: to where it ends, except that a line or more never falls back.
    Tick,
}

fn extra(style: &ComputedStyle, id: PropId) -> Option<&str> {
    style.box_style.ext.as_ref()?.extra(id)
}

fn port_style(tree: &PaintableTree, port: ScrollPort) -> Option<&ComputedStyle> {
    match port { Some(id) => tree.find(id), None => tree.nodes.first() }.map(|n| &*n.style)
}

/// What aligns in a snap container: a box, or the column of a multicol container with that
/// number, from 1 on.
type AreaId = (LayoutNodeId, u32);

/// The `::column` boxes of the multicol container `id` as snap areas, and the scroll containers
/// that take their positions on x and y.
struct Columns {
    id: LayoutNodeId,
    style: ComputedStyle,
    ports: [ScrollPort; 2],
}

/// An [`AreaId`] in the offsets of its snap container, per axis x and y.
struct Area {
    id: AreaId,
    /// Its place in the flat tree.
    order: u32,
    /// The offset that aligns it, `None` on an axis it does not snap on.
    position: [Option<f32>; 2],
    /// The offsets between which some of it is in the snapport.
    seen: [(f32, f32); 2],
    /// The offsets between which it covers the snapport, when it is the larger of the two.
    covering: [Option<(f32, f32)>; 2],
    /// `scroll-snap-stop: always`.
    stop: bool,
}

impl Area {
    /// Whether some of it shows at offset `at`; one without a size only has to touch the snapport.
    fn visible(&self, axis: usize, at: f32, size: f32) -> bool {
        let (from, to) = self.seen[axis];
        if to - from <= size + 0.01 { from <= at + SAME && to >= at - SAME } else { from < at - 0.01 && to > at + 0.01 }
    }
}

/// A snap container read off a laid-out tree.
struct Container {
    areas: Vec<Area>,
    size: [f32; 2],
    /// The axes `scroll-snap-type` snaps.
    snaps: [bool; 2],
    mandatory: bool,
    /// `pair`: one area decides both axes.
    pair: bool,
    /// The block axis, 0 for x.
    block: usize,
}

/// What a snap container chose on one axis.
#[derive(Debug)]
struct Pick {
    area: AreaId,
    /// Every area that was aligned with it.
    aligned: Vec<AreaId>,
    /// Aligned at its own position, not anywhere it covers the snapport.
    exact: bool,
}

/// The block and inline snap targets: each an area and the element events report for it.
type Targets = [Option<(AreaId, NodeId)>; 2];

/// A snap container, or a scroll container with a `scroll-initial-target`.
#[derive(Default)]
struct Track {
    /// Where it was left; any other offset is a scroll that nothing snapped yet.
    at: Point,
    /// The offset `targets` were found for.
    noted: Point,
    picks: [Option<Pick>; 2],
    /// The user or a script has scrolled it, which ends its `scroll-initial-target`.
    scrolled: bool,
    /// `scroll-snap-type` and the `scroll-snap-align` of both picks, as last laid out.
    styles: [String; 3],
    /// What it is snapped to, or would be if a gesture ended here.
    targets: Targets,
    /// Those `scrollsnapchanging` and `scrollsnapchange` last told of.
    changing: Targets,
    changed: Targets,
}

/// The snap containers of a document and what each is snapped to.
#[derive(Default)]
pub(crate) struct Snapping {
    pub(crate) watch: ScrollWatch,
    columns: Vec<Columns>,
    /// The device pixels of a CSS px, which offsets fall on.
    dpi: f32,
    /// The first `scroll-initial-target` of each scroll container that has one.
    initial: Vec<(ScrollPort, LayoutNodeId)>,
    tracks: HashMap<ScrollPort, Track>,
}

/// The scroll container that takes the snap positions on an axis of what is right inside the
/// box `around`: the nearest that scrolls that way (§5.1). As in browsers, a box with a
/// `scroll-snap-type` that does not scroll leaves them to the one around it.
fn port_of(tree: &PaintableTree, around: Option<usize>, body: Option<LayoutNodeId>, horizontal: bool) -> ScrollPort {
    std::iter::successors(around, |&p| tree.nodes[p].parent).filter(|&p| p != 0).map(|p| &tree.nodes[p]).find(|node| {
        let b = &node.style.box_style;
        node.id.is_some() && b.is_scroll_container() && (body.is_none() || node.id != body)
            && (if horizontal { b.overflow_x } else { b.overflow_y }) != Overflow::Clip
    }).and_then(|node| node.id)
}

/// `v` on the nearest device pixel.
fn on_pixel(v: f32, dpi: f32) -> f32 {
    (v * dpi).round() / dpi
}

/// The bounds of `b`, a part of the box at `index` or a child of it, as the transforms inside
/// `port` leave them. O(depth).
pub(crate) fn placed(tree: &PaintableTree, index: usize, b: Rect, port: ScrollPort) -> Rect {
    let mut corners = [(b.x, b.y), (b.right(), b.y), (b.x, b.bottom()), (b.right(), b.bottom())].map(|(x, y)| Point::new(x, y));
    let mut mapped = false;
    let mut at = Some(index);
    while let Some(i) = at.filter(|&i| port.is_none() || tree.nodes[i].id != port) {
        if let Some(m) = tree.node_transform(i) {
            mapped = true;
            corners = corners.map(|p| makepad_web_css::map_point(m, p));
        }
        at = tree.nodes[i].parent;
    }
    if !mapped { return b; }
    let (mut lo, mut hi) = (corners[0], corners[0]);
    for p in &corners[1..] {
        lo = Point::new(lo.x.min(p.x), lo.y.min(p.y));
        hi = Point::new(hi.x.max(p.x), hi.y.max(p.y));
    }
    Rect::new(lo.x, lo.y, hi.x - lo.x, hi.y - lo.y)
}

/// The border box of the box at `index`, all its fragments, as the transforms inside `port`
/// leave it (§5.1). Cost: one pass over the tree for a fragmented box.
fn border_bounds(tree: &PaintableTree, index: usize, port: ScrollPort) -> Rect {
    let one = |index: usize| placed(tree, index, tree.nodes[index].border_box, port);
    let n = &tree.nodes[index];
    let first = one(index);
    if n.fragment_count <= 1 { return first; }
    tree.nodes.iter().enumerate().filter(|(i, f)| *i != index && f.id == n.id).fold(first, |all, (i, _)| {
        let b = one(i);
        let (x, y) = (all.x.min(b.x), all.y.min(b.y));
        Rect::new(x, y, all.right().max(b.right()) - x, all.bottom().max(b.bottom()) - y)
    })
}

/// `id` as an area of `port`; `all` aligns it on the axes `scroll-snap-align` leaves out too,
/// as `start`.
fn measure(tree: &PaintableTree, snapping: &Snapping, id: AreaId, port: ScrollPort, all: bool) -> Option<Area> {
    let (index, dpi) = (tree.index_of(id.0)?, snapping.dpi);
    let n = &tree.nodes[index];
    let own = snapping.style_of(tree, id)?;
    let (around, b) = match id.1.checked_sub(1) {
        Some(column) => (Some(index), placed(tree, index, *column_boxes_of(tree, n).get(column as usize)?, port)),
        None => (n.parent, border_bounds(tree, index, port)),
    };
    let style = port_style(tree, port)?;
    let rect = match port {
        Some(id) => tree.find(id)?.padding_box,
        None => Rect::new(0.0, 0.0, tree.viewport.width, tree.viewport.height),
    };
    let (min, max) = scroll_range(tree, port)?;
    // The scroll container around it gives the alignment its axes, whichever axis that scrolls.
    let space = std::iter::successors(around, |&p| tree.nodes[p].parent)
        .find(|&p| p == 0 || tree.nodes[p].style.box_style.is_scroll_container())
        .map_or(WritingSpace::of(&style.inherited), |p| WritingSpace::of(&tree.nodes[p].style.inherited));
    let mut words = extra(own, PropId::ScrollSnapAlign).unwrap_or("none").split_whitespace();
    let block = words.next()?;
    let inline = words.next().unwrap_or(block);
    let [block_start, _, _, inline_start] = space.logical_to_physical_edges();
    let [m_top, m_right, m_bottom, m_left] = scroll_insets(own, Size::ZERO,
        [PropId::ScrollMarginTop, PropId::ScrollMarginRight, PropId::ScrollMarginBottom, PropId::ScrollMarginLeft]);
    let [p_top, p_right, p_bottom, p_left] = scroll_insets(style, Size::new(rect.width, rect.height),
        [PropId::ScrollPaddingTop, PropId::ScrollPaddingRight, PropId::ScrollPaddingBottom, PropId::ScrollPaddingLeft]);
    let axis = |align: &str, far: usize, (lo, hi): (f32, f32), (port_lo, port_hi): (f32, f32), (min, max): (f32, f32)| {
        // The side `start` names on this axis; `true` when it is the right or bottom one.
        let flipped = block_start == far || inline_start == far;
        let offset = match (align, flipped) {
            ("center", _) => (lo + hi - port_lo - port_hi) / 2.0,
            ("end", false) | ("start" | "none", true) => hi - port_hi,
            _ => lo - port_lo,
        };
        let place = |v: f32| on_pixel(v, dpi).clamp(min, max);
        let covering = (hi - lo > port_hi - port_lo + SAME).then(|| (place(lo - port_lo), place(hi - port_hi)));
        ((all || align != "none").then(|| place(offset)), (lo - port_hi, hi - port_lo), covering)
    };
    let (align_x, align_y) = if space.inline_is_y() { (block, inline) } else { (inline, block) };
    let x = axis(align_x, 1, (b.x - m_left, b.right() + m_right), (rect.x + p_left, rect.right() - p_right), (min.x, max.x));
    let y = axis(align_y, 2, (b.y - m_top, b.bottom() + m_bottom), (rect.y + p_top, rect.bottom() - p_bottom), (min.y, max.y));
    Some(Area {
        id, order: n.tree_order, position: [x.0, y.0], seen: [x.1, y.1], covering: [x.2, y.2],
        stop: extra(own, PropId::ScrollSnapStop) == Some("always"),
    })
}

impl Container {
    /// `port` as a snap container, `None` when it does not snap.
    fn read(tree: &PaintableTree, snapping: &Snapping, port: ScrollPort) -> Option<Self> {
        let style = port_style(tree, port)?;
        let mut words = extra(style, PropId::ScrollSnapType).filter(|v| *v != "none")?.split_whitespace();
        let axis = words.next()?;
        let mandatory = words.next() == Some("mandatory");
        let vertical = WritingSpace::of(&style.inherited).inline_is_y();
        let snaps = match axis {
            "x" => [true, false],
            "y" => [false, true],
            "block" => [vertical, !vertical],
            "inline" => [!vertical, vertical],
            _ => [true, true],
        };
        let rect = match port {
            Some(id) => tree.find(id)?.padding_box,
            None => Rect::new(0.0, 0.0, tree.viewport.width, tree.viewport.height),
        };
        let [top, right, bottom, left] = scroll_insets(style, Size::new(rect.width, rect.height),
            [PropId::ScrollPaddingTop, PropId::ScrollPaddingRight, PropId::ScrollPaddingBottom, PropId::ScrollPaddingLeft]);
        let pair = axis == "pair";
        let boxes = snapping.watch.targets.iter().filter(|t| t.1 == port).map(|&(id, _, mask)| ((id, 0), mask));
        let columns = snapping.columns.iter().flat_map(|c| {
            let mask = [AXIS_X, AXIS_Y].into_iter().zip(c.ports).filter(|&(_, p)| p == port).fold(0, |mask, (bit, _)| mask | bit);
            let count = tree.find(c.id).map_or(0, |n| column_boxes_of(tree, n).len()) as u32;
            (1..=if mask == 0 { 0 } else { count }).map(move |column| ((c.id, column), mask))
        });
        let mut areas: Vec<Area> = boxes.chain(columns).filter_map(|(id, mask)| {
            let mut area = measure(tree, snapping, id, port, false)?;
            for (axis, bit) in [(0, AXIS_X), (1, AXIS_Y)] {
                area.position[axis] = area.position[axis].filter(|_| snaps[axis] && mask & bit != 0);
            }
            (!pair || area.position.iter().all(Option::is_some)).then_some(area)
        }).collect();
        areas.sort_by_key(|a| a.order);
        let size = [rect.width - left - right, rect.height - top - bottom];
        Some(Self { areas, size, snaps, mandatory, pair, block: usize::from(!vertical) })
    }

    fn area(&self, id: AreaId) -> Option<&Area> {
        self.areas.iter().find(|a| a.id == id)
    }

    fn visible(&self, area: &Area, axis: usize, at: f32) -> bool {
        area.visible(axis, at, self.size[axis])
    }

    /// The areas in view across `axis` with the other axis at `at`.
    fn across(&self, axis: usize, at: Option<f32>) -> Vec<&Area> {
        self.areas.iter().filter(|a| a.position[axis].is_some() && at.is_none_or(|at| self.visible(a, 1 - axis, at))).collect()
    }

    /// The offset nearest `goal` at which `area` covers the snapport with neither of its
    /// neighbours in `open` cut off, when those lie more than a snapport apart (§5.2).
    fn covered(&self, area: &Area, axis: usize, goal: f32, open: &[&Area]) -> Option<f32> {
        let (first, last) = area.covering[axis]?;
        let base = goal.clamp(first, last);
        let size = self.size[axis];
        let (mut lo, mut hi, mut before, mut after) = (first, last, first, None::<f32>);
        for other in open.iter().filter(|o| o.id != area.id) {
            let (from, to) = other.seen[axis];
            if from <= area.seen[axis].0 && to >= area.seen[axis].1 { continue; }
            let start = from + size;
            if start <= base {
                before = before.max(start);
                lo = lo.max(to);
            } else {
                after = Some(after.map_or(start, |a| a.min(start)));
                hi = hi.min(from);
            }
        }
        if after.is_some_and(|after| after - before < size - 0.01) { return None; }
        let at = if lo > hi { lo } else { base.clamp(lo, hi) };
        (at >= first - SAME && at <= last + SAME).then_some(at)
    }

    /// The offset on `axis` a scroll from `from` meant to end at `goal` comes to rest at,
    /// among the areas in view with the other axis at `across` that `fits` accepts.
    fn nearest(&self, axis: usize, goal: f32, from: f32, intent: Intent, across: Option<f32>, fits: &dyn Fn(f32) -> bool) -> Option<f32> {
        let open = self.across(axis, across);
        let mut offers: Vec<(f32, bool)> = Vec::with_capacity(open.len());
        for area in &open {
            offers.extend(area.position[axis].map(|at| (at, area.stop)));
            offers.extend(self.covered(area, axis, goal, &open).map(|at| (at, false)));
        }
        offers.retain(|o| fits(o.0));
        let closest = |to: f32, keep: &dyn Fn(&(f32, bool)) -> bool| offers.iter().filter(|o| keep(o)).map(|o| o.0)
            .min_by(|a, b| (a - to).abs().total_cmp(&(b - to).abs()).then(a.total_cmp(b)));
        let way = goal - from;
        let ahead = |o: &(f32, bool)| (o.0 - from) * way.signum() > SAME;
        let directed = way.abs() > SAME && matches!(intent, Intent::By | Intent::Line | Intent::Page);
        let best = match intent {
            Intent::By if directed => closest(goal, &ahead),
            Intent::Line if directed => closest(from, &ahead),
            Intent::Page if directed => closest(goal, &|o| ahead(o) && (o.0 - from).abs() <= way.abs() + SAME).or_else(|| closest(from, &ahead)),
            Intent::Tick if way.abs() >= LINE_STEP => closest(goal, &|_| true)
                .map(|best| if (best - from).abs() > SAME { best } else { closest(from, &ahead).unwrap_or(best) }),
            _ => closest(goal, &|_| true),
        };
        // A scroll in a direction passes no `scroll-snap-stop: always` on its way.
        let best = match best {
            Some(best) if directed => closest(from, &|o| o.1 && ahead(o) && (o.0 - from).abs() < (best - from).abs()).unwrap_or(best),
            Some(best) => best,
            None if self.mandatory => closest(from, &|_| true)?,
            None => return None,
        };
        (self.mandatory || (best - goal).abs() <= self.size[axis] * PROXIMITY).then_some(best)
    }

    /// The areas aligned on `axis` with the container at `at`, first in tree order first.
    fn aligned(&self, axis: usize, at: [f32; 2]) -> Vec<&Area> {
        let open = self.across(axis, Some(at[1 - axis]));
        let there = |v: f32| (v - at[axis]).abs() <= SAME;
        open.iter().copied().filter(|a| a.position[axis].is_some_and(there)
            || self.covered(a, axis, at[axis], &open).is_some_and(there)).collect()
    }

    /// The best rest that has `axis` at `at`: both axes keep an aligned area in view.
    fn holding(&self, axis: usize, at: f32, goal: [f32; 2], from: [f32; 2], intent: Intent) -> Option<[f32; 2]> {
        let place = |other: f32| if axis == 0 { [at, other] } else { [other, at] };
        let other = 1 - axis;
        self.nearest(other, goal[other], from[other], intent, Some(at), &|v| !self.aligned(axis, place(v)).is_empty()).map(place)
    }

    /// Where a scroll from `from` meant to end at `goal` comes to rest.
    fn rest(&self, goal: [f32; 2], from: [f32; 2], intent: Intent) -> [f32; 2] {
        if self.pair { return self.rest_pair(goal, from, intent); }
        let search = |axis: usize, across| self.nearest(axis, goal[axis], from[axis], intent, across, &|_| true);
        // An axis that does not snap stays put and hides what is off to its side.
        let found = [0, 1].map(|axis| if self.snaps[axis] { search(axis, (!self.snaps[1 - axis]).then_some(goal[1 - axis])) } else { None });
        match found {
            [Some(x), Some(y)] => {
                if !self.aligned(0, [x, y]).is_empty() && !self.aligned(1, [x, y]).is_empty() { return [x, y]; }
                let far = |at: &[f32; 2]| (at[0] - goal[0]).powi(2) + (at[1] - goal[1]).powi(2);
                let (by_x, by_y) = (self.holding(0, x, goal, from, intent), self.holding(1, y, goal, from, intent));
                match (by_x, by_y) {
                    (Some(a), Some(b)) => if far(&a) < far(&b) - 0.01 { a } else { b },
                    (Some(at), None) | (None, Some(at)) => at,
                    (None, None) => if (x - goal[0]).abs() < (y - goal[1]).abs() { [x, goal[1]] } else { [goal[0], y] },
                }
            }
            // The other axis has nothing near enough: it keeps its offset, which must show the area.
            [Some(_), None] => [search(0, Some(goal[1])).unwrap_or(goal[0]), goal[1]],
            [None, Some(_)] => [goal[0], search(1, Some(goal[0])).unwrap_or(goal[1])],
            [None, None] => goal,
        }
    }

    /// [`Self::rest`] for `pair`, which takes both offsets from one area.
    fn rest_pair(&self, goal: [f32; 2], from: [f32; 2], intent: Intent) -> [f32; 2] {
        let places = || self.areas.iter().filter_map(|a| Some(([a.position[0]?, a.position[1]?], a.stop)));
        let far = |a: [f32; 2], b: [f32; 2]| (a[0] - b[0]).hypot(a[1] - b[1]);
        let closest = |to: [f32; 2]| places().map(|p| p.0).min_by(|a, b| far(*a, to).total_cmp(&far(*b, to)));
        let way = [goal[0] - from[0], goal[1] - from[1]];
        let length = way[0].hypot(way[1]);
        // The nearest area ahead on each axis the scroll moves along; the one that lies most its way wins.
        let ahead = || [0, 1].into_iter().filter(|&axis| way[axis].abs() > SAME).filter_map(|axis| {
            let gone = |p: [f32; 2]| (p[axis] - from[axis]) * way[axis].signum();
            let past = || places().filter(move |p| gone(p.0) > SAME);
            let best = past().map(|p| p.0).min_by(|a, b| {
                (a[axis] - goal[axis]).abs().total_cmp(&(b[axis] - goal[axis]).abs()).then(far(*a, goal).total_cmp(&far(*b, goal)))
            })?;
            Some(past().filter(|p| p.1 && gone(p.0) < gone(best)).map(|p| p.0).min_by(|a, b| gone(*a).total_cmp(&gone(*b))).unwrap_or(best))
        }).max_by(|a, b| {
            let along = |p: &[f32; 2]| ((p[0] - from[0]) * way[0] + (p[1] - from[1]) * way[1]) / far(*p, from).max(0.01);
            along(a).total_cmp(&along(b))
        });
        let best = match intent {
            Intent::End => closest(goal),
            Intent::Tick => closest(goal).map(|best| if length >= LINE_STEP && far(best, from) <= SAME { ahead().unwrap_or(best) } else { best }),
            _ if length <= SAME => closest(goal),
            _ => ahead().or_else(|| closest(from).filter(|_| self.mandatory)),
        };
        let near = |p: &[f32; 2]| self.mandatory || (0..2).all(|axis| (p[axis] - goal[axis]).abs() <= self.size[axis] * PROXIMITY);
        best.filter(near).unwrap_or(goal)
    }

    /// Where the container goes to keep what it picked aligned, resting at `at` (§6.1), and
    /// the picks it can keep. `rank` orders areas that were aligned together, and `realigned`
    /// tells of picks with a new `scroll-snap-align`. `None` to look again from `at`.
    fn follow(&self, picks: &[Option<Pick>; 2], at: [f32; 2], realigned: [bool; 2], rank: &dyn Fn(AreaId) -> u8) -> Option<([f32; 2], [Option<&Area>; 2])> {
        let mut kept: [Option<&Area>; 2] = [None; 2];
        for axis in [0, 1] {
            let Some(pick) = &picks[axis] else { continue };
            // An area that covers the snapport is as well aligned where it is.
            let covers = |a: &Area| a.covering[axis].is_some_and(|(first, last)| at[axis] >= first - SAME && at[axis] <= last + SAME);
            if !pick.exact || (realigned[axis] && self.area(pick.area).is_some_and(covers)) { return None; }
            let snaps = |id: &AreaId| self.area(*id).filter(|a| a.position[axis].is_some());
            let urgent = pick.aligned.iter().filter(|&&id| rank(id) > 0).max_by_key(|&&id| rank(id)).and_then(snaps);
            kept[axis] = urgent.or_else(|| snaps(&pick.area));
        }
        if self.pair && kept[0].map(|a| a.id) != kept[1].map(|a| a.id) {
            kept = [kept[self.block]; 2];
        }
        let to = [0, 1].map(|axis| kept[axis].and_then(|a| a.position[axis]));
        let shows = |axis: usize, across: f32| kept[axis].is_some_and(|a| self.visible(a, 1 - axis, across));
        let held = match to {
            [None, None] => return None,
            [Some(x), Some(y)] if shows(0, y) && shows(1, x) => return Some(([x, y], kept)),
            [Some(_), Some(_)] => {
                let of = |axis: usize| kept[axis].map_or(0, |a| rank(a.id));
                if of(0) == of(1) { self.block } else { usize::from(of(1) > of(0)) }
            }
            [x, _] => usize::from(x.is_none()),
        };
        let other = 1 - held;
        let fixed = to[held]?;
        let found = if self.snaps[other] {
            self.nearest(other, at[other], at[other], Intent::End, Some(fixed), &|v| shows(held, v))
        } else { None };
        kept[other] = None;
        let mut rest = at;
        (rest[held], rest[other]) = (fixed, found.unwrap_or(at[other]));
        Some((rest, kept))
    }
}

impl Snapping {
    /// Finds the boxes of a tree just laid out whose state follows scrolling; the viewport
    /// scrolls in place of `body`. `columns` are the multicol containers whose `::column`s snap.
    fn read(&mut self, tree: &PaintableTree, body: Option<LayoutNodeId>, dpi: f32, columns: Vec<(LayoutNodeId, ComputedStyle)>) {
        self.dpi = dpi;
        self.watch = ScrollWatch::default();
        self.initial.clear();
        let snaps = |port: ScrollPort| port_style(tree, port).and_then(|s| extra(s, PropId::ScrollSnapType)).is_some_and(|v| v != "none");
        self.columns = columns.into_iter().filter_map(|(id, style)| {
            let index = tree.index_of(id)?;
            let ports = [port_of(tree, Some(index), body, true), port_of(tree, Some(index), body, false)];
            ports.into_iter().any(snaps).then_some(Columns { id, style, ports })
        }).collect();
        for n in tree.nodes.iter().filter(|n| n.fragment_index == 0) {
            let Some(id) = n.id else { continue };
            if n.style.box_style.fx.scroll_state_container {
                self.watch.containers.push(id);
            }
            let Some(ext) = n.style.box_style.ext.as_ref() else { continue };
            if ext.extra(PropId::ScrollSnapAlign).is_some_and(|v| v != "none") {
                let [x, y] = [port_of(tree, n.parent, body, true), port_of(tree, n.parent, body, false)];
                if x == y { self.watch.targets.push((id, x, AXIS_X | AXIS_Y)); } else { self.watch.targets.extend([(id, x, AXIS_X), (id, y, AXIS_Y)]); }
            }
            if ext.extra(PropId::ScrollInitialTarget).is_some_and(|v| v != "none") {
                let port = std::iter::successors(n.parent, |&p| tree.nodes[p].parent).filter(|&p| p != 0)
                    .find(|&p| tree.nodes[p].style.box_style.is_scroll_container() && (body.is_none() || tree.nodes[p].id != body))
                    .and_then(|p| tree.nodes[p].id);
                match self.initial.iter_mut().find(|i| i.0 == port) {
                    Some(first) if tree.find(first.1).is_some_and(|f| f.tree_order > n.tree_order) => first.1 = id,
                    Some(_) => {}
                    None => self.initial.push((port, id)),
                }
            }
        }
        // Areas that no container snaps to leave nothing to do after a scroll.
        self.watch.targets.retain(|t| snaps(t.1));
    }

    fn has_areas(&self) -> bool {
        !self.watch.targets.is_empty() || !self.columns.is_empty()
    }

    /// Whether the document has no snap container and no `scroll-initial-target`.
    pub(crate) fn is_idle(&self) -> bool {
        !self.has_areas() && self.initial.is_empty() && self.tracks.is_empty()
    }

    fn style_of<'a>(&'a self, tree: &'a PaintableTree, area: AreaId) -> Option<&'a ComputedStyle> {
        if area.1 == 0 { return tree.find(area.0).map(|n| &*n.style); }
        self.columns.iter().find(|c| c.id == area.0).map(|c| &c.style)
    }

    /// The `scroll-snap-align` of a picked area, empty without one.
    fn align_of<'a>(&'a self, tree: &'a PaintableTree, pick: &Option<Pick>) -> &'a str {
        pick.as_ref().and_then(|p| self.style_of(tree, p.area)).and_then(|s| extra(s, PropId::ScrollSnapAlign)).unwrap_or_default()
    }

    /// Whether `port` is snapped to anything, and so follows that through a layout.
    pub(crate) fn is_snapped(&self, port: ScrollPort) -> bool {
        self.tracks.get(&port).is_some_and(|t| t.picks.iter().any(Option::is_some))
    }

    /// Where a scroll of `port` from `from` meant to end at `to` comes to rest.
    pub(crate) fn rest(&self, tree: &PaintableTree, port: ScrollPort, from: Point, to: Point, intent: Intent) -> Point {
        if !self.has_areas() { return to; }
        let Some(container) = Container::read(tree, self, port) else { return to };
        let [x, y] = container.rest([to.x, to.y], [from.x, from.y], intent);
        Point::new(x, y)
    }
}

impl WebHost {
    /// Whether the element whose box `area` is holds `node` in the flat tree.
    fn area_holds(&self, area: AreaId, node: NodeId) -> bool {
        area.1 == 0 && area.0.0 < PSEUDO_ID_BASE && dom_node(area.0, &self.owners).is_some_and(|area| {
            let mut at = Some(node);
            while let Some(n) = at.filter(|&n| n != area) { at = flat_tree_parent(&self.page.dom, &self.shadow, n); }
            at.is_some()
        })
    }

    /// The element the URL's fragment names.
    fn fragment_element(&self) -> Option<NodeId> {
        let frame = self.frames.frame_of_doc(self.page.doc).and_then(|iframe| self.frames.by_iframe.get(&iframe));
        let fragment = frame.map_or(&self.page.url, |f| &f.url).fragment().filter(|f| !f.is_empty())?;
        let find = |id: &str| self.page.dom.get_element_by_id(self.page.doc, id);
        find(fragment).or_else(|| find(&crate::events_extra::percent_decode(fragment)))
    }

    /// Which of several aligned areas a container is snapped to (§5.2.1): one holding the
    /// focused element, else one holding the target of the URL.
    fn area_rank(&self) -> impl Fn(AreaId) -> u8 + '_ {
        let target = std::cell::OnceCell::new();
        move |area| {
            let holds = |node: Option<NodeId>| node.is_some_and(|node| self.area_holds(area, node));
            if holds(self.input.focus) { 2 } else { u8::from(holds(*target.get_or_init(|| self.fragment_element()))) }
        }
    }

    /// What `container` is snapped to at `at`: after focus and target an area inside another,
    /// then one aligned on both axes, then the first in the tree.
    fn pick_areas(&self, container: &Container, at: [f32; 2]) -> [Option<Pick>; 2] {
        let aligned = [0, 1].map(|axis| if container.snaps[axis] { container.aligned(axis, at) } else { Vec::new() });
        let rank = self.area_rank();
        let narrowed = [&aligned[0], &aligned[1]].map(|areas| {
            let mut areas: Vec<AreaId> = areas.iter().map(|a| a.id).collect();
            if areas.len() > 1 {
                let ranks: Vec<u8> = areas.iter().map(|&id| rank(id)).collect();
                let top = ranks.iter().copied().max().unwrap_or(0);
                let mut each = ranks.iter();
                areas.retain(|_| each.next() == Some(&top));
                let inner: Vec<Option<NodeId>> = areas.iter().map(|&id| dom_node(id.0, &self.owners)).collect();
                let outer: Vec<bool> = areas.iter().enumerate()
                    .map(|(i, &id)| inner.iter().enumerate().any(|(j, n)| i != j && n.is_some_and(|n| inner[i] != Some(n) && self.area_holds(id, n))))
                    .collect();
                let mut each = outer.iter();
                areas.retain(|_| each.next() == Some(&false));
            }
            areas
        });
        let common = narrowed[0].iter().find(|id| narrowed[1].contains(id)).copied();
        [0, 1].map(|axis| {
            let area = common.or_else(|| narrowed[axis].first().copied())?;
            let exact = container.area(area)?.position[axis].is_some_and(|p| (p - at[axis]).abs() <= SAME);
            Some(Pick { area, aligned: aligned[axis].iter().map(|a| a.id).collect(), exact })
        })
    }

    /// The snap targets `picks` are, with the elements they show as: a pseudo-element as the
    /// element it is of, one in a shadow tree of the container as its host.
    fn snap_targets(&self, port: ScrollPort, picks: &[Option<Pick>; 2]) -> Targets {
        let Some(scroller) = self.scroll_target(port) else { return [None; 2] };
        let dom = &self.page.dom;
        let retarget = |pick: &Option<Pick>| {
            let area = pick.as_ref()?.area;
            let mut node = dom_node(area.0, &self.owners)?;
            while dom.subtree_root(node) != dom.subtree_root(scroller) {
                node = dom.shadow_host(dom.subtree_root(node))?;
            }
            Some((area, node))
        };
        let [x, y] = [retarget(&picks[0]), retarget(&picks[1])];
        let vertical = port_style(&self.paint_tree, port).is_some_and(|s| WritingSpace::of(&s.inherited).inline_is_y());
        if vertical { [x, y] } else { [y, x] }
    }

    /// [`Snapping::rest`] in the page.
    fn snapped(&self, port: ScrollPort, from: Point, to: Point, intent: Intent) -> Point {
        self.page.scroll_state.snapping.rest(&self.paint_tree, port, from, to, intent)
    }

    /// Notes where a scroll asked of `port` ends or will end, and what it is snapped to there.
    pub(crate) fn track_scroll(&mut self, port: ScrollPort, to: Point, moved: bool) {
        let Some(track) = self.page.scroll_state.snapping.tracks.get_mut(&port) else { return };
        track.scrolled = true;
        if !moved && track.at == to { return; }
        let picks = self.picks_at(port, to);
        self.set_picks(port, to, picks);
    }

    fn picks_at(&self, port: ScrollPort, at: Point) -> [Option<Pick>; 2] {
        Container::read(&self.paint_tree, &self.page.scroll_state.snapping, port)
            .map_or([None, None], |container| self.pick_areas(&container, [at.x, at.y]))
    }

    fn set_picks(&mut self, port: ScrollPort, at: Point, picks: [Option<Pick>; 2]) {
        let align = |pick: &Option<Pick>| self.page.scroll_state.snapping.align_of(&self.paint_tree, pick).to_string();
        let kind = port_style(&self.paint_tree, port).and_then(|s| extra(s, PropId::ScrollSnapType)).unwrap_or_default().to_string();
        let styles = [kind, align(&picks[0]), align(&picks[1])];
        let targets = self.snap_targets(port, &picks);
        let track = self.page.scroll_state.snapping.tracks.entry(port).or_default();
        (track.at, track.picks, track.styles) = (at, picks, styles);
        self.note_targets(port, at, targets);
    }

    /// Asks for the next frame's snap events when the `targets` at `at` are news.
    fn note_targets(&mut self, port: ScrollPort, at: Point, targets: Targets) {
        let Some(track) = self.page.scroll_state.snapping.tracks.get_mut(&port) else { return };
        (track.noted, track.targets) = (at, targets);
        if self.config.enable_js && (track.changing != targets || track.changed != targets) { self.smooth_scrolls.note_snap(port); }
    }

    /// Snaps the scrolls nothing snapped yet, in the tree they were made in.
    pub(crate) fn snap_before_layout(&mut self) {
        if !self.page.scroll_state.snapping.tracks.is_empty() { self.sync_snapping(false); }
    }

    /// Brings every snap container to rest after a layout or a scroll.
    pub(crate) fn sync_snapping(&mut self, laid_out: bool) {
        // A spliced subtree may add, drop or move snap areas as a full layout does.
        if laid_out {
            let body = self.viewport_scrolling(self.page.doc).body;
            let columns = self.snapping_columns();
            self.page.scroll_state.snapping.read(&self.paint_tree, body, self.dpi, columns);
        }
        let snapping = &self.page.scroll_state.snapping;
        if snapping.is_idle() { return; }
        let mut ports = snapping.watch.ports();
        ports.extend(snapping.columns.iter().flat_map(|c| c.ports).chain(snapping.initial.iter().map(|i| i.0)).chain(snapping.tracks.keys().copied()));
        ports.sort_unstable();
        ports.dedup();
        for port in ports {
            let Some(at) = offset(&self.paint_tree, port) else {
                self.page.scroll_state.snapping.tracks.remove(&port);
                continue;
            };
            let (left, noted) = self.page.scroll_state.snapping.tracks.get(&port).map_or((None, None), |t| (Some(t.at), Some(t.noted)));
            // A gesture in progress moves freely and snaps at its end; it only tells where to.
            if self.input.scroll_gesture_active && self.smooth_scrolls.in_gesture(port) {
                if noted != Some(at) || laid_out { self.note_gesture_targets(port, at); }
            } else if laid_out {
                self.resnap(port, at);
            } else if left.is_some_and(|left| left != at) && self.smooth_scrolls.destination(port).is_none() {
                self.snap_user_scroll(port, Intent::Tick);
            }
        }
    }

    /// The multicol containers whose columns are snap areas, with their `::column` styles.
    fn snapping_columns(&self) -> Vec<(LayoutNodeId, ComputedStyle)> {
        if !self.engine.has_pseudo_rules(PseudoElement::Column) { return Vec::new(); }
        let tree = &self.paint_tree;
        tree.nodes.iter().filter(|n| !n.column_boxes().is_empty()).filter_map(|n| {
            // The contents of a `<fieldset>` are in an anonymous box.
            let id = n.id.or_else(|| tree.nodes[n.parent?].id)?;
            let node = dom_node(id, &self.owners)?;
            let style = crate::cssom_js::pseudo_style(self, node, PseudoElement::Column, self.styles.elements.get(&node)?)?;
            extra(&style, PropId::ScrollSnapAlign).is_some_and(|v| v != "none").then_some((id, style))
        }).collect()
    }

    /// Takes `port` from where the user left it to where it comes to rest.
    pub(crate) fn snap_user_scroll(&mut self, port: ScrollPort, intent: Intent) {
        let (Some(at), Some(track)) = (offset(&self.paint_tree, port), self.page.scroll_state.snapping.tracks.get_mut(&port)) else { return };
        track.scrolled = true;
        let from = track.at;
        let to = self.snapped(port, from, at, intent);
        let Some(movement) = ScrollMove::apply(&mut self.paint_tree, port, to) else { return };
        let to = movement.to();
        self.finish_scroll_with(movement, true, self.clock.now(), (true, true));
        // Without a snap there is no motion, and the offset is where it stays.
        let picks = self.picks_at(port, to);
        self.set_picks(port, to, picks);
    }

    fn note_gesture_targets(&mut self, port: ScrollPort, at: Point) {
        let Some(track) = self.page.scroll_state.snapping.tracks.get(&port) else { return };
        let to = self.snapped(port, track.at, at, Intent::End);
        let targets = self.snap_targets(port, &self.picks_at(port, to));
        self.note_targets(port, at, targets);
    }

    /// Re-snaps `port` after a layout (§6.1), or takes it to its `scroll-initial-target`.
    fn resnap(&mut self, port: ScrollPort, at: Point) {
        let tree = &self.paint_tree;
        let snapping = &self.page.scroll_state.snapping;
        let container = Container::read(tree, snapping, port);
        let old = snapping.tracks.get(&port);
        let moving = self.smooth_scrolls.destination(port);
        let start = moving.unwrap_or(at);
        let scrolled = old.map_or(at != Point::ZERO, |t| t.scrolled);
        let target = snapping.initial.iter().find(|i| i.0 == port && !scrolled)
            .and_then(|i| measure(tree, snapping, (i.1, 0), port, true));
        let mut goal = [start.x, start.y];
        if let Some(target) = &target { goal = [0, 1].map(|axis| target.position[axis].unwrap_or(goal[axis])); }
        let realigned = old.map_or([false; 2], |old| [0, 1].map(|axis| snapping.align_of(tree, &old.picks[axis]) != old.styles[1 + axis]));
        let followed = container.as_ref().zip(old.filter(|_| target.is_none())).and_then(|(c, old)| {
            let (to, kept) = c.follow(&old.picks, goal, realigned, &self.area_rank())?;
            Some((to, kept.map(|a| a.map(|a| a.id))))
        });
        let to = match (&followed, &container) {
            (Some((to, _)), _) => *to,
            (None, Some(c)) => c.rest(goal, goal, Intent::End),
            (None, None) => goal,
        };
        // New snap styles on what the container was snapped to are a change of position the
        // author made, which scrolls as `scroll-behavior` says; a layout shift is not.
        let restyled = || realigned.contains(&true) || old.is_some_and(|old| {
            port_style(tree, port).and_then(|s| extra(s, PropId::ScrollSnapType)).unwrap_or_default() != old.styles[0]
        });
        let smooth = moving.is_none() && target.is_none() && to != goal && restyled() && self.smooth_scroll(port, None);
        let mut picks = container.as_ref().map_or([None, None], |c| self.pick_areas(c, to));
        if let (Some((_, kept)), Some(track)) = (followed, self.page.scroll_state.snapping.tracks.get_mut(&port)) {
            for axis in [0, 1] {
                let Some(area) = kept[axis] else { continue };
                // What else was aligned when the container was last scrolled stays a choice.
                picks[axis] = track.picks[axis].take().map(|pick| Pick { area, ..pick });
            }
        }
        let to = Point::new(to[0], to[1]);
        let rest = if moving.is_some() {
            self.smooth_scrolls.redirect(port, to);
            to
        } else if to == at {
            at
        } else {
            let Some(movement) = ScrollMove::apply(&mut self.paint_tree, port, to) else { return };
            let to = movement.to();
            if smooth {
                self.finish_scroll_with(movement, true, self.clock.now(), (true, true));
            } else if to != at {
                self.page.scroll_state.anchoring.scrolled(port);
                self.layout_moved(port, at);
            }
            to
        };
        self.set_picks(port, rest, picks);
        if let Some(track) = self.page.scroll_state.snapping.tracks.get_mut(&port) { track.scrolled = scrolled; }
    }

    /// What `port` still has to tell of its snap targets: the elements for
    /// `scrollsnapchanging` and, once it is at rest, for `scrollsnapchange`.
    pub(crate) fn take_snap_news(&mut self, port: ScrollPort) -> [Option<[Option<NodeId>; 2]>; 2] {
        let resting = self.smooth_scrolls.destination(port).is_none()
            && !(self.input.scroll_gesture_active && self.smooth_scrolls.in_gesture(port));
        let Some(track) = self.page.scroll_state.snapping.tracks.get_mut(&port) else { return [None; 2] };
        let now = track.targets;
        let changing = (std::mem::replace(&mut track.changing, now) != now).then_some(now);
        let changed = (resting && std::mem::replace(&mut track.changed, now) != now).then_some(now);
        [changing, changed].map(|news| news.map(|targets| targets.map(|t| t.map(|(_, element)| element))))
    }
}
