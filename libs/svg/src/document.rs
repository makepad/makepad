//! Unified SVG 2 document model & backwards-compatible legacy scene types.
//! Preserves all existing `SvgNode`, `SvgPaint`, `SvgFilter`, `SvgStyle`, `SvgGradient`,
//! and `SvgAnimate*` APIs for downstream crates while providing full SVG 2 scene nodes,
//! defs, unresolved `<use>` inheritance trees, masks, clips, patterns, filters, and views.

use crate::animate::PreparedPathAnim;
use crate::filter::{SvgFilterDef, SvgFilterStep};
use crate::paint::GradientStop;
use crate::path::{FillRule, LineCap, LineJoin, VectorPath};
pub use crate::transform::Transform2d;
use crate::transform::{SvgTransformOp, TransformBox};
pub use crate::values::SpreadMethod;
use crate::values::{PreserveAspectRatio, SvgClipSpec, SvgLen, SvgUnits};
use std::collections::{HashMap, HashSet};

// ---- Paint ----

#[derive(Clone, Debug, PartialEq)]
pub enum SvgPaint {
    None,
    Color(f32, f32, f32, f32),
    GradientRef(String),
    /// SVG `currentColor` keyword: resolves to the inherited `color` property at render time.
    CurrentColor,
}

impl Default for SvgPaint {
    fn default() -> Self {
        SvgPaint::None
    }
}

// ---- Typography & Paint Order ----

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TextAnchor {
    #[default]
    Start,
    Middle,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DominantBaseline {
    #[default]
    Auto,
    Alphabetic,
    Central,
    Middle,
    Hanging,
    TextTop,
    TextBottom,
    Ideographic,
    Mathematical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaintLayer {
    Fill,
    Stroke,
    Markers,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PaintOrder {
    #[default]
    Normal,
    Custom([PaintLayer; 3]),
}

/// Mask reference and raw CSS `mask-*` properties on an SVG element.
#[derive(Clone, Debug, PartialEq)]
pub struct SvgMaskRef {
    pub url_id: Option<String>,
    pub raw_props: Vec<(String, String)>,
}

// ---- Style ----

#[derive(Clone, Debug)]
pub struct SvgStyle {
    pub fill: Option<SvgPaint>,
    pub fill_opacity: f32,
    pub fill_rule: FillRule,
    pub stroke: Option<SvgPaint>,
    pub stroke_opacity: f32,
    pub stroke_width: f32,
    pub stroke_linecap: LineCap,
    pub stroke_linejoin: LineJoin,
    pub stroke_miterlimit: f32,
    pub stroke_dasharray: Option<Vec<f32>>,
    pub stroke_dashoffset: f32,
    pub opacity: f32,
    /// CSS `color` property (inherited). Used to resolve `currentColor` paint values.
    pub color: (f32, f32, f32, f32),
    /// Custom shader effect ID, parsed from `data-shader-id` attribute.
    pub shader_id: f32,
    /// Reference to a `<filter>` definition (e.g. `url(#shadow)`).
    pub filter: Option<String>,
    // ---- Extended SVG 2 properties ----
    pub fill_fallback: Option<(f32, f32, f32, f32)>,
    pub stroke_fallback: Option<(f32, f32, f32, f32)>,
    pub clip_rule: FillRule,
    pub stroke_width_len: SvgLen,
    pub stroke_dasharray_lens: Vec<SvgLen>,
    pub stroke_dashoffset_len: SvgLen,
    pub non_scaling_stroke: bool,
    pub font_size: f32,
    pub font_families: Vec<String>,
    pub text_anchor: TextAnchor,
    pub dominant_baseline: DominantBaseline,
    pub paint_order: PaintOrder,
    pub display_none: bool,
    pub visible: bool,
    pub clip_path: Option<SvgClipSpec>,
    pub mask: Option<SvgMaskRef>,
    pub transform_origin: Option<(SvgLen, SvgLen)>,
    pub transform_box: TransformBox,
    pub translate: Option<(SvgLen, SvgLen)>,
    pub rotate: Option<f32>,
    pub scale: Option<(f32, f32)>,
    pub filter_steps: Vec<SvgFilterStep>,
    pub backdrop_filter_steps: Vec<SvgFilterStep>,
    pub marker_start: Option<String>,
    pub marker_mid: Option<String>,
    pub marker_end: Option<String>,
}

impl Default for SvgStyle {
    fn default() -> Self {
        Self::with_default_fill((1.0, 1.0, 1.0, 1.0))
    }
}

impl SvgStyle {
    /// Spec-conforming SVG 2 initial style (`fill: black`).
    pub fn svg_default() -> Self {
        Self::with_default_fill((0.0, 0.0, 0.0, 1.0))
    }

    pub fn with_default_fill(default_fill: (f32, f32, f32, f32)) -> Self {
        Self {
            fill: Some(SvgPaint::Color(default_fill.0, default_fill.1, default_fill.2, default_fill.3)),
            fill_opacity: 1.0,
            fill_rule: FillRule::NonZero,
            stroke: None,
            stroke_opacity: 1.0,
            stroke_width: 1.0,
            stroke_linecap: LineCap::Butt,
            stroke_linejoin: LineJoin::Miter,
            stroke_miterlimit: 4.0,
            stroke_dasharray: None,
            stroke_dashoffset: 0.0,
            opacity: 1.0,
            color: (0.0, 0.0, 0.0, 1.0),
            shader_id: 0.0,
            filter: None,
            fill_fallback: None,
            stroke_fallback: None,
            clip_rule: FillRule::NonZero,
            stroke_width_len: SvgLen::Px(1.0),
            stroke_dasharray_lens: Vec::new(),
            stroke_dashoffset_len: SvgLen::Px(0.0),
            non_scaling_stroke: false,
            font_size: 16.0,
            font_families: Vec::new(),
            text_anchor: TextAnchor::Start,
            dominant_baseline: DominantBaseline::Auto,
            paint_order: PaintOrder::Normal,
            display_none: false,
            visible: true,
            clip_path: None,
            mask: None,
            transform_origin: None,
            transform_box: TransformBox::ViewBox,
            translate: None,
            rotate: None,
            scale: None,
            filter_steps: Vec::new(),
            backdrop_filter_steps: Vec::new(),
            marker_start: None,
            marker_mid: None,
            marker_end: None,
        }
    }
}

// ---- Gradient ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GradientKind {
    Linear,
    Radial,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum GradientUnits {
    UserSpaceOnUse,
    #[default]
    ObjectBoundingBox,
}

#[derive(Clone, Debug)]
pub struct SvgGradient {
    pub kind: GradientKind,
    pub stops: Vec<GradientStop>,
    pub transform: Transform2d,
    pub units: GradientUnits,
    pub spread: SpreadMethod,
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub cx: f32,
    pub cy: f32,
    pub r: f32,
    pub fx: f32,
    pub fy: f32,
    pub fr: f32,
    pub href: Option<String>,
    // Unresolved SVG 2 lengths & explicit attribute tracking for multi-hop href inheritance
    pub x1_len: Option<SvgLen>,
    pub y1_len: Option<SvgLen>,
    pub x2_len: Option<SvgLen>,
    pub y2_len: Option<SvgLen>,
    pub cx_len: Option<SvgLen>,
    pub cy_len: Option<SvgLen>,
    pub r_len: Option<SvgLen>,
    pub fx_len: Option<SvgLen>,
    pub fy_len: Option<SvgLen>,
    pub fr_len: Option<SvgLen>,
    pub units_explicit: Option<GradientUnits>,
    pub spread_explicit: Option<SpreadMethod>,
    pub transform_explicit: Option<Transform2d>,
}

impl SvgGradient {
    pub fn new_linear() -> Self {
        Self {
            kind: GradientKind::Linear,
            stops: Vec::new(),
            transform: Transform2d::identity(),
            units: GradientUnits::default(),
            spread: SpreadMethod::default(),
            x1: 0.0, y1: 0.0, x2: 1.0, y2: 0.0,
            cx: 0.5, cy: 0.5, r: 0.5, fx: 0.5, fy: 0.5, fr: 0.0,
            href: None,
            x1_len: None, y1_len: None, x2_len: None, y2_len: None,
            cx_len: None, cy_len: None, r_len: None, fx_len: None, fy_len: None, fr_len: None,
            units_explicit: None, spread_explicit: None, transform_explicit: None,
        }
    }

    pub fn new_radial() -> Self {
        Self { kind: GradientKind::Radial, ..Self::new_linear() }
    }

    pub fn resolve_href(&mut self, gradients: &HashMap<String, SvgGradient>) {
        let mut visited = HashSet::new();
        let mut cur = self.href.take();
        while let Some(href) = cur {
            if visited.len() > 32 || !visited.insert(href.clone()) {
                break;
            }
            let Some(parent) = gradients.get(&href) else { break };
            if self.stops.is_empty() {
                self.stops = parent.stops.clone();
            }
            if self.units_explicit.is_none() {
                if let Some(u) = parent.units_explicit {
                    self.units = u;
                    self.units_explicit = Some(u);
                }
            }
            if self.spread_explicit.is_none() {
                if let Some(sp) = parent.spread_explicit {
                    self.spread = sp;
                    self.spread_explicit = Some(sp);
                }
            }
            if self.transform_explicit.is_none() {
                if let Some(xf) = parent.transform_explicit {
                    self.transform = xf;
                    self.transform_explicit = Some(xf);
                }
            }
            self.x1_len = self.x1_len.or(parent.x1_len);
            self.y1_len = self.y1_len.or(parent.y1_len);
            self.x2_len = self.x2_len.or(parent.x2_len);
            self.y2_len = self.y2_len.or(parent.y2_len);
            self.cx_len = self.cx_len.or(parent.cx_len);
            self.cy_len = self.cy_len.or(parent.cy_len);
            self.r_len = self.r_len.or(parent.r_len);
            self.fx_len = self.fx_len.or(parent.fx_len);
            self.fy_len = self.fy_len.or(parent.fy_len);
            self.fr_len = self.fr_len.or(parent.fr_len);
            cur = parent.href.clone();
        }
        crate::gradient::sync_gradient_scalars(self);
    }
}

// ---- Animation ----

#[derive(Clone, Debug)]
pub enum AnimateAttribute {
    Fill, Stroke, StrokeWidth, Opacity, FillOpacity, StrokeOpacity, Transform,
    D, R, Cx, Cy, Rx, Ry, X, Y, Width, Height, Custom(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AnimateCalcMode {
    #[default]
    Linear,
    Discrete,
    Paced,
    Spline,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AnimateFill {
    #[default]
    Remove,
    Freeze,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RepeatCount {
    Count(f32),
    Indefinite,
}

impl Default for RepeatCount {
    fn default() -> Self {
        RepeatCount::Count(1.0)
    }
}

#[derive(Clone, Debug)]
pub struct SvgAnimate {
    pub attribute: AnimateAttribute,
    pub from: Option<String>,
    pub to: Option<String>,
    pub values: Option<Vec<String>>,
    pub key_times: Option<Vec<f32>>,
    pub key_splines: Option<Vec<[f32; 4]>>,
    pub dur: f32,
    pub begin: f32,
    pub repeat_count: RepeatCount,
    pub calc_mode: AnimateCalcMode,
    pub fill: AnimateFill,
}

impl Default for SvgAnimate {
    fn default() -> Self {
        Self {
            attribute: AnimateAttribute::Custom(String::new()),
            from: None, to: None, values: None, key_times: None, key_splines: None,
            dur: 0.0, begin: 0.0,
            repeat_count: RepeatCount::default(),
            calc_mode: AnimateCalcMode::default(),
            fill: AnimateFill::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnimateTransformType {
    Translate, Scale, Rotate, SkewX, SkewY,
}

#[derive(Clone, Debug)]
pub struct SvgAnimateTransform {
    pub kind: AnimateTransformType,
    pub from: Option<String>,
    pub to: Option<String>,
    pub values: Option<Vec<String>>,
    pub key_times: Option<Vec<f32>>,
    pub dur: f32,
    pub begin: f32,
    pub repeat_count: RepeatCount,
    pub calc_mode: AnimateCalcMode,
    pub fill: AnimateFill,
}

impl Default for SvgAnimateTransform {
    fn default() -> Self {
        Self {
            kind: AnimateTransformType::Translate,
            from: None, to: None, values: None, key_times: None,
            dur: 0.0, begin: 0.0,
            repeat_count: RepeatCount::default(),
            calc_mode: AnimateCalcMode::default(),
            fill: AnimateFill::default(),
        }
    }
}

// ---- Legacy Compat Nodes (exact existing fields & 9 variants) ----

#[derive(Clone, Debug, Default)]
pub struct SvgGroup {
    pub id: Option<String>,
    pub style: SvgStyle,
    pub transform: Transform2d,
    pub children: Vec<SvgNode>,
    pub animations: Vec<SvgAnimate>,
    pub animate_transforms: Vec<SvgAnimateTransform>,
}

#[derive(Clone, Debug)]
pub struct SvgPath {
    pub id: Option<String>,
    pub style: SvgStyle,
    pub transform: Transform2d,
    pub path: VectorPath,
    pub animations: Vec<SvgAnimate>,
    pub animate_transforms: Vec<SvgAnimateTransform>,
}

#[derive(Clone, Debug)]
pub struct SvgRect {
    pub id: Option<String>,
    pub style: SvgStyle,
    pub transform: Transform2d,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub rx: f32,
    pub ry: f32,
    pub animations: Vec<SvgAnimate>,
    pub animate_transforms: Vec<SvgAnimateTransform>,
}

#[derive(Clone, Debug)]
pub struct SvgCircle {
    pub id: Option<String>,
    pub style: SvgStyle,
    pub transform: Transform2d,
    pub cx: f32,
    pub cy: f32,
    pub r: f32,
    pub animations: Vec<SvgAnimate>,
    pub animate_transforms: Vec<SvgAnimateTransform>,
}

#[derive(Clone, Debug)]
pub struct SvgEllipse {
    pub id: Option<String>,
    pub style: SvgStyle,
    pub transform: Transform2d,
    pub cx: f32,
    pub cy: f32,
    pub rx: f32,
    pub ry: f32,
    pub animations: Vec<SvgAnimate>,
    pub animate_transforms: Vec<SvgAnimateTransform>,
}

#[derive(Clone, Debug)]
pub struct SvgLine {
    pub id: Option<String>,
    pub style: SvgStyle,
    pub transform: Transform2d,
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub animations: Vec<SvgAnimate>,
    pub animate_transforms: Vec<SvgAnimateTransform>,
}

#[derive(Clone, Debug)]
pub struct SvgPolyline {
    pub id: Option<String>,
    pub style: SvgStyle,
    pub transform: Transform2d,
    pub points: Vec<(f32, f32)>,
    pub animations: Vec<SvgAnimate>,
    pub animate_transforms: Vec<SvgAnimateTransform>,
}

#[derive(Clone, Debug)]
pub struct SvgPolygon {
    pub id: Option<String>,
    pub style: SvgStyle,
    pub transform: Transform2d,
    pub points: Vec<(f32, f32)>,
    pub animations: Vec<SvgAnimate>,
    pub animate_transforms: Vec<SvgAnimateTransform>,
}

#[derive(Clone, Debug)]
pub struct SvgUse {
    pub id: Option<String>,
    pub href: String,
    pub x: f32,
    pub y: f32,
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub style: SvgStyle,
    pub transform: Transform2d,
    pub animations: Vec<SvgAnimate>,
    pub animate_transforms: Vec<SvgAnimateTransform>,
}

#[derive(Clone, Debug)]
pub enum SvgNode {
    Group(SvgGroup),
    Path(SvgPath),
    Rect(SvgRect),
    Circle(SvgCircle),
    Ellipse(SvgEllipse),
    Line(SvgLine),
    Polyline(SvgPolyline),
    Polygon(SvgPolygon),
    Use(SvgUse),
}

impl SvgNode {
    pub fn transform_mut(&mut self) -> &mut Transform2d {
        match self {
            SvgNode::Group(n) => &mut n.transform,
            SvgNode::Path(n) => &mut n.transform,
            SvgNode::Rect(n) => &mut n.transform,
            SvgNode::Circle(n) => &mut n.transform,
            SvgNode::Ellipse(n) => &mut n.transform,
            SvgNode::Line(n) => &mut n.transform,
            SvgNode::Polyline(n) => &mut n.transform,
            SvgNode::Polygon(n) => &mut n.transform,
            SvgNode::Use(n) => &mut n.transform,
        }
    }
}

// ---- Full SVG 2 Core v2 Scene Nodes ----

#[derive(Clone, Debug)]
pub struct SvgTextSpan {
    pub text: String,
    pub x: Option<SvgLen>,
    pub y: Option<SvgLen>,
    pub dx: Option<SvgLen>,
    pub dy: Option<SvgLen>,
    pub style: SvgStyle,
}

#[derive(Clone, Debug)]
pub enum SvgSceneKind {
    Group(Vec<SvgSceneNode>),
    NestedSvg {
        x: SvgLen,
        y: SvgLen,
        width: Option<SvgLen>,
        height: Option<SvgLen>,
        viewbox: Option<ViewBox>,
        preserve_aspect_ratio: PreserveAspectRatio,
        overflow_x_visible: bool,
        overflow_y_visible: bool,
        children: Vec<SvgSceneNode>,
    },
    Path { path: VectorPath },
    Rect {
        x: SvgLen,
        y: SvgLen,
        width: SvgLen,
        height: SvgLen,
        rx: Option<SvgLen>,
        ry: Option<SvgLen>,
    },
    Circle { cx: SvgLen, cy: SvgLen, r: SvgLen },
    Ellipse { cx: SvgLen, cy: SvgLen, rx: SvgLen, ry: SvgLen },
    Line { x1: SvgLen, y1: SvgLen, x2: SvgLen, y2: SvgLen },
    Polyline { points: Vec<(f32, f32)> },
    Polygon { points: Vec<(f32, f32)> },
    Use {
        href: String,
        x: SvgLen,
        y: SvgLen,
        width: Option<SvgLen>,
        height: Option<SvgLen>,
    },
    Text {
        x: SvgLen,
        y: SvgLen,
        dx: Option<SvgLen>,
        dy: Option<SvgLen>,
        text: String,
        spans: Vec<SvgTextSpan>,
    },
    Image {
        href: String,
        x: SvgLen,
        y: SvgLen,
        width: SvgLen,
        height: SvgLen,
        preserve_aspect_ratio: PreserveAspectRatio,
    },
    ForeignObject {
        x: SvgLen,
        y: SvgLen,
        width: SvgLen,
        height: SvgLen,
    },
}

#[derive(Clone, Debug)]
pub struct SvgSceneNode {
    pub id: Option<String>,
    pub style: SvgStyle,
    pub transform: Transform2d,
    pub transform_ops: Vec<SvgTransformOp>,
    pub kind: SvgSceneKind,
    pub animations: Vec<SvgAnimate>,
    pub animate_transforms: Vec<SvgAnimateTransform>,
    pub prepared_path_anims: Vec<PreparedPathAnim>,
}

/// Unresolved element subtree stored in `defs.nodes_by_id` and `SvgSymbol` so `<use>`
/// shadow instances inherit `fill`/`stroke`/`color` from their `<use>` host per SVG 2.
#[derive(Clone, Debug, Default)]
pub struct UnresolvedNode {
    pub tag: String,
    pub id: Option<String>,
    pub attrs: Vec<(String, String)>,
    pub own_props: HashMap<String, String>,
    pub css_transform: Option<String>,
    pub text: String,
    pub children: Vec<UnresolvedNode>,
    pub animations: Vec<SvgAnimate>,
    pub animate_transforms: Vec<SvgAnimateTransform>,
}

impl Drop for UnresolvedNode {
    fn drop(&mut self) {
        if self.children.is_empty() { return; }
        let mut stack = std::mem::take(&mut self.children);
        while let Some(mut node) = stack.pop() {
            stack.append(&mut node.children);
        }
    }
}

impl UnresolvedNode {
    pub fn attr(&self, name_lc: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| k == name_lc).map(|(_, v)| v.as_str())
    }
}

// ---- Legacy Filter Compat ----

#[derive(Clone, Debug)]
pub struct SvgFilter {
    pub id: String,
    pub effects: Vec<SvgFilterEffect>,
}

#[derive(Clone, Debug)]
pub enum SvgFilterEffect {
    DropShadow {
        dx: f32,
        dy: f32,
        std_dev: f32,
        color: (f32, f32, f32, f32),
    },
}

// ---- SVG 2 Defs Resources ----

#[derive(Clone, Debug)]
pub struct SvgClipPath {
    pub id: String,
    pub units: SvgUnits,
    pub transform: Transform2d,
    pub clip_path: Option<String>,
    pub children: Vec<SvgSceneNode>,
}

#[derive(Clone, Debug)]
pub struct SvgMaskDef {
    pub id: String,
    pub units: SvgUnits,
    pub content_units: SvgUnits,
    pub luminance: bool,
    pub x: SvgLen,
    pub y: SvgLen,
    pub width: SvgLen,
    pub height: SvgLen,
    pub children: Vec<SvgSceneNode>,
}

#[derive(Clone, Debug)]
pub struct SvgPattern {
    pub id: String,
    pub units: SvgUnits,
    pub content_units: SvgUnits,
    pub units_explicit: Option<SvgUnits>,
    pub content_units_explicit: Option<SvgUnits>,
    pub x: Option<SvgLen>,
    pub y: Option<SvgLen>,
    pub width: Option<SvgLen>,
    pub height: Option<SvgLen>,
    pub viewbox: Option<ViewBox>,
    pub preserve_aspect_ratio: Option<PreserveAspectRatio>,
    pub transform: Option<Transform2d>,
    pub href: Option<String>,
    pub children: Vec<SvgSceneNode>,
}

#[derive(Clone, Debug)]
pub struct SvgSymbol {
    pub id: String,
    pub viewbox: Option<ViewBox>,
    pub children: Vec<SvgNode>,
    pub preserve_aspect_ratio: PreserveAspectRatio,
    pub scene_children: Vec<SvgSceneNode>,
    pub unresolved: Vec<UnresolvedNode>,
}

#[derive(Clone, Debug)]
pub struct SvgDefNode {
    pub id: String,
    pub unresolved: UnresolvedNode,
    pub scene: SvgSceneNode,
}

#[derive(Clone, Debug)]
pub struct SvgView {
    pub id: String,
    pub viewbox: Option<ViewBox>,
    pub preserve_aspect_ratio: Option<PreserveAspectRatio>,
}

#[derive(Clone, Debug, Default)]
pub struct SvgDefs {
    pub gradients: HashMap<String, SvgGradient>,
    pub symbols: HashMap<String, SvgSymbol>,
    pub filters: HashMap<String, SvgFilter>,
    pub filter_defs: HashMap<String, SvgFilterDef>,
    pub clip_paths: HashMap<String, SvgClipPath>,
    pub masks: HashMap<String, SvgMaskDef>,
    pub patterns: HashMap<String, SvgPattern>,
    pub nodes_by_id: HashMap<String, SvgDefNode>,
}

// ---- ViewBox & Document ----

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewBox {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Debug)]
pub struct SvgDocument {
    pub viewbox: Option<ViewBox>,
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub defs: SvgDefs,
    pub root: Vec<SvgNode>,
    pub collapse: Option<crate::parse::SvgCollapse>,
    // ---- Extended SVG 2 document properties ----
    pub width_len: Option<SvgLen>,
    pub height_len: Option<SvgLen>,
    pub preserve_aspect_ratio: PreserveAspectRatio,
    pub root_background: Option<(f32, f32, f32, f32)>,
    pub root_filter: Vec<SvgFilterStep>,
    pub root_transform: Transform2d,
    pub overflow_x_visible: bool,
    pub overflow_y_visible: bool,
    pub nodes: Vec<SvgSceneNode>,
    pub views: HashMap<String, SvgView>,
    pub default_fill_black: bool,
}

impl Default for SvgDocument {
    fn default() -> Self {
        Self {
            viewbox: None,
            width: None,
            height: None,
            defs: SvgDefs::default(),
            root: Vec::new(),
            collapse: None,
            width_len: None,
            height_len: None,
            preserve_aspect_ratio: PreserveAspectRatio::default(),
            root_background: None,
            root_filter: Vec::new(),
            root_transform: Transform2d::identity(),
            overflow_x_visible: false,
            overflow_y_visible: false,
            nodes: Vec::new(),
            views: HashMap::new(),
            default_fill_black: false,
        }
    }
}

impl SvgDocument {
    /// Returns the logical size `(width, height)`, honoring single-axis + `viewBox` aspect ratio.
    pub fn logical_size(&self) -> (f32, f32) {
        let vb = self.viewbox.as_ref().filter(|v| v.width > 0.0 && v.height > 0.0);
        match (self.width, self.height) {
            (Some(w), Some(h)) => (w, h),
            (Some(w), None) => (w, vb.map_or(150.0, |v| w * v.height / v.width)),
            (None, Some(h)) => (vb.map_or(300.0, |v| h * v.width / v.height), h),
            (None, None) => vb.map_or((300.0, 150.0), |v| (v.width, v.height)),
        }
    }

    pub fn compute_bounds(&self) -> Option<(f32, f32, f32, f32)> {
        crate::resolve::document_bounds(self, &Transform2d::identity())
    }

    pub fn compute_bounds_with_transform(&self, base_xf: &Transform2d) -> Option<(f32, f32, f32, f32)> {
        crate::resolve::document_bounds(self, base_xf)
    }

    pub fn has_animations(&self) -> bool {
        let mut stack: Vec<&SvgNode> = self.root.iter().collect();
        while let Some(node) = stack.pop() {
            match node {
                SvgNode::Group(g) => {
                    if !g.animations.is_empty() || !g.animate_transforms.is_empty() { return true; }
                    stack.extend(g.children.iter());
                }
                SvgNode::Path(n) if !n.animations.is_empty() || !n.animate_transforms.is_empty() => return true,
                SvgNode::Rect(n) if !n.animations.is_empty() || !n.animate_transforms.is_empty() => return true,
                SvgNode::Circle(n) if !n.animations.is_empty() || !n.animate_transforms.is_empty() => return true,
                SvgNode::Ellipse(n) if !n.animations.is_empty() || !n.animate_transforms.is_empty() => return true,
                SvgNode::Line(n) if !n.animations.is_empty() || !n.animate_transforms.is_empty() => return true,
                SvgNode::Polyline(n) if !n.animations.is_empty() || !n.animate_transforms.is_empty() => return true,
                SvgNode::Polygon(n) if !n.animations.is_empty() || !n.animate_transforms.is_empty() => return true,
                SvgNode::Use(n) if !n.animations.is_empty() || !n.animate_transforms.is_empty() => return true,
                _ => {}
            }
        }
        false
    }

    pub fn resolve_gradient_hrefs(&mut self) {
        crate::gradient::resolve_all_gradient_hrefs(&mut self.defs.gradients);
    }

    /// Multi-hop, cycle-safe `<pattern href="#...">` inheritance across all attributes & children.
    pub fn resolve_pattern_hrefs(&mut self) {
        let snapshot = self.defs.patterns.clone();
        for (self_id, pat) in self.defs.patterns.iter_mut() {
            let mut visited = HashSet::new();
            visited.insert(self_id.clone());
            let mut cur = pat.href.clone();
            while let Some(ref target_id) = cur.clone() {
                if visited.len() > 32 || !visited.insert(target_id.clone()) {
                    break;
                }
                let Some(p) = snapshot.get(target_id) else { break };
                if pat.units_explicit.is_none() {
                    if let Some(u) = p.units_explicit {
                        pat.units = u;
                        pat.units_explicit = Some(u);
                    }
                }
                if pat.content_units_explicit.is_none() {
                    if let Some(u) = p.content_units_explicit {
                        pat.content_units = u;
                        pat.content_units_explicit = Some(u);
                    }
                }
                pat.x = pat.x.or(p.x);
                pat.y = pat.y.or(p.y);
                pat.width = pat.width.or(p.width);
                pat.height = pat.height.or(p.height);
                pat.viewbox = pat.viewbox.or(p.viewbox);
                pat.preserve_aspect_ratio = pat.preserve_aspect_ratio.or(p.preserve_aspect_ratio);
                pat.transform = pat.transform.or(p.transform);
                if pat.children.is_empty() && !p.children.is_empty() {
                    pat.children = p.children.clone();
                }
                cur = p.href.clone();
            }
        }
    }
}
