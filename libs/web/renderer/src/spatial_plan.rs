//! Spatial acceleration for [`crate::paint_plan`]: builds a balanced scope index
//! and 1D Y-interval BVH over a `DisplayList`'s root-level entries so [`plan_paint_indexed`]
//! visits only viewport-intersecting items in O(log N + N_visible), skipping offscreen
//! effect scopes that would otherwise force a full-document two-pass scan.
//!
//! Transparent wrappers do not collapse the index: the root uniform scale of a zoomed list and
//! tall plain `PushClip`s are peeled (see [`scopes`]), so their children stay separate entries.
#![forbid(unsafe_code)]

use crate::affine::Affine;
use crate::paint_plan::{is_empty, item_bounds, plan_full_into, plan_into, viewport_of, PaintPlanScratch, shape_bounds, PaintPlan, PlanEnv};
use crate::wt;
#[path = "spatial_scopes.rs"]
mod scopes;
use scopes::{Peeler, WrapperScope};

const BVH_THRESHOLD: usize = 32;
const BVH_LEAF: usize = 16;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Bounds {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl Bounds {
    const EMPTY: Self = Self {
        x0: f32::INFINITY,
        y0: f32::INFINITY,
        x1: f32::NEG_INFINITY,
        y1: f32::NEG_INFINITY,
    };
    const UNBOUNDED: Self = Self {
        x0: f32::NEG_INFINITY,
        y0: f32::NEG_INFINITY,
        x1: f32::INFINITY,
        y1: f32::INFINITY,
    };

    #[inline]
    fn is_empty(self) -> bool {
        !(self.x0 <= self.x1 && self.y0 <= self.y1)
    }

    #[inline]
    fn from_rect(r: wt::Rect) -> Self {
        if !(r.x.is_finite() && r.y.is_finite() && r.width.is_finite() && r.height.is_finite()) {
            return Self::UNBOUNDED;
        }
        if r.width < 0.0 || r.height < 0.0 {
            return Self::EMPTY;
        }
        Self { x0: r.x, y0: r.y, x1: r.x + r.width, y1: r.y + r.height }
    }

    #[inline]
    fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    #[inline]
    fn expand_xy(self, dx: f32, dy: f32) -> Self {
        if self.is_empty() {
            return self;
        }
        Self { x0: self.x0 - dx, y0: self.y0 - dy, x1: self.x1 + dx, y1: self.y1 + dy }
    }

    /// Closed-interval intersection: empty only when an input is or the result inverts.
    #[inline]
    fn intersect(self, other: Self) -> Self {
        let r = Self {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        };
        if self.is_empty() || other.is_empty() || r.is_empty() { Self::EMPTY } else { r }
    }

    #[inline]
    fn intersects_rect(self, r: wt::Rect) -> bool {
        if self.is_empty() {
            return false;
        }
        self.x1 >= r.x && self.x0 <= r.x + r.width && self.y1 >= r.y && self.y0 <= r.y + r.height
    }
}

#[derive(Clone, Copy, Debug)]
struct BvhNode {
    min_y: f32,
    max_y: f32,
    start: u32,
    end: u32,
    right: u32,
}

#[derive(Clone, Debug)]
struct IntervalBvh {
    nodes: Vec<BvhNode>,
}

impl IntervalBvh {
    fn build(entries: &[Entry]) -> Option<Self> {
        if entries.len() < BVH_THRESHOLD {
            return None;
        }
        let cap = (entries.len() / BVH_LEAF + 1) * 2 + 2;
        let mut nodes = Vec::with_capacity(cap);
        Self::build_node(entries, 0, entries.len(), &mut nodes);
        Some(Self { nodes })
    }

    fn build_node(entries: &[Entry], start: usize, end: usize, nodes: &mut Vec<BvhNode>) -> (f32, f32) {
        let idx = nodes.len();
        nodes.push(BvhNode {
            min_y: f32::INFINITY,
            max_y: f32::NEG_INFINITY,
            start: start as u32,
            end: end as u32,
            right: 0,
        });
        if end - start <= BVH_LEAF {
            let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
            for e in &entries[start..end] {
                if !e.bounds.is_empty() {
                    lo = lo.min(e.bounds.y0);
                    hi = hi.max(e.bounds.y1);
                }
            }
            nodes[idx].min_y = lo;
            nodes[idx].max_y = hi;
            return (lo, hi);
        }
        let mid = start + (end - start) / 2;
        let (l0, l1) = Self::build_node(entries, start, mid, nodes);
        let right = nodes.len() as u32;
        let (r0, r1) = Self::build_node(entries, mid, end, nodes);
        let (lo, hi) = (l0.min(r0), l1.max(r1));
        nodes[idx].min_y = lo;
        nodes[idx].max_y = hi;
        nodes[idx].right = right;
        (lo, hi)
    }

    #[inline]
    fn visit_y(&self, y0: f32, y1: f32, mut f: impl FnMut(usize)) {
        if !self.nodes.is_empty() {
            self.visit_rec(0, y0, y1, &mut f);
        }
    }

    fn visit_rec(&self, idx: usize, y0: f32, y1: f32, f: &mut impl FnMut(usize)) {
        let node = self.nodes[idx];
        if !(node.min_y <= node.max_y) || node.max_y < y0 || node.min_y > y1 {
            return;
        }
        if node.right == 0 {
            for i in node.start..node.end {
                f(i as usize);
            }
            return;
        }
        self.visit_rec(idx + 1, y0, y1, f);
        self.visit_rec(node.right as usize, y0, y1, f);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tag {
    Clip,
    Opacity,
    Transform,
    Scroll,
    Filter,
    Mask,
    Group,
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    start: usize,
    end: usize,
    bounds: Bounds,
    draw_count: usize,
    has_effects: bool,
    /// The innermost peeled scope the entry lies in (`0` = root body).
    scope: u32,
}

/// Ink governed by a scroll-dependent translation. It stays outside the static BVH.
#[derive(Clone, Debug)]
struct MovingBounds {
    item: usize,
    entry: usize,
    /// Ink before the translation and the root scale.
    local: Bounds,
    offset: wt::Point,
    /// The root scale the translation sits under: `1.0` unzoomed, `z` zoomed.
    scale: f32,
}

impl MovingBounds {
    fn intersects(&self, query: wt::Rect) -> bool {
        if self.local.is_empty() { return false; }
        let s = self.scale;
        // Translating the query instead of every ink rectangle changes rounding at
        // fractional edges. Include the rounding error in this broad-phase test.
        let axis = |lo: f32, hi: f32, offset: f32, a: f32, b: f32| {
            if !lo.is_finite() || !hi.is_finite() { return true; }
            let slop = ((lo.abs().max(hi.abs()) + offset.abs()) * s + a.abs().max(b.abs())) * (16.0 * f32::EPSILON);
            (lo + offset) * s - slop <= b && (hi + offset) * s + slop >= a
        };
        axis(self.local.x0, self.local.x1, self.offset.x, query.x, query.right())
            && axis(self.local.y0, self.local.y1, self.offset.y, query.y, query.bottom())
    }
}

fn translation(m: &[f32; 6]) -> bool {
    m[..4] == [1., 0., 0., 1.] && m[4].is_finite() && m[5].is_finite()
}

/// Precomputed spatial index for a [`wt::DisplayList`].
#[derive(Clone, Debug)]
pub struct DisplayListSpatialIndex {
    usable: bool,
    item_count: usize,
    /// When the entire list is wrapped in a single outermost `PushScroll`/`PopScroll`.
    root_scroll: Option<(usize, usize)>,
    /// Optional single outermost balanced uniform-scale `PushTransform` inside `root_scroll`
    /// (e.g., `zoomed_list`'s `[z, 0, 0, z, 0, 0]`).
    root_scale: Option<(usize, usize, f32)>,
    build_scroll: wt::Point,
    /// Scope 0 is implicit root; indices `1..=scopes.len()` are peeled tall `PushClip` scopes.
    scopes: Vec<WrapperScope>,
    entries: Vec<Entry>,
    bvh: Option<IntervalBvh>,
    total_draws: usize,
    /// Entries containing `PushTransform` (must be visited if root scroll changed in place).
    transform_entries: Vec<usize>,
    moving: Vec<MovingBounds>,
}

/// How far a filter's output reaches past its input, in the space `xf` maps to. The planner
/// scales sigma by each axis's length and adds one viewport px per stage; `const_pad_scale`
/// takes the constant pad into a space the root scale has yet to apply to.
fn filter_reach(ops: &[wt::FilterOp], xf: Affine, const_pad_scale: f32) -> (f32, f32) {
    let (sx, sy) = (xf.a.hypot(xf.c), xf.b.hypot(xf.d));
    let pad = 2.0 * const_pad_scale;
    let (mut dx, mut dy) = (0.0f32, 0.0f32);
    for op in ops {
        match op {
            wt::FilterOp::ColorMatrix(_) => {}
            wt::FilterOp::Blur(sigma) => {
                dx += sigma.abs() * 3.0 * sx + pad;
                dy += sigma.abs() * 3.0 * sy + pad;
            }
            wt::FilterOp::DropShadow { offset, blur, .. } => {
                dx += (xf.a * offset.x + xf.c * offset.y).abs() + blur.abs() * 3.0 * sx + pad;
                dy += (xf.b * offset.x + xf.d * offset.y).abs() + blur.abs() * 3.0 * sy + pad;
            }
        }
    }
    (dx, dy)
}

fn map_bounds(xf: Affine, r: wt::Rect) -> Bounds {
    if is_empty(r) {
        return Bounds::EMPTY;
    }
    if xf.is_singular() {
        return Bounds::EMPTY;
    }
    Bounds::from_rect(xf.map_bounds(r))
}

impl DisplayListSpatialIndex {
    /// Builds a spatial index over `list` in a single O(N) pass.
    pub fn build(list: &wt::DisplayList) -> Self {
        let len = list.items.len();
        let unusable = Self {
            usable: false,
            item_count: len,
            root_scroll: None,
            root_scale: None,
            build_scroll: wt::Point::ZERO,
            scopes: Vec::new(),
            entries: Vec::new(),
            bvh: None,
            total_draws: 0,
            transform_entries: Vec::new(),
            moving: Vec::new(),
        };
        if len == 0 {
            return unusable;
        }
        // Detect whether items[0..len-1] is a single balanced root PushScroll..PopScroll.
        let (root_scroll, build_scroll, body_start, body_end) = match list.items.first() {
            Some(wt::DisplayItem::PushScroll { offset, .. }) if len >= 2 => {
                // Verify the opening PushScroll only closes at `len - 1`.
                let mut depth = 0usize;
                let mut wraps_all = true;
                for (i, item) in list.items.iter().enumerate() {
                    match item {
                        wt::DisplayItem::PushScroll { .. } => depth += 1,
                        wt::DisplayItem::PopScroll => {
                            if depth == 0 {
                                return unusable;
                            }
                            depth -= 1;
                            if depth == 0 && i + 1 != len {
                                wraps_all = false;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if wraps_all && depth == 0 {
                    (Some((0, len - 1)), *offset, 1, len - 1)
                } else {
                    (None, wt::Point::ZERO, 0, len)
                }
            }
            _ => (None, wt::Point::ZERO, 0, len),
        };
        let root_scale = scopes::root_scale_of(&list.items, body_start, body_end);
        let (body_start, body_end) = if root_scale.is_some() { (body_start + 1, body_end - 1) } else { (body_start, body_end) };
        let zoom = root_scale.map_or(1.0, |(_, _, z)| z);
        let base_xf = Affine::from_array(scopes::scale_matrix(zoom));
        let mut peel = Peeler::new(&list.items, body_start, body_end);

        let mut entries = Vec::new();
        let mut transform_entries = Vec::new();
        let movable_root = root_scroll.is_some() && matches!(list.items[0], wt::DisplayItem::PushScroll { id: wt::ScrollId(0), .. });
        let mut moving = Vec::<MovingBounds>::new();
        let mut active: Option<usize> = None;
        let mut total_draws = 0usize;

        let mut stack: Vec<(Tag, Affine, (f32, f32), bool, Option<usize>)> = Vec::with_capacity(16);
        let mut cur_start = body_start;
        let mut cur_bounds = Bounds::EMPTY;
        let mut cur_draws = 0usize;
        let mut cur_effects = false;
        let mut cur_has_xf = false;
        let mut xf = base_xf;
        let mut filter_pad = (0.0f32, 0.0f32);
        let mut in_mask_source = false;

        for pos in body_start..body_end {
            let item = &list.items[pos];
            if stack.is_empty() {
                if peel.step(pos, item, base_xf) {
                    continue;
                }
                cur_start = pos;
                cur_bounds = Bounds::EMPTY;
                cur_draws = 0;
                cur_effects = false;
                cur_has_xf = false;
                xf = base_xf;
                filter_pad = (0.0, 0.0);
                in_mask_source = false;
            }
            use wt::DisplayItem::*;
            let mut ink = Bounds::EMPTY;
            let pad_scale = if active.is_some() { 1.0 / zoom } else { 1.0 };
            match item {
                PushClip { rect, .. } => {
                    stack.push((Tag::Clip, xf, filter_pad, in_mask_source, active));
                    ink = map_bounds(xf, *rect).expand_xy(filter_pad.0, filter_pad.1);
                }
                PushClipShape(shape) => {
                    cur_effects = true;
                    stack.push((Tag::Clip, xf, filter_pad, in_mask_source, active));
                    ink = map_bounds(xf, shape_bounds(shape)).expand_xy(filter_pad.0, filter_pad.1);
                }
                PushOpacity(_) => {
                    cur_effects = true;
                    stack.push((Tag::Opacity, xf, filter_pad, in_mask_source, active));
                }
                PushTransform(m) => {
                    cur_has_xf = true;
                    stack.push((Tag::Transform, xf, filter_pad, in_mask_source, active));
                    if movable_root && translation(m) {
                        let complex = active.is_some() || xf != base_xf || filter_pad != (0.0, 0.0);
                        active = Some(moving.len());
                        moving.push(MovingBounds { item: pos, entry: entries.len(),
                            local: if complex { Bounds::UNBOUNDED } else { Bounds::EMPTY },
                            offset: wt::Point::new(m[4], m[5]), scale: zoom });
                        xf = Affine::IDENTITY;
                    } else {
                        if let Some(i) = active { moving[i].local = Bounds::UNBOUNDED; }
                        xf = xf.then_inner(&Affine::from_array(*m));
                    }
                }
                PushScroll { offset, .. } => {
                    stack.push((Tag::Scroll, xf, filter_pad, in_mask_source, active));
                    if let Some(i) = active { moving[i].local = Bounds::UNBOUNDED; }
                    xf = xf.then_inner(&Affine::translation(-offset.x, -offset.y));
                }
                PushFilter { bounds, ops } => {
                    cur_effects = true;
                    stack.push((Tag::Filter, xf, filter_pad, in_mask_source, active));
                    let (dx, dy) = filter_reach(ops, xf, pad_scale);
                    filter_pad = (filter_pad.0 + dx, filter_pad.1 + dy);
                    ink = map_bounds(xf, *bounds).expand_xy(filter_pad.0, filter_pad.1);
                }
                PushMask { bounds } => {
                    cur_effects = true;
                    stack.push((Tag::Mask, xf, filter_pad, in_mask_source, active));
                    ink = map_bounds(xf, *bounds).expand_xy(filter_pad.0, filter_pad.1);
                }
                MaskSource { .. } => {
                    if stack.last().is_some_and(|(t, ..)| *t == Tag::Mask) {
                        in_mask_source = true;
                    }
                }
                PushGroup { blend, isolate } => {
                    if *isolate || *blend != wt::BlendMode::Normal {
                        cur_effects = true;
                    }
                    stack.push((Tag::Group, xf, filter_pad, in_mask_source, active));
                }
                PopClip | PopOpacity | PopTransform | PopScroll | PopFilter | PopMask | PopGroup => {
                    let expected = match item {
                        PopClip => Tag::Clip,
                        PopOpacity => Tag::Opacity,
                        PopTransform => Tag::Transform,
                        PopScroll => Tag::Scroll,
                        PopFilter => Tag::Filter,
                        PopMask => Tag::Mask,
                        PopGroup => Tag::Group,
                        _ => unreachable!(),
                    };
                    let Some((tag, prev_xf, prev_pad, prev_src, prev_active)) = stack.pop() else {
                        return unusable;
                    };
                    if tag != expected {
                        return unusable;
                    }
                    xf = prev_xf;
                    filter_pad = prev_pad;
                    in_mask_source = prev_src;
                    active = prev_active;
                }
                BackdropFilter { rect, ops, .. } => {
                    cur_effects = true;
                    let (dx, dy) = filter_reach(ops, xf, pad_scale);
                    ink = map_bounds(xf, *rect).expand_xy(filter_pad.0 + dx, filter_pad.1 + dy);
                }
                // The GPU planner handles these scopes, whose ink this index does not model.
                PushSvgMask { .. } | PushSvgFilter { .. } | PushSvgClipPath { .. } | PushScene3D
                | PushTransform3D { .. } | BeginPlane3D { .. } | EndPlane3D | PopTransform3D | PopScene3D => return unusable,
                draw => {
                    if let Some(local) = item_bounds(draw) {
                        if !in_mask_source {
                            cur_draws += 1;
                            total_draws += 1;
                        }
                        ink = map_bounds(xf, local).expand_xy(filter_pad.0, filter_pad.1);
                    }
                }
            }
            if let Some(i) = active { moving[i].local = moving[i].local.union(ink); }
            else { cur_bounds = cur_bounds.union(ink); }
            if stack.is_empty() {
                let entry_idx = entries.len();
                if cur_has_xf {
                    transform_entries.push(entry_idx);
                }
                let scope = peel.current();
                if scope != 0 {
                    cur_bounds = scopes::clip_to_scope(cur_bounds, peel.bounds(scope));
                }
                entries.push(Entry {
                    start: cur_start,
                    end: pos,
                    bounds: cur_bounds,
                    draw_count: cur_draws,
                    has_effects: cur_effects,
                    scope,
                });
            }
        }
        if !stack.is_empty() || !peel.finished() {
            return unusable;
        }
        let bvh = IntervalBvh::build(&entries);
        Self {
            usable: true,
            item_count: len,
            root_scroll,
            root_scale,
            build_scroll,
            scopes: peel.scopes,
            entries,
            bvh,
            total_draws,
            transform_entries,
            moving,
        }
    }

    /// After structural validation, refresh only the translations. Static bounds,
    /// entry ranges and the BVH keep their original allocations and contents.
    pub fn apply_scroll_update(&mut self, scroll: wt::Point, items: &[wt::DisplayItem]) {
        self.build_scroll = scroll;
        for part in &mut self.moving {
            let wt::DisplayItem::PushTransform(m) = &items[part.item] else { unreachable!() };
            part.offset = wt::Point::new(m[4], m[5]);
        }
    }

    /// True when [`Self::apply_scroll_update`] can take `items` as they are, checked in
    /// O(1 + moving): the root wrappers are where they were, and every scroll-dependent
    /// translation is still a finite pure translation. A caller that knows the structure is
    /// unchanged (the same structure generation) skips [`can_reuse_for_scroll_update`].
    pub fn can_fast_apply_scroll_update(&self, items: &[wt::DisplayItem]) -> bool {
        use wt::DisplayItem::*;
        if !self.usable || self.item_count != items.len() {
            return false;
        }
        let Some((open, close)) = self.root_scroll else { return false };
        if !matches!(items[open], PushScroll { id: wt::ScrollId(0), .. }) || !matches!(items[close], PopScroll) {
            return false;
        }
        if let Some((open, close, z)) = self.root_scale {
            if !matches!(&items[open], PushTransform(m) if *m == scopes::scale_matrix(z)) || !matches!(items[close], PopTransform) {
                return false;
            }
        }
        self.moving.iter().all(|part| matches!(&items[part.item], PushTransform(m) if translation(m)))
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Peeled tall clips.
    pub fn scope_count(&self) -> usize {
        self.scopes.len()
    }
}

/// True if an index for `prev` can be used for `next`. Compare complete payloads
/// between the tracked positions, including nested strings, paths and gradients.
pub fn can_reuse_for_scroll_update(prev: &wt::DisplayList, next: &wt::DisplayList, index: &DisplayListSpatialIndex) -> bool {
    if prev.items.len() != next.items.len() || prev.viewport != next.viewport || prev.background != next.background
        || prev.content_size != next.content_size || index.item_count != prev.items.len() || index.root_scroll.is_none() {
        return false;
    }
    let root = |list: &wt::DisplayList| match list.items.first() {
        Some(wt::DisplayItem::PushScroll { id: wt::ScrollId(0), offset }) => Some(*offset),
        _ => None,
    };
    let (Some(old), Some(new)) = (root(prev), root(next)) else { return false };
    if old != index.build_scroll || old == new { return false; }
    let mut start = 1;
    for part in &index.moving {
        let pos = part.item;
        if prev.items[start..pos] != next.items[start..pos]
            || !matches!(&next.items[pos], wt::DisplayItem::PushTransform(m) if translation(m)) {
            return false;
        }
        start = pos + 1;
    }
    prev.items[start..] == next.items[start..]
}

/// Plans `list` using a precomputed [`DisplayListSpatialIndex`] in O(log N + N_visible).
/// Produces the exact same `PaintPlan` (`ops`, `layers`, and `stats`) as [`plan_paint_with`].
pub fn plan_paint_indexed<'a>(
    list: &'a wt::DisplayList,
    index: &DisplayListSpatialIndex,
    env: PlanEnv,
) -> PaintPlan<'a> {
    plan_windowed(list, index, viewport_of(list), env)
}

pub fn plan_windowed<'a>(list: &'a wt::DisplayList, index: &DisplayListSpatialIndex, viewport: wt::Rect, env: PlanEnv) -> PaintPlan<'a> {
    let mut scratch = PaintPlanScratch::default();
    plan_windowed_into(list, index, viewport, env, &mut scratch);
    scratch.into_borrowed(list)
}

pub fn plan_windowed_into(list: &wt::DisplayList, index: &DisplayListSpatialIndex, viewport: wt::Rect, env: PlanEnv, scratch: &mut PaintPlanScratch) {
    if !index.usable || index.item_count != list.items.len() || is_empty(viewport) {
        return plan_full_into(list, viewport, env, scratch);
    }
    let current_scroll = match index.root_scroll {
        Some((open_idx, _)) => match list.items.get(open_idx) {
            Some(wt::DisplayItem::PushScroll { offset, .. }) => *offset,
            _ => return plan_full_into(list, viewport, env, scratch),
        },
        None => wt::Point::ZERO,
    };
    if let Some((open_idx, _, z)) = index.root_scale {
        if !matches!(list.items.get(open_idx), Some(wt::DisplayItem::PushTransform(m)) if *m == scopes::scale_matrix(z)) {
            return plan_full_into(list, viewport, env, scratch);
        }
    }
    let query_rect = wt::Rect::new(viewport.x + current_scroll.x, viewport.y + current_scroll.y, viewport.width, viewport.height);
    let scroll_changed = current_scroll != index.build_scroll;

    let marks = &mut scratch.scope_marks;
    marks.clear();
    marks.extend(index.scopes.iter().map(|s| s.always_emit_if_visible && scopes::scope_visible(s.bounds, query_rect)));
    let hit_indices = &mut scratch.hits;
    hit_indices.clear();
    if let Some(bvh) = &index.bvh {
        bvh.visit_y(query_rect.y, query_rect.bottom(), |idx| {
            if index.entries[idx].bounds.intersects_rect(query_rect) {
                hit_indices.push(idx);
            }
        });
    } else {
        for (idx, e) in index.entries.iter().enumerate() {
            if e.bounds.intersects_rect(query_rect) {
                hit_indices.push(idx);
            }
        }
    }
    let static_hits = hit_indices.len();
    if scroll_changed {
        // Compatibility with callers that change a list in place without installing an update.
        hit_indices.extend_from_slice(&index.transform_entries);
    } else {
        for part in &index.moving {
            // Everything under a clip that is off screen is culled, wherever it moves.
            let scope = index.entries[part.entry].scope;
            if scope != 0 && !marks[scope as usize - 1] { continue; }
            if part.intersects(query_rect) { hit_indices.push(part.entry); }
        }
    }
    if hit_indices.len() != static_hits {
        hit_indices.sort_unstable();
        hit_indices.dedup();
    }
    scopes::mark_scopes(index, hit_indices, marks);

    let mut ranges = std::mem::take(&mut scratch.ranges);
    ranges.clear();
    let (mut visited_draws, mut two_pass) = (0usize, false);
    for &idx in scratch.hits.iter() {
        let e = index.entries[idx];
        visited_draws += e.draw_count;
        two_pass |= e.has_effects;
    }
    scopes::emit_ranges(index, &scratch.hits, &scratch.scope_marks, &mut ranges);
    let skipped_draws = index.total_draws.saturating_sub(visited_draws);
    plan_into(list, viewport, Some(&ranges), two_pass, skipped_draws, env, scratch);
    scratch.ranges = ranges;
}

#[cfg(test)]
#[path = "spatial_plan_tests.rs"]
mod tests;
