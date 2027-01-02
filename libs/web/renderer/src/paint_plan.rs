#![forbid(unsafe_code)]
//! Measures visible ink bottom-up and resolves compositing scopes in pre-order. A second walk
//! emits balanced clip and layer operations, including for malformed or unclosed pushes.

use crate::affine::{Affine, ColorMatrix};
use crate::draw_web_box::RoundedClip;
use crate::draw_web_fx::FxChain;
use crate::svg_reference::SvgGraph;
use crate::WebResourceStore;
use crate::wt;
use makepad_widgets::log;
use makepad_widgets::makepad_platform::HardwareBudgets;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Once};
#[path = "paint_plan_budget.rs"]
mod budget;
pub use budget::PlanEnv;
pub(crate) use budget::{chain_unit, expand, reach, snapped_px, snapped_start};
use budget::stages;
#[path = "paint_plan_scratch.rs"]
mod scratch;
pub use scratch::{LayerSpec, PaintPlanScratch, PlanOp};
use scratch::{IndexedShape, OpacityTarget, ScratchPool};
#[path = "paint_plan_3d.rs"]
mod plane3d;
pub use plane3d::PlanePlan;
pub(crate) use plane3d::{mul3, translation3, IDENTITY3};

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

pub(crate) fn union_rect(a: wt::Rect, b: wt::Rect) -> wt::Rect {
    if is_empty(a) { return b; }
    if is_empty(b) { return a; }
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    wt::Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

/// `rect`, which the upright `xf` maps to layout pixels, with every edge on the nearest device
/// pixel boundary. Boxes that share an edge then neither blend over each other nor leave a seam.
pub(crate) fn snap_rect(xf: Affine, dpi: f32, rect: wt::Rect) -> wt::Rect {
    // Layout places boxes on 64ths of a pixel. A threshold between those steps keeps an edge
    // halfway between two pixels on one of them, whatever rounding its offsets went through.
    let edge = |v: f32, scale: f32, offset: f32| {
        let (scale, offset) = (f64::from(scale) * f64::from(dpi), f64::from(offset) * f64::from(dpi));
        (((f64::from(v) * scale + offset + 0.5 + 1.0 / 256.0).floor() - offset) / scale) as f32
    };
    let (x, y) = (edge(rect.x, xf.a, xf.tx), edge(rect.y, xf.d, xf.ty));
    let snapped = wt::Rect::new(x, y, edge(rect.right(), xf.a, xf.tx) - x, edge(rect.bottom(), xf.d, xf.ty) - y);
    if crate::draw_order::finite(snapped) { snapped } else { rect }
}

/// The upright `xf` with its translation rounded to whole device pixels, as [`snap_rect`] rounds.
fn whole_translation(xf: Affine, dpi: f32) -> Affine {
    let whole = |v: f32| ((f64::from(v) * f64::from(dpi) + 0.5 + 1.0 / 256.0).floor() / f64::from(dpi)) as f32;
    let moved = Affine { tx: whole(xf.tx), ty: whole(xf.ty), ..xf };
    if moved.is_finite() { moved } else { xf }
}

/// Whether boxes under transform `m` keep their edges on device pixels: a translation, or the
/// zoom of the whole page, outside every other scale.
fn keeps_grid(m: &[f32; 6], outer: Affine) -> bool {
    let [a, b, c, d, x, y] = *m;
    (b, c) == (0., 0.) && a == d && (a == 1. || (a > 0. && (x, y) == (0., 0.) && (outer.a, outer.d) == (1., 1.)))
}

pub(crate) fn has_radii(r: wt::BorderRadii) -> bool {
    r.tl > 0.0 || r.tr > 0.0 || r.br > 0.0 || r.bl > 0.0
}

/// One radius per corner in viewport coordinates can't describe an ellipse.
pub(crate) fn stretches_corners(xf: Affine) -> bool {
    xf.a.abs() != xf.d.abs()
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

/// The rounded clip that cuts like `inner` and `outer` together within the rectangle they have in
/// common, which the pass clips to. There is none when an arc of each shows there, unless every
/// arc that shows rounds a corner of that rectangle.
fn common_rounded_clip(inner: RoundedClip, outer: RoundedClip) -> Option<RoundedClip> {
    let rect = intersect(inner.rect, outer.rect);
    // Each corner's radius, and how far inside it the corner of the common rectangle is.
    let arcs = |clip: RoundedClip| {
        let (c, r) = (clip.rect, crate::draw_web_calls::fit_radii(clip.radii, clip.rect.width, clip.rect.height));
        let (left, top) = (rect.x - c.x, rect.y - c.y);
        let (right, bottom) = (c.right() - rect.right(), c.bottom() - rect.bottom());
        [(r.tl, left, top), (r.tr, right, top), (r.br, right, bottom), (r.bl, left, bottom)]
    };
    let shows = |&(r, dx, dy): &(f32, f32, f32)| dx < r && dy < r && (r - dx).powi(2) + (r - dy).powi(2) > r * r + 1e-3;
    let (inner_arcs, outer_arcs) = (arcs(inner), arcs(outer));
    if !outer_arcs.iter().any(shows) { return Some(inner); }
    if !inner_arcs.iter().any(shows) { return Some(outer); }
    let mut radii = [0f32; 4];
    for (i, arc) in inner_arcs.iter().enumerate().chain(outer_arcs.iter().enumerate()).filter(|(_, arc)| shows(arc)) {
        if arc.1.max(arc.2) > 1e-3 { return None; }
        radii[i] = radii[i].max(arc.0);
    }
    let [tl, tr, br, bl] = radii;
    let (width, height) = (rect.width + 1e-3, rect.height + 1e-3);
    (tl + tr <= width && bl + br <= width && tl + bl <= height && tr + br <= height)
        .then_some(RoundedClip { rect, radii: wt::BorderRadii { tl, tr, br, bl } })
}

fn needs_two_pass(items: &[wt::DisplayItem], overrides: &crate::compositor::LayerOverrides) -> bool {
    use crate::compositor::LayerValue;
    let mut turned = false;
    let mut stretched = overrides.pinch.is_some_and(|m| stretches_corners(Affine::from_array(m)));
    let mut rounded_override = false;
    for value in overrides.values.values() {
        match value {
            LayerValue::Transform(m) => {
                let xf = Affine::from_array(*m);
                if !xf.is_axis_aligned() { return true; }
                stretched |= stretches_corners(xf);
            }
            LayerValue::ClipPath(_, radii) => rounded_override |= has_radii(*radii),
            _ => {}
        }
    }
    items.iter().any(|item| match item {
        wt::DisplayItem::PushTransform(m) => {
            let xf = Affine::from_array(*m);
            turned |= !xf.is_axis_aligned();
            stretched |= stretches_corners(xf);
            false
        }
        wt::DisplayItem::PushClip { radii, .. } => turned || (stretched && (rounded_override || has_radii(*radii))),
        wt::DisplayItem::PushOpacity(_)
        | wt::DisplayItem::PushFilter(_)
        | wt::DisplayItem::PushClipShape(_)
        | wt::DisplayItem::PushMask { .. }
        | wt::DisplayItem::PushSvgMask(_)
        | wt::DisplayItem::PushSvgFilter(_)
        | wt::DisplayItem::PushSvgClipPath(_)
        | wt::DisplayItem::BackdropFilter(_) => true,
        wt::DisplayItem::PushGroup { blend, isolate } => *isolate || *blend != wt::BlendMode::Normal,
        _ => false,
    })
}

/// The clip a draw is under: the rectangle every open clip leaves, `None` when nothing bounds it.
type ClipBounds = Option<wt::Rect>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum FxStage {
    Svg(Arc<SvgGraph>),
    Matrix(Arc<ColorMatrix>),
    Blur { sigma: wt::Size },
    DropShadow { offset: wt::Point, sigma: wt::Size, color: wt::Color },
}

#[derive(Default)]
pub(crate) struct TextBoundsMemo {
    widths: HashMap<(u32, u32, u32), f32>,
    scanned_bytes: usize,
}

impl TextBoundsMemo {
    /// The memo for another plan: its widths are of the last plan's list.
    fn cleared(mut self) -> Self {
        self.widths.clear();
        self.scanned_bytes = 0;
        self
    }

    fn width(&mut self, list: &wt::DisplayList, font_id: wt::FontTableId, span: wt::TextSpan, font: &wt::FontSpec, em: f32) -> f32 {
        let key = (font_id.0, span.start, span.len);
        if let Some(&w) = self.widths.get(&key) {
            return w;
        }
        let text = list.text(span);
        // Cap aggregate text-bounds scans across overlapping/shared arena slices to O(items + arena).
        let w = if self.scanned_bytes > list.text_arena.len().max(4096) {
            let per_byte = em + font.letter_spacing.max(0.0) + font.word_spacing.max(0.0);
            text.len() as f32 * if per_byte.is_finite() { per_byte } else { em }
        } else {
            self.scanned_bytes = self.scanned_bytes.saturating_add(text.len());
            let extra = font.spacing(text);
            let extra = if extra.is_finite() { extra.max(0.0) } else { 0.0 };
            text.chars().count() as f32 * em + extra
        };
        if list.items.len() > 32 || self.scanned_bytes > 512 {
            self.widths.insert(key, w);
        }
        w
    }
}

/// The bounds of what `item` of `list` draws, in its own coordinates; `None` for the state items.
///
/// A text run's box is not known without shaping, so it gets a generous one from its font in
/// `list`: an em around it, three ems tall, and as wide as `max_width` or, without one, an em
/// per character.
pub fn item_bounds_in(list: &wt::DisplayList, item: &wt::DisplayItem) -> Option<wt::Rect> {
    item_bounds_memo(list, item, None)
}

pub(crate) fn item_bounds_memo(list: &wt::DisplayList, item: &wt::DisplayItem, memo: Option<&mut TextBoundsMemo>) -> Option<wt::Rect> {
    use wt::DisplayItem::*;
    Some(match item {
        PushClip { .. } | PushClipShape(_) | PopClip | PushOpacity(_) | PopOpacity | PushTransform(_)
        | PopTransform | PushScroll { .. } | PopScroll | PushFilter(_) | PopFilter | BackdropFilter(_)
        | PushMask { .. } | MaskSource { .. } | PopMask | PushGroup { .. } | PopGroup | PushSvgFilter(_) | PushSvgClipPath(_) | PushSvgMask(_)
        | PushTransform3D(_) | PopTransform3D | PushScene3D | BeginPlane3D(_) | EndPlane3D | PopScene3D
        | SurfaceHitRegion { .. } | SetImageRendering { .. } => {
            return None;
        }
        EmbedSurface { rect, .. } | FillRect { rect, .. } | DrawImage { rect, .. } | DrawSvg { rect, .. } | DrawCanvas { rect, .. } | DrawVideo { rect, .. } => *rect,
        FillGradient(g) => g.rect,
        FillImage(f) => f.rect,
        Border(b) => b.rect,
        FormControl(c) => c.rect,
        BoxShadow(s) => {
            let wt::BoxShadowData { rect, offset, blur, spread, inset, .. } = **s;
            if inset {
                rect
            } else {
                let reach = spread.max(0.0) + blur.max(0.0) * 1.5 + 1.0;
                wt::Rect {
                    x: rect.x + offset.x - reach, y: rect.y + offset.y - reach,
                    width: rect.width + reach * 2.0, height: rect.height + reach * 2.0,
                }
            }
        }
        TextRun { pos, max_width, span, font_id, decoration, .. } => {
            let font = list.font_or_default(*font_id);
            let em = font.size_px.max(1.0);
            let width = if *max_width > 0.0 && max_width.is_finite() {
                *max_width
            } else if let Some(memo) = memo {
                memo.width(list, *font_id, *span, font, em)
            } else {
                let text = list.text(*span);
                let extra = font.spacing(text);
                let extra = if extra.is_finite() { extra.max(0.0) } else { 0.0 };
                text.chars().count() as f32 * em + extra
            };
            let decoration = decoration.as_deref().copied().unwrap_or_default();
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
    /// Its straight edges are drawn on device pixel boundaries (see [`State::on_grid`]).
    pub(crate) on_grid: bool,
    /// A picture is sampled at its nearest texel (`image-rendering: pixelated | crisp-edges`).
    pub(crate) pixelated: bool,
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
    /// Draws up to the matching `EndPlane` are in the local space of plane `n`
    /// ([`PaintPlan::planes`]), seen through its homography.
    BeginPlane(u32),
    EndPlane,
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
    /// The 3D planes `BeginPlane` names.
    pub planes: Vec<PlanePlan>,
    pub stats: PaintStats,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameKind { Clip, Opacity, Transform, Scroll, Filter, Mask, Group, Scene, Plane }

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LayerKind {
    Root, Opacity, Filter, ClipShape,
    /// A `PushClip` whose edges are at an angle or whose corners stretch into ellipses.
    TurnedClip,
    Mask, Blend(wt::BlendMode), Isolate,
}

/// What a [`LayerKind::ClipShape`] or [`LayerKind::TurnedClip`] layer shows through.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MaskShape<'a> {
    Shape(&'a wt::ClipShape),
    Box(RoundedClip),
    /// An SVG `<clipPath>` or `<mask>`, looked up in the store when the layer is drawn.
    SvgClip(&'a wt::SvgClipPathData),
    SvgMask(&'a wt::SvgMaskData),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShapeMask<'a> { pub shape: MaskShape<'a>, pub transform: Affine }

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
    /// The one nonidentity opacity contributing to this value, if it can change independently.
    opacity_item: Option<usize>,
}
impl Default for Resolved {
    fn default() -> Self { Self { opacity: 1., matrix: None, layer: None, blocked: false, hidden: false, has_host_backdrop: false, opacity_item: None } }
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
/// What measuring learns about a [`LayerKind::TurnedClip`].
struct TurnedClip {
    /// The turned clip it is in.
    outer: Option<usize>,
    /// Viewport coordinates to the clip's, where its box is grown by a rounding error.
    to_clip: Affine,
    clip: RoundedClip,
    /// Some ink in it may be outside it.
    leaves: bool,
    /// A backdrop filter in it reads what is under it: it cannot be a surface of its own.
    shared: bool,
}
struct Scope {
    open_item: usize,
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
    /// It is in a 3D plane: only opacity and filters take a layer there.
    in_plane: bool,
    turned: Option<TurnedClip>,
    visible: ClipBounds,
    draws: usize,
    mask_child: bool,
    opacity_item: Option<usize>,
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
        Self { open_item: usize::MAX, parent, backdrop_owner: 0, extras: None, host_crop: None,
            source_pos: None, in_source: None, in_plane: false, turned: None, visible, draws: 0, mask_child: false, opacity_item: None,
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
    /// The plane the draws are in; `transform`, `bounds` and `rounded` are then in its space.
    plane: Option<u32>,
    /// The plane is a piece of the innermost open 3D context.
    piece: bool,
    /// The scope that took the open plane's ink as a whole: local ink stays out of it.
    ink_owner: Option<usize>,
    /// Boxes have their edges on device pixels, as layout places them: under scrolls,
    /// translations and the page's zoom. Under any other transform they keep antialiased
    /// edges, so a box that scales or turns slowly does not move in steps.
    on_grid: bool,
    /// The translation of `transform` before it was rounded to device pixels, while `on_grid`.
    exact: (f32, f32),
    /// The innermost turned clip, while measuring.
    turned: Option<usize>,
}
struct Frame { kind: FrameKind, saved: State, emitted_clip: bool }
struct Planner<'a> {
    resources: Option<&'a WebResourceStore>,
    pass_budget: usize,
    plan: &'a mut PaintPlanScratch, scopes: Vec<Scope>, stack: Vec<Frame>, clips: Vec<wt::Rect>,
    open: [usize; 9], state: State, two_pass: bool, measuring: bool, next_scope: usize, dpi: f32, text_memo: TextBoundsMemo,
    /// The last `SetImageRendering`: no push or pop restores it.
    pixelated: bool,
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
        match frame.kind {
            FrameKind::Plane => self.close_plane(&frame.saved),
            FrameKind::Scene => self.close_scene(),
            _ => {}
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
            // A filter enclosing a mask must run after coverage. Opacity alone can be
            // applied by the mask composite, even though the mask owns two targets.
            let (r, n, masked) = if scope.wants { (scope.layer.extent, 1, scope.layer.kind == LayerKind::Mask) }
                else { (scope.ink, scope.draws, scope.mask_child) };
            let add_ink = !is_empty(scope.layer.extent) || scope.layer.kind == LayerKind::Mask;
            let is_blend = scope.wants && matches!(scope.layer.kind, LayerKind::Blend(_));
            // Only a filter with visible output can force a clip target.
            // An indexed walk may have culled the entire filter subtree.
            if add_ink && (scope.reach != wt::Size::ZERO || matches!(scope.layer.stages.first(), Some(FxStage::Svg(_)))) {
                self.note_ink(None);
            }
            let (parents, child) = self.scopes.split_at_mut(id);
            let parent = &mut parents[self.state.scope];
            // A plane's scope outside it took the plane's projected ink instead.
            if add_ink && self.state.ink_owner != Some(self.state.scope) {
                parent.add(r, n);
                parent.mask_child |= masked && !is_empty(r);
            }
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
    /// Puts what follows under `m`. On the grid the whole translation is rounded, not each part:
    /// what scrolls keeps its place between two pixels, and its boxes their size and distance to
    /// the text, while what a translation holds still in a scroll does not move.
    fn transform(&mut self, m: &Affine, keeps_grid: bool) {
        let State { transform: outer, exact: (tx, ty), on_grid, .. } = self.state;
        if on_grid && keeps_grid {
            let inner = Affine { tx, ty, ..outer }.then_inner(m);
            self.state.exact = (inner.tx, inner.ty);
            self.state.transform = whole_translation(inner, self.dpi);
        } else {
            self.state.on_grid = false;
            self.state.transform = outer.then_inner(m);
        }
    }
    /// `rect`, which `xf` maps to the viewport, with its edges on device pixels where boxes have them there.
    fn gridded(&self, xf: Affine, rect: wt::Rect) -> wt::Rect {
        if self.state.on_grid { snap_rect(xf, self.dpi, rect) } else { rect }
    }
    fn mapped(&self, rect: wt::Rect) -> wt::Rect {
        if is_empty(rect) || self.state.transform.is_singular() { wt::Rect::ZERO }
        else { self.state.transform.map_bounds(rect) }
    }
    fn clip(&mut self, rect: wt::Rect, radii: wt::BorderRadii) {
        let mapped = self.mapped(rect);
        let bounds = clipped(mapped, self.state.bounds);
        self.state.bounds = Some(bounds);
        if self.state.plane.is_some() {
            if !self.measuring && !self.state.skip_source { self.plane_clip(mapped, bounds, radii); }
            return;
        }
        if is_empty(bounds) || self.measuring || self.state.skip_source { return; }
        if !self.state.transform.is_axis_aligned() {
            self.plan.stats.approximated_clips += 1;
        } else if has_radii(radii) {
            let inner = RoundedClip { rect: self.gridded(Affine::IDENTITY, mapped), radii: transform_radii(radii, self.state.transform) };
            let both = self.state.rounded.map_or(Some(inner), |outer| common_rounded_clip(inner, outer));
            self.plan.stats.approximated_clips += usize::from(both.is_none() || stretches_corners(self.state.transform));
            self.state.rounded = Some(both.unwrap_or(inner));
        }
        self.clips.push(bounds);
        self.plan.ops.push(PlanOp::PushClip(bounds));
        self.stack.last_mut().unwrap().emitted_clip = true;
        self.plan.stats.clips_pushed += 1;
        self.plan.stats.max_clip_depth = self.plan.stats.max_clip_depth.max(self.clips.len());
    }
    fn enter(&mut self, kind: LayerKind, opacity: f32, ops: &[wt::FilterOp]) {
        let frame = match kind { LayerKind::Opacity => FrameKind::Opacity, LayerKind::Filter => FrameKind::Filter,
            LayerKind::ClipShape | LayerKind::TurnedClip => FrameKind::Clip, LayerKind::Mask => FrameKind::Mask,
            LayerKind::Blend(_) | LayerKind::Isolate => FrameKind::Group, LayerKind::Root => unreachable!() };
        let effects = if self.measuring { stages(ops, self.state.transform, &mut self.plan.pool) } else { Vec::new() };
        self.enter_frame(frame, kind, opacity, effects, None);
    }
    /// A group cut to the shape that item `index` names, which shows nothing outside `bounds`
    /// when they are known. `frame` is closed by `PopClip` or `PopMask`.
    fn enter_shape(&mut self, frame: FrameKind, index: usize, bounds: Option<wt::Rect>) {
        self.enter_frame(frame, LayerKind::ClipShape, 1., Vec::new(), Some((index, bounds)));
    }
    /// A clip that needs its original coordinate system. It takes a layer if ink in it leaves it,
    /// unless a blended group or a backdrop filter in it reads what is under it.
    fn turned_clip(&mut self, pos: usize, rect: wt::Rect, radii: wt::BorderRadii) {
        let (outer, to_clip) = (self.state.turned, self.state.transform.invert());
        self.enter_frame(FrameKind::Clip, LayerKind::TurnedClip, 1., Vec::new(), Some((pos, Some(rect))));
        if let (true, Some(to_clip)) = (self.measuring, to_clip) {
            if !self.state.bounds.is_some_and(is_empty) { self.note_ink(Some(rect)); }
            let clip = RoundedClip { rect: expand(rect, wt::Size::new(0.01, 0.01)), radii };
            self.scopes[self.state.scope].turned = Some(TurnedClip { outer, to_clip, clip, leaves: false, shared: false });
            self.state.turned = Some(self.state.scope);
        }
    }
    /// Notes whether ink over `local` may leave the turned clip it is in; with no bounds it may.
    fn note_ink(&mut self, local: Option<wt::Rect>) {
        let Some(id) = self.state.turned else { return };
        let Some(turned) = self.scopes[id].turned.as_mut().filter(|t| !t.leaves) else { return };
        let to_clip = turned.to_clip.then_inner(&self.state.transform);
        turned.leaves = local.is_none_or(|r| !rect_inside_rounded_clip(to_clip.map_bounds(r), turned.clip));
    }
    fn enter_frame(&mut self, frame: FrameKind, kind: LayerKind, opacity: f32, effects: Vec<FxStage>, shape: Option<(usize, Option<wt::Rect>)>) {
        self.push(frame);
        let id = self.next_scope;
        self.next_scope += 1;
        if self.measuring {
            let xf = self.state.transform;
            let visible = match shape {
                Some((_, Some(bounds))) => Some(clipped(self.mapped(bounds), self.state.bounds)),
                _ => self.state.bounds,
            };
            let mut scope = Scope::new(self.state.scope, visible, kind, opacity, effects,
                shape.map(|(index, _)| IndexedShape { index, transform: xf, resolved: None }), self.dpi);
            scope.in_source = self.state.mask_source;
            scope.in_plane = self.state.plane.is_some();
            let identity = kind == LayerKind::TurnedClip || (kind == LayerKind::Opacity && opacity == 1.) || (kind == LayerKind::Filter && scope.layer.stages.is_empty());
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
        if let Some((_, Some(bounds))) = shape {
            let whole = scope.turned.as_ref().is_some_and(|t| !t.leaves);
            if self.measuring || scope.layer.layered || whole { self.state.bounds = scope.visible; }
            else {
                let radii = scope.turned.as_ref().map_or(wt::BorderRadii::ZERO, |t| t.clip.radii);
                self.clip(bounds, radii);
            }
        }
    }
    fn mask_source(&mut self, pos: usize, luminance: bool) {
        let id = self.state.scope;
        // An SVG mask is drawn from its document: no item of the list is its source.
        if self.stack.last().is_none_or(|f| f.kind != FrameKind::Mask) || self.scopes[id].layer.kind != LayerKind::Mask { return; }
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
        if self.measuring && !is_empty(ink) { self.note_ink(Some(local)); }
        let scope = &mut self.scopes[self.state.scope];
        if self.measuring {
            if self.state.ink_owner != Some(self.state.scope) { scope.add(ink, 1); }
            return;
        }
        self.plan.stats.items += 1;
        if is_empty(ink) || scope.inside.opacity == 0. { self.plan.stats.culled += 1; return; }
        self.plan.stats.drawn += 1;
        self.plan.stats.flattened_opacity += usize::from(scope.inside.opacity < 1.);
        if let Some(index) = scope.inside.opacity_item {
            // A 3D scene can still reorder these draws.
            if self.state.plane.is_none() && self.plan.scenes.is_empty() {
                self.plan.opacities.insert(index, OpacityTarget::Draw(self.plan.ops.len()));
            }
        }
        self.plan.ops.push(PlanOp::Draw(DrawItem { item, transform: self.state.transform, opacity: scope.inside.opacity,
            matrix: scope.inside.matrix.clone(), rounded_clip: self.state.rounded,
            on_grid: self.state.on_grid, pixelated: self.pixelated }));
    }
    fn backdrop(&mut self, pos: usize, rect: wt::Rect, radii: wt::BorderRadii, ops: &[wt::FilterOp]) {
        // What is under a plane is not in its space: a backdrop filter in a plane draws nothing.
        if self.state.mask_source.is_some() || self.state.plane.is_some() { return; }
        let owner = self.scopes[self.state.scope].backdrop_owner;
        if self.measuring {
            let extent = clipped(self.mapped(rect), self.state.bounds);
            if is_empty(extent) { return; }
            self.note_ink(Some(rect));
            let mut turned = self.state.turned;
            while let Some(clip) = turned.filter(|&id| id > owner).and_then(|id| self.scopes[id].turned.as_mut()) {
                clip.shared = true;
                turned = clip.outer;
            }
            let transform = self.state.transform;
            let rect = self.gridded(transform, rect);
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
        (self.next_scope, self.pixelated) = (1, false);
        for (pos, item) in list.items.iter().enumerate() {
            self.step(list, pos, item);
        }
        self.plan.stats.unclosed_pushes += self.stack.len();
        while !self.stack.is_empty() { self.close(); }
    }
    fn walk_ranges(&mut self, list: &wt::DisplayList, ranges: &[(usize, usize)]) {
        (self.next_scope, self.pixelated) = (1, false);
        for &(start, end) in ranges {
            for pos in start..=end {
                self.step(list, pos, &list.items[pos]);
            }
        }
        self.plan.stats.unclosed_pushes += self.stack.len();
        while !self.stack.is_empty() { self.close(); }
    }
    /// A masked group clipped to `bounds`.
    fn mask(&mut self, bounds: wt::Rect) {
        self.enter(LayerKind::Mask, 1., &[]);
        if self.measuring {
            let extent = clipped(self.mapped(bounds), self.state.bounds);
            self.scopes[self.state.scope].layer.extent = extent;
            self.state.bounds = Some(extent);
        } else if !self.scopes[self.state.scope].layer.layered {
            self.clip(bounds, wt::BorderRadii::ZERO);
        }
    }

    #[inline(always)]
    fn step(&mut self, list: &wt::DisplayList, pos: usize, item: &wt::DisplayItem) {
        use wt::DisplayItem::*;
        use crate::compositor::LayerValue;
        let scopes = self.scopes.len();
        match item {
            PushMask { bounds } => self.mask(*bounds),
            PushSvgMask(mask) => self.enter_shape(FrameKind::Mask, pos, Some(mask.bounds)),
            MaskSource { luminance } => self.mask_source(pos, *luminance),
            PopMask => self.pop(FrameKind::Mask),
            PushGroup { blend: wt::BlendMode::Normal, isolate: false } => {
                self.push(FrameKind::Group);
                self.state.backdrop_host = Some(self.scopes[self.state.scope].backdrop_owner);
            }
            PushGroup { blend: wt::BlendMode::Normal, isolate: true } => self.enter(LayerKind::Isolate, 1., &[]),
            PushGroup { blend, .. } => self.enter(LayerKind::Blend(*blend), 1., &[]),
            PopGroup => self.pop(FrameKind::Group),
            PushClip { rect, radii } => {
                let resolved = match self.plan.overrides.get(pos) {
                    Some(LayerValue::ClipPath(r, b)) if (r, b) != (*rect, *radii) => Some(RoundedClip { rect: r, radii: b }),
                    _ => None,
                };
                let RoundedClip { rect, radii } = resolved.unwrap_or(RoundedClip { rect: *rect, radii: *radii });
                let xf = self.state.transform;
                let simple = xf.is_axis_aligned() && !(stretches_corners(xf) && has_radii(radii));
                if simple || xf.is_singular() || self.state.plane.is_some() || !self.two_pass {
                    self.push(FrameKind::Clip);
                    self.clip(rect, radii);
                } else {
                    self.turned_clip(pos, rect, radii);
                    let layer = &mut self.scopes[self.state.scope].layer;
                    if layer.layered {
                        layer.shape.as_mut().unwrap().resolved = resolved.map(Arc::new);
                    }
                }
            }
            PushClipShape(shape) => self.enter_shape(FrameKind::Clip, pos, Some(shape_bounds(shape))),
            PushFilter(filter) => match self.plan.overrides.get(pos) {
                Some(LayerValue::Filter(op)) => self.enter(LayerKind::Filter, 1., &[op]),
                _ => self.enter(LayerKind::Filter, 1., &filter.ops),
            },
            PushSvgFilter(filter) => {
                let mut effects = Vec::new();
                if self.measuring {
                    let source = self.resources.and_then(|res| res.svg(filter.svg));
                    self.plan.filter_sources.insert(filter.svg, source.map(|svg| svg.generation));
                    if let Some(graph) = SvgGraph::compile(filter, source, self.state.transform, self.dpi, self.pass_budget) {
                        effects.push(FxStage::Svg(Arc::new(graph)));
                    }
                }
                self.enter_frame(FrameKind::Filter, LayerKind::Filter, 1., effects, None);
            }
            PushSvgClipPath(_) => self.enter_shape(FrameKind::Clip, pos, None),
            PushOpacity(a) => {
                let a = match self.plan.overrides.get(pos) { Some(LayerValue::Opacity(v)) => v, _ => *a };
                let a = if a.is_finite() { a.clamp(0., 1.) } else { 1. };
                self.enter(LayerKind::Opacity, a, &[]);
                if self.measuring && a > 0. && a < 1. {
                    self.scopes[self.state.scope].opacity_item = Some(pos);
                }
            }
            PushTransform(m) => {
                let m = match self.plan.overrides.get(pos) { Some(LayerValue::Transform(v)) => v, _ => *m };
                self.push(FrameKind::Transform);
                self.transform(&Affine::from_array(m), keeps_grid(&m, self.state.transform));
            }
            PushTransform3D(t) => self.plane(&t.matrix, None, t.backface_hidden, false),
            BeginPlane3D(plane) => self.plane(&plane.matrix, Some(plane.bounds), plane.backface_hidden, true),
            PushScene3D => self.scene(),
            PopTransform3D | EndPlane3D => self.pop(FrameKind::Plane),
            PopScene3D => self.pop(FrameKind::Scene),
            PushScroll { offset, .. } => {
                let offset = match self.plan.overrides.get(pos) { Some(LayerValue::Scroll(v)) => v, _ => *offset };
                self.push(FrameKind::Scroll);
                self.transform(&Affine::translation(-offset.x, -offset.y), true);
            }
            PopClip => self.pop(FrameKind::Clip),
            PopFilter => self.pop(FrameKind::Filter),
            PopOpacity => self.pop(FrameKind::Opacity),
            PopScroll => self.pop(FrameKind::Scroll),
            PopTransform => self.pop(FrameKind::Transform),
            BackdropFilter(b) => self.backdrop(pos, b.rect, b.radii, &b.ops),
            SetImageRendering { pixelated } => self.pixelated = *pixelated,
            draw => if let Some(local) = item_bounds_memo(list, draw, Some(&mut self.text_memo)) { self.draw(pos, local); },
        }
        if self.scopes.len() > scopes { self.scopes[scopes].open_item = pos; }
    }

}

/// Plans with a 256-pass budget and up to sixteen viewport-sized device surfaces.
pub fn plan_paint(list: &wt::DisplayList) -> PaintPlan<'_> { plan_paint_with(list, PlanEnv::default()) }

impl PlanEnv {
    /// The budgets of a paint on this hardware: the layers' device texels within sixteen
    /// viewports at `dpi` and within its offscreen surface bytes (4 a texel), and its offscreen
    /// passes. An empty viewport is bounded by the surface bytes alone.
    pub fn from_hardware(budgets: &HardwareBudgets, viewport: wt::Rect, dpi: f32) -> Self {
        let dpi = plan_dpi(dpi);
        let surfaces = budgets.offscreen_surface_bytes as u64 / 4;
        let texel_budget = viewport_texel_budget(viewport, dpi).map_or(surfaces, |viewports| viewports.min(surfaces));
        Self { dpi, texel_budget, pass_budget: u32::try_from(budgets.offscreen_pass_budget).unwrap_or(u32::MAX) }
    }
}

/// A finite, positive device pixel ratio: 1 for any other.
fn plan_dpi(dpi: f32) -> f32 {
    if dpi.is_finite() && dpi > 0. { dpi } else { 1. }
}

/// The device texels of sixteen viewport-sized surfaces at `dpi`; `None` for an empty viewport.
fn viewport_texel_budget(viewport: wt::Rect, dpi: f32) -> Option<u64> {
    if is_empty(viewport) { return None; }
    let axis = |v| (f64::from(v) * f64::from(dpi)).ceil() as u64;
    Some(axis(viewport.width).saturating_mul(axis(viewport.height)).saturating_mul(16))
}

pub fn plan_paint_with(list: &wt::DisplayList, env: PlanEnv) -> PaintPlan<'_> {
    let mut scratch = PaintPlanScratch::default();
    plan_full_into(list, viewport_of(list), env, &mut scratch, None);
    scratch.into_borrowed(list)
}

pub(crate) fn viewport_of(list: &wt::DisplayList) -> wt::Rect {
    wt::Rect::new(0., 0., list.viewport.width, list.viewport.height)
}

/// A flat subtree, on a fixed grid in document device pixels. Only the viewport
/// portion of an edge tile is known. Its complete op sequence is rechecked as
/// the edge advances, including ink newly admitted by the spatial index.
pub(crate) struct ScrollTile {
    pub cell: (i32, i32),
    pub layer: LayerSpec,
    pub ops: Vec<PlanOp>,
    /// The page's opaque background, painted first here so that the tile hides what is behind it.
    pub ground: Option<wt::Color>,
    clip: Option<wt::Rect>,
}

impl ScrollTile {
    const SIDE: u32 = 512;

    fn set_clip(&mut self, clip: Option<wt::Rect>) {
        if self.clip == clip { return; }
        if self.clip.is_some() { self.ops.push(PlanOp::PopClip); }
        if let Some(rect) = clip { self.ops.push(PlanOp::PushClip(rect)); }
        self.clip = clip;
    }
}

/// Whether `draw` hides everything under `area`: an opaque fill with square corners over all of it.
fn hides(list: &wt::DisplayList, draw: &DrawItem<usize>, area: wt::Rect) -> bool {
    let wt::DisplayItem::FillRect { rect, color, radii } = &list.items[draw.item] else { return false };
    if color.a != 255 || has_radii(*radii) || draw.opacity != 1. || draw.matrix.is_some() || draw.rounded_clip.is_some()
        || !draw.on_grid
    { return false; }
    let r = draw.transform.map_bounds(*rect);
    r.x <= area.x && r.y <= area.y && r.right() >= area.right() && r.bottom() >= area.bottom()
}

/// Whether the first draw of `plan` hides the page's own background: the opaque one of its root element.
pub(crate) fn hides_background(list: &wt::DisplayList, plan: &PaintPlanScratch, view: wt::Rect) -> bool {
    let mut ops = plan.ops.iter().skip_while(|op| matches!(op, PlanOp::PushClip(clip) if intersect(*clip, view) == view));
    matches!(ops.next(), Some(PlanOp::Draw(draw)) if hides(list, draw, view))
}

/// Where a tile can paint `draw` as the page does, with room for what it may ink past its box.
/// Live surfaces keep their own draw calls, and a repeated SVG opens a pass of its own.
fn tile_ink(list: &wt::DisplayList, draw: &DrawItem<usize>, view: wt::Rect) -> Option<wt::Rect> {
    use wt::DisplayItem::*;
    if !draw.on_grid { return None; }
    let item = &list.items[draw.item];
    let mut local = item_bounds_in(list, item)?;
    match item {
        FillRect { .. } | FillGradient(_) | BoxShadow(_) | Border(_) | TextRun { .. } | DrawImage { .. } | DrawSvg { .. } => {}
        FillImage(f) if matches!(f.picture, wt::PictureRef::Image(_)) || f.pitch == wt::Size::ZERO => {}
        // The thumb of a low slider reaches past its box.
        FormControl(_) => local = expand(local, wt::Size::new(6., 6.)),
        _ => return None,
    }
    let mut bounds = draw.transform.map_bounds(local);
    if !crate::draw_order::finite(bounds) { return None; }
    // TextRun::max_width is a layout estimate, not a clip. Keep the
    // complete row across columns for glyph overhang and spaced runs.
    if matches!(item, TextRun { .. }) {
        bounds.x = view.x;
        bounds.width = view.width;
    }
    Some(bounds)
}

/// The end of the opacity group that `ops[start]` opens, and the device texels and passes that
/// painting it once more takes. `None` when it holds more than ink and other such groups.
fn tile_group(list: &wt::DisplayList, plan: &PaintPlanScratch, start: usize, view: wt::Rect, dpi: f64) -> Option<(usize, u64, u64)> {
    let (mut texels, mut passes, mut open) = (0u64, 0, 0);
    for (at, op) in plan.ops.iter().enumerate().skip(start) {
        match op {
            PlanOp::BeginLayer(id) => {
                let spec = &plan.layers[*id as usize];
                if spec.kind != LayerKind::Opacity || !spec.stages.is_empty() || spec.shape.is_some() || !spec.backdrops.is_empty() { return None; }
                let (w, h) = snapped_px(spec.extent, dpi, (1., 1.));
                texels = texels.saturating_add(w.saturating_mul(h));
                passes += 1;
                open += 1;
            }
            PlanOp::EndLayer(_) => {
                open -= 1;
                if open == 0 { return Some((at, texels, passes)); }
            }
            PlanOp::Draw(draw) => { tile_ink(list, draw, view)?; }
            PlanOp::PushClip(_) | PlanOp::PopClip => {}
            _ => return None,
        }
    }
    None
}

/// Bin only the visible draws. Effects and live surfaces keep their original pass
/// graph. An opacity group is painted in every tile it touches, where `groups` says
/// that a tile holding one is still found again after a scroll. The tile grid consumes
/// the same pass and texel budgets as isolated groups and never changes the ordinary plan.
/// The answer says whether the tiles leave no hole in the viewport.
pub(crate) fn scroll_tiles(list: &wt::DisplayList, plan: &PaintPlanScratch, origin: wt::Point, dpi: f64, groups: bool,
    stats: &mut PaintStats) -> Option<(Vec<ScrollTile>, bool)> {
    let wt::DisplayItem::PushScroll { id: wt::ScrollId(0), offset } = list.items.first()? else { return None };
    let view = viewport_of(list);
    if is_empty(view) || !crate::draw_order::finite(view) || !dpi.is_finite() || dpi <= 0.
        || list.content_size.width <= view.width && list.content_size.height <= view.height
        || ![origin.x, origin.y].iter().all(|&v| (f64::from(v) * dpi).fract() == 0.)
    { return None; }
    let px = f64::from(ScrollTile::SIDE);
    let side = (px / dpi) as f32;
    let shift = whole_translation(Affine::translation(-offset.x, -offset.y), dpi as f32);
    let axis = |t: f32, size: f32| {
        let scroll = (-f64::from(t) * dpi).round();
        let first = (scroll / px).floor();
        let start = first * px - scroll;
        if !(start > -px && start <= 0.) { return None; }
        Some((first as i32, start, ((f64::from(size) * dpi - start) / px).ceil() as u64))
    };
    let (col, left, cols) = axis(shift.tx, view.width)?;
    let (row, top, rows) = axis(shift.ty, view.height)?;
    let count = cols.checked_mul(rows)?;
    let texels = u64::from(ScrollTile::SIDE).pow(2);
    if count == 0 || count > stats.passes_left || count > stats.texels_left / texels { return None; }
    let mut tiles = Vec::with_capacity(count as usize);
    for j in 0..rows {
        for i in 0..cols {
            let cell = (col.checked_add(i as i32)?, row.checked_add(j as i32)?);
            let (x, y) = (left + i as f64 * px, top + j as f64 * px);
            let extent = wt::Rect::new((x / dpi) as f32, (y / dpi) as f32, side, side);
            // The layer pass rounds outward. Both edges must land exactly on
            // this cell, including at a fractional monitor scale.
            let edge = u64::from(ScrollTile::SIDE) + 1;
            if snapped_px(extent, dpi, (1., 1.)) != (edge, edge)
                || snapped_start(extent.x, dpi, 1.) != x || snapped_start(extent.y, dpi, 1.) != y
            { return None; }
            let layer = LayerSpec { kind: LayerKind::Isolate, parent: None, extent, opacity: 1., stages: Vec::new(),
                shape: None, luminance: false, content_splits: 0, backdrops: Vec::new(), outer_clip: None, layered: true };
            let ground = (list.background.a == 255).then_some(list.background);
            tiles.push(ScrollTile { cell, layer, ops: Vec::new(), ground, clip: None });
        }
    }
    let mut clips = Vec::new();
    let (mut copies, mut copied) = (0u64, 0u64);
    let mut at = 0;
    while at < plan.ops.len() {
        let start = at;
        at += 1;
        let (bounds, group) = match &plan.ops[start] {
            PlanOp::PushClip(rect) => { clips.push(*rect); continue; }
            PlanOp::PopClip => { clips.pop()?; continue; }
            PlanOp::Draw(draw) => (tile_ink(list, draw, view)?, None),
            PlanOp::BeginLayer(id) if groups => {
                let (end, texels, passes) = tile_group(list, plan, start, view, dpi)?;
                at = end + 1;
                (plan.layers[*id as usize].extent, Some((texels, passes)))
            }
            _ => return None,
        };
        let clip = clips.last().copied().filter(|r| *r != view);
        let pad = (2. / dpi) as f32;
        let ink = clipped(expand(bounds, wt::Size::new(pad, pad)), clip);
        if is_empty(ink) { continue; }
        let column = |v: f32| (((f64::from(v) * dpi - left) / px).floor() as usize).min(cols as usize - 1);
        let line = |v: f32| (((f64::from(v) * dpi - top) / px).floor() as usize).min(rows as usize - 1);
        let (across, down) = (column(ink.x)..=column(ink.right()), line(ink.y)..=line(ink.bottom()));
        if let Some((texels, passes)) = group {
            // The plan has paid for one painting of the group.
            let more = (across.clone().count() * down.clone().count()) as u64 - 1;
            copied = copied.saturating_add(texels.saturating_mul(more));
            copies = copies.saturating_add(passes * more);
        }
        for j in down {
            for i in across.clone() {
                let tile = &mut tiles[j * cols as usize + i];
                tile.set_clip(clip.map(|rect| intersect(rect, tile.layer.extent)));
                tile.ops.extend_from_slice(&plan.ops[start..at]);
            }
        }
    }
    if count.saturating_add(copies) > stats.passes_left || (count * texels).saturating_add(copied) > stats.texels_left { return None; }
    let whole = tiles.iter().all(|t| !t.ops.is_empty());
    tiles.retain(|t| !t.ops.is_empty());
    for tile in &mut tiles { tile.set_clip(None); }
    let used = tiles.len() as u64;
    stats.layers += tiles.len();
    stats.layer_passes += used + copies;
    stats.passes_left -= used + copies;
    stats.layer_texels += used * texels + copied;
    stats.texels_left -= used * texels + copied;
    Some((tiles, whole))
}

pub(crate) fn plan_full_into(list: &wt::DisplayList, viewport: wt::Rect, env: PlanEnv, scratch: &mut PaintPlanScratch,
    resources: Option<&WebResourceStore>) {
    scratch.filter_index = Default::default();
    plan_into(list, viewport, None, needs_two_pass(&list.items, &scratch.overrides), 0, env, scratch, resources);
}

pub(crate) fn plan_into(
    list: &wt::DisplayList, viewport: wt::Rect, ranges: Option<&[(usize, usize)]>,
    two_pass: bool, skipped_draws: usize, mut env: PlanEnv, plan: &mut PaintPlanScratch, resources: Option<&WebResourceStore>,
) {
    plan.reset();
    let bounds = (!is_empty(viewport)).then_some(viewport);
    env.dpi = plan_dpi(env.dpi);
    if env.texel_budget == PlanEnv::AUTO {
        if let Some(viewports) = viewport_texel_budget(viewport, env.dpi) { env.texel_budget = viewports; }
    }
    let root = Scope::new(0, bounds, LayerKind::Root, 1., Vec::new(), None, env.dpi);
    let transform = plan.overrides.pinch.map_or(Affine::IDENTITY, Affine::from_array);
    let state = State { scope: 0, bounds, rounded: None, transform, clip_base: 0,
        mask_source: None, skip_source: false, backdrop_host: None, plane: None, piece: false, ink_owner: None,
        on_grid: true, exact: (transform.tx, transform.ty), turned: None };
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
    let text_memo = std::mem::take(&mut plan.text_memo).cleared();
    let mut planner = Planner { resources, pass_budget: env.pass_budget as usize, scopes,
        stack: std::mem::take(&mut plan.stack), clips: std::mem::take(&mut plan.clips), plan,
        open: [0; 9], state, two_pass, measuring: two_pass, next_scope: 1, dpi: env.dpi, text_memo, pixelated: false };
    if two_pass {
        match ranges { Some(r) => planner.walk_ranges(list, r), None => planner.walk(list) }
        planner.scopes[0].finish(&mut planner.plan.pool);
        planner.plan.stats = PaintStats::default();
        planner.plan.planes.clear();
        planner.plan.plane_sort.clear();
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
    planner.plan.index_layers(list);
    planner.plan.scopes = planner.scopes;
    planner.plan.stack = planner.stack;
    planner.plan.clips = planner.clips;
    planner.plan.text_memo = planner.text_memo;
}

#[cfg(test)]
#[path = "paint_plan_tests.rs"]
mod tests;

#[cfg(test)]
mod hardware_env_tests {
    use super::*;
    use makepad_widgets::makepad_platform::{GpuDeviceKind, HardwareCaps, PlatformClass};

    #[test]
    fn plan_env_from_hardware_bounds_layers_by_viewport_and_device() {
        const GIB: u64 = 1 << 30;
        let machine = |working_set: u64, kind: GpuDeviceKind| HardwareBudgets::from_caps(&HardwareCaps {
            physical_memory_bytes: 16 * GIB, gpu_working_set_bytes: working_set, gpu_device_kind: kind, cpu_cores: 8,
            ..HardwareCaps::unknown(PlatformClass::Desktop)
        });
        let (big, small, software) = (machine(48 * GIB, GpuDeviceKind::Integrated), machine(2 * GIB, GpuDeviceKind::Discrete), machine(0, GpuDeviceKind::Software));
        let window = wt::Rect::new(0., 0., 1000., 800.);
        // A large GPU keeps the sixteen viewports the automatic budget allows.
        let env = PlanEnv::from_hardware(&big, window, 2.);
        assert_eq!((env.dpi, env.texel_budget, env.pass_budget), (2., 2000 * 1600 * 16, 256));
        // A 4K viewport on a 2 GiB GPU is bounded by its 256 MiB of offscreen surfaces.
        let uhd = wt::Rect::new(0., 0., 3840., 2160.);
        assert_eq!(PlanEnv::from_hardware(&small, uhd, 1.).texel_budget, (256 << 20) / 4);
        let env = PlanEnv::from_hardware(&software, wt::Rect::ZERO, f32::NAN);
        assert_eq!((env.dpi, env.texel_budget, env.pass_budget), (1., (128 << 20) / 4, 64), "an empty viewport or a broken dpi");
        assert_eq!(PlanEnv::default().texel_budget, PlanEnv::AUTO, "the default stays automatic");
    }
}

#[cfg(test)]
mod scroll_tile_tests {
    use super::*;
    use wt::{BorderRadii, Color, DisplayItem::*};

    #[test]
    fn cards_shadows_and_opacity_groups_ride_the_scroll_tiles() {
        let mut list = wt::DisplayList::new(wt::Size::new(512., 768.), wt::Size::new(512., 2048.), Color::WHITE);
        let fill = |rect, radius| FillRect { rect, color: Color::BLACK, radii: BorderRadii::all(radius) };
        list.push(PushScroll { id: wt::ScrollId(0), offset: wt::Point::ZERO });
        list.push(fill(wt::Rect::new(10., 10., 100., 100.), 8.));
        // Its blur alone reaches the second tile.
        list.push(wt::BoxShadowData { rect: wt::Rect::new(10., 470., 100., 36.), offset: wt::Point::ZERO, blur: 12., spread: 0.,
            color: Color::BLACK, radii: BorderRadii::ZERO, inset: false });
        list.items.extend([PushOpacity(0.5), fill(wt::Rect::new(200., 500., 60., 40.), 4.),
            fill(wt::Rect::new(220., 500., 60., 40.), 0.), PopOpacity, PopScroll]);
        let mut plan = PaintPlanScratch::default();
        plan_full_into(&list, viewport_of(&list), Default::default(), &mut plan, None);
        assert_eq!(plan.stats.layers, 1, "overlapping items take a group");
        let mut stats = plan.stats;
        assert!(scroll_tiles(&list, &plan, wt::Point::ZERO, 1., false, &mut stats).is_none());
        let (tiles, whole) = scroll_tiles(&list, &plan, wt::Point::ZERO, 1., true, &mut stats).unwrap();
        assert!(whole && tiles.iter().all(|tile| tile.ground == Some(Color::WHITE)));
        let ink = |tile: &ScrollTile| tile.ops.iter().filter_map(|op| match op { PlanOp::Draw(d) => Some(d.item), _ => None }).collect::<Vec<_>>();
        assert_eq!(tiles.iter().map(ink).collect::<Vec<_>>(), [vec![1, 2, 4, 5], vec![2, 4, 5]]);
        assert_eq!(stats.layer_passes, plan.stats.layer_passes + 2 + 1, "a pass a tile, and the group's second painting");
    }
}
