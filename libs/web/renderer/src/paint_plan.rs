//! Measures visible ink bottom-up and resolves compositing scopes in pre-order. A second walk
//! emits balanced clip and layer operations, including for malformed or unclosed pushes.

use crate::affine::{Affine, ColorMatrix};
use crate::draw_web_box::RoundedClip;
use crate::{draw_web_fx::{fx_passes, FxChain}, wt};
use makepad_widgets::log;
use std::collections::VecDeque;
use std::sync::{Arc, Once};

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

fn has_radii(r: wt::BorderRadii) -> bool {
    r.tl > 0.0 || r.tr > 0.0 || r.br > 0.0 || r.bl > 0.0
}

fn scale_radii(r: wt::BorderRadii, s: f32) -> wt::BorderRadii {
    wt::BorderRadii { tl: r.tl * s, tr: r.tr * s, br: r.br * s, bl: r.bl * s }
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
        | PushMask { .. } | MaskSource { .. } | PopMask | PushGroup { .. } | PopGroup => {
            return None;
        }
        FillRect { rect, .. } | FillGradient { rect, .. } | FillImage { rect, .. } | Border { rect, .. } | DrawImage { rect, .. }
        | DrawSvg { rect, .. } | DrawCanvas { rect, .. } | FormControl { rect, .. } => *rect,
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
                text.chars().count() as f32 * em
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
pub struct PlannedItem<'a> {
    pub item: &'a wt::DisplayItem,
    /// Item coordinates to viewport coordinates.
    pub transform: Affine,
    /// Product of folded opacities since the innermost layer began.
    pub opacity: f32,
    pub(crate) matrix: Option<Arc<ColorMatrix>>,
    /// The innermost rounded clip the item is under, in viewport coordinates.
    pub rounded_clip: Option<RoundedClip>,
}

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
fn shape_bounds(shape: &wt::ClipShape) -> wt::Rect {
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

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlanEnv {
    pub dpi: f32,
    pub texel_budget: u64,
    pub pass_budget: u32,
}
impl PlanEnv { pub const AUTO: u64 = u64::MAX; }
impl Default for PlanEnv {
    fn default() -> Self { Self { dpi: 1.0, texel_budget: Self::AUTO, pass_budget: 256 } }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerKind { Root, Opacity, Filter, ClipShape, Mask, Blend(wt::BlendMode), Isolate }

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ShapeMask<'a> { pub shape: &'a wt::ClipShape, pub transform: Affine }

#[derive(Clone, Debug, PartialEq)]
pub struct BackdropPlan {
    pub(crate) rect: wt::Rect,
    pub(crate) radii: wt::BorderRadii,
    pub(crate) transform: Affine,
    pub(crate) stages: Vec<FxStage>,
    pub(crate) extent: wt::Rect,
    pub(crate) rounded_clip: Option<RoundedClip>,
    pub(crate) open_clips: Vec<wt::Rect>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LayerPlan<'a> {
    pub(crate) kind: LayerKind,
    pub(crate) parent: Option<u32>,
    pub(crate) extent: wt::Rect,
    pub(crate) opacity: f32,
    pub(crate) stages: Vec<FxStage>,
    pub(crate) shape: Option<ShapeMask<'a>>,
    pub(crate) luminance: bool,
    /// Number of splits before a mask switches to drawing its source.
    pub(crate) content_splits: usize,
    pub(crate) backdrops: Vec<BackdropPlan>,
    pub(crate) outer_clip: Option<RoundedClip>,
    pub(crate) layered: bool,
}

fn stages(ops: &[wt::FilterOp], xf: Affine) -> Vec<FxStage> {
    let sigma = |s: f32| wt::Size::new(s.max(0.) * xf.a.hypot(xf.c), s.max(0.) * xf.b.hypot(xf.d));
    ops.iter().filter_map(|op| match op {
        wt::FilterOp::ColorMatrix(m) if m.iter().all(|v| v.is_finite()) => Some(FxStage::Matrix(Arc::new(ColorMatrix(*m)))),
        wt::FilterOp::Blur(s) if s.is_finite() => Some(FxStage::Blur { sigma: sigma(*s) }),
        wt::FilterOp::DropShadow { offset, blur, color } if blur.is_finite() => {
            let offset = wt::Point::new(xf.a * offset.x + xf.c * offset.y, xf.b * offset.x + xf.d * offset.y);
            Some(FxStage::DropShadow { offset, sigma: sigma(*blur), color: *color })
        }
        _ => None,
    }).filter(|stage| match stage {
        FxStage::Matrix(_) => true,
        FxStage::Blur { sigma } => sigma.width.is_finite() && sigma.height.is_finite(),
        FxStage::DropShadow { offset, sigma, .. } =>
            offset.x.is_finite() && offset.y.is_finite() && sigma.width.is_finite() && sigma.height.is_finite(),
    }).collect()
}

pub(crate) fn reach(stages: &[FxStage], dpi: f32) -> wt::Size {
    let mut r = wt::Size::ZERO;
    let limit = wt::MAX_FILTER_REACH_PX / dpi;
    for stage in stages {
        let (s, off) = match stage {
            FxStage::Matrix(_) => continue,
            FxStage::Blur { sigma } => (sigma, wt::Point::ZERO),
            FxStage::DropShadow { sigma, offset, .. } => (sigma, *offset),
        };
        r.width = (r.width + 3. * s.width + off.x.abs() + 1.).min(limit);
        r.height = (r.height + 3. * s.height + off.y.abs() + 1.).min(limit);
    }
    r
}

pub(crate) fn expand(r: wt::Rect, by: wt::Size) -> wt::Rect {
    if is_empty(r) { return wt::Rect::ZERO; }
    wt::Rect::new((r.x - by.width).max(f32::MIN), (r.y - by.height).max(f32::MIN),
        r.width + 2. * by.width, r.height + 2. * by.height)
}
fn clipped(r: wt::Rect, visible: ClipBounds) -> wt::Rect {
    if is_empty(r) { wt::Rect::ZERO } else { visible.map_or(r, |v| intersect(r, v)) }
}
fn fold_matrix(stages: &[FxStage], outer: &Option<Arc<ColorMatrix>>) -> Option<Arc<ColorMatrix>> {
    let mut group = None;
    for stage in stages {
        if let FxStage::Matrix(m) = stage {
            group = Some(group.map_or(**m, |prev| m.then_inner(&prev)));
        }
    }
    group.map_or_else(|| outer.clone(), |inner|
        Some(Arc::new(outer.as_ref().map_or(inner, |outer| outer.then_inner(&inner)))))
}

#[derive(Clone)]
struct Resolved {
    opacity: f32, matrix: Option<Arc<ColorMatrix>>, layer: Option<u32>, blocked: bool, hidden: bool,
}
impl Default for Resolved {
    fn default() -> Self { Self { opacity: 1., matrix: None, layer: None, blocked: false, hidden: false } }
}
struct Scope<'a> {
    parent: usize,
    /// Identity filters and opacities leave backdrops on the enclosing surface.
    backdrop_owner: usize,
    /// Measured targets in list order, consumed when emission reaches their item.
    pending: VecDeque<(usize, BackdropPlan)>,
    /// Blend groups that read this surface. Their splits are funded with the groups themselves.
    blends: Vec<usize>,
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
    layer: LayerPlan<'a>,
}
impl<'a> Scope<'a> {
    fn new(parent: usize, visible: ClipBounds, kind: LayerKind, opacity: f32, stages: Vec<FxStage>, shape: Option<ShapeMask<'a>>, dpi: f32) -> Self {
        let layer = LayerPlan { kind, parent: None, extent: wt::Rect::ZERO, opacity, stages, shape,
            outer_clip: None, backdrops: Vec::new(), layered: false, luminance: false, content_splits: 0 };
        Self { parent, backdrop_owner: 0, pending: VecDeque::new(), blends: Vec::new(), source_pos: None, in_source: None, visible, draws: 0,
            ink: wt::Rect::ZERO, reach: reach(&layer.stages, dpi), wants: false, id: None, inside: Resolved::default(), layer }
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
    fn finish(&mut self) {
        let l = &mut self.layer;
        l.extent = match l.kind {
            LayerKind::Root => self.visible.unwrap_or(wt::Rect::ZERO),
            LayerKind::Mask if self.source_pos.is_some() => l.extent,
            LayerKind::Filter => clipped(expand(self.ink, self.reach), self.visible.map(|v| expand(v, self.reach))),
            _ => clipped(self.ink, self.visible),
        };
        if l.kind != LayerKind::Root || self.visible.is_some() {
            self.pending.retain_mut(|(_, backdrop)| {
                backdrop.extent = intersect(backdrop.extent, l.extent);
                !is_empty(backdrop.extent)
            });
        }
        let backdrop = !self.pending.is_empty() || !self.blends.is_empty();
        let group = self.draws > 1 || backdrop;
        self.wants = match l.kind {
            LayerKind::Root => backdrop, // A missing viewport is charged as a fallback.
            _ if is_empty(l.extent) => false,
            LayerKind::Opacity => l.opacity < 1. && group,
            LayerKind::Filter => !l.stages.is_empty() && (group || self.reach != wt::Size::ZERO),
            LayerKind::ClipShape => true,
            LayerKind::Mask => self.source_pos.is_some(),
            LayerKind::Blend(_) => true,
            LayerKind::Isolate => !self.blends.is_empty(),
        };
    }
}

pub(crate) fn chain_unit(chain: &FxChain) -> (f64, f64) {
    chain.passes.iter().fold((1.0, 1.0), |(x, y), pass| (x.max(pass.scale.0), y.max(pass.scale.1)))
}

pub(crate) fn snapped_start(start: f32, dpi: f64, unit: f64) -> f64 {
    (f64::from(start) * dpi / unit + 0.01).floor() * unit
}

/// Outward-snapped device pixels, including the extra cell a fractional viewport origin can need.
pub(crate) fn snapped_px(extent: wt::Rect, dpi: f64, unit: (f64, f64)) -> (u64, u64) {
    let axis = |start, end, unit| {
        let lo = snapped_start(start, dpi, unit);
        let hi = (f64::from(end) * dpi / unit - 0.01).ceil() * unit;
        (hi - lo + unit).max(unit) as u64
    };
    (axis(extent.x, extent.right(), unit.0), axis(extent.y, extent.bottom(), unit.1))
}

fn layer_cost(l: &LayerPlan, backdrops: &VecDeque<(usize, BackdropPlan)>, dpi: f32) -> Option<(u64, u64)> {
    if is_empty(l.extent) { return None; }
    let (mut passes, mut pixels) = (0u64, 0u64);
    let mut add_chain = |stages: &[FxStage], rect, segments: u64| {
        let chain = fx_passes(stages, dpi);
        let (w, h) = snapped_px(rect, f64::from(dpi), chain_unit(&chain));
        if chain.too_large || w > 8190 || h > 8190 { return None; }
        passes = passes.saturating_add(segments).saturating_add(chain.passes.len() as u64);
        pixels = pixels.saturating_add(segments.saturating_mul(w.saturating_mul(h)));
        for pass in chain.passes {
            pixels = pixels.saturating_add((w / pass.scale.0 as u64).saturating_mul(h / pass.scale.1 as u64));
        }
        Some(())
    };
    let segments = if l.kind == LayerKind::Mask { 2u64 } else { 1 };
    add_chain(&l.stages, l.extent, segments.saturating_add(backdrops.len() as u64))?;
    for (_, b) in backdrops {
        add_chain(&b.stages, intersect(expand(b.extent, reach(&b.stages, dpi)), l.extent), 0)?;
    }
    Some((passes, pixels))
}

/// Fund an owner's own passes, then each directly owned blend together with its split.
/// A root needed only for blending, or an isolation group, consumes nothing if no blend fits.
///
/// A split costs what the group covers, not what its owner does: a copy of the owner under the
/// group, as large as the group, and the pass that carries on in the owner's own texture.
fn fund(scope: &Scope, children: &mut [Scope], first_child: usize, available: (u64, u64), dpi: f32) -> Option<(u64, u64)> {
    let l = &scope.layer;
    let mut cost = if matches!(l.kind, LayerKind::Blend(_)) {
        // The owner reserved this group's passes along with the segment it will read.
        if !l.layered { return None; }
        (0, 0)
    } else {
        if available.0 == 0 || available.1 == 0 { return None; }
        layer_cost(l, &scope.pending, dpi)?
    };
    if cost.0 > available.0 || cost.1 > available.1 { return None; }
    if !scope.blends.is_empty() {
        let mut funded = false;
        for &id in &scope.blends {
            let child = &mut children[id - first_child];
            let Some((p, t)) = layer_cost(&child.layer, &child.pending, dpi) else { continue };
            let (w, h) = snapped_px(child.layer.extent, f64::from(dpi), (1.0, 1.0));
            let next = (cost.0.saturating_add(2).saturating_add(p), cost.1.saturating_add(w.saturating_mul(h)).saturating_add(t));
            if next.0 <= available.0 && next.1 <= available.1 {
                cost = next;
                child.layer.layered = true;
                funded = true;
            }
        }
        if !funded && (l.kind == LayerKind::Isolate || (l.kind == LayerKind::Root && scope.pending.is_empty())) {
            return None;
        }
    }
    Some(cost)
}

#[derive(Clone, Copy)]
struct State {
    scope: usize, bounds: ClipBounds, rounded: Option<RoundedClip>, transform: Affine, clip_base: usize,
    mask_source: Option<usize>, skip_source: bool,
}
struct Frame { kind: FrameKind, saved: State, emitted_clip: bool }
struct Planner<'a> {
    plan: PaintPlan<'a>, scopes: Vec<Scope<'a>>, stack: Vec<Frame>, clips: Vec<wt::Rect>,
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
            self.plan.ops.push(PaintOp::PopClip);
        }
        let id = self.state.scope;
        self.state = frame.saved;
        if id == self.state.scope { return; }
        let scope = &mut self.scopes[id];
        if self.measuring {
            // Transparent groups forward their effects in display-list order.
            let forward = match scope.layer.kind {
                LayerKind::Mask => scope.source_pos.is_none() || is_empty(scope.layer.extent),
                LayerKind::Isolate => scope.blends.is_empty(),
                _ => false,
            };
            let pending = if forward { std::mem::take(&mut scope.pending) } else { VecDeque::new() };
            scope.finish();
            // A filter or opacity enclosing a mask must run after coverage has been applied.
            let (r, n) = if scope.wants { (scope.layer.extent, if scope.layer.kind == LayerKind::Mask { 2 } else { 1 }) }
                else { (scope.ink, scope.draws) };
            let add_ink = !is_empty(scope.layer.extent) || scope.layer.kind == LayerKind::Mask;
            let is_blend = scope.wants && matches!(scope.layer.kind, LayerKind::Blend(_));
            let nested = if scope.wants { Vec::new() } else { std::mem::take(&mut scope.blends) };
            let parent = &mut self.scopes[self.state.scope];
            if add_ink { parent.add(r, n); }
            if is_blend { parent.blends.push(id); }
            if !nested.is_empty() {
                if parent.blends.is_empty() { parent.blends = nested; } else { parent.blends.extend(nested); }
            }
            if forward {
                let owner = parent.backdrop_owner;
                self.scopes[owner].pending.extend(pending);
            }
        } else if scope.layer.layered {
            self.plan.ops.push(PaintOp::EndLayer(scope.id.unwrap()));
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
            self.plan.stats.approximated_clips += usize::from(self.state.rounded.is_some());
            self.state.rounded = Some(RoundedClip { rect: mapped, radii: scale_radii(radii, self.state.transform.scale()) });
        }
        self.clips.push(bounds);
        self.plan.ops.push(PaintOp::PushClip(bounds));
        self.stack.last_mut().unwrap().emitted_clip = true;
        self.plan.stats.clips_pushed += 1;
        self.plan.stats.max_clip_depth = self.plan.stats.max_clip_depth.max(self.clips.len());
    }
    fn enter(&mut self, kind: LayerKind, opacity: f32, ops: &[wt::FilterOp], shape: Option<&'a wt::ClipShape>) {
        self.push(match kind { LayerKind::Opacity => FrameKind::Opacity, LayerKind::Filter => FrameKind::Filter,
            LayerKind::ClipShape => FrameKind::Clip, LayerKind::Mask => FrameKind::Mask,
            LayerKind::Blend(_) | LayerKind::Isolate => FrameKind::Group, LayerKind::Root => unreachable!() });
        let id = self.next_scope;
        self.next_scope += 1;
        if self.measuring {
            let xf = self.state.transform;
            let visible = shape.map_or(self.state.bounds, |s| Some(clipped(self.mapped(shape_bounds(s)), self.state.bounds)));
            let mut scope = Scope::new(self.state.scope, visible, kind, opacity, stages(ops, xf),
                shape.map(|shape| ShapeMask { shape, transform: xf }), self.dpi);
            scope.in_source = self.state.mask_source;
            let identity = (kind == LayerKind::Opacity && opacity == 1.) || (kind == LayerKind::Filter && scope.layer.stages.is_empty());
            scope.backdrop_owner = if identity { self.scopes[self.state.scope].backdrop_owner } else { id };
            self.scopes.push(scope);
        }
        if matches!(kind, LayerKind::Blend(_)) && self.scopes[id].layer.layered {
            let owner = self.scopes[self.state.scope].backdrop_owner;
            let extent = self.scopes[id].layer.extent;
            // An empty filter chain marks a copy of the owner's segment before a blended group.
            self.emit_split(owner, BackdropPlan { rect: extent, radii: wt::BorderRadii::ZERO, transform: Affine::IDENTITY,
                stages: Vec::new(), extent, rounded_clip: None, open_clips: Vec::new() });
        }
        self.state.scope = id;
        let scope = &mut self.scopes[id];
        if scope.layer.layered {
            self.plan.ops.push(PaintOp::BeginLayer(scope.id.unwrap()));
            self.state.clip_base = self.clips.len();
            if kind != LayerKind::Opacity { scope.layer.outer_clip = self.state.rounded.take(); }
            if kind == LayerKind::Mask { self.state.bounds = Some(scope.layer.extent); }
        }
        if opacity == 0. || scope.inside.hidden { self.state.bounds = Some(wt::Rect::ZERO); }
        if kind == LayerKind::Filter && (self.measuring || scope.layer.layered) {
            self.state.bounds = self.state.bounds.map(|b| expand(b, scope.reach));
        }
        if let Some(shape) = shape {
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
                self.plan.ops.push(PaintOp::MaskSource(scope.id.unwrap()));
            } else {
                self.state.skip_source = true;
            }
        }
    }
    fn draw(&mut self, item: &'a wt::DisplayItem, local: wt::Rect) {
        if self.state.skip_source { return; }
        let ink = clipped(self.mapped(local), self.state.bounds);
        let scope = &mut self.scopes[self.state.scope];
        if self.measuring { scope.add(ink, 1); return; }
        self.plan.stats.items += 1;
        if is_empty(ink) || scope.inside.opacity == 0. { self.plan.stats.culled += 1; return; }
        self.plan.stats.drawn += 1;
        self.plan.stats.flattened_opacity += usize::from(scope.inside.opacity < 1.);
        self.plan.ops.push(PaintOp::Draw(PlannedItem { item, transform: self.state.transform, opacity: scope.inside.opacity,
            matrix: scope.inside.matrix.clone(), rounded_clip: self.state.rounded }));
    }
    fn backdrop(&mut self, pos: usize, rect: wt::Rect, radii: wt::BorderRadii, ops: &[wt::FilterOp]) {
        if self.state.mask_source.is_some() { return; }
        let owner = self.scopes[self.state.scope].backdrop_owner;
        if self.measuring {
            let extent = clipped(self.mapped(rect), self.state.bounds);
            if is_empty(extent) { return; }
            let transform = self.state.transform;
            let stages = stages(ops, transform);
            if !stages.is_empty() {
                self.scopes[owner].pending.push_back((pos, BackdropPlan { rect, radii, transform, stages,
                    extent, rounded_clip: None, open_clips: Vec::new() }));
            }
        } else {
            let scope = &mut self.scopes[owner];
            if !scope.layer.layered || !scope.pending.front().is_some_and(|(at, _)| *at == pos) { return; }
            let (_, b) = scope.pending.pop_front().unwrap();
            self.emit_split(owner, b);
        }
    }
    fn emit_split(&mut self, owner: usize, mut b: BackdropPlan) {
        let scope = &mut self.scopes[owner];
        b.open_clips.extend_from_slice(&self.clips[self.state.clip_base..]);
        b.rounded_clip = self.state.rounded;
        let index = scope.layer.backdrops.len() as u32;
        scope.layer.backdrops.push(b);
        self.plan.ops.push(PaintOp::Backdrop { layer: scope.id.unwrap(), index });
    }
    fn walk(&mut self, list: &'a wt::DisplayList) {
        use wt::DisplayItem::*;
        self.next_scope = 1;
        for (pos, item) in list.items.iter().enumerate() {
            match item {
                PushMask { bounds } => {
                    self.enter(LayerKind::Mask, 1., &[], None);
                    if self.measuring {
                        // Nothing of a masked group shows outside the mask's bounds: with them
                        // empty or off screen the group is hidden, as the software raster hides it.
                        let extent = clipped(self.mapped(*bounds), self.state.bounds);
                        self.scopes[self.state.scope].layer.extent = extent;
                        self.state.bounds = Some(extent);
                    } else if !self.scopes[self.state.scope].layer.layered {
                        // Without a layer (no source, or folded) the group is still cut at the bounds.
                        self.clip(*bounds, wt::BorderRadii::ZERO);
                    }
                }
                MaskSource { luminance } => self.mask_source(pos, *luminance),
                PopMask => self.pop(FrameKind::Mask),
                PushGroup { blend: wt::BlendMode::Normal, isolate: false } => self.push(FrameKind::Group),
                PushGroup { blend: wt::BlendMode::Normal, isolate: true } => self.enter(LayerKind::Isolate, 1., &[], None),
                PushGroup { blend, .. } => self.enter(LayerKind::Blend(*blend), 1., &[], None),
                PopGroup => self.pop(FrameKind::Group),
                PushClip { rect, radii } => { self.push(FrameKind::Clip); self.clip(*rect, *radii); }
                PushClipShape(shape) => self.enter(LayerKind::ClipShape, 1., &[], Some(shape)),
                PushFilter { ops, .. } => self.enter(LayerKind::Filter, 1., ops, None),
                PushOpacity(a) => self.enter(LayerKind::Opacity, if a.is_finite() { a.clamp(0., 1.) } else { 1. }, &[], None),
                PushTransform(m) => {
                    self.push(FrameKind::Transform);
                    self.state.transform = self.state.transform.then_inner(&Affine::from_array(*m));
                }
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
                draw => if let Some(local) = item_bounds(draw) { self.draw(draw, local); },
            }
        }
        self.plan.stats.unclosed_pushes += self.stack.len();
        while !self.stack.is_empty() { self.close(); }
    }
    fn resolve(&mut self, env: PlanEnv) {
        let (mut passes, mut pixels) = (u64::from(env.pass_budget), env.texel_budget);
        let mut next_layer = 0;
        for id in 0..self.scopes.len() {
            let parent = self.scopes[id].parent;
            let mut inside = self.scopes[parent].inside.clone();
            inside.hidden |= self.scopes[id].in_source.is_some_and(|mask| !self.scopes[mask].layer.layered);
            let owner = self.scopes[parent].backdrop_owner;
            let (current, children) = self.scopes.split_at_mut(id + 1);
            let scope = &mut current[id];
            // Ink that no pixel of its scope can show, and a mask whose bounds leave no pixel.
            inside.hidden |= id != 0 && is_empty(scope.layer.extent) && (scope.draws != 0 || scope.source_pos.is_some());
            if scope.wants && !inside.hidden {
                scope.id = Some(next_layer);
                next_layer += 1;
                scope.layer.parent = inside.layer;
                if !inside.blocked {
                    if let Some(matrix) = &inside.matrix { scope.layer.stages.push(FxStage::Matrix(matrix.clone())); }
                    if let Some((p, t)) = fund(scope, children, id + 1, (passes, pixels), env.dpi) {
                        passes -= p;
                        pixels -= t;
                        scope.layer.layered = true;
                        scope.layer.opacity *= inside.opacity;
                        inside = Resolved { layer: scope.id, ..Default::default() };
                        self.plan.stats.layers += 1;
                        self.plan.stats.layer_passes += p;
                        self.plan.stats.layer_texels = self.plan.stats.layer_texels.saturating_add(t);
                    } else {
                        if inside.matrix.is_some() { scope.layer.stages.pop(); }
                        // A surface requested solely by a blend can disappear. Count the fold at
                        // the blend itself and leave unrelated effects free to use the budget.
                        if !scope.pending.is_empty() || !matches!(scope.layer.kind, LayerKind::Root | LayerKind::Isolate) {
                            inside.blocked = true;
                            self.plan.stats.folded_layer();
                        }
                    }
                }
            }
            let l = &scope.layer;
            if !l.layered {
                scope.backdrop_owner = owner;
                inside.opacity *= l.opacity;
                inside.matrix = fold_matrix(&l.stages, &inside.matrix);
            }
            scope.inside = inside;
        }
        self.plan.stats.texels_left = if env.texel_budget == PlanEnv::AUTO && self.scopes[0].visible.is_none() {
            u64::MAX
        } else { pixels };
        self.plan.stats.passes_left = passes;
    }
}

/// Plans with a 256-pass budget and up to sixteen viewport-sized device surfaces.
pub fn plan_paint(list: &wt::DisplayList) -> PaintPlan<'_> { plan_paint_with(list, PlanEnv::default()) }

pub fn plan_paint_with(list: &wt::DisplayList, mut env: PlanEnv) -> PaintPlan<'_> {
    let viewport = wt::Rect::new(0., 0., list.viewport.width, list.viewport.height);
    let bounds = (!is_empty(viewport)).then_some(viewport);
    if !env.dpi.is_finite() || env.dpi <= 0. { env.dpi = 1.; }
    if env.texel_budget == PlanEnv::AUTO && bounds.is_some() {
        let axis = |v| (f64::from(v) * f64::from(env.dpi)).ceil() as u64;
        env.texel_budget = axis(viewport.width).saturating_mul(axis(viewport.height)).saturating_mul(16);
    }
    let root = Scope::new(0, bounds, LayerKind::Root, 1., Vec::new(), None, env.dpi);
    let state = State { scope: 0, bounds, rounded: None, transform: Affine::IDENTITY, clip_base: 0,
        mask_source: None, skip_source: false };
    let mut planner = Planner { plan: PaintPlan::default(), scopes: vec![root], stack: Vec::new(), clips: Vec::new(),
        open: [0; 7], state, measuring: true, next_scope: 1, dpi: env.dpi };
    planner.walk(list);
    planner.scopes[0].finish();
    planner.plan.stats = PaintStats::default();
    planner.resolve(env);
    planner.measuring = false;
    let root_layer = planner.scopes[0].layer.layered;
    if root_layer { planner.plan.ops.push(PaintOp::BeginLayer(0)); }
    planner.walk(list);
    if root_layer { planner.plan.ops.push(PaintOp::EndLayer(0)); }
    planner.plan.layers = planner.scopes.into_iter().filter(|s| s.id.is_some()).map(|s| s.layer).collect();
    planner.plan
}

#[cfg(test)]
#[path = "paint_plan_tests.rs"]
mod tests;
