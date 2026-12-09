#![forbid(unsafe_code)]
//! Measures visible ink bottom-up and resolves compositing scopes in pre-order. A second walk
//! emits balanced clip and layer operations, including for malformed or unclosed pushes.

use crate::affine::{Affine, ColorMatrix};
use crate::draw_web_box::RoundedClip;
use crate::draw_web_fx::FxChain;
use crate::wt;
use makepad_widgets::log;
use std::collections::VecDeque;
use std::sync::{Arc, Once};
#[path = "paint_plan_budget.rs"]
mod budget;
pub use budget::PlanEnv;
pub(crate) use budget::{chain_unit, expand, reach, snapped_px, snapped_start};
use budget::stages;
#[path = "paint_plan_scratch.rs"]
mod scratch;
pub use scratch::{LayerSpec, PaintPlanScratch, PlanOp};
use scratch::{IndexedShape, ScratchPool};

pub(crate) fn is_empty(r: wt::Rect) -> bool {
    // Written so that a NaN anywhere reads as empty.
    !(r.width > 0.0 && r.height > 0.0 && r.x.is_finite() && r.y.is_finite())
}

pub(crate) fn intersect(a: wt::Rect, b: wt::Rect) -> wt::Rect {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.width).min(b.x + b.width);
    let y1 = (a.y + a.height).min(b.y + b.height);
    wt::Rect { x: x0, y: y0, width: (x1 - x0).max(0.0), height: (y1 - y0).max(0.0) }
}

fn union_rect(a: wt::Rect, b: wt::Rect) -> wt::Rect {
    if is_empty(a) { return b; }
    if is_empty(b) { return a; }
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    wt::Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

fn has_radii(r: wt::BorderRadii) -> bool {
    r.tl > 0.0 || r.tr > 0.0 || r.br > 0.0 || r.bl > 0.0
}

fn transform_radii(r: wt::BorderRadii, xf: Affine) -> wt::BorderRadii {
    let s = xf.scale();
    let (mut tl, mut tr, mut br, mut bl) = (r.tl * s, r.tr * s, r.br * s, r.bl * s);
    if xf.a < 0.0 {
        std::mem::swap(&mut tl, &mut tr);
        std::mem::swap(&mut bl, &mut br);
    }
    if xf.d < 0.0 {
        std::mem::swap(&mut tl, &mut bl);
        std::mem::swap(&mut tr, &mut br);
    }
    wt::BorderRadii { tl, tr, br, bl }
}

/// True when `inner` lies wholly inside `outer`'s rounded rectangle (including its four corner
/// arcs), so replacing `outer` with an inner rounded clip drops no clipping pixels.
fn rect_inside_rounded_clip(inner: wt::Rect, outer: RoundedClip) -> bool {
    let o = outer.rect;
    if inner.x < o.x || inner.y < o.y || inner.right() > o.right() || inner.bottom() > o.bottom() {
        return false;
    }
    let r = crate::draw_web_calls::fit_radii(outer.radii, o.width, o.height);
    let corner_ok = |px: f32, py: f32, cx: f32, cy: f32, rad: f32, x_out: bool, y_out: bool| {
        if !x_out || !y_out || rad <= 0.0 {
            return true;
        }
        let (dx, dy) = (px - cx, py - cy);
        dx * dx + dy * dy <= rad * rad + 1e-3
    };
    corner_ok(inner.x, inner.y, o.x + r.tl, o.y + r.tl, r.tl, inner.x < o.x + r.tl, inner.y < o.y + r.tl)
        && corner_ok(inner.right(), inner.y, o.right() - r.tr, o.y + r.tr, r.tr, inner.right() > o.right() - r.tr, inner.y < o.y + r.tr)
        && corner_ok(inner.right(), inner.bottom(), o.right() - r.br, o.bottom() - r.br, r.br, inner.right() > o.right() - r.br, inner.bottom() > o.bottom() - r.br)
        && corner_ok(inner.x, inner.bottom(), o.x + r.bl, o.bottom() - r.bl, r.bl, inner.x < o.x + r.bl, inner.bottom() > o.bottom() - r.bl)
}

fn needs_two_pass(items: &[wt::DisplayItem]) -> bool {
    items.iter().any(|item| match item {
        wt::DisplayItem::PushOpacity(_)
        | wt::DisplayItem::PushFilter { .. }
        | wt::DisplayItem::PushClipShape(_)
        | wt::DisplayItem::PushMask { .. }
        | wt::DisplayItem::PushSvgMask { .. }
        | wt::DisplayItem::PushSvgFilter { .. }
        | wt::DisplayItem::BackdropFilter { .. } => true,
        wt::DisplayItem::PushGroup { blend, isolate } => *isolate || *blend != wt::BlendMode::Normal,
        _ => false,
    })
}

/// The clip a draw is under: the rectangle every open clip leaves, `None` when nothing bounds it.
type ClipBounds = Option<wt::Rect>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum FxStage {
    Matrix(Arc<ColorMatrix>),
    Blur { sigma: wt::Size },
    DropShadow { offset: wt::Point, sigma: wt::Size, color: wt::Color },
}

/// The bounds of what an item draws, in its own coordinates; `None` for the state items.
///
/// A text run's box is not known without its font, so it gets a generous one: an em around it,
/// three ems tall, and as wide as `max_width` or, without one, an em per character.
pub fn item_bounds(item: &wt::DisplayItem) -> Option<wt::Rect> {
    use wt::DisplayItem::*;
    Some(match item {
        PushClip { .. } | PushClipShape(_) | PopClip | PushOpacity(_) | PopOpacity | PushTransform(_)
        | PopTransform | PushScroll { .. } | PopScroll | PushFilter { .. } | PopFilter | BackdropFilter { .. }
        | PushMask { .. } | MaskSource { .. } | PopMask | PushGroup { .. } | PopGroup | PushSvgFilter { .. } | PushSvgClipPath { .. } | PushSvgMask { .. }
        | PushTransform3D { .. } | PopTransform3D | PushScene3D | BeginPlane3D { .. } | EndPlane3D | PopScene3D
        | SetImageRendering { .. } => {
            return None;
        }
        FillRect { rect, .. } | FillGradient { rect, .. } | FillImage { rect, .. } | Border { rect, .. } | DrawImage { rect, .. }
        | DrawSvg { rect, .. } | DrawCanvas { rect, .. } | DrawVideo { rect, .. } | FormControl { rect, .. } => *rect,
        BoxShadow { rect, offset, blur, spread, inset, .. } => {
            if *inset {
                *rect
            } else {
                let reach = spread.max(0.0) + blur.max(0.0) * 1.5 + 1.0;
                wt::Rect {
                    x: rect.x + offset.x - reach, y: rect.y + offset.y - reach,
                    width: rect.width + reach * 2.0, height: rect.height + reach * 2.0,
                }
            }
        }
        TextRun { pos, max_width, text, font, decoration, .. } => {
            let em = font.size_px.max(1.0);
            let width = if *max_width > 0.0 && max_width.is_finite() {
                *max_width
            } else {
                let extra = font.spacing(text);
                let extra = if extra.is_finite() { extra.max(0.0) } else { 0.0 };
                text.chars().count() as f32 * em + extra
            };
            let mut bounds = wt::Rect { x: pos.x - em, y: pos.y - em, width: width + em * 2.0, height: em * 3.0 };
            if decoration.underline || decoration.overline || decoration.line_through {
                let auto = (em / 16.0).max(1.0);
                let thickness = decoration.thickness.unwrap_or(auto).max(0.0);
                let (default_offset, above, below) = if decoration.style == wt::DecorationStyle::Wavy {
                    // The band runs from -t to +2t. A strike starts another half thickness higher.
                    (auto, if decoration.line_through { 1.5 } else { 1.0 }, 2.0)
                } else {
                    (thickness, 2.0, 2.0 + std::f32::consts::SQRT_2)
                };
                let offset = if decoration.underline { decoration.underline_offset.unwrap_or(default_offset) } else { 0.0 };
                let top = bounds.y + offset.min(0.0) - thickness * above;
                bounds.height = bounds.bottom() + offset.max(0.0) + thickness * below - top;
                bounds.y = top;
            }
            bounds
        }
    })
}

/// One draw that survived culling, with the state it is drawn under.
#[derive(Clone, Debug, PartialEq)]
pub struct DrawItem<I> {
    pub item: I,
    /// Item coordinates to viewport coordinates.
    pub transform: Affine,
    /// Product of folded opacities since the innermost layer began.
    pub opacity: f32,
    pub(crate) matrix: Option<Arc<ColorMatrix>>,
    /// The innermost rounded clip the item is under, in viewport coordinates.
    pub rounded_clip: Option<RoundedClip>,
}

pub type PlannedItem<'a> = DrawItem<&'a wt::DisplayItem>;
pub type LayerPlan<'a> = LayerDescriptor<ShapeMask<'a>>;

#[derive(Clone, Debug, PartialEq)]
pub enum PaintOp<'a> {
    /// Clip to a rectangle in viewport coordinates until the matching `PopClip`.
    PushClip(wt::Rect),
    PopClip,
    Draw(PlannedItem<'a>),
    BeginLayer(u32),
    MaskSource(u32),
    EndLayer(u32),
    Backdrop { layer: u32, index: u32 },
}

/// What a plan did with a list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PaintStats {
    /// Drawing items in the list (state items not counted).
    pub items: usize,
    /// Items planned for drawing.
    pub drawn: usize,
    /// Items dropped: outside the viewport or a clip, empty, or fully transparent.
    pub culled: usize,
    /// `PushClip` ops in the plan.
    pub clips_pushed: usize,
    /// `Pop*` items that had no matching push open and were ignored.
    pub unbalanced_pops: usize,
    /// Pushes closed by the planner: skipped over by a pop of another kind, or still open at the
    /// end of the list.
    pub unclosed_pushes: usize,
    /// The deepest the plan's clip stack gets.
    pub max_clip_depth: usize,
    /// Retained for stats readers. All planned draws use the full affine map.
    pub approximated_transforms: usize,
    /// Draws under a group opacity (applied per item).
    pub flattened_opacity: usize,
    /// Layer subtrees rendered through the per-item fallback.
    pub unsupported_effects: usize,
    pub layers: usize,
    pub layer_passes: u64,
    pub layer_texels: u64,
    /// Budget available to repeated SVG tiles after funding the planned layers.
    pub texels_left: u64,
    pub passes_left: u64,
    pub layer_fallbacks: usize,
    pub approximated_clips: usize,
}

impl PaintStats {
    fn folded_layer(&mut self) {
        self.layer_fallbacks += 1;
        self.unsupported_effects += 1;
        static LOG: Once = Once::new();
        LOG.call_once(|| log!("web GPU renderer: layer unavailable, folding its subtree"));
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PaintPlan<'a> {
    pub ops: Vec<PaintOp<'a>>,
    /// Requested layers in pre-order. Operations index the entries that the budget funded.
    pub layers: Vec<LayerPlan<'a>>,
    pub stats: PaintStats,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameKind { Clip, Opacity, Transform, Scroll, Filter, Mask, Group }

/// The bounding box of a clip shape.
pub(crate) fn shape_bounds(shape: &wt::ClipShape) -> wt::Rect {
    match shape {
        wt::ClipShape::Ellipse { center, radii } => wt::Rect {
            x: center.x - radii.width, y: center.y - radii.height,
            width: radii.width * 2.0, height: radii.height * 2.0,
        },
        wt::ClipShape::Polygon { points, .. } => {
            let fold = |f: fn(f32, f32) -> f32, pick: fn(&wt::Point) -> f32, start: f32| points.iter().map(pick).fold(start, f);
            let (x0, y0) = (fold(f32::min, |p| p.x, f32::INFINITY), fold(f32::min, |p| p.y, f32::INFINITY));
            let (x1, y1) = (fold(f32::max, |p| p.x, f32::NEG_INFINITY), fold(f32::max, |p| p.y, f32::NEG_INFINITY));
            if points.is_empty() { wt::Rect::ZERO } else { wt::Rect { x: x0, y: y0, width: x1 - x0, height: y1 - y0 } }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerKind { Root, Opacity, Filter, ClipShape, Mask, Blend(wt::BlendMode), Isolate }

#[derive(Clone, Debug, PartialEq)]
pub struct ShapeMask<'a> { pub shape: &'a wt::ClipShape, pub transform: Affine }

#[derive(Clone, Debug, PartialEq)]
pub struct BackdropPlan {
    pub(crate) rect: wt::Rect,
    pub(crate) radii: wt::BorderRadii,
    pub(crate) transform: Affine,
    pub(crate) stages: Vec<FxStage>,
    pub(crate) extent: wt::Rect,
    pub(crate) rounded_clip: Option<RoundedClip>,
    pub(crate) open_clips: Vec<wt::Rect>,
    /// When `Some`, this backdrop reads the enclosing `PushBackdropHost` crop over this viewport region.
    pub(crate) host_region: Option<wt::Rect>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LayerDescriptor<S> {
    pub(crate) kind: LayerKind,
    pub(crate) parent: Option<u32>,
    pub(crate) extent: wt::Rect,
    pub(crate) opacity: f32,
    pub(crate) stages: Vec<FxStage>,
    pub(crate) shape: Option<S>,
    pub(crate) luminance: bool,
    /// Number of splits before a mask switches to drawing its source.
    pub(crate) content_splits: usize,
    pub(crate) backdrops: Vec<BackdropPlan>,
    pub(crate) outer_clip: Option<RoundedClip>,
    pub(crate) layered: bool,
}

fn clipped(r: wt::Rect, visible: ClipBounds) -> wt::Rect {
    if is_empty(r) { wt::Rect::ZERO } else { visible.map_or(r, |v| intersect(r, v)) }
}
#[derive(Clone)]
struct Resolved {
    opacity: f32, matrix: Option<Arc<ColorMatrix>>, layer: Option<u32>, blocked: bool, hidden: bool,
    has_host_backdrop: bool,
}
impl Default for Resolved {
    fn default() -> Self { Self { opacity: 1., matrix: None, layer: None, blocked: false, hidden: false, has_host_backdrop: false } }
}
#[derive(Default)]
struct ScopeExtras {
    /// Measured targets in list order, consumed when emission reaches their item.
    pending: VecDeque<(usize, BackdropPlan)>,
    /// Blend groups that read this surface. Their splits are funded with the groups themselves.
    blends: Vec<usize>,
    /// Child effect scopes inside a `PushBackdropHost` that read a cropped snapshot of this surface.
    host_crops: Vec<(usize, wt::Rect)>,
}
struct Scope {
    parent: usize,
    /// Identity filters and opacities leave backdrops on the enclosing surface.
    backdrop_owner: usize,
    extras: Option<Box<ScopeExtras>>,
    /// Funded host-backdrop crop region delivered to this scope when it opens.
    host_crop: Option<wt::Rect>,
    /// Item that separates this mask's content and source.
    source_pos: Option<usize>,
    /// An enclosing mask whose source contains this scope.
    in_source: Option<usize>,
    visible: ClipBounds,
    draws: usize,
    ink: wt::Rect,
    reach: wt::Size,
    wants: bool,
    id: Option<u32>,
    inside: Resolved,
    layer: LayerDescriptor<IndexedShape>,
}
impl Scope {
    fn new(parent: usize, visible: ClipBounds, kind: LayerKind, opacity: f32, stages: Vec<FxStage>, shape: Option<IndexedShape>, dpi: f32) -> Self {
        let layer = LayerDescriptor { kind, parent: None, extent: wt::Rect::ZERO, opacity, stages, shape,
            outer_clip: None, backdrops: Vec::new(), layered: false, luminance: false, content_splits: 0 };
        Self { parent, backdrop_owner: 0, extras: None, host_crop: None,
            source_pos: None, in_source: None, visible, draws: 0,
            ink: wt::Rect::ZERO, reach: reach(&layer.stages, dpi), wants: false, id: None, inside: Resolved::default(), layer }
    }
    fn extras(&self) -> &ScopeExtras {
        static EMPTY: ScopeExtras = ScopeExtras { pending: VecDeque::new(), blends: Vec::new(), host_crops: Vec::new() };
        self.extras.as_deref().unwrap_or(&EMPTY)
    }

    fn extras_mut(&mut self, pool: &mut ScratchPool) -> &mut ScopeExtras {
        self.extras.get_or_insert_with(|| pool.extras.pop().unwrap_or_default())
    }

    fn add(&mut self, r: wt::Rect, draws: usize) {
        if is_empty(r) { return; }
        let old = self.ink;
        let (x, y) = (r.x.min(old.x), r.y.min(old.y));
        self.ink = if is_empty(old) { r } else {
            wt::Rect::new(x, y, old.right().max(r.right()) - x, old.bottom().max(r.bottom()) - y)
        };
        self.draws += draws;
    }

}

#[derive(Clone, Copy)]
struct State {
    scope: usize, bounds: ClipBounds, rounded: Option<RoundedClip>, transform: Affine, clip_base: usize,
    mask_source: Option<usize>, skip_source: bool, backdrop_host: Option<usize>,
}
struct Frame { kind: FrameKind, saved: State, emitted_clip: bool }
struct Planner<'a> {
    plan: &'a mut PaintPlanScratch, scopes: Vec<Scope>, stack: Vec<Frame>, clips: Vec<wt::Rect>,
    open: [usize; 7], state: State, measuring: bool, next_scope: usize, dpi: f32,
}

impl<'a> Planner<'a> {
    fn push(&mut self, kind: FrameKind) {
        self.stack.push(Frame { kind, saved: self.state, emitted_clip: false });
        self.open[kind as usize] += 1;
    }
    fn close(&mut self) {
        let frame = self.stack.pop().unwrap();
        self.open[frame.kind as usize] -= 1;
        if frame.emitted_clip {
            self.clips.pop();
            self.plan.ops.push(PlanOp::PopClip);
        }
        let id = self.state.scope;
        self.state = frame.saved;
        if id == self.state.scope { return; }
        let scope = &mut self.scopes[id];
        if self.measuring {
            // Transparent groups forward their effects in display-list order.
            let forward = match scope.layer.kind {
                LayerKind::Mask => scope.source_pos.is_none() || is_empty(scope.layer.extent),
                LayerKind::Isolate => scope.extras().blends.is_empty() && scope.extras().pending.is_empty() && scope.extras().host_crops.is_empty(),
                _ => false,
            };
            // Forwarded targets no longer depend on this host. Keep the queue allocation in its scope.
            let mut pending = if forward { scope.extras.as_mut().map(|e| std::mem::take(&mut e.pending)) } else { None };
            if let Some(queue) = &mut pending { for (_, b) in queue { b.host_region = None; } }
            scope.finish(&mut self.plan.pool);
            // A filter or opacity enclosing a mask must run after coverage has been applied.
            let (r, n) = if scope.wants { (scope.layer.extent, if scope.layer.kind == LayerKind::Mask { 2 } else { 1 }) }
                else { (scope.ink, scope.draws) };
            let add_ink = !is_empty(scope.layer.extent) || scope.layer.kind == LayerKind::Mask;
            let is_blend = scope.wants && matches!(scope.layer.kind, LayerKind::Blend(_));
            let (parents, child) = self.scopes.split_at_mut(id);
            let parent = &mut parents[self.state.scope];
            if add_ink { parent.add(r, n); }
            if is_blend { parent.extras_mut(&mut self.plan.pool).blends.push(id); }
            let child = &mut child[0];
            if !child.wants {
                if let Some(extra) = &mut child.extras {
                    if !extra.blends.is_empty() {
                        parent.extras_mut(&mut self.plan.pool).blends.append(&mut extra.blends);
                    }
                }
            }
            if let Some(mut pending) = pending.take() {
                let owner = parent.backdrop_owner;
                if !pending.is_empty() {
                    parents[owner].extras_mut(&mut self.plan.pool).pending.append(&mut pending);
                }
                child.extras.as_mut().unwrap().pending = pending;
            }
        } else if scope.layer.layered {
            self.plan.ops.push(PlanOp::EndLayer(scope.id.unwrap()));
        }
    }
    fn pop(&mut self, kind: FrameKind) {
        // An unmatched pop costs O(1), even at the bottom of a long series of unmatched pushes.
        if self.open[kind as usize] == 0 { self.plan.stats.unbalanced_pops += 1; return; }
        while self.stack.last().unwrap().kind != kind {
            self.plan.stats.unclosed_pushes += 1;
            self.close();
        }
        self.close();
    }
    fn mapped(&self, rect: wt::Rect) -> wt::Rect {
        if is_empty(rect) || self.state.transform.is_singular() { wt::Rect::ZERO }
        else { self.state.transform.map_bounds(rect) }
    }
    fn clip(&mut self, rect: wt::Rect, radii: wt::BorderRadii) {
        let mapped = self.mapped(rect);
        let bounds = clipped(mapped, self.state.bounds);
        self.state.bounds = Some(bounds);
        if is_empty(bounds) || self.measuring || self.state.skip_source { return; }
        if !self.state.transform.is_axis_aligned() {
            self.plan.stats.approximated_clips += 1;
        } else if has_radii(radii) {
            if let Some(outer) = self.state.rounded {
                self.plan.stats.approximated_clips += usize::from(!rect_inside_rounded_clip(mapped, outer));
            }
            self.state.rounded = Some(RoundedClip { rect: mapped, radii: transform_radii(radii, self.state.transform) });
        }
        self.clips.push(bounds);
        self.plan.ops.push(PlanOp::PushClip(bounds));
        self.stack.last_mut().unwrap().emitted_clip = true;
        self.plan.stats.clips_pushed += 1;
        self.plan.stats.max_clip_depth = self.plan.stats.max_clip_depth.max(self.clips.len());
    }
    fn enter(&mut self, kind: LayerKind, opacity: f32, ops: &[wt::FilterOp], shape: Option<(usize, &wt::ClipShape)>) {
        self.push(match kind { LayerKind::Opacity => FrameKind::Opacity, LayerKind::Filter => FrameKind::Filter,
            LayerKind::ClipShape => FrameKind::Clip, LayerKind::Mask => FrameKind::Mask,
            LayerKind::Blend(_) | LayerKind::Isolate => FrameKind::Group, LayerKind::Root => unreachable!() });
        let id = self.next_scope;
        self.next_scope += 1;
        if self.measuring {
            let xf = self.state.transform;
            let visible = shape.map_or(self.state.bounds, |s| Some(clipped(self.mapped(shape_bounds(s.1)), self.state.bounds)));
            let mut scope = Scope::new(self.state.scope, visible, kind, opacity, stages(ops, xf, &mut self.plan.pool),
                shape.map(|(index, _)| IndexedShape { index, transform: xf }), self.dpi);
            scope.in_source = self.state.mask_source;
            let identity = (kind == LayerKind::Opacity && opacity == 1.) || (kind == LayerKind::Filter && scope.layer.stages.is_empty());
            scope.backdrop_owner = if identity { self.scopes[self.state.scope].backdrop_owner } else { id };
            self.scopes.push(scope);
        }
        let is_blend = matches!(kind, LayerKind::Blend(_));
        let host_crop = self.scopes[id].host_crop;
        if self.scopes[id].layer.layered && (is_blend || host_crop.is_some()) {
            let owner = self.scopes[self.state.scope].backdrop_owner;
            if self.scopes[owner].layer.layered {
                let extent = match (is_blend, host_crop) {
                    (true, Some(crop)) => union_rect(self.scopes[id].layer.extent, crop),
                    (true, None) => self.scopes[id].layer.extent,
                    (false, Some(crop)) => crop,
                    (false, None) => unreachable!(),
                };
                // An empty filter chain marks a copy of the owner's segment before a blended or host-backdrop group.
                self.emit_split(owner, BackdropPlan { rect: extent, radii: wt::BorderRadii::ZERO, transform: Affine::IDENTITY,
                    stages: Vec::new(), extent, rounded_clip: None, open_clips: Vec::new(), host_region: None });
            }
        }
        self.state.scope = id;
        let scope = &mut self.scopes[id];
        if scope.layer.layered {
            self.plan.ops.push(PlanOp::BeginLayer(scope.id.unwrap()));
            self.state.clip_base = self.clips.len();
            if kind != LayerKind::Opacity { scope.layer.outer_clip = self.state.rounded.take(); }
            if kind == LayerKind::Mask { self.state.bounds = Some(scope.layer.extent); }
        }
        if opacity == 0. || scope.inside.hidden { self.state.bounds = Some(wt::Rect::ZERO); }
        if kind == LayerKind::Filter && (self.measuring || scope.layer.layered) {
            self.state.bounds = self.state.bounds.map(|b| expand(b, scope.reach));
        }
        if let Some((_, shape)) = shape {
            if self.measuring || scope.layer.layered { self.state.bounds = scope.visible; }
            else { self.clip(shape_bounds(shape), wt::BorderRadii::ZERO); }
        }
    }
    fn mask_source(&mut self, pos: usize, luminance: bool) {
        if self.stack.last().is_none_or(|f| f.kind != FrameKind::Mask) { return; }
        let id = self.state.scope;
        let scope = &mut self.scopes[id];
        if self.measuring && scope.source_pos.is_none() {
            scope.source_pos = Some(pos);
            scope.layer.luminance = luminance;
        }
        if scope.source_pos != Some(pos) { return; }
        self.state.mask_source = Some(id);
        self.state.bounds = Some(scope.layer.extent);
        if !self.measuring {
            if scope.layer.layered {
                scope.layer.content_splits = scope.layer.backdrops.len();
                self.plan.ops.push(PlanOp::MaskSource(scope.id.unwrap()));
            } else {
                self.state.skip_source = true;
            }
        }
    }
    fn draw(&mut self, item: usize, local: wt::Rect) {
        if self.state.skip_source { return; }
        let ink = clipped(self.mapped(local), self.state.bounds);
        let scope = &mut self.scopes[self.state.scope];
        if self.measuring { scope.add(ink, 1); return; }
        self.plan.stats.items += 1;
        if is_empty(ink) || scope.inside.opacity == 0. { self.plan.stats.culled += 1; return; }
        self.plan.stats.drawn += 1;
        self.plan.stats.flattened_opacity += usize::from(scope.inside.opacity < 1.);
        self.plan.ops.push(PlanOp::Draw(DrawItem { item, transform: self.state.transform, opacity: scope.inside.opacity,
            matrix: scope.inside.matrix.clone(), rounded_clip: self.state.rounded }));
    }
    fn backdrop(&mut self, pos: usize, rect: wt::Rect, radii: wt::BorderRadii, ops: &[wt::FilterOp]) {
        if self.state.mask_source.is_some() { return; }
        let owner = self.scopes[self.state.scope].backdrop_owner;
        if self.measuring {
            let extent = clipped(self.mapped(rect), self.state.bounds);
            if is_empty(extent) { return; }
            let transform = self.state.transform;
            let mut stages = stages(ops, transform, &mut self.plan.pool);
            if stages.is_empty() { self.plan.pool.recycle_stages(&mut stages); return; }
            if let Some(host) = self.state.backdrop_host.take().filter(|&h| h != owner) {
                let crop_region = clipped(expand(extent, reach(&stages, self.dpi)), self.scopes[host].visible);
                if is_empty(crop_region) { self.plan.pool.recycle_stages(&mut stages); return; }
                self.scopes[owner].add(extent, 1);
                self.scopes[owner].extras_mut(&mut self.plan.pool).pending.push_back((pos, BackdropPlan {
                    rect, radii, transform, stages, extent, rounded_clip: None, open_clips: Vec::new(),
                    host_region: Some(crop_region),
                }));
                let crops = &mut self.scopes[host].extras_mut(&mut self.plan.pool).host_crops;
                if let Some((_, existing)) = crops.iter_mut().find(|(cid, _)| *cid == owner) {
                    *existing = union_rect(*existing, crop_region);
                } else {
                    crops.push((owner, crop_region));
                }
            } else {
                self.scopes[owner].extras_mut(&mut self.plan.pool).pending.push_back((pos, BackdropPlan {
                    rect, radii, transform, stages, extent, rounded_clip: None, open_clips: Vec::new(),
                    host_region: None,
                }));
            }
        } else {
            let scope = &mut self.scopes[owner];
            if !scope.layer.layered || !scope.extras().pending.front().is_some_and(|(at, _)| *at == pos) { return; }
            let (_, b) = scope.extras.as_mut().unwrap().pending.pop_front().unwrap();
            self.emit_split(owner, b);
        }
    }
    fn emit_split(&mut self, owner: usize, mut b: BackdropPlan) {
        let scope = &mut self.scopes[owner];
        if self.clips.len() > self.state.clip_base {
            b.open_clips = self.plan.pool.clips.pop().unwrap_or_default();
            b.open_clips.extend_from_slice(&self.clips[self.state.clip_base..]);
        }
        if scope.layer.backdrops.capacity() == 0 {
            scope.layer.backdrops = self.plan.pool.backdrops.pop().unwrap_or_default();
        }
        b.rounded_clip = self.state.rounded;
        let index = scope.layer.backdrops.len() as u32;
        scope.layer.backdrops.push(b);
        self.plan.ops.push(PlanOp::Backdrop { layer: scope.id.unwrap(), index });
    }
    fn walk(&mut self, list: &wt::DisplayList) {
        self.next_scope = 1;
        for (pos, item) in list.items.iter().enumerate() {
            self.step(pos, item);
        }
        self.plan.stats.unclosed_pushes += self.stack.len();
        while !self.stack.is_empty() { self.close(); }
    }
    fn walk_ranges(&mut self, list: &wt::DisplayList, ranges: &[(usize, usize)]) {
        self.next_scope = 1;
        for &(start, end) in ranges {
            for pos in start..=end {
                self.step(pos, &list.items[pos]);
            }
        }
        self.plan.stats.unclosed_pushes += self.stack.len();
        while !self.stack.is_empty() { self.close(); }
    }
    #[inline(always)]
    fn step(&mut self, pos: usize, item: &wt::DisplayItem) {
        use wt::DisplayItem::*;
        match item {
            PushMask { bounds } | PushSvgMask { bounds, .. } => {
                self.enter(LayerKind::Mask, 1., &[], None);
                if self.measuring {
                    let extent = clipped(self.mapped(*bounds), self.state.bounds);
                    self.scopes[self.state.scope].layer.extent = extent;
                    self.state.bounds = Some(extent);
                } else if !self.scopes[self.state.scope].layer.layered {
                    self.clip(*bounds, wt::BorderRadii::ZERO);
                }
            }
            MaskSource { luminance } => self.mask_source(pos, *luminance),
            PopMask => self.pop(FrameKind::Mask),
            PushGroup { blend: wt::BlendMode::Normal, isolate: false } => {
                self.push(FrameKind::Group);
                self.state.backdrop_host = Some(self.scopes[self.state.scope].backdrop_owner);
            }
            PushGroup { blend: wt::BlendMode::Normal, isolate: true } => self.enter(LayerKind::Isolate, 1., &[], None),
            PushGroup { blend, .. } => self.enter(LayerKind::Blend(*blend), 1., &[], None),
            PopGroup => self.pop(FrameKind::Group),
            PushClip { rect, radii } => { self.push(FrameKind::Clip); self.clip(*rect, *radii); }
            PushClipShape(shape) => self.enter(LayerKind::ClipShape, 1., &[], Some((pos, shape))),
            PushFilter { ops, .. } => self.enter(LayerKind::Filter, 1., ops, None),
            // SVG references are the software rasterizer's; here the content shows as it is.
            PushSvgFilter { .. } => self.enter(LayerKind::Filter, 1., &[], None),
            PushSvgClipPath { .. } => self.push(FrameKind::Clip),
            PushOpacity(a) => self.enter(LayerKind::Opacity, if a.is_finite() { a.clamp(0., 1.) } else { 1. }, &[], None),
            PushTransform(m) => { self.push(FrameKind::Transform); self.state.transform = self.state.transform.then_inner(&Affine::from_array(*m)); }
            // 3D planes are drawn flat here, in paint order, under their x/y part.
            PushTransform3D { matrix: m, .. } | BeginPlane3D { matrix: m, .. } => { self.push(FrameKind::Transform);
                self.state.transform = self.state.transform.then_inner(&Affine::from_array([m[0], m[1], m[4], m[5], m[12], m[13]])); }
            PushScene3D => self.push(FrameKind::Transform),
            PopTransform3D | EndPlane3D | PopScene3D => self.pop(FrameKind::Transform),
            PushScroll { offset, .. } => {
                self.push(FrameKind::Scroll);
                self.state.transform = self.state.transform.then_inner(&Affine::translation(-offset.x, -offset.y));
            }
            PopClip => self.pop(FrameKind::Clip),
            PopFilter => self.pop(FrameKind::Filter),
            PopOpacity => self.pop(FrameKind::Opacity),
            PopScroll => self.pop(FrameKind::Scroll),
            PopTransform => self.pop(FrameKind::Transform),
            BackdropFilter { rect, radii, ops } => self.backdrop(pos, *rect, *radii, ops),
            // The GPU plan samples pictures as the painter does; the hint is the rasterizer's.
            SetImageRendering { .. } => {}
            draw => if let Some(local) = item_bounds(draw) { self.draw(pos, local); },
        }
    }

}

/// Plans with a 256-pass budget and up to sixteen viewport-sized device surfaces.
pub fn plan_paint(list: &wt::DisplayList) -> PaintPlan<'_> { plan_paint_with(list, PlanEnv::default()) }

pub fn plan_paint_with(list: &wt::DisplayList, env: PlanEnv) -> PaintPlan<'_> {
    let mut scratch = PaintPlanScratch::default();
    plan_full_into(list, viewport_of(list), env, &mut scratch);
    scratch.into_borrowed(list)
}

pub(crate) fn viewport_of(list: &wt::DisplayList) -> wt::Rect {
    wt::Rect::new(0., 0., list.viewport.width, list.viewport.height)
}

pub(crate) fn plan_full_into(list: &wt::DisplayList, viewport: wt::Rect, env: PlanEnv, scratch: &mut PaintPlanScratch) {
    plan_into(list, viewport, None, needs_two_pass(&list.items), 0, env, scratch);
}

pub(crate) fn plan_into(
    list: &wt::DisplayList, viewport: wt::Rect, ranges: Option<&[(usize, usize)]>,
    two_pass: bool, skipped_draws: usize, mut env: PlanEnv, plan: &mut PaintPlanScratch,
) {
    plan.reset();
    let bounds = (!is_empty(viewport)).then_some(viewport);
    if !env.dpi.is_finite() || env.dpi <= 0. { env.dpi = 1.; }
    if env.texel_budget == PlanEnv::AUTO && bounds.is_some() {
        let axis = |v| (f64::from(v) * f64::from(env.dpi)).ceil() as u64;
        env.texel_budget = axis(viewport.width).saturating_mul(axis(viewport.height)).saturating_mul(16);
    }
    let root = Scope::new(0, bounds, LayerKind::Root, 1., Vec::new(), None, env.dpi);
    let state = State { scope: 0, bounds, rounded: None, transform: Affine::IDENTITY, clip_base: 0,
        mask_source: None, skip_source: false, backdrop_host: None };
    if !two_pass {
        plan.stats.passes_left = u64::from(env.pass_budget);
        plan.stats.texels_left = if env.texel_budget == PlanEnv::AUTO && bounds.is_none() {
            u64::MAX
        } else {
            env.texel_budget
        };
    }
    let mut scopes = std::mem::take(&mut plan.scopes);
    scopes.push(root);
    let mut planner = Planner { scopes, stack: std::mem::take(&mut plan.stack), clips: std::mem::take(&mut plan.clips), plan,
        open: [0; 7], state, measuring: two_pass, next_scope: 1, dpi: env.dpi };
    if two_pass {
        match ranges { Some(r) => planner.walk_ranges(list, r), None => planner.walk(list) }
        planner.scopes[0].finish(&mut planner.plan.pool);
        planner.plan.stats = PaintStats::default();
        planner.resolve(env);
        planner.measuring = false;
        let root_layer = planner.scopes[0].layer.layered;
        if root_layer { planner.plan.ops.push(PlanOp::BeginLayer(0)); }
        match ranges { Some(r) => planner.walk_ranges(list, r), None => planner.walk(list) }
        if root_layer { planner.plan.ops.push(PlanOp::EndLayer(0)); }

    } else {
        match ranges { Some(r) => planner.walk_ranges(list, r), None => planner.walk(list) }
    }
    planner.plan.stats.items += skipped_draws;
    planner.plan.stats.culled += skipped_draws;
    for scope in planner.scopes.drain(..) {
        planner.plan.finish_scope(scope);
    }
    planner.plan.scopes = planner.scopes;
    planner.plan.stack = planner.stack;
    planner.plan.clips = planner.clips;
}

#[cfg(test)]
#[path = "paint_plan_tests.rs"]
mod tests;
