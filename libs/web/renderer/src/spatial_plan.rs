//! Spatial acceleration for [`crate::paint_plan`]: builds a balanced scope index
//! and 1D Y-interval BVH over a `DisplayList`'s root-level entries so [`plan_paint_indexed`]
//! visits only viewport-intersecting items in O(log N + N_visible), skipping offscreen
//! effect scopes that would otherwise force a full-document two-pass scan.
//!
//! Transparent wrappers do not collapse the index: the root uniform scale of a zoomed list and
//! tall plain `PushClip`s are peeled (see [`scopes`]), so their children stay separate entries.
#![forbid(unsafe_code)]

use crate::affine::Affine;
use crate::paint_plan::{has_radii, is_empty, item_bounds_memo, plan_full_into, plan_into, shape_bounds, stretches_corners,
    viewport_of, PaintPlan, PaintPlanScratch, PlanEnv, TextBoundsMemo};
use crate::wt;
use std::collections::HashMap;
use std::sync::Arc;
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
    fn build<T>(entries: &[T], bounds: fn(&T) -> Bounds) -> Option<Self> {
        if entries.len() < BVH_THRESHOLD {
            return None;
        }
        let cap = (entries.len() / BVH_LEAF + 1) * 2 + 2;
        let mut nodes = Vec::with_capacity(cap);
        Self::build_node(entries, bounds, 0, entries.len(), &mut nodes);
        Some(Self { nodes })
    }

    fn build_node<T>(entries: &[T], bounds: fn(&T) -> Bounds, start: usize, end: usize, nodes: &mut Vec<BvhNode>) -> (f32, f32) {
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
                let b = bounds(e);
                if !b.is_empty() {
                    lo = lo.min(b.y0);
                    hi = hi.max(b.y1);
                }
            }
            nodes[idx].min_y = lo;
            nodes[idx].max_y = hi;
            return (lo, hi);
        }
        let mid = start + (end - start) / 2;
        let (l0, l1) = Self::build_node(entries, bounds, start, mid, nodes);
        let right = nodes.len() as u32;
        let (r0, r1) = Self::build_node(entries, bounds, mid, end, nodes);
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
    Scene3D,
    Plane3D,
    Transform3D,
    Scroll,
    Filter,
    Mask,
    Group,
    /// From `SetImageRendering { pixelated: true }` to the one that resets it.
    Pixelated,
}

impl Tag {
    fn closing(item: &wt::DisplayItem) -> Option<Self> {
        use wt::DisplayItem::*;
        Some(match item {
            PopClip => Self::Clip,
            PopOpacity => Self::Opacity,
            PopTransform => Self::Transform,
            PopScene3D => Self::Scene3D,
            EndPlane3D => Self::Plane3D,
            PopTransform3D => Self::Transform3D,
            PopScroll => Self::Scroll,
            PopFilter => Self::Filter,
            PopMask => Self::Mask,
            PopGroup => Self::Group,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    start: usize,
    end: usize,
    bounds: Bounds,
    draw_count: usize,
    has_effects: bool,
    rounded_clip: bool,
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
    /// Most blur/shadow stages on any path, including enclosing filters.
    max_filter_stages: usize,
    svg_filters: Option<Arc<Vec<FilterPlacement>>>,
}

/// Filter definitions arrive independently of the display list. Index only the
/// extra output they can generate, retaining the ordinary BVH for source ink.
#[derive(Debug)]
struct FilterPlacement {
    item: usize,
    entry: usize,
    moving: Option<usize>,
    xf: Affine,
    pad: (f32, f32),
}

#[derive(Default)]
pub(crate) struct FilterIndex {
    placements: Option<Arc<Vec<FilterPlacement>>>,
    sources: HashMap<wt::SvgHandle, Option<u64>>,
    entries: Vec<(usize, Bounds)>,
    moving: Vec<(usize, Bounds)>,
    bvh: Option<IntervalBvh>,
    edge: f32,
}

impl FilterIndex {
    pub(crate) fn current(&self, resources: Option<&crate::WebResourceStore>) -> bool {
        self.sources.iter().all(|(&id, &generation)| resources.and_then(|r| r.svg(id)).map(|svg| svg.generation) == generation)
    }

    fn visit(&mut self, list: &wt::DisplayList, index: &DisplayListSpatialIndex, resources: Option<&crate::WebResourceStore>,
        edge: f32, query: wt::Rect, hits: &mut Vec<usize>) {
        let Some(placements) = &index.svg_filters else {
            if self.placements.is_some() { *self = Self::default(); }
            return;
        };
        if self.edge != edge || !self.placements.as_ref().is_some_and(|p| Arc::ptr_eq(p, placements)) || !self.current(resources) {
            self.placements = Some(placements.clone());
            self.edge = edge;
            self.sources.clear();
            self.entries.clear();
            self.moving.clear();
            for p in placements.iter() {
                let wt::DisplayItem::PushSvgFilter(filter) = &list.items[p.item] else { continue };
                let source = resources.and_then(|r| r.svg(filter.svg));
                self.sources.insert(filter.svg, source.map(|svg| svg.generation));
                let pixel = p.moving.map_or(edge, |i| edge / index.moving[i].scale);
                let Some(bounds) = p.output(filter, source, pixel) else { continue };
                if let Some(i) = p.moving {
                    self.moving.push((i, bounds));
                } else {
                    let scope = index.entries[p.entry].scope;
                    let ink = if scope == 0 { bounds } else { scopes::clip_to_scope(bounds, index.scopes[scope as usize - 1].bounds) };
                    self.entries.push((p.entry, ink));
                }
            }
            self.bvh = IntervalBvh::build(&self.entries, |e| e.1);
        }
        let mut visit = |i: usize| {
            let (entry, bounds) = self.entries[i];
            if bounds.intersects_rect(query) { hits.push(entry); }
        };
        match &self.bvh {
            Some(bvh) => bvh.visit_y(query.y, query.bottom(), visit),
            None => (0..self.entries.len()).for_each(&mut visit),
        }
        for &(i, local) in &self.moving {
            let part = MovingBounds { local, ..index.moving[i] };
            if part.intersects(query) { hits.push(part.entry); }
        }
    }
}

impl FilterPlacement {
    /// The last URL clips the whole graph to its filter region. Only CSS
    /// operations after it can extend that region. No primitive lowering here.
    fn output(&self, filter: &wt::SvgFilterData, source: Option<&crate::WebSvg>, pixel: f32) -> Option<Bounds> {
        use makepad_svg::filter::{parse_filter_list, SvgFilterStep};
        use makepad_web_paint::software::{css_filter_op_to_ops, svg_filter_region};
        let b = filter.bbox;
        let bbox = wt::Rect::new(0., 0., b.width, b.height);
        let basis = (filter.bounds.width, filter.bounds.height);
        let xf = self.xf.then_inner(&Affine::translation(b.x, b.y));
        let (mut dx, mut dy) = self.pad;
        for step in parse_filter_list(&filter.filter, (0., 0., 0., 1.)).into_iter().rev() {
            let region = match step {
                SvgFilterStep::Css { op, .. } => {
                    let pad = filter_reach(&css_filter_op_to_ops(op), xf, pixel);
                    dx += pad.0;
                    dy += pad.1;
                    continue;
                }
                SvgFilterStep::Url(id) => svg_filter_region(source?.doc.defs.filter_defs.get(&id)?, bbox, basis),
                SvgFilterStep::DataUrl { svg_src, id } => {
                    let doc = makepad_svg::parse_svg_with(&svg_src, &makepad_svg::SvgParseOptions::web()).ok()?;
                    svg_filter_region(doc.defs.filter_defs.get(&id)?, bbox, basis)
                }
            };
            return Some(map_bounds(xf, region).expand_xy(dx + pixel, dy + pixel));
        }
        None
    }
}

/// Padding already included in indexed bounds, in committed viewport pixels per stage.
const FILTER_PAD: f32 = 2.;

/// How far a filter's output reaches past its input, in the space `xf` maps to. The planner
/// scales sigma by each axis's length and adds one viewport px per stage. `const_pad_scale`
/// takes the constant pad into a space the root scale has yet to apply to.
fn filter_reach(ops: &[wt::FilterOp], xf: Affine, const_pad_scale: f32) -> (f32, f32, usize) {
    let (sx, sy) = (xf.a.hypot(xf.c), xf.b.hypot(xf.d));
    let pad = FILTER_PAD * const_pad_scale;
    let (mut dx, mut dy, mut stages) = (0.0f32, 0.0f32, 0);
    for op in ops {
        match op {
            wt::FilterOp::ColorMatrix(_) => continue,
            wt::FilterOp::Blur(sigma) => {
                dx += sigma.abs() * 3.0 * sx + pad;
                dy += sigma.abs() * 3.0 * sy + pad;
            }
            wt::FilterOp::DropShadow { offset, blur, .. } => {
                dx += (xf.a * offset.x + xf.c * offset.y).abs() + blur.abs() * 3.0 * sx + pad;
                dy += (xf.b * offset.x + xf.d * offset.y).abs() + blur.abs() * 3.0 * sy + pad;
            }
        }
        stages += 1;
    }
    (dx, dy, stages)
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
            max_filter_stages: 0,
            svg_filters: None,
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

        // At most an entry per item, which most flat pages come close to.
        let mut entries = Vec::with_capacity(body_end - body_start);
        let mut transform_entries = Vec::new();
        let movable_root = root_scroll.is_some() && matches!(list.items[0], wt::DisplayItem::PushScroll { id: wt::ScrollId(0), .. });
        let mut moving = Vec::<MovingBounds>::new();
        let mut svg_filters = Vec::new();
        let mut active: Option<usize> = None;
        let mut total_draws = 0usize;

        let mut stack: Vec<(Tag, Affine, (f32, f32, usize), bool, Option<usize>)> = Vec::with_capacity(16);
        let mut cur_start = body_start;
        let mut cur_bounds = Bounds::EMPTY;
        let mut cur_draws = 0usize;
        let mut cur_effects = false;
        let mut rounded_clip = false;
        let mut cur_has_xf = false;
        let mut xf = base_xf;
        let mut filter_pad = (0.0f32, 0.0f32, 0);
        let mut max_filter_stages = 0;
        let mut in_mask_source = false;
        let mut text_memo = TextBoundsMemo::default();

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
                rounded_clip = false;
                cur_has_xf = false;
                xf = base_xf;
                filter_pad = (0.0, 0.0, 0);
                in_mask_source = false;
            }
            use wt::DisplayItem::*;
            let mut ink = Bounds::EMPTY;
            let pad_scale = if active.is_some() { 1.0 / zoom } else { 1.0 };
            match item {
                PushClip { rect, radii } => {
                    // A compositor transform can stretch a circular corner.
                    let rounded = has_radii(*radii);
                    rounded_clip |= rounded;
                    cur_effects |= !xf.is_axis_aligned() || (rounded && stretches_corners(xf));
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
                        let complex = active.is_some() || xf != base_xf || filter_pad.2 != 0;
                        active = Some(moving.len());
                        moving.push(MovingBounds { item: pos, entry: entries.len(),
                            local: if complex { Bounds::UNBOUNDED } else { Bounds::EMPTY },
                            offset: wt::Point::new(m[4], m[5]), scale: zoom });
                        // A complex part is already unbounded. Keep its outer
                        // scale and rotation for classifying descendant clips.
                        if !complex { xf = Affine::IDENTITY; }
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
                PushFilter(filter) => {
                    cur_effects = true;
                    stack.push((Tag::Filter, xf, filter_pad, in_mask_source, active));
                    let (dx, dy, stages) = filter_reach(&filter.ops, xf, pad_scale);
                    filter_pad = (filter_pad.0 + dx, filter_pad.1 + dy, filter_pad.2 + stages);
                    max_filter_stages = max_filter_stages.max(filter_pad.2);
                    ink = map_bounds(xf, filter.bounds).expand_xy(filter_pad.0, filter_pad.1);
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
                BackdropFilter(backdrop) => {
                    cur_effects = true;
                    let (dx, dy, stages) = filter_reach(&backdrop.ops, xf, pad_scale);
                    max_filter_stages = max_filter_stages.max(filter_pad.2 + stages);
                    ink = map_bounds(xf, backdrop.rect).expand_xy(filter_pad.0 + dx, filter_pad.1 + dy);
                }
                // The hint holds until it is reset: the pictures between stay in one entry with it.
                SetImageRendering { pixelated } => {
                    let open = stack.last().is_some_and(|(tag, ..)| *tag == Tag::Pixelated);
                    if *pixelated && !open {
                        stack.push((Tag::Pixelated, xf, filter_pad, in_mask_source, active));
                    } else if !*pixelated && open {
                        stack.pop();
                    } else if !*pixelated && stack.iter().any(|(tag, ..)| *tag == Tag::Pixelated) {
                        return unusable;
                    }
                }
                PushSvgMask(mask) => {
                    cur_effects = true;
                    stack.push((Tag::Mask, xf, filter_pad, in_mask_source, active));
                    ink = map_bounds(xf, mask.bounds).expand_xy(filter_pad.0, filter_pad.1);
                }
                PushSvgClipPath(_) => {
                    cur_effects = true;
                    stack.push((Tag::Clip, xf, filter_pad, in_mask_source, active));
                }
                PushSvgFilter(_) => {
                    cur_effects = true;
                    svg_filters.push(FilterPlacement { item: pos, entry: entries.len(), moving: active, xf, pad: (filter_pad.0, filter_pad.1) });
                    stack.push((Tag::Filter, xf, filter_pad, in_mask_source, active));
                }
                // Windowed paint culls projected scenes. Keep the remaining
                // planes together for the GPU planner's depth sort. Their local
                // ink cannot bound the scene in the surrounding affine space.
                PushScene3D | PushTransform3D(_) | BeginPlane3D(_) => {
                    let tag = match item {
                        PushScene3D => Tag::Scene3D,
                        BeginPlane3D(_) => Tag::Plane3D,
                        _ => Tag::Transform3D,
                    };
                    stack.push((tag, xf, filter_pad, in_mask_source, active));
                    ink = Bounds::UNBOUNDED;
                }
                _ => {
                    if let Some(expected) = Tag::closing(item) {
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
                    } else if let Some(local) = item_bounds_memo(list, item, Some(&mut text_memo)) {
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
                    rounded_clip,
                    scope,
                });
            }
        }
        if !stack.is_empty() || !peel.finished() {
            return unusable;
        }
        // The index lives as long as its list: a nested page keeps no item-sized reserve.
        if entries.capacity() > entries.len() * 2 {
            entries.shrink_to_fit();
        }
        let bvh = IntervalBvh::build(&entries, |e| e.bounds);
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
            max_filter_stages,
            svg_filters: (!svg_filters.is_empty()).then(|| Arc::new(svg_filters)),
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

    /// True when [`Self::apply_scroll_update`] keeps this index right for `items`, a list of
    /// the same structure scrolled in place: [`Self::can_fast_apply_scroll_update`], or an index
    /// that cannot model the list at all. That is a property of the structure alone, so a
    /// rebuild would find the same and the planner plans such a list whole either way.
    pub fn follows_scroll_shift(&self, items: &[wt::DisplayItem]) -> bool {
        (!self.usable && self.item_count == items.len()) || self.can_fast_apply_scroll_update(items)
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
/// between the tracked positions, including nested strings, paths and gradients, and the
/// font and text tables the text runs point into (equal spans over other text are other runs).
pub fn can_reuse_for_scroll_update(prev: &wt::DisplayList, next: &wt::DisplayList, index: &DisplayListSpatialIndex) -> bool {
    if prev.items.len() != next.items.len() || prev.viewport != next.viewport || prev.background != next.background
        || prev.content_size != next.content_size || index.item_count != prev.items.len() || index.root_scroll.is_none()
        || prev.fonts != next.fonts || prev.text_arena != next.text_arena {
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
    plan_windowed_with_resources(list, index, viewport, env, scratch, None);
}

pub(crate) fn plan_windowed_with_resources(list: &wt::DisplayList, index: &DisplayListSpatialIndex, viewport: wt::Rect,
    env: PlanEnv, scratch: &mut PaintPlanScratch, resources: Option<&crate::WebResourceStore>) {
    if !index.usable || index.item_count != list.items.len() || is_empty(viewport) {
        return plan_full_into(list, viewport, env, scratch, resources);
    }
    let current_scroll = match index.root_scroll {
        Some((open_idx, _)) => match list.items.get(open_idx) {
            Some(wt::DisplayItem::PushScroll { offset, .. }) => *offset,
            _ => return plan_full_into(list, viewport, env, scratch, resources),
        },
        None => wt::Point::ZERO,
    };
    if let Some((open_idx, _, z)) = index.root_scale {
        if !matches!(list.items.get(open_idx), Some(wt::DisplayItem::PushTransform(m)) if *m == scopes::scale_matrix(z)) {
            return plan_full_into(list, viewport, env, scratch, resources);
        }
    }
    // The planner rounds the scroll to a device pixel.
    let edge = if env.dpi > 0.0 && env.dpi.is_finite() { 1.0 / env.dpi } else { 1.0 };
    // The index stays in committed coordinates during a compositor transform.
    // As the page shrinks, a device pixel spans more of the index on that axis.
    // Each CSS filter stage also needs one drawable pixel beyond its scaled
    // blur or shadow. Add only what's missing from the indexed padding.
    let pad = |scale: f32| edge / scale.min(1.)
        + (scale.recip() - FILTER_PAD).max(0.) * index.max_filter_stages as f32;
    let (query, dx, dy, pixel) = match scratch.overrides.pinch {
        Some([sx, _, _, sy, tx, ty]) if sx > 0. && sy > 0. => (
            wt::Rect::new((viewport.x - tx) / sx, (viewport.y - ty) / sy, viewport.width / sx, viewport.height / sy),
            pad(sx), pad(sy), edge / sx.min(sy).min(1.)),
        _ => (viewport, edge, edge, edge),
    };
    let query_rect = wt::Rect::new(query.x + current_scroll.x - dx, query.y + current_scroll.y - dy,
        query.width + 2.0 * dx, query.height + 2.0 * dy);
    let scroll_changed = current_scroll != index.build_scroll;

    let stretched = scratch.overrides.pinch.is_some_and(|m| stretches_corners(Affine::from_array(m)));
    let mut two_pass = false;
    let marks = &mut scratch.scope_marks;
    marks.clear();
    marks.extend(index.scopes.iter().map(|s| {
        let visible = s.always_emit_if_visible && scopes::scope_visible(s.bounds, query_rect);
        if stretched && visible {
            two_pass |= matches!(list.items[s.open], wt::DisplayItem::PushClip { radii, .. } if has_radii(radii));
        }
        visible
    }));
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
    // The immutable BVH describes the committed transform. Include the balanced
    // entry for each moved slot even when its old bounds miss the viewport.
    let mut moved = false;
    for (&slot, value) in &scratch.overrides.values {
        if matches!(value, crate::compositor::LayerValue::Opacity(_)) { continue; }
        let item = slot + scratch.overrides.zoom_slot;
        let k = index.entries.partition_point(|entry| entry.end < item);
        if index.entries.get(k).is_some_and(|entry| entry.start <= item) {
            hit_indices.push(k);
            moved = true;
        } else {
            // A transform peeled as the outer zoom no longer wraps a static grid.
            return plan_full_into(list, viewport, env, scratch, resources);
        }
    }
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
    scratch.filter_index.visit(list, index, resources, pixel, query_rect, hit_indices);
    if hit_indices.len() != static_hits {
        hit_indices.sort_unstable();
        hit_indices.dedup();
    }
    scopes::mark_scopes(index, hit_indices, marks);

    let mut ranges = std::mem::take(&mut scratch.ranges);
    ranges.clear();
    two_pass |= moved;
    let mut visited_draws = 0usize;
    for &idx in scratch.hits.iter() {
        let e = index.entries[idx];
        visited_draws += e.draw_count;
        two_pass |= e.has_effects || (stretched && e.rounded_clip);
    }
    scopes::emit_ranges(index, &scratch.hits, &scratch.scope_marks, &mut ranges);
    let skipped_draws = index.total_draws.saturating_sub(visited_draws);
    plan_into(list, viewport, Some(&ranges), two_pass, skipped_draws, env, scratch, resources);
    scratch.ranges = ranges;
}

#[cfg(test)]
#[path = "spatial_plan_tests.rs"]
mod tests;
