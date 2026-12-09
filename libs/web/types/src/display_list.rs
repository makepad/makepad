#![forbid(unsafe_code)]
use crate::geom::{BorderRadii, BorderStyle, Color, EdgeSizes, Point, Rect, Size};
use crate::media::VideoHandle;
use crate::text::FontSpec;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScrollId(pub u64);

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

#[derive(Clone, Debug, PartialEq)]
pub enum DisplayItem {
    PushClip {
        rect: Rect,
        radii: BorderRadii,
    },
    /// A non-rectangular clip, closed by `PopClip`.
    PushClipShape(ClipShape),
    /// Clips to the SVG `<clipPath id=clip_id>` of `svg`, closed by `PopClip`; `bbox` as in
    /// `PushSvgFilter`. A missing reference does not clip (CSS Masking 1 §8.2).
    PushSvgClipPath {
        bbox: Rect,
        svg: SvgHandle,
        clip_id: String,
    },
    PopClip,
    /// Everything up to the matching `PopFilter` is drawn into a layer of
    /// `bounds`, which the ops then filter in order.
    PushFilter {
        bounds: Rect,
        ops: Vec<FilterOp>,
    },
    /// Like `PushFilter`, closed by `PopFilter`, for a chain that names SVG `<filter>`s:
    /// `filter` is the computed list (`blur(2px) url("#f")`), whose `url()`s resolve in `svg`.
    /// `bbox` is the element's border box: the object bounding box and the user space origin.
    /// A reference that does not resolve leaves the content unfiltered (Filter Effects 1 §5).
    PushSvgFilter {
        bounds: Rect,
        bbox: Rect,
        svg: SvgHandle,
        filter: String,
        current_color: Color,
    },
    PopFilter,
    /// Filters what is already painted inside the rounded rectangle.
    BackdropFilter {
        rect: Rect,
        radii: BorderRadii,
        ops: Vec<FilterOp>,
    },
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
    /// A masked group, closed by `PopMask` without a `MaskSource`: the mask is the SVG
    /// `<mask id=mask_id>` of `svg`, read as luminance or alpha, or by its `mask-type` when
    /// `luminance` is `None` (`mask-mode: match-source`). A missing reference hides the group.
    PushSvgMask {
        bounds: Rect,
        bbox: Rect,
        svg: SvgHandle,
        mask_id: String,
        luminance: Option<bool>,
    },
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
    /// A projective 4×4 transform (column-major, CSS px) of flat content; content up to
    /// `PopTransform3D` is drawn in its local space and projected. With `backface_hidden` it is
    /// not drawn when its back faces the viewer.
    PushTransform3D { matrix: [f32; 16], backface_hidden: bool },
    PopTransform3D,
    /// A 3D rendering context (`transform-style: preserve-3d`): its planes are depth-sorted
    /// together, intersecting ones split, and drawn back to front at `PopScene3D`.
    PushScene3D,
    /// One plane of the enclosing scene, up to `EndPlane3D`: `matrix` maps its local space
    /// (`bounds`, z = 0) into the scene's.
    BeginPlane3D { matrix: [f32; 16], bounds: Rect, backface_hidden: bool },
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
    /// One background layer. A pixel `p` of `rect` samples the gradient at
    /// `u = p - tile.origin`, wrapped by `pitch` on each axis whose pitch is
    /// positive; outside the tile it is transparent.
    FillGradient {
        /// The painted area: the layer's clip box.
        rect: Rect,
        radii: BorderRadii,
        /// One tile; the gradient geometry is relative to it.
        tile: Rect,
        /// Tile size plus gap per axis; `0.0` on an axis means no repeat there.
        pitch: Size,
        fill: GradientFill,
    },
    /// One image background layer, with the same tile geometry as `FillGradient`.
    FillImage {
        rect: Rect,
        radii: BorderRadii,
        tile: Rect,
        pitch: Size,
        picture: PictureRef,
    },
    BoxShadow {
        rect: Rect,
        offset: Point,
        blur: f32,
        spread: f32,
        color: Color,
        radii: BorderRadii,
        inset: bool,
    },
    Border {
        rect: Rect,
        widths: EdgeSizes,
        colors: [Color; 4],
        styles: [BorderStyle; 4],
        radii: BorderRadii,
    },
    TextRun {
        pos: Point,
        max_width: f32,
        text: String,
        font: FontSpec,
        color: Color,
        decoration: TextDecoration,
    },
    DrawImage {
        rect: Rect,
        image: ImageHandle,
    },
    DrawSvg {
        rect: Rect,
        svg: SvgHandle,
    },
    DrawCanvas {
        rect: Rect,
        canvas: CanvasHandle,
    },
    DrawVideo {
        rect: Rect,
        video: VideoHandle,
    },
    FormControl {
        rect: Rect,
        kind: FormControlKind,
        font_size: f32,
        disabled: bool,
        /// The native look is drawn. Without it (`appearance: none`, or an author background or
        /// border) the control is its CSS box, and this item is only its text, in `ink`.
        face: bool,
        /// `accent-color` for a checked box, a radio button and a range; `None` is the default.
        accent: Option<Color>,
        /// The text colour of the element.
        ink: Color,
    },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DisplayList {
    pub viewport: Size,
    pub content_size: Size,
    pub background: Color,
    pub items: Vec<DisplayItem>,
}
