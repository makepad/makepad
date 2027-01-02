#![forbid(unsafe_code)]
use crate::geom::{BorderRadii, BorderStyle, Color, EdgeSizes, Point, Rect, Size};
use crate::media::VideoHandle;
use crate::text::FontSpec;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageHandle(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SvgHandle(pub u64);

impl SvgHandle {
    /// The document's own SVG resources: every `<filter>`, `<clipPath>` and `<mask>` of its
    /// inline `<svg>` elements, gathered into one picture that `url(#id)` references resolve in.
    pub const DOC_DEFS: SvgHandle = SvgHandle((1 << 63) | 0xFFFF_FFFF);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PictureRef {
    Image(ImageHandle),
    Svg(SvgHandle),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CanvasHandle(pub u64);

/// A compositor slot allocated by the browser for one live placement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SurfaceId(pub u64);

impl SurfaceId {
    /// Input stays in the document that owns this display list.
    pub const LOCAL: Self = Self(0);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScrollId(pub u64);

/// One child surface in a committed frame, in paint order. Geometry is in CSS px.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EmbeddedSurfacePlacement {
    pub surface_id: SurfaceId,
    /// The child document in the parent's frame tree.
    pub frame_id: u64,
    /// Local content box and corner radii from the indexed `EmbedSurface`.
    pub content_rect: Rect,
    /// Child bounds intersected with ancestor clips in parent viewport coordinates.
    pub visible_clip_rect: Rect,
    pub clip_radii: BorderRadii,
    /// Column-major matrix from the child's viewport to the parent's at commit.
    pub transform_to_parent: [f32; 16],
    /// Innermost scroller other than the root viewport.
    pub scroll_id: Option<ScrollId>,
    pub effective_opacity: f32,
    /// Index into the parent's display list.
    pub paint_order: u32,
    pub hit_test_exempt: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GradientStop {
    pub offset: f32,
    pub color: Color,
}

/// How a gradient maps a point of its tile to a position `t` along its stops.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GradientKind {
    /// CSS angle (0 up, 90 right); the line runs through the tile centre.
    Linear { angle_deg: f32 },
    /// Centre relative to the tile origin; `t = |((p - c) / radii)|`.
    Radial { center: Point, radii: Size },
    /// `t = fract((atan2(dx, -dy) - from) / 2π)`, clockwise from `from_deg`.
    Conic { center: Point, from_deg: f32 },
}

impl GradientKind {
    /// The gradient position of the point `u`, relative to the origin of a
    /// tile of the given size. Both rasterizers sample with this formula.
    pub fn t(&self, u: Point, tile: Size) -> f32 {
        match *self {
            GradientKind::Linear { angle_deg } => {
                let a = angle_deg.to_radians();
                let (dx, dy) = (a.sin(), -a.cos());
                let len = (tile.width * dx).abs() + (tile.height * dy).abs();
                if len <= 0.0 {
                    return 0.5;
                }
                ((u.x - tile.width * 0.5) * dx + (u.y - tile.height * 0.5) * dy) / len + 0.5
            }
            GradientKind::Radial { center, radii } => {
                if radii.width <= 0.0 || radii.height <= 0.0 {
                    return f32::INFINITY;
                }
                let (x, y) = ((u.x - center.x) / radii.width, (u.y - center.y) / radii.height);
                (x * x + y * y).sqrt()
            }
            GradientKind::Conic { center, from_deg } => {
                let turn = (u.x - center.x).atan2(-(u.y - center.y)) / std::f32::consts::TAU;
                (turn - from_deg / 360.0).rem_euclid(1.0)
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct GradientFill {
    pub kind: GradientKind,
    /// The stops of ONE period, offsets ascending, in units of `t`.
    pub stops: Vec<GradientStop>,
    /// `t` wraps over `[stops[0].offset, stops[last].offset)`.
    pub repeating: bool,
}

impl GradientFill {
    /// `t` wrapped into the stop range of a repeating gradient. A zero-length
    /// period maps to the last stop.
    pub fn wrap(&self, t: f32) -> f32 {
        let (Some(first), Some(last)) = (self.stops.first(), self.stops.last()) else { return t };
        let period = last.offset - first.offset;
        if !self.repeating || !t.is_finite() {
            return t;
        }
        if period <= 0.0 {
            return last.offset;
        }
        first.offset + (t - first.offset).rem_euclid(period)
    }
}

/// The farthest a `filter` or `backdrop-filter` chain reads beyond its output, per side, in
/// device pixels. Both rasterizers clamp a chain's cumulative reach to it, so a filter's cost is
/// bounded by its target; ink farther away no longer contributes.
pub const MAX_FILTER_REACH_PX: f32 = 2048.0;

/// One step of a `filter` or `backdrop-filter` chain.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FilterOp {
    /// Gaussian blur; the standard deviation in pixels.
    Blur(f32),
    /// A 4x5 row-major matrix on unpremultiplied sRGB `[r, g, b, a, 1]`, channels in `0..=1`.
    ColorMatrix([f32; 20]),
    DropShadow { offset: Point, blur: f32, color: Color },
}

/// A `mix-blend-mode` (Compositing and Blending 1 §10). The order is the wire encoding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

impl BlendMode {
    pub const ALL: [BlendMode; 16] = [Self::Normal, Self::Multiply, Self::Screen, Self::Overlay, Self::Darken, Self::Lighten,
        Self::ColorDodge, Self::ColorBurn, Self::HardLight, Self::SoftLight, Self::Difference, Self::Exclusion, Self::Hue,
        Self::Saturation, Self::Color, Self::Luminosity];
}

/// The weights of red, green and blue in a luminance mask, applied to premultiplied sRGB
/// (CSS Masking 1 §7.10.1). Both rasterizers use them.
pub const MASK_LUMINANCE: [f32; 3] = [0.2125, 0.7154, 0.0721];

/// A clip that is not a rounded rectangle.
#[derive(Clone, Debug, PartialEq)]
pub enum ClipShape {
    Ellipse { center: Point, radii: Size },
    Polygon { points: Vec<Point>, even_odd: bool },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DecorationStyle {
    #[default]
    Solid,
    Double,
    Dotted,
    Dashed,
    Wavy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TextDecoration {
    pub underline: bool,
    pub overline: bool,
    pub line_through: bool,
    pub color: Color,
    pub style: DecorationStyle,
    /// Line thickness in pixels; `None` is the rasterizer's own.
    pub thickness: Option<f32>,
    /// Distance from the baseline to the underline's top edge; `None` is the rasterizer's own.
    pub underline_offset: Option<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FormControlKind {
    Button {
        label: String,
        pressed: bool,
    },
    TextInput {
        value: String,
        placeholder: String,
        password: bool,
        focused: bool,
        caret: usize,
    },
    Checkbox {
        checked: bool,
    },
    Radio {
        checked: bool,
    },
    Select {
        selected_label: String,
    },
    Range {
        /// Thumb position as a fraction of the distance along the track.
        value: f32,
        focused: bool,
        active: bool,
    },
}

/// The display list's index of a font in [`DisplayList::fonts`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FontTableId(pub u32);

/// A run's text: `len` bytes of [`DisplayList::text_arena`] from `start`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TextSpan {
    pub start: u32,
    pub len: u32,
}

/// Clips to the SVG `<clipPath id=clip_id>` of `svg`; `bbox` as in [`SvgFilterData`].
#[derive(Clone, Debug, PartialEq)]
pub struct SvgClipPathData {
    pub bbox: Rect,
    pub svg: SvgHandle,
    pub clip_id: String,
}

/// Everything up to the matching `PopFilter` is drawn into a layer of `bounds`, which the ops
/// then filter in order.
#[derive(Clone, Debug, PartialEq)]
pub struct PushFilterData {
    pub bounds: Rect,
    pub ops: Vec<FilterOp>,
}

/// A filter chain that names SVG `<filter>`s: `filter` is the computed list (`blur(2px)
/// url("#f")`), whose `url()`s resolve in `svg`. `bbox` is the element's border box: the object
/// bounding box and the user space origin.
#[derive(Clone, Debug, PartialEq)]
pub struct SvgFilterData {
    pub bounds: Rect,
    pub bbox: Rect,
    pub svg: SvgHandle,
    pub filter: String,
    pub current_color: Color,
}

/// Filters what is already painted inside the rounded rectangle.
#[derive(Clone, Debug, PartialEq)]
pub struct BackdropFilterData {
    pub rect: Rect,
    pub radii: BorderRadii,
    pub ops: Vec<FilterOp>,
}

/// The SVG `<mask id=mask_id>` of `svg`, read as luminance or alpha, or by its `mask-type`
/// when `luminance` is `None` (`mask-mode: match-source`).
#[derive(Clone, Debug, PartialEq)]
pub struct SvgMaskData {
    pub bounds: Rect,
    pub bbox: Rect,
    pub svg: SvgHandle,
    pub mask_id: String,
    pub luminance: Option<bool>,
}

/// A projective 4×4 transform (column-major, CSS px) of flat content.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transform3DData {
    pub matrix: [f32; 16],
    pub backface_hidden: bool,
}

/// One plane of a 3D scene: `matrix` maps its local space (`bounds`, z = 0) into the scene's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Plane3DData {
    pub matrix: [f32; 16],
    pub bounds: Rect,
    pub backface_hidden: bool,
}

/// One gradient background layer. A pixel `p` of `rect` samples the gradient at
/// `u = p - tile.origin`, wrapped by `pitch` on each axis whose pitch is positive; outside the
/// tile it is transparent.
#[derive(Clone, Debug, PartialEq)]
pub struct FillGradientData {
    /// The painted area: the layer's clip box.
    pub rect: Rect,
    pub radii: BorderRadii,
    /// One tile; the gradient geometry is relative to it.
    pub tile: Rect,
    /// Tile size plus gap per axis; `0.0` on an axis means no repeat there.
    pub pitch: Size,
    pub fill: GradientFill,
}

/// One image background layer, with the same tile geometry as [`FillGradientData`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FillImageData {
    pub rect: Rect,
    pub radii: BorderRadii,
    pub tile: Rect,
    pub pitch: Size,
    pub picture: PictureRef,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoxShadowData {
    pub rect: Rect,
    pub offset: Point,
    pub blur: f32,
    pub spread: f32,
    pub color: Color,
    pub radii: BorderRadii,
    pub inset: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BorderData {
    pub rect: Rect,
    pub widths: EdgeSizes,
    pub colors: [Color; 4],
    pub styles: [BorderStyle; 4],
    pub radii: BorderRadii,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FormControlData {
    pub rect: Rect,
    pub kind: FormControlKind,
    pub font_size: f32,
    pub disabled: bool,
    /// The native look is drawn. Without it (`appearance: none`, or an author background or
    /// border) the control is its CSS box, and this item is only its text, in `ink`.
    pub face: bool,
    /// `accent-color` for a checked box, a radio button and a range; `None` is the default.
    pub accent: Option<Color>,
    /// The text colour of the element.
    pub ink: Color,
}

/// One paint step. Hot items stay inline; rare or large ones are boxed, so an item is at most
/// 48 bytes and a list of them stays dense.
#[derive(Clone, Debug, PartialEq)]
pub enum DisplayItem {
    PushClip {
        rect: Rect,
        radii: BorderRadii,
    },
    /// A non-rectangular clip, closed by `PopClip`.
    PushClipShape(Box<ClipShape>),
    /// Clips to an SVG `<clipPath>`, closed by `PopClip`. A missing reference does not clip
    /// (CSS Masking 1 §8.2).
    PushSvgClipPath(Box<SvgClipPathData>),
    PopClip,
    /// A filtered layer, closed by `PopFilter`.
    PushFilter(Box<PushFilterData>),
    /// Like `PushFilter`, closed by `PopFilter`, for a chain that names SVG `<filter>`s. A
    /// reference that does not resolve leaves the content unfiltered (Filter Effects 1 §5).
    PushSvgFilter(Box<SvgFilterData>),
    PopFilter,
    BackdropFilter(Box<BackdropFilterData>),
    PushOpacity(f32),
    PopOpacity,
    /// Sets how the following `DrawImage`/`FillImage` pictures are resampled: nearest
    /// neighbour when `pixelated` (CSS Images 3 `image-rendering: pixelated | crisp-edges`),
    /// smooth otherwise. Emitted only around pixelated pictures and always reset after them.
    SetImageRendering {
        pixelated: bool,
    },
    /// A masked group. The items up to `MaskSource` are its content, drawn into a layer clipped
    /// to `bounds`. The items from `MaskSource` to `PopMask` draw the mask into a second layer,
    /// and the content shows through it: scaled by the mask's alpha, or by its luminance.
    /// Without a `MaskSource` the content is drawn as it is.
    PushMask {
        bounds: Rect,
    },
    MaskSource {
        luminance: bool,
    },
    /// A masked group, closed by `PopMask` without a `MaskSource`, masked by an SVG `<mask>`.
    /// A missing reference hides the group.
    PushSvgMask(Box<SvgMaskData>),
    PopMask,
    /// A compositing group, closed by `PopGroup`. An isolated group is drawn on transparent, so
    /// that a blend inside it sees the group alone; `blend` is how the finished group goes onto
    /// what is under it in the group it sits in.
    PushGroup {
        blend: BlendMode,
        isolate: bool,
    },
    PopGroup,
    /// 2D affine transform `[a, b, c, d, tx, ty]`.
    PushTransform([f32; 6]),
    PopTransform,
    /// Content up to `PopTransform3D` is drawn in its local space and projected. With
    /// `backface_hidden` it is not drawn when its back faces the viewer.
    PushTransform3D(Box<Transform3DData>),
    PopTransform3D,
    /// A 3D rendering context (`transform-style: preserve-3d`): its planes are depth-sorted
    /// together, intersecting ones split, and drawn back to front at `PopScene3D`.
    PushScene3D,
    /// One plane of the enclosing scene, up to `EndPlane3D`.
    BeginPlane3D(Box<Plane3DData>),
    EndPlane3D,
    PopScene3D,
    PushScroll {
        id: ScrollId,
        offset: Point,
    },
    PopScroll,
    FillRect {
        rect: Rect,
        color: Color,
        radii: BorderRadii,
    },
    FillGradient(Box<FillGradientData>),
    FillImage(Box<FillImageData>),
    BoxShadow(Box<BoxShadowData>),
    Border(Box<BorderData>),
    /// Text in the font `font_id` of the list's [`DisplayList::fonts`]; its characters are
    /// `span` of the list's [`DisplayList::text_arena`]. `None` is the default decoration.
    TextRun {
        pos: Point,
        max_width: f32,
        span: TextSpan,
        font_id: FontTableId,
        color: Color,
        decoration: Option<Box<TextDecoration>>,
    },
    DrawImage {
        rect: Rect,
        image: ImageHandle,
    },
    DrawSvg {
        rect: Rect,
        svg: SvgHandle,
    },
    /// Input coverage in stacking order, including transparent elements above an iframe.
    SurfaceHitRegion { surface_id: SurfaceId, rect: Rect, radii: BorderRadii },
    EmbedSurface {
        surface_id: SurfaceId,
        rect: Rect,
        clip_radii: BorderRadii,
    },
    DrawCanvas {
        rect: Rect,
        canvas: CanvasHandle,
    },
    DrawVideo {
        rect: Rect,
        video: VideoHandle,
    },
    FormControl(Box<FormControlData>),
}

const _: () = assert!(std::mem::size_of::<DisplayItem>() <= 48);

macro_rules! boxed_items {
    ($($data:ty => $variant:ident),* $(,)?) => {$(
        impl From<$data> for DisplayItem {
            fn from(data: $data) -> Self {
                DisplayItem::$variant(Box::new(data))
            }
        }
    )*};
}

boxed_items! {
    ClipShape => PushClipShape,
    SvgClipPathData => PushSvgClipPath,
    PushFilterData => PushFilter,
    SvgFilterData => PushSvgFilter,
    BackdropFilterData => BackdropFilter,
    SvgMaskData => PushSvgMask,
    Transform3DData => PushTransform3D,
    Plane3DData => BeginPlane3D,
    FillGradientData => FillGradient,
    FillImageData => FillImage,
    BoxShadowData => BoxShadow,
    BorderData => Border,
    FormControlData => FormControl,
}

impl DisplayItem {
    pub fn push_clip_shape(shape: ClipShape) -> Self {
        shape.into()
    }

    pub fn push_svg_clip_path(bbox: Rect, svg: SvgHandle, clip_id: impl Into<String>) -> Self {
        SvgClipPathData { bbox, svg, clip_id: clip_id.into() }.into()
    }

    pub fn push_filter(bounds: Rect, ops: Vec<FilterOp>) -> Self {
        PushFilterData { bounds, ops }.into()
    }

    pub fn push_svg_filter(bounds: Rect, bbox: Rect, svg: SvgHandle, filter: impl Into<String>, current_color: Color) -> Self {
        SvgFilterData { bounds, bbox, svg, filter: filter.into(), current_color }.into()
    }

    pub fn backdrop_filter(rect: Rect, radii: BorderRadii, ops: Vec<FilterOp>) -> Self {
        BackdropFilterData { rect, radii, ops }.into()
    }

    pub fn push_svg_mask(bounds: Rect, bbox: Rect, svg: SvgHandle, mask_id: impl Into<String>, luminance: Option<bool>) -> Self {
        SvgMaskData { bounds, bbox, svg, mask_id: mask_id.into(), luminance }.into()
    }

    pub fn push_transform_3d(matrix: [f32; 16], backface_hidden: bool) -> Self {
        Transform3DData { matrix, backface_hidden }.into()
    }

    pub fn begin_plane_3d(matrix: [f32; 16], bounds: Rect, backface_hidden: bool) -> Self {
        Plane3DData { matrix, bounds, backface_hidden }.into()
    }

    pub fn fill_gradient(rect: Rect, radii: BorderRadii, tile: Rect, pitch: Size, fill: GradientFill) -> Self {
        FillGradientData { rect, radii, tile, pitch, fill }.into()
    }

    pub fn fill_image(rect: Rect, radii: BorderRadii, tile: Rect, pitch: Size, picture: PictureRef) -> Self {
        FillImageData { rect, radii, tile, pitch, picture }.into()
    }

    pub fn border(rect: Rect, widths: EdgeSizes, colors: [Color; 4], styles: [BorderStyle; 4], radii: BorderRadii) -> Self {
        BorderData { rect, widths, colors, styles, radii }.into()
    }
}

impl TextDecoration {
    /// The decoration as a [`DisplayItem::TextRun`] keeps it: `None` when it is the default,
    /// so an undecorated run allocates nothing.
    pub fn boxed(self) -> Option<Box<Self>> {
        (self != Self::default()).then(|| Box::new(self))
    }
}

/// A [`DisplayItem::TextRun`] with its text and font looked up in its list.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextRunRef<'a> {
    pub pos: Point,
    pub max_width: f32,
    pub text: &'a str,
    pub font: &'a FontSpec,
    pub color: Color,
    pub decoration: TextDecoration,
}

/// A property of a promoted node. Slots name the unzoomed list, as in the
/// scroll shift plan. A node can have several properties or painted fragments.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompositorLayerSlot<N = u32> {
    pub node: N,
    pub item: usize,
    pub property: CompositorLayerProp,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CompositorLayerProp {
    Transform,
    Opacity,
    ClipPath,
    Filter,
    Fixed,
    Sticky,
    Surface,
    Effect,
    Scroll(ScrollLayer),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollLayer {
    pub min: Point,
    pub max: Point,
    /// The range for which this list includes all newly exposed ink.
    pub covered_min: Point,
    pub covered_max: Point,
    /// Whether a delta at an edge can continue to an ancestor on each axis.
    pub chain: [bool; 2],
}

/// A zero scroller id refers to the document scrollport. Ranges are resolved
/// in CSS pixels by layout, including the subject bounds for a view timeline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TimelineBinding {
    DocumentTime,
    ScrollTimeline { scroller_node: u32, horizontal: bool, start_px: f32, end_px: f32 },
    ViewTimeline { scroller_node: u32, horizontal: bool, start_px: f32, end_px: f32 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CompositorValue {
    Transform([f32; 6]),
    Opacity(f32),
    ClipPath(Rect, BorderRadii),
    Filter(FilterOp),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompositorKeyframe {
    pub offset: f32,
    pub value: CompositorValue,
    /// Cubic Bezier (x1, y1, x2, y2) to the following keyframe.
    pub easing: [f32; 4],
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompositorAnimTrack {
    pub id: u64,
    pub node: u32,
    pub timeline: TimelineBinding,
    pub elapsed_ms: f64,
    pub duration_ms: f64,
    pub playback_rate: f64,
    /// None means infinite.
    pub iterations: Option<f32>,
    pub reverse: bool,
    pub alternate: bool,
    pub easing: [f32; 4],
    pub keyframes: Vec<CompositorKeyframe>,
}

/// What to draw for one frame. The text runs in `items` point into `fonts` and `text_arena`,
/// so a run owns no allocation of its own.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DisplayList {
    pub viewport: Size,
    pub content_size: Size,
    pub background: Color,
    /// The viewport's scrollbars. They are not among `items`.
    pub scrollbars: crate::Scrollbars,
    pub items: Vec<DisplayItem>,
    /// The fonts of the text runs, each once.
    pub fonts: Vec<FontSpec>,
    /// The characters of every text run, back to back.
    pub text_arena: String,
    pub layer_slots: Vec<CompositorLayerSlot>,
    pub compositor_anims: Vec<CompositorAnimTrack>,
}

impl DisplayList {
    /// An empty list of the given geometry.
    pub fn new(viewport: Size, content_size: Size, background: Color) -> Self {
        Self { viewport, content_size, background, ..Self::default() }
    }

    /// The viewport's scroll offset: that of the outermost root `PushScroll`.
    pub fn root_scroll(&self) -> Point {
        self.items.iter().find_map(|item| match item {
            DisplayItem::PushScroll { id: ScrollId(0), offset } => Some(*offset),
            _ => None,
        }).unwrap_or(Point::ZERO)
    }

    pub fn push(&mut self, item: impl Into<DisplayItem>) {
        self.items.push(item.into());
    }

    /// The id of `font` in [`Self::fonts`], added when it is not there yet. The search runs from
    /// the newest font, as neighbouring runs mostly share one: O(distinct fonts) at worst.
    pub fn intern_font(&mut self, font: &FontSpec) -> FontTableId {
        if let Some(at) = self.fonts.iter().rposition(|known| known == font) {
            return FontTableId(at as u32);
        }
        // Keep `u32::MAX` reserved as the overflow sentinel so `fonts.len()` never exceeds `u32::MAX`.
        let Some(id) = u32::try_from(self.fonts.len()).ok().filter(|&id| id < u32::MAX) else {
            return FontTableId(u32::MAX);
        };
        self.fonts.push(font.clone());
        FontTableId(id)
    }

    /// Appends `text` to [`Self::text_arena`] and returns where it went. Text that would take
    /// the arena past `u32::MAX` bytes is not added: its span is empty.
    pub fn push_text_str(&mut self, text: &str) -> TextSpan {
        let (Ok(start), Ok(len)) = (u32::try_from(self.text_arena.len()), u32::try_from(text.len())) else {
            return TextSpan::default();
        };
        if start.checked_add(len).is_none() {
            return TextSpan::default();
        }
        self.text_arena.push_str(text);
        TextSpan { start, len }
    }

    /// A text run of `text` in `font`, both stored in this list, for the caller to place.
    pub fn text_run(&mut self, pos: Point, max_width: f32, text: &str, font: &FontSpec, color: Color, decoration: TextDecoration) -> DisplayItem {
        let span = self.push_text_str(text);
        let font_id = self.intern_font(font);
        DisplayItem::TextRun { pos, max_width, span, font_id, color, decoration: decoration.boxed() }
    }

    /// Appends a text run of `text` in `font`.
    pub fn push_text_run(&mut self, pos: Point, max_width: f32, text: &str, font: &FontSpec, color: Color, decoration: TextDecoration) {
        let run = self.text_run(pos, max_width, text, font, color, decoration);
        self.items.push(run);
    }

    /// The text of `span`; empty when the span is out of the arena or splits a character.
    pub fn text(&self, span: TextSpan) -> &str {
        let Some(end) = span.start.checked_add(span.len) else { return "" };
        self.text_arena.get(span.start as usize..end as usize).unwrap_or("")
    }

    pub fn font(&self, id: FontTableId) -> Option<&FontSpec> {
        self.fonts.get(id.0 as usize)
    }

    /// The font `id`, or the default font for an id the table does not hold.
    pub fn font_or_default(&self, id: FontTableId) -> &FontSpec {
        static DEFAULT: OnceLock<FontSpec> = OnceLock::new();
        self.font(id).unwrap_or_else(|| DEFAULT.get_or_init(FontSpec::default))
    }

    /// `item`'s text, font and decoration when it is a text run.
    pub fn text_run_of<'a>(&'a self, item: &DisplayItem) -> Option<TextRunRef<'a>> {
        match item {
            DisplayItem::TextRun { pos, max_width, span, font_id, color, decoration } => Some(TextRunRef {
                pos: *pos,
                max_width: *max_width,
                text: self.text(*span),
                font: self.font_or_default(*font_id),
                color: *color,
                decoration: decoration.as_deref().copied().unwrap_or_default(),
            }),
            _ => None,
        }
    }

    /// Every text run of the list in order.
    pub fn text_runs(&self) -> impl Iterator<Item = TextRunRef<'_>> + '_ {
        self.items.iter().filter_map(|item| self.text_run_of(item))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_item_size_is_at_most_48_bytes_and_text_arena_interns_fonts_and_utf8() {
        assert!(std::mem::size_of::<DisplayItem>() <= 48, "{} bytes", std::mem::size_of::<DisplayItem>());
        let serif = FontSpec::with_families(&["serif"]);
        let mono = FontSpec { size_px: 13.0, ..FontSpec::with_families(&["monospace"]) };
        let underline = TextDecoration { underline: true, ..TextDecoration::default() };
        let words = ["a", "héllo", "日本語", "🦀 crab", ""];
        let mut list = DisplayList::default();
        let mut texts = Vec::new();
        for i in 0..500 {
            let text = format!("{}{i}", words[i % words.len()]);
            let font = if i % 2 == 0 { &serif } else { &mono };
            let decoration = if i % 7 == 0 { underline } else { TextDecoration::default() };
            list.push_text_run(Point::new(i as f32, 0.0), 0.0, &text, font, Color::BLACK, decoration);
            texts.push(text);
        }
        assert_eq!(list.fonts, [serif.clone(), mono.clone()], "two fonts, each stored once");
        assert_eq!(list.text_arena, texts.concat(), "the runs' text lies back to back");
        assert_eq!(list.text_runs().count(), 500);
        let mut end = 0;
        for (i, (item, text)) in list.items.iter().zip(&texts).enumerate() {
            let DisplayItem::TextRun { span, font_id, decoration, .. } = item else { panic!("item {i} is not a run") };
            assert_eq!((span.start, list.text(*span)), (end, text.as_str()));
            end += span.len;
            assert_eq!(*font_id, FontTableId((i % 2) as u32));
            assert_eq!(decoration.is_some(), i % 7 == 0, "only a decorated run allocates its decoration");
            let run = list.text_run_of(item).unwrap();
            assert_eq!((run.text, run.font, run.decoration.underline), (text.as_str(), [&serif, &mono][i % 2], i % 7 == 0));
        }
        assert_eq!(list.text_run_of(&DisplayItem::PopClip), None);

        let crab = list.text_arena.find('🦀').unwrap() as u32;
        let arena = list.text_arena.len() as u32;
        assert_eq!(list.text(TextSpan { start: crab, len: 4 }), "🦀");
        for span in [
            TextSpan { start: u32::MAX, len: 2 },
            TextSpan { start: 1, len: u32::MAX },
            TextSpan { start: arena, len: 1 },
            TextSpan { start: arena + 5, len: 0 },
            TextSpan { start: crab + 1, len: 3 },
            TextSpan { start: crab, len: 2 },
        ] {
            assert_eq!(list.text(span), "", "{span:?} is out of the arena or splits a character");
        }
        assert_eq!(list.text(TextSpan { start: arena, len: 0 }), "");
        let empty = list.push_text_str("");
        assert_eq!((empty, list.text(empty)), (TextSpan { start: arena, len: 0 }, ""));
        assert_eq!(list.font(FontTableId(2)), None);
        assert_eq!(list.font_or_default(FontTableId(u32::MAX)), &FontSpec::default());
    }
}
