#![forbid(unsafe_code)]
//! The one evaluator of a [`Scene`]'s geometry: where its property nodes put content now,
//! with the scroll offsets and animated values a compositor holds since the commit; which
//! blocks show; what a point hits; where a wheel goes; where a child surface lands. Painting,
//! culling, wheel routing and pointer routing read the same answers, so they cannot disagree.
//!
//! [`SceneIndex`] is built once per installed scene (one pass over its items);
//! [`SceneSpatial`] once per set of live values (one pass over the property tree).
//!
//! The scene has passed [`Scene::validate`]: parents come before their children, so every
//! walk up a table ends.

use std::collections::HashMap;
use std::sync::Arc;

use makepad_web_layout::transform_3d::IDENTITY4;
use makepad_web_layout::{clamp_sticky_offset, StickyInsets};
use makepad_web_types::input::WheelCoalescing;
use makepad_web_types::scene::EmbeddedSurfacePlacement;
use makepad_web_types::{
    BorderRadii, ClipValue, DisplayItem, FilterOp, PaintBlock, PaintBlockId, Point, PropertyIndex, PropertyNodeKey,
    PropertyTree, Rect, Scene, ScrollKey, ScrollNode, ScrollRangeAndOffset, Size, StickyConstraint, SurfaceId, TransformOp, TransformValue, WheelHandling,
};

use crate::scene_emit::UNBOUNDED_INK;
use crate::{mul4, projected_bounds, shows_back, unproject, Mat4};

/// Values that replace a scene's own: what the compositor scrolled and animated since the
/// commit. A scroll offset is clamped into its node's range.
#[derive(Clone, Debug, Default)]
pub struct SceneOverrides {
    pub scrolls: HashMap<ScrollKey, Point>,
    pub transforms: HashMap<PropertyNodeKey, TransformValue>,
    pub clips: HashMap<PropertyNodeKey, ClipValue>,
    pub opacities: HashMap<PropertyNodeKey, f32>,
}

/// How device pixels map onto a placement's CSS px. Page zoom is layout's: the scene is
/// already laid out for it, so it only scales. A pinch magnifies the laid-out scene around
/// `pinch_origin` (the visual viewport's corner, in scene px) with no relayout, so boxes
/// fixed to the layout viewport move on screen with everything else.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewTransform {
    pub dpi: f32,
    pub page_zoom: f32,
    pub pinch_scale: f32,
    pub pinch_origin: Point,
}

impl ViewTransform {
    /// Device pixels per scene px.
    pub fn scale(&self) -> f32 {
        self.dpi * self.page_zoom * self.pinch_scale
    }

    pub fn to_scene(&self, device: Point) -> Point {
        let k = self.scale();
        Point::new(self.pinch_origin.x + device.x / k, self.pinch_origin.y + device.y / k)
    }

    pub fn to_device(&self, scene: Point) -> Point {
        let k = self.scale();
        Point::new((scene.x - self.pinch_origin.x) * k, (scene.y - self.pinch_origin.y) * k)
    }

    /// A distance in device pixels, in scene px.
    pub fn delta_to_scene(&self, device: Point) -> Point {
        let k = self.scale();
        Point::new(device.x / k, device.y / k)
    }
}

/// How far a filter chain spreads ink on every side, in the filter's own space; `None` when
/// no distance bounds it.
pub fn filter_reach(ops: &[FilterOp]) -> Option<f32> {
    let mut reach = 0.0f32;
    for op in ops {
        match op {
            FilterOp::Blur(sigma) => reach += 3.0 * sigma,
            FilterOp::DropShadow { offset, blur, .. } => reach += offset.x.abs().max(offset.y.abs()) + 3.0 * blur,
            // A matrix that gives transparent pixels alpha paints the whole filter region.
            FilterOp::ColorMatrix(m) => if m[19] != 0.0 { return None; },
        }
    }
    reach.is_finite().then_some(reach)
}

fn inflate(r: Rect, by: f32) -> Option<Rect> {
    let b = Rect::new(r.x - by, r.y - by, r.width + 2.0 * by, r.height + 2.0 * by);
    [b.x, b.y, b.width, b.height].iter().all(|v| v.is_finite()).then_some(b)
}

fn intersect(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.max(b.x), a.y.max(b.y));
    Rect::new(x, y, (a.right().min(b.right()) - x).max(0.0), (a.bottom().min(b.bottom()) - y).max(0.0))
}

/// Whether `p` is inside the rounded rectangle.
pub fn rounded_contains(rect: Rect, radii: BorderRadii, p: Point) -> bool {
    if !(rect.x..rect.right()).contains(&p.x) || !(rect.y..rect.bottom()).contains(&p.y) { return false; }
    let corner = |r: f32, cx: f32, cy: f32, left: bool, top: bool| {
        let beyond = (if left { p.x < cx } else { p.x > cx }) && (if top { p.y < cy } else { p.y > cy });
        !(r > 0.0 && beyond) || (p.x - cx).powi(2) + (p.y - cy).powi(2) <= r * r
    };
    corner(radii.tl, rect.x + radii.tl, rect.y + radii.tl, true, true)
        && corner(radii.tr, rect.right() - radii.tr, rect.y + radii.tr, false, true)
        && corner(radii.br, rect.right() - radii.br, rect.bottom() - radii.br, false, false)
        && corner(radii.bl, rect.x + radii.bl, rect.bottom() - radii.bl, true, false)
}

fn translation(by: Point) -> Mat4 {
    let mut m = IDENTITY4;
    (m[12], m[13]) = (f64::from(by.x), f64::from(by.y));
    m
}

/// Whether the matrix maps the plane with a perspective divide.
fn projects(m: &Mat4) -> bool {
    m[3] != 0.0 || m[7] != 0.0 || m[15] != 1.0
}

/// A filter reaches independently along both axes. The furthest projected
/// corner of its unit square gives the required outset, including shear.
fn stretch(m: &Mat4) -> Option<f32> {
    (!projects(m)).then(|| (m[0].abs() + m[4].abs()).max(m[1].abs() + m[5].abs()) as f32)
}

/// Where the affine `m` sends a point from, or `None` when it has no inverse.
fn invert_affine(m: &[f32; 6], p: Point) -> Option<Point> {
    let det = m[0] * m[3] - m[1] * m[2];
    if !det.is_finite() || det.abs() <= 1e-12 { return None; }
    let (x, y) = (p.x - m[4], p.y - m[5]);
    Some(Point::new((m[3] * x - m[2] * y) / det, (m[0] * y - m[1] * x) / det))
}

/// What a transform node does at the live values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LiveTransform {
    Scroll { key: ScrollKey, offset: Point },
    /// `x' = a x + c y + e`, `y' = b x + d y + f`.
    Affine([f32; 6]),
    /// Column-major.
    Projective([f32; 16]),
}

/// One backdrop filter of a block: its rectangle in the block's space (`None` under an item
/// transform) and how far it reads around it.
#[derive(Clone, Copy)]
struct Backdrop {
    block: u32,
    rect: Option<Rect>,
    reach: Option<f32>,
}

/// A run in one coordinate space, before the live scroll, sticky or
/// animated transform. Mixed runs and unsupported ink stay unbounded.
#[derive(Clone, Copy)]
struct RowBounds {
    transform: u32,
    lo: f32,
    hi: f32,
}

impl RowBounds {
    const EMPTY: Self = Self { transform: 0, lo: f32::INFINITY, hi: f32::NEG_INFINITY };
    const ALL: Self = Self { transform: 0, lo: f32::NEG_INFINITY, hi: f32::INFINITY };

    fn union(self, other: Self) -> Self {
        if self.lo > self.hi { return other; }
        if other.lo > other.hi { return self; }
        if self.transform != other.transform { return Self::ALL; }
        Self { transform: self.transform, lo: self.lo.min(other.lo), hi: self.hi.max(other.hi) }
    }

    fn outside(self, world: &[Mat4], view: Rect) -> bool {
        if self.lo > self.hi { return true; }
        if !self.lo.is_finite() { return false; }
        let Some(m) = world.get(self.transform as usize) else { return false };
        // Only a translation of the z=0 plane. A live matrix can change
        // its shape without installing a new index.
        if m[..8] != IDENTITY4[..8] || m[15] != 1.0 || !m[14].is_finite()
            || !m[12..14].iter().all(|v| v.abs() <= f64::from(f32::MAX / 4.0))
        { return false; }
        let (lo, hi) = (f64::from(self.lo) + m[13], f64::from(self.hi) + m[13]);
        // projected_bounds rounds origin and extent independently. Use
        // upper bounds on both. Clips can only raise a top. A bottom at
        // or below zero stays there after clipping: height <= -top,
        // exactly representable. Don't rely on this at other origins.
        lo as f32 >= view.bottom() || (view.y >= 0.0 && hi as f32 + (hi - lo) as f32 <= 0.0)
    }
}

/// Y intervals for consecutive groups of blocks. An implicit binary
/// tree keeps the cost below three bytes per block without reordering
/// paint. Unsupported runs get individual tests.
struct ScrollRows {
    bounds: Vec<RowBounds>,
}

impl ScrollRows {
    const WIDTH: usize = 16;

    fn new(scene: &Scene) -> Option<Self> {
        if scene.blocks.len() <= Self::WIDTH || scene.property_tree.transforms.is_empty() { return None; }
        let leaves = scene.blocks.len().div_ceil(Self::WIDTH).next_power_of_two();
        Some(Self { bounds: vec![RowBounds::EMPTY; 2 * leaves] })
    }

    fn include(&mut self, at: usize, block: &PaintBlock, transform: Option<u32>, filters: bool) {
        let leaf = self.bounds.len() / 2 + at / Self::WIDTH;
        let bounds = &mut self.bounds[leaf];
        if bounds.lo == f32::NEG_INFINITY { return; }
        let r = block.local_bounds;
        // Leave room for both translation and two endpoint subtractions
        // in the f32 rectangle. Overflow in projected_bounds is unbounded.
        let Some(transform) = transform else { *bounds = RowBounds::ALL; return };
        if (filters && block.property.effect.is_some()) || r == UNBOUNDED_INK
            || ![r.x, r.y, r.right(), r.bottom()].iter().all(|v| v.abs() <= f32::MAX / 4.0)
        {
            *bounds = RowBounds::ALL;
        } else {
            *bounds = bounds.union(RowBounds { transform, lo: r.y.min(r.bottom()), hi: r.y.max(r.bottom()) });
        }
    }

    fn finish(mut self) -> Option<Self> {
        if !self.bounds[self.bounds.len() / 2..].iter().any(|b| b.lo.is_finite()) { return None; }
        for i in (1..self.bounds.len() / 2).rev() {
            self.bounds[i] = self.bounds[2 * i].union(self.bounds[2 * i + 1]);
        }
        Some(self)
    }

    fn visit(&self, i: usize, world: &[Mat4], view: Rect, count: usize, check: &mut impl FnMut(usize)) {
        if self.bounds[i].outside(world, view) { return; }
        let leaves = self.bounds.len() / 2;
        if i < leaves {
            self.visit(2 * i + 1, world, view, count, check);
            self.visit(2 * i, world, view, count, check);
        } else {
            let first = (i - leaves) * Self::WIDTH;
            (first..count.min(first + Self::WIDTH)).rev().for_each(check);
        }
    }
}

/// What stays true of a scene whatever its live values.
pub struct SceneIndex {
    props: PropertyIndex,
    rows: Option<ScrollRows>,
    backdrops: Vec<Backdrop>,
    /// Blocks with a hit region or a child surface, in paint order.
    routed: Vec<u32>,
    /// First block of each run under the same innermost scroll node, in paint order.
    scroll_runs: Vec<(u32, Option<u32>)>,
    /// The first block painted under each scroll node, last block first.
    scroll_starts: Vec<(u32, u32)>,
    /// Per scroll node: a held displacement follows it.
    held: Vec<bool>,
    wheel_coalescing: WheelCoalescing,
}

impl SceneIndex {
    pub fn new(scene: &Scene) -> Self {
        Self::build(scene, None).0
    }

    /// Re-index after a patch. Reuse the hit and backdrop entries of
    /// unchanged blocks in place. The count is items actually visited.
    pub fn patched(&self, before: &Scene, scene: &Scene) -> (Self, usize) {
        Self::build(scene, Some((before, self)))
    }

    fn build(scene: &Scene, previous: Option<(&Scene, &Self)>) -> (Self, usize) {
        let tree = &*scene.property_tree;
        let props = PropertyIndex::new(tree);
        let mut scroll_of: Vec<(Option<u32>, bool)> = Vec::with_capacity(tree.transforms.len());
        let mut held = vec![false; tree.scrolls.len()];
        for node in &tree.transforms {
            let (above, projected) = node.parent.and_then(|p| scroll_of.get(p.0 as usize)).copied().unwrap_or_default();
            scroll_of.push(match node.op {
                TransformOp::Scroll(scroll) => (Some(scroll.0), projected),
                // A CSS matrix may also be animated between commits.
                TransformOp::Matrix(_) => (above, true),
                _ => (above, projected),
            });
            if let TransformOp::StickyHeld { scrollports, .. } = node.op {
                for port in scrollports.into_iter().flatten() {
                    if let Some(held) = held.get_mut(port.0 as usize) { *held = true; }
                }
            }
        }
        // A listener by itself does not imply a transformed scroll chain.
        // Baked scrollports and inline documents have no scroll node here.
        let mut wheel_coalescing = WheelCoalescing::Axes;
        for region in scene.wheel_regions.iter() {
            match region.handling {
                WheelHandling::Observed => {}
                WheelHandling::Cancelable => wheel_coalescing = WheelCoalescing::Parallel,
                WheelHandling::SiteScroll => { wheel_coalescing = WheelCoalescing::Separate; break; }
            }
        }
        if tree.scrolls.iter().any(|s| s.wheel.iter().any(|axis| axis.scrolls() || !axis.chains())
            && s.transform.is_some_and(|t| scroll_of.get(t.0 as usize).is_some_and(|&(_, projected)| projected))) {
            wheel_coalescing = WheelCoalescing::Separate;
        }
        let (mut backdrops, mut routed) = (Vec::new(), Vec::new());
        let (mut glass, mut routes_at, mut inspected) = (0, 0, 0);
        let mut rows = ScrollRows::new(scene);
        let filters = tree.effects.iter().any(|e| !e.value.filters.is_empty());
        let mut first: Vec<Option<u32>> = vec![None; tree.scrolls.len()];
        let mut scroll_runs = Vec::new();
        for (at, block) in scene.blocks.iter().enumerate() {
            let transform = block.property.transform.and_then(|key| props.transform(key)).map(|t| t.0);
            if let Some(rows) = &mut rows { rows.include(at, block, transform, filters); }
            let at = at as u32;
            let mut scroll = transform.and_then(|t| scroll_of.get(t as usize).and_then(|v| v.0));
            if scroll_runs.last().map(|&(_, port)| port) != Some(scroll) {
                scroll_runs.push((at, scroll));
            }
            while let Some(s) = scroll.filter(|&s| first.get(s as usize).is_some_and(|f| f.is_none())) {
                first[s as usize] = Some(at);
                scroll = tree.scrolls[s as usize].parent.map(|p| p.0);
            }
            if let Some((_, index)) = previous.filter(|(old, _)|
                old.blocks.get(at as usize).is_some_and(|b| Arc::ptr_eq(b, block))) {
                while let Some(b) = index.backdrops.get(glass).filter(|b| b.block <= at) {
                    if b.block == at { backdrops.push(*b); }
                    glass += 1;
                }
                while let Some(&route) = index.routed.get(routes_at).filter(|&&slot| slot <= at) {
                    if route == at { routed.push(at); }
                    routes_at += 1;
                }
                continue;
            }
            inspected += block.items.len();
            let (mut moved, mut routes) = (0usize, false);
            for item in &block.items {
                match item {
                    DisplayItem::PushTransform(_) | DisplayItem::PushTransform3D(_) | DisplayItem::BeginPlane3D(_) => moved += 1,
                    DisplayItem::PopTransform | DisplayItem::PopTransform3D | DisplayItem::EndPlane3D => moved = moved.saturating_sub(1),
                    DisplayItem::BackdropFilter(data) => {
                        backdrops.push(Backdrop { block: at, rect: (moved == 0).then_some(data.rect), reach: filter_reach(&data.ops) });
                    }
                    DisplayItem::SurfaceHitRegion { .. } | DisplayItem::EmbedSurface { .. } => routes = true,
                    _ => {}
                }
            }
            if routes { routed.push(at); }
        }
        let mut scroll_starts: Vec<(u32, u32)> = first.iter().enumerate()
            .filter_map(|(scroll, block)| Some(((*block)?, scroll as u32)))
            .collect();
        scroll_starts.sort_unstable_by(|a, b| b.cmp(a));
        // A showing backdrop may read ink outside the viewport.
        let rows = if backdrops.is_empty() { rows.and_then(ScrollRows::finish) } else { None };
        (Self { props, rows, backdrops, routed, scroll_runs, scroll_starts, held, wheel_coalescing }, inspected)
    }

    pub fn wheel_coalescing(&self) -> WheelCoalescing { self.wheel_coalescing }

    pub fn properties(&self) -> &PropertyIndex {
        &self.props
    }
}

/// One thing under a point, in a block's items.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SceneHit {
    /// The block's place in the scene, and the item's in the block.
    pub block: u32,
    pub item: u32,
    pub block_id: PaintBlockId,
    /// Where input goes: `SurfaceId::LOCAL` is the scene's own document.
    pub surface: SurfaceId,
    /// The point in the item's space.
    pub local: Point,
}

/// One scroll container a wheel reaches, innermost first.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WheelStep {
    pub scroll: ScrollKey,
    /// The wheel's delta in the container's own space.
    pub delta: Point,
    /// Whether what it leaves over goes on to the next step, per axis.
    pub chain: [bool; 2],
    /// A displacement held since the commit follows this container
    /// ([`TransformOp::StickyHeld`]): the site resolves the scroll before it shows.
    pub held: bool,
}

fn wheel_delta(space: &Mat4, point: Point, delta: Point) -> Option<Point> {
    // A translation leaves the vector intact, even for a fractional
    // wheel over content a long way down a document.
    if space[..8] == IDENTITY4[..8] && space[15] == 1.0 { return Some(delta); }
    let (from, _) = unproject(space, point)?;
    let (to, _) = unproject(space, Point::new(point.x + delta.x, point.y + delta.y))?;
    Some(Point::new(to.x - from.x, to.y - from.y))
}

fn wheel_axes(space: &Mat4, point: Point) -> Option<[Point; 2]> {
    Some([wheel_delta(space, point, Point::new(1., 0.))?, wheel_delta(space, point, Point::new(0., 1.))?])
}

/// What remains of one wheel in viewport coordinates as the site or
/// compositor moves each scrollport, innermost first.
pub struct WheelDelta {
    remaining: Point,
    whole: bool,
}

impl WheelDelta {
    pub fn new(delta: Point) -> Self { Self { remaining: delta, whole: true } }

    /// Screen directions do not stay on independent axes under a shear,
    /// rotation or perspective projection of the placement's plane.
    pub fn mixes_axes(space: &Mat4) -> bool {
        space[1] != 0. || space[4] != 0. || space[3] != 0. || space[7] != 0.
    }

    pub fn remaining(&self) -> Point { self.remaining }

    pub fn advance_in(&mut self, port: ScrollRangeAndOffset, chain: [bool; 2], point: Point, space: &Mat4) -> Point {
        self.advance(port, chain, |delta| wheel_delta(space, point, delta), || wheel_axes(space, point))
    }

    /// The route already knows the whole vector projected through perspective.
    /// Only a partial handoff needs the two local axes at the hit point.
    pub fn advance(&mut self, port: ScrollRangeAndOffset, chain: [bool; 2], project: impl FnOnce(Point) -> Option<Point>,
        mut axes: impl FnMut() -> Option<[Point; 2]>) -> Point {
        use makepad_web_types::input::advance_scroll_axis;
        let ScrollRangeAndOffset { min, max, offset: at } = port;
        let mut basis = None;
        let mut axes = || *basis.get_or_insert_with(&mut axes);
        let want = if self.whole {
            let Some(d) = project(self.remaining) else { return at };
            d
        } else {
            let Some([ex, ey]) = axes() else { self.remaining = Point::ZERO; return at };
            let p = self.remaining;
            Point::new(p.x * ex.x + p.y * ey.x, p.x * ex.y + p.y * ey.y)
        };
        let (x, rx) = advance_scroll_axis(at.x, want.x, min.x, max.x);
        let (y, ry) = advance_scroll_axis(at.y, want.y, min.y, max.y);
        let to = Point::new(x, y);
        let rest = Point::new(if chain[0] { rx } else { 0. }, if chain[1] { ry } else { 0. });
        if rest == Point::ZERO {
            self.remaining = Point::ZERO;
        } else if rest != want {
            self.whole = false;
            self.remaining = Point::ZERO;
            let Some([ex, ey]) = axes() else { return to };
            let det = ex.x * ey.y - ey.x * ex.y;
            if det != 0.0 && det.is_finite() {
                self.remaining = Point::new((rest.x * ey.y - rest.y * ey.x) / det, (rest.y * ex.x - rest.x * ex.y) / det);
            }
        }
        to
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WheelRoute {
    /// Set when the point is in a wheel region: the site hears of the wheel.
    pub handling: Option<WheelHandling>,
    pub steps: Vec<WheelStep>,
    /// Possible hits would route this delta to different containers. `steps` start at
    /// the topmost of them, and the site has to target the wheel.
    pub site_targets: bool,
}

/// Where a child surface is now, in the placement's space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlacedSurface {
    /// Column-major: the child's viewport to the placement's.
    pub transform_to_parent: [f32; 16],
    /// The child's content box inside every clip above it.
    pub visible_clip_rect: Rect,
}

/// The geometry of a scene at one set of live values.
pub struct SceneSpatial<'a> {
    scene: &'a Scene,
    index: &'a SceneIndex,
    offsets: Vec<Point>,
    live: Vec<LiveTransform>,
    /// Per transform node: its space to the placement's.
    world: Vec<Mat4>,
    /// Per transform node: it, or a node above it, shows its hidden back.
    turned: Vec<bool>,
    clips: Vec<ClipValue>,
    opacities: Vec<f32>,
}

fn sticky_shift(c: &StickyConstraint, tree: &PropertyTree, offsets: &[Point]) -> Point {
    let port = |axis: usize| {
        let at = c.scrollports[axis]?.0 as usize;
        Some((tree.scrolls.get(at)?.container, *offsets.get(at)?))
    };
    let (px, py) = (port(0), port(1));
    let viewport = Rect::new(
        px.map_or(0.0, |(c, o)| c.x + o.x), py.map_or(0.0, |(c, o)| c.y + o.y),
        px.map_or(0.0, |(c, _)| c.width), py.map_or(0.0, |(c, _)| c.height),
    );
    let (r, i) = (c.natural_rect, c.insets);
    let insets = StickyInsets { top: i.top, right: i.right, bottom: i.bottom, left: i.left, end_wins_x: i.end_wins_x, end_wins_y: i.end_wins_y };
    let shift = clamp_sticky_offset(Point::new(r.x, r.y), Size::new(r.width, r.height), c.containing_rect, viewport, insets);
    Point::new(if px.is_some() { shift.x } else { 0.0 }, if py.is_some() { shift.y } else { 0.0 })
}

impl<'a> SceneSpatial<'a> {
    pub fn new(scene: &'a Scene, index: &'a SceneIndex, live: &SceneOverrides) -> Self {
        let tree = &*scene.property_tree;
        let offsets: Vec<Point> = tree.scrolls.iter().map(|node| {
            let (s, at) = (node.state, live.scrolls.get(&node.key).copied().unwrap_or(node.state.offset));
            Point::new(at.x.clamp(s.min.x, s.max.x), at.y.clamp(s.min.y, s.max.y))
        }).collect();
        let n = tree.transforms.len();
        let (mut ops, mut world, mut turned) = (Vec::with_capacity(n), Vec::<Mat4>::with_capacity(n), Vec::with_capacity(n));
        for node in &tree.transforms {
            let translate = |by: Point| LiveTransform::Affine([1.0, 0.0, 0.0, 1.0, by.x, by.y]);
            let op = match &node.op {
                TransformOp::Matrix(value) => {
                    let m = live.transforms.get(&node.key).unwrap_or(value).matrix;
                    let flat = m[2] == 0.0 && m[3] == 0.0 && m[6] == 0.0 && m[7] == 0.0 && m[14] == 0.0 && m[15] == 1.0;
                    if flat { LiveTransform::Affine([m[0], m[1], m[4], m[5], m[12], m[13]]) } else { LiveTransform::Projective(m) }
                }
                TransformOp::Scroll(scroll) => {
                    let at = scroll.0 as usize;
                    let key = tree.scrolls.get(at).map_or(ScrollKey { placement_id: 0, scroll_node: 0 }, |s| s.key);
                    LiveTransform::Scroll { key, offset: offsets.get(at).copied().unwrap_or(Point::ZERO) }
                }
                TransformOp::Sticky(constraint) => translate(sticky_shift(constraint, tree, &offsets)),
                TransformOp::StickyHeld { offset, .. } => translate(*offset),
            };
            let local = match op {
                LiveTransform::Scroll { offset, .. } => translation(Point::new(-offset.x, -offset.y)),
                LiveTransform::Affine(m) => crate::from_affine(m),
                LiveTransform::Projective(m) => m.map(f64::from),
            };
            let above = node.parent.and_then(|p| Some((*world.get(p.0 as usize)?, *turned.get(p.0 as usize)?)));
            let mut to_root = above.map_or(local, |(parent, _)| mul4(&parent, &local));
            if node.flattens {
                // The content is drawn into the node's plane: its depth is gone.
                for i in [2, 6, 8, 9, 11, 14] { to_root[i] = 0.0; }
                to_root[10] = 1.0;
            }
            turned.push(above.is_some_and(|(_, turned)| turned) || (node.backface_hidden && shows_back(&to_root)));
            world.push(to_root);
            ops.push(op);
        }
        let clips = tree.clips.iter().map(|node| live.clips.get(&node.key).copied().unwrap_or(node.value)).collect();
        let opacities = tree.effects.iter()
            .map(|node| live.opacities.get(&node.key).copied().unwrap_or(node.value.opacity).clamp(0.0, 1.0))
            .collect();
        Self { scene, index, offsets, live: ops, world, turned, clips, opacities }
    }

    pub fn scene(&self) -> &'a Scene {
        self.scene
    }

    pub fn index(&self) -> &'a SceneIndex {
        self.index
    }

    /// The live offset of scroll node `at`.
    pub fn scroll_offset(&self, at: usize) -> Point {
        self.offsets.get(at).copied().unwrap_or(Point::ZERO)
    }

    /// What transform node `at` does now.
    pub fn live_transform(&self, at: usize) -> LiveTransform {
        self.live.get(at).copied().unwrap_or(LiveTransform::Affine([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]))
    }

    pub fn clip(&self, at: usize) -> Option<ClipValue> {
        self.clips.get(at).copied()
    }

    pub fn opacity(&self, at: usize) -> f32 {
        self.opacities.get(at).copied().unwrap_or(1.0)
    }

    fn transform_at(&self, key: Option<PropertyNodeKey>) -> Option<usize> {
        Some(self.index.props.transform(key?)?.0 as usize)
    }

    /// The matrix from the space of transform `key` to the placement's.
    pub fn space(&self, key: Option<PropertyNodeKey>) -> Mat4 {
        *self.space_of(self.transform_at(key))
    }

    fn space_of(&self, at: Option<usize>) -> &Mat4 {
        at.and_then(|at| self.world.get(at)).unwrap_or(&IDENTITY4)
    }

    fn visible_space(&self, key: Option<PropertyNodeKey>) -> Option<&Mat4> {
        let at = self.transform_at(key);
        if at.is_some_and(|i| self.turned.get(i).copied().unwrap_or(false)) { return None; }
        Some(self.space_of(at))
    }

    /// Whether content under transform `key` is turned away with its back hidden.
    pub fn turned_away(&self, key: Option<PropertyNodeKey>) -> bool {
        self.visible_space(key).is_none()
    }

    /// `bounds` inside the clips from `from` up to (not including) `until`. `None` is unbounded.
    fn narrowed(&self, mut bounds: Option<Rect>, mut from: Option<u32>, until: Option<u32>) -> Option<Rect> {
        let tree = &*self.scene.property_tree;
        while let Some(at) = from.filter(|at| Some(*at) != until) {
            let Some(node) = tree.clips.get(at as usize) else { break };
            // A clip that crosses the eye has no finite image and narrows nothing.
            if let Some(clip) = projected_bounds(self.space_of(node.transform.map(|t| t.0 as usize)), self.clips[at as usize].rect) {
                bounds = Some(bounds.map_or(clip, |b| intersect(b, clip)));
            }
            from = node.parent.map(|p| p.0);
        }
        bounds
    }

    /// Where `block`'s ink can show, in the placement's space; `None` when nothing bounds it.
    /// A filter above the block widens its ink by all the filter can spread, with no cutoff;
    /// one with no such distance leaves the block unbounded under the clips above the filter.
    pub fn block_view_bounds(&self, block: &PaintBlock) -> Option<Rect> {
        self.block_bounds_in(block, self.space_of(self.transform_at(block.property.transform)))
    }

    fn block_bounds_in(&self, block: &PaintBlock, space: &Mat4) -> Option<Rect> {
        let tree = &*self.scene.property_tree;
        let props = &self.index.props;
        let mut bounds = (block.local_bounds != UNBOUNDED_INK)
            .then(|| projected_bounds(space, block.local_bounds))
            .flatten();
        let mut clip = block.property.clip.and_then(|key| props.clip(key)).map(|c| c.0);
        let mut effect = block.property.effect.and_then(|key| props.effect(key)).map(|e| e.0);
        while let Some(node) = effect.and_then(|at| tree.effects.get(at as usize)) {
            if !node.value.filters.is_empty() {
                // Clips inside the group cut its input; the filter then spreads what is left.
                let outside = node.clip.map(|c| c.0);
                bounds = self.narrowed(bounds, clip, outside);
                clip = outside;
                let spread = filter_reach(&node.value.filters).zip(stretch(self.space_of(node.transform.map(|t| t.0 as usize))));
                bounds = bounds.zip(spread).and_then(|(b, (reach, stretch))| inflate(b, reach * stretch));
            }
            effect = node.parent.map(|p| p.0);
        }
        self.narrowed(bounds, clip, None)
    }

    /// Which blocks a painter of `view` (a rectangle of the placement) needs, in paint order:
    /// every block whose ink can show there, and everything under a showing backdrop filter
    /// that the filter reads, followed backwards through the paint order.
    pub fn visible_blocks(&self, view: Rect) -> Vec<bool> {
        let mut show = vec![false; self.scene.blocks.len()];
        self.visit_visible(view, |at| show[at] = true);
        show
    }

    /// Just the showing block indices in paint order. A scroll can carry
    /// this sparse selection directly into the painter and retain its ink.
    pub fn visible_block_indices(&self, view: Rect) -> Vec<usize> {
        let mut visible = Vec::new();
        self.visit_visible(view, |at| visible.push(at));
        visible.reverse();
        visible
    }

    fn visit_visible(&self, view: Rect, mut show: impl FnMut(usize)) {
        let blocks = &self.scene.blocks;
        // The output of one backdrop can be the input of another even
        // when their overlap lies entirely outside the viewport.
        let mut needs: Vec<Rect> = Vec::new();
        let mut unbounded = false;
        let mut backdrops = self.index.backdrops.iter().rev().peekable();
        self.visit_candidates(view, |at| {
            let block = &blocks[at];
            let Some(space) = self.visible_space(block.property.transform) else { return };
            if unbounded { show(at); return; }
            let bounds = self.block_bounds_in(block, space);
            let shows = |r: Rect| bounds.is_none_or(|b| b.width > 0.0 && b.height > 0.0 && b.intersects(r));
            if !shows(view) && !needs.iter().copied().any(shows) { return; }
            show(at);
            while let Some(backdrop) = backdrops.next_if(|b| b.block as usize >= at) {
                if backdrop.block as usize != at { continue; }
                let Some((rect, (reach, stretch))) = backdrop.rect.and_then(|r| projected_bounds(space, r))
                    .zip(backdrop.reach.zip(stretch(space))) else { unbounded = true; break };
                // An outer effect can spread a backdrop's output beyond
                // its own rectangle. Retain its full input in that case.
                let output = if block.property.effect.is_some() { rect } else {
                    let Some(output) = std::iter::once(view).chain(needs.iter().copied())
                        .filter(|&r| rect.intersects(r)).map(|r| intersect(rect, r)).reduce(crate::mask::union)
                        else { continue };
                    output
                };
                let Some(read) = inflate(output, reach * stretch) else { unbounded = true; break };
                needs.push(read);
            }
        });
    }

    pub(crate) fn visit_candidates(&self, view: Rect, mut check: impl FnMut(usize)) {
        let count = self.scene.blocks.len();
        match &self.index.rows {
            Some(rows) => rows.visit(1, &self.world, view, count, &mut check),
            None => (0..count).rev().for_each(check),
        }
    }

    /// Whether `point` (in the placement's space) is inside every clip from `key` up.
    fn inside_clips(&self, key: Option<PropertyNodeKey>, point: Point) -> bool {
        let tree = &*self.scene.property_tree;
        let mut at = key.and_then(|key| self.index.props.clip(key)).map(|c| c.0);
        while let Some((node, value)) = at.and_then(|at| Some((tree.clips.get(at as usize)?, self.clips.get(at as usize)?))) {
            let inside = unproject(self.space_of(node.transform.map(|t| t.0 as usize)), point)
                .is_some_and(|(p, _)| rounded_contains(value.rect, value.radii, p));
            if !inside { return false; }
            at = node.parent.map(|p| p.0);
        }
        true
    }

    /// `point` in the space of `block`, when the block can be hit there.
    fn into_block(&self, block: &PaintBlock, point: Point) -> Option<Point> {
        let space = self.visible_space(block.property.transform)?;
        if !self.inside_clips(block.property.clip, point) { return None; }
        unproject(space, point).map(|(p, _)| p)
    }

    /// What block `at` has under `point`, topmost first. Inside a 3D rendering context the
    /// nearer plane is on top, as its planes are split and sorted when painted.
    fn block_hits(&self, at: u32, point: Point) -> Vec<SceneHit> {
        let Some(block) = self.scene.blocks.get(at as usize) else { return Vec::new() };
        let Some(start) = self.into_block(block, point) else { return Vec::new() };
        #[derive(Clone, Copy)]
        struct At {
            p: Point,
            inside: bool,
            depth: Option<f64>,
            /// The 3D context being painted: its first item and the point in its space.
            scene: Option<(u32, Point)>,
        }
        /// Carries the point onto a plane of the context, unless the plane cannot be hit there.
        fn onto_plane(cur: &mut At, matrix: &[f32; 16], backface_hidden: bool, from: Point) {
            let m: Mat4 = matrix.map(f64::from);
            match unproject(&m, from).filter(|_| !(backface_hidden && shows_back(&m))) {
                Some((p, depth)) => (cur.p, cur.depth) = (p, Some(depth)),
                None => cur.inside = false,
            }
        }
        let mut cur = At { p: start, inside: true, depth: None, scene: None };
        let mut stack: Vec<At> = Vec::new();
        let mut found: Vec<(u32, Option<f64>, SceneHit)> = Vec::new();
        let exempt = |surface: SurfaceId| self.scene.embedded_surfaces.iter().any(|placed| placed.surface_id == surface && placed.hit_test_exempt);
        for (item_at, item) in block.items.iter().enumerate() {
            let item_at = item_at as u32;
            match item {
                DisplayItem::PushTransform(m) => {
                    stack.push(cur);
                    match invert_affine(m, cur.p) {
                        Some(p) => cur.p = p,
                        None => cur.inside = false,
                    }
                }
                DisplayItem::PushTransform3D(t) => {
                    stack.push(cur);
                    let from = cur.p;
                    onto_plane(&mut cur, &t.matrix, t.backface_hidden, from);
                }
                DisplayItem::PushScene3D => {
                    stack.push(cur);
                    cur.scene = Some((item_at, cur.p));
                }
                DisplayItem::BeginPlane3D(data) => {
                    stack.push(cur);
                    let from = cur.scene.map_or(cur.p, |(_, p)| p);
                    onto_plane(&mut cur, &data.matrix, data.backface_hidden, from);
                }
                DisplayItem::PushClip { rect, radii } => {
                    stack.push(cur);
                    cur.inside &= rounded_contains(*rect, *radii, cur.p);
                }
                DisplayItem::PushClipShape(shape) => {
                    stack.push(cur);
                    cur.inside &= crate::shape_contains(shape, cur.p);
                }
                DisplayItem::PushSvgClipPath(_) | DisplayItem::PushMask { .. } | DisplayItem::PushSvgMask(_) => stack.push(cur),
                // What follows draws the mask, not content.
                DisplayItem::MaskSource { .. } => cur.inside = false,
                DisplayItem::PopTransform | DisplayItem::PopTransform3D | DisplayItem::PopScene3D | DisplayItem::EndPlane3D
                | DisplayItem::PopClip | DisplayItem::PopMask => cur = stack.pop().unwrap_or(cur),
                &DisplayItem::SurfaceHitRegion { surface_id, rect, radii } | &DisplayItem::EmbedSurface { surface_id, rect, clip_radii: radii } => {
                    if cur.inside && rounded_contains(rect, radii, cur.p) && !exempt(surface_id) {
                        let hit = SceneHit { block: at, item: item_at, block_id: block.block_id, surface: surface_id, local: cur.p };
                        found.push((cur.scene.map_or(item_at, |(first, _)| first), cur.depth, hit));
                    }
                }
                _ => {}
            }
        }
        // Later paint is on top; inside one 3D context, the nearer plane.
        found.sort_by(|(group_a, depth_a, a), (group_b, depth_b, b)| {
            group_b.cmp(group_a)
                .then(depth_b.partial_cmp(depth_a).unwrap_or(std::cmp::Ordering::Equal))
                .then(b.item.cmp(&a.item))
        });
        found.into_iter().map(|(_, _, hit)| hit).collect()
    }

    /// Everything under `point` (in the placement's space) that routes input, topmost first.
    /// The scene is walked from its last block back and only as far as the caller reads.
    pub fn hits(&self, point: Point) -> impl Iterator<Item = SceneHit> + '_ {
        self.index.routed.iter().rev().flat_map(move |&at| self.block_hits(at, point))
    }

    /// The topmost thing under `point` that `exclude` does not skip: what is under the
    /// things a caller has already seen, with no copy of the scene.
    pub fn hit_excluding(&self, point: Point, mut exclude: impl FnMut(&SceneHit) -> bool) -> Option<SceneHit> {
        self.hits(point).find(|hit| !exclude(hit))
    }

    fn wheel_delta(&self, node: &ScrollNode, point: Point, delta: Point) -> Option<Point> {
        let space = self.space_of(node.transform.map(|t| t.0 as usize));
        wheel_delta(space, point, delta)
    }

    /// One px along each placement axis in the scrollport's space. A partial
    /// wheel can cross a transformed boundary without hit-testing again.
    pub fn wheel_axes(&self, key: ScrollKey, point: Point) -> Option<[Point; 2]> {
        let node = self.scene.property_tree.scrolls.get(self.index.props.scroll(key)?.0 as usize)?;
        wheel_axes(self.space_of(node.transform.map(|t| t.0 as usize)), point)
    }

    /// Skip only ports that pass this entire wheel to their parent. A port at
    /// an edge with overscroll containment still owns the corresponding axis.
    fn wheel_target(&self, mut scroll: Option<u32>, point: Point, delta: Point) -> Option<u32> {
        while let Some(at) = scroll {
            let Some(node) = self.scene.property_tree.scrolls.get(at as usize) else { break };
            let Some(parent) = node.parent else { break };
            let Some(d) = self.wheel_delta(node, point, delta) else { break };
            let pos = self.scroll_offset(at as usize);
            let range = node.wheel_range();
            let takes = |d: f32, at, lo, hi, chain: bool| d != 0. && (!chain || if d > 0. { at < hi } else { at > lo });
            if d == Point::ZERO || takes(d.x, pos.x, range.min.x, range.max.x, node.wheel[0].chains()) || takes(d.y, pos.y, range.min.y, range.max.y, node.wheel[1].chains()) {
                break;
            }
            scroll = Some(parent.0);
        }
        scroll
    }

    /// A scrollport sits under its first block. Its own overflow clip
    /// precedes the scroll transform, unlike clips of the block's children.
    fn inside_port(&self, node: &ScrollNode, first: &PaintBlock, point: Point) -> bool {
        let transform = node.transform.map(|t| t.0 as usize);
        if transform.is_some_and(|at| self.turned.get(at) == Some(&true)) { return false; }
        if !unproject(self.space_of(transform), point).is_some_and(|(p, _)| node.container.contains(p)) { return false; }
        if node.parent.is_none() { return true; }
        let mut clip = first.property.clip.and_then(|key| self.index.props.clip(key));
        while let Some(c) = clip.and_then(|id| self.scene.property_tree.clips.get(id.0 as usize)) {
            if c.transform == node.transform { return self.inside_clips(Some(c.key), point); }
            clip = c.parent;
        }
        true
    }

    /// A block's bounds say where its ink may be. Overlap is harmless if
    /// every possible hit would deliver the whole wheel to the same port.
    fn scroller_at(&self, point: Point, delta: Point, root: Option<u32>) -> (Option<u32>, bool) {
        let tree = &*self.scene.property_tree;
        // Content outside a scroll node goes with the root too. With no
        // other scrollport the whole paint order agrees, even over fixed ink.
        if tree.scrolls.len() == 1 && root == Some(0) { return (root, true); }
        let mut starts = self.index.scroll_starts.iter().peekable();
        let agrees = |a, b| a == b || self.wheel_target(a, point, delta) == self.wheel_target(b, point, delta);
        let mut above = None;
        let mut end = self.scene.blocks.len();
        for &(start, scroll) in self.index.scroll_runs.iter().rev() {
            let scroll = scroll.or(root);
            // Only a competing target needs another ink test. Long runs
            // scrolling together need at most one hit.
            if above.is_none_or(|top| !agrees(top, scroll)) && self.scene.blocks[start as usize..end].iter().rev().any(|block| {
                !block.items.is_empty() && self.into_block(block, point).is_some_and(|p| block.local_bounds.contains(p))
            }) {
                if let Some(top) = above { return (top, false); }
                above = Some(scroll);
            }
            end = start as usize;
            // A port and each ancestor first seen here begin at the run boundary.
            while let Some(&(_, scroll)) = starts.next_if(|(block, _)| *block == start) {
                let Some(node) = tree.scrolls.get(scroll as usize) else { continue };
                if self.inside_port(node, &self.scene.blocks[start as usize], point) {
                    let top = above.unwrap_or(Some(scroll));
                    return (top, agrees(top, Some(scroll)));
                }
            }
        }
        (above.unwrap_or(root), true)
    }

    /// Where a wheel of `delta` at `point` goes (both in the placement's space): whether the
    /// site hears of it, and the scroll containers it reaches, innermost first. Each step's
    /// delta is the wheel's in that container's own space, found by carrying both ends of the
    /// wheel's vector back through the container's transform, perspective included.
    pub fn wheel_route(&self, point: Point, delta: Point) -> WheelRoute {
        let tree = &*self.scene.property_tree;
        let mut handling = None;
        for region in self.scene.wheel_regions.iter() {
            let inside = self.inside_clips(region.property.clip, point)
                && unproject(&self.space(region.property.transform), point)
                    .is_some_and(|(p, _)| region.rect == UNBOUNDED_INK || region.rect.contains(p));
            if inside {
                match region.handling {
                    WheelHandling::SiteScroll => {
                        handling = Some(WheelHandling::SiteScroll);
                        break;
                    }
                    WheelHandling::Cancelable => handling = Some(WheelHandling::Cancelable),
                    WheelHandling::Observed => { handling.get_or_insert(WheelHandling::Observed); }
                }
            }
        }
        let root = tree.scrolls.iter().position(|node| node.parent.is_none()).map(|at| at as u32);
        let (scroll, settled) = self.scroller_at(point, delta, root);
        WheelRoute { handling, steps: self.wheel_steps(scroll, point, delta), site_targets: !settled }
    }

    /// The steps of a wheel that `from` and the containers around it keep, whatever is at
    /// `point` now.
    pub fn wheel_steps_from(&self, from: ScrollKey, point: Point, delta: Point) -> Vec<WheelStep> {
        self.wheel_steps(self.index.props.scroll(from).map(|at| at.0), point, delta)
    }

    fn wheel_steps(&self, mut scroll: Option<u32>, point: Point, delta: Point) -> Vec<WheelStep> {
        let tree = &*self.scene.property_tree;
        let mut steps = Vec::new();
        while let Some((at, node)) = scroll.and_then(|at| Some((at, tree.scrolls.get(at as usize)?))) {
            if let Some(delta) = self.wheel_delta(node, point, delta) {
                let held = self.index.held.get(at as usize).copied().unwrap_or(false);
                steps.push(WheelStep { scroll: node.key, delta, chain: node.wheel.map(|axis| axis.chains()), held });
            }
            scroll = node.parent.map(|p| p.0);
        }
        steps
    }

    /// Where the child surface `placed` is now.
    pub fn placed_surface(&self, placed: &EmbeddedSurfacePlacement) -> PlacedSurface {
        let space = self.space(placed.property.transform);
        let origin = translation(Point::new(placed.content_rect.x, placed.content_rect.y));
        let view = Rect::new(0.0, 0.0, self.scene.viewport.width, self.scene.viewport.height);
        let clip = placed.property.clip.and_then(|key| self.index.props.clip(key)).map(|c| c.0);
        let shown = self.narrowed(projected_bounds(&space, placed.content_rect), clip, None);
        PlacedSurface {
            transform_to_parent: mul4(&space, &origin).map(|v| v as f32),
            visible_clip_rect: shown.map_or(view, |r| intersect(r, view)),
        }
    }
}
