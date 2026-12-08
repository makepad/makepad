//! A deterministic software rasterizer for `DisplayList`s, the W3C Ahem test
//! font, WPT `<meta name="fuzzy">` matching and pixel diffs.
//!
//! Conformance runs compare a test page with its reference pixel by pixel,
//! so every pixel here is a pure function of the list: no GPU, no system
//! font, no threads. Pixels are blended in premultiplied `f32` and rounded
//! once at the end. Coverage is sampled at pixel centres: axis-aligned
//! rectangles get their exact area coverage, everything else (rounded
//! corners, rotations) `0.5 - signed distance` in device pixels, so integer
//! edges come out fully on or off. Group opacity draws into a layer the size
//! of the clip and composites it once, as CSS asks.
//!
//! Cost: each item touches only the pixels of its clipped device bounds;
//! a box shadow also blurs its own bounds with three separable box passes.

pub use crate::software_diff::{
    diff_framebuffers, encode_ppm, parse_fuzzy_meta, render_diff_image, FuzzyRange, FuzzyRule, FuzzySpec, PixelDiff,
};
use makepad_web_css::mul_affine;
use makepad_web_types::{
    media::VideoFrameSurface,
    BlendMode, BorderRadii, BorderStyle, CanvasHandle, Color, CoverageMask, DisplayItem, DisplayList, EdgeSizes,
    FilterOp, FontSpec, FormControlKind, ImageHandle, PictureRef, Point, Rect, SvgHandle, TextDecoration, VideoHandle,
};
use std::collections::HashMap;
use std::sync::Arc;

#[path = "software_fx.rs"]
mod software_fx;
#[path = "software_ellipse.rs"]
mod software_ellipse;
#[path = "software_layer.rs"]
mod software_layer;
#[path = "software_mask.rs"]
mod software_mask;
#[path = "software_blend.rs"]
mod software_blend;
#[path = "software_svg.rs"]
mod software_svg;
#[path = "software_svg_extra.rs"]
mod software_svg_extra;
#[path = "software_svg_filter.rs"]
mod software_svg_filter;
#[path = "software_svg_filter_ops.rs"]
mod software_svg_filter_ops;
#[path = "software_svg_geom.rs"]
mod software_svg_geom;
#[path = "software_svg_mask.rs"]
mod software_svg_mask;
#[path = "software_text.rs"]
mod software_text;
#[path = "software_video.rs"]
mod software_video;
#[path = "svg_defs_bridge.rs"]
pub(crate) mod svg_defs_bridge;
#[path = "transform_3d.rs"]
pub(crate) mod transform_3d;
pub use software_video::{nv12_to_rgba8, video_frame_to_rgba8};
pub use software_blend::blend;
pub use software_fx::triple_box_blur;
pub use software_svg::{rasterize_svg_document, rasterize_svg_document_with_measurer, SvgPicture};
pub use software_text::{ahem_glyph_shape, is_ahem_font, AhemGlyphShape, AhemTextMeasurer};
use software_layer::{intersect, pixel_bounds, Clip, Layer, RoundedClip, Space, DEVICE_COORD_LIMIT};

pub const MAX_RASTER_DIM: u32 = 4096;
pub const MAX_RASTER_PIXELS: usize = 4096 * 4096;
/// Pushes nested deeper than this still pair with their pops but change nothing.
pub const MAX_STATE_DEPTH: usize = 128;
pub const MAX_SHADOW_BLUR_RADIUS: usize = 64;

/// Straight-alpha RGBA8 pixels, row by row (`rgba.len() == width * height * 4`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaFramebuffer {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl RgbaFramebuffer {
    pub fn new(width: u32, height: u32, fill: Color) -> Self {
        let rgba = [fill.r, fill.g, fill.b, fill.a].repeat(width as usize * height as usize);
        Self { width, height, rgba }
    }

    fn sample_tile(&self, u: Point, tile: Rect) -> Px {
        let axis = |u: f32, size: f32, pixels: u32| {
            let s = (u / size * pixels as f32 - 0.5).clamp(0.0, (pixels - 1) as f32);
            (s as usize, (s.ceil() as usize).min(pixels as usize - 1), s.fract())
        };
        let (x0, x1, fx) = axis(u.x, tile.width, self.width);
        let (y0, y1, fy) = axis(u.y, tile.height, self.height);
        let mix = |a: f32, b: f32, t: f32| a + (b - a) * t;
        let row = |y: usize, k: usize| {
            let at = |x: usize| self.rgba[(y * self.width as usize + x) * 4 + k] as f32;
            mix(at(x0), at(x1), fx)
        };
        let c: Px = std::array::from_fn(|k| mix(row(y0, k), row(y1, k), fy) / 255.0);
        [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]]
    }

    pub fn pixel(&self, x: u32, y: u32) -> Color {
        if x >= self.width || y >= self.height {
            return Color::TRANSPARENT;
        }
        let i = (y as usize * self.width as usize + x as usize) * 4;
        let p = &self.rgba[i..i + 4];
        Color::rgba(p[0], p[1], p[2], p[3])
    }
}

/// Decoded pictures the list draws, from the session's `ResourceOp`s.
#[derive(Clone, Debug, Default)]
pub struct SoftwareResources {
    pub images: HashMap<ImageHandle, RgbaFramebuffer>,
    pub canvases: HashMap<CanvasHandle, RgbaFramebuffer>,
    pub videos: HashMap<VideoHandle, RgbaFramebuffer>,
    pub svgs: HashMap<SvgHandle, Arc<SvgPicture>>,
}

impl SoftwareResources {
    /// Parses `source` and stores it under `handle`; invalid markup removes any prior entry.
    pub fn put_svg(&mut self, handle: SvgHandle, source: &str) {
        if let Some(pic) = SvgPicture::parse(source) {
            self.svgs.insert(handle, Arc::new(pic));
        } else {
            self.svgs.remove(&handle);
        }
    }

    /// Stores an already-parsed shared `SvgDocument` under `handle`.
    pub fn put_svg_doc(&mut self, handle: SvgHandle, doc: Arc<makepad_svg::SvgDocument>) {
        self.svgs.insert(handle, Arc::new(SvgPicture::from_doc(doc)));
    }

    pub fn remove_svg(&mut self, handle: SvgHandle) { self.svgs.remove(&handle); }

    /// Converts and stores a decoded video frame for headless software rasterization.
    pub fn put_video_frame(&mut self, handle: VideoHandle, frame: &VideoFrameSurface) {
        if let Some(rgba) = video_frame_to_rgba8(frame) {
            self.videos.insert(handle, RgbaFramebuffer { width: frame.width, height: frame.height, rgba });
        }
    }
    pub fn remove_video(&mut self, handle: VideoHandle) { self.videos.remove(&handle); }
}

type Px = [f32; 4];
const IDENTITY: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

fn premul(c: Color) -> Px {
    let a = c.a as f32 / 255.0;
    [c.r as f32 / 255.0 * a, c.g as f32 / 255.0 * a, c.b as f32 / 255.0 * a, a]
}

fn scale(p: Px, k: f32) -> Px {
    [p[0] * k, p[1] * k, p[2] * k, p[3] * k]
}

/// CSS corner radii, scaled down together when adjacent ones overlap.
pub(crate) fn fit_radii(r: Rect, radii: BorderRadii) -> BorderRadii {
    let f = [
        (radii.tl + radii.tr, r.width), (radii.bl + radii.br, r.width),
        (radii.tl + radii.bl, r.height), (radii.tr + radii.br, r.height),
    ]
    .iter()
    .fold(1.0f32, |f, (sum, side)| if *sum > *side && *sum > 0.0 { f.min(side / sum) } else { f });
    let k = |v: f32| (v * f).max(0.0);
    BorderRadii { tl: k(radii.tl), tr: k(radii.tr), br: k(radii.br), bl: k(radii.bl) }
}

/// Signed distance from `p` to the rounded rectangle (negative inside).
pub fn rounded_rect_sdf(p: Point, r: Rect, radii: BorderRadii) -> f32 {
    let (hx, hy) = (r.width * 0.5, r.height * 0.5);
    let (qx, qy) = (p.x - (r.x + hx), p.y - (r.y + hy));
    // An asymmetric corner can cross a midline when its neighbour is
    // small. In that case select the arcs by their centres, not quadrants.
    if radii.tl.max(radii.tr).max(radii.br).max(radii.bl) > hx.min(hy) {
        let (dx, dy) = (qx.abs() - hx, qy.abs() - hy);
        let mut d = dx.max(0.).hypot(dy.max(0.)) + dx.max(dy).min(0.);
        let (left, right, top, bottom) = (p.x-r.x, r.right()-p.x, p.y-r.y, r.bottom()-p.y);
        for (x, y, radius) in [(left, top, radii.tl), (right, top, radii.tr),
            (right, bottom, radii.br), (left, bottom, radii.bl)] {
            if x < radius && y < radius {
                d = d.max((radius-x).hypot(radius-y) - radius);
            }
        }
        return d;
    }
    let rad = match (qx < 0.0, qy < 0.0) {
        (true, true) => radii.tl,
        (false, true) => radii.tr,
        (false, false) => radii.br,
        (true, false) => radii.bl,
    }
    .min(hx)
    .min(hy)
    .max(0.0);
    let (dx, dy) = (qx.abs() - (hx - rad), qy.abs() - (hy - rad));
    (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt() + dx.max(dy).min(0.0) - rad
}

fn has_radii(r: BorderRadii) -> bool {
    r.tl > 0.0 || r.tr > 0.0 || r.br > 0.0 || r.bl > 0.0
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Clip,
    Opacity,
    Filter,
    Transform,
    Mask,
    Group,
    Transform3D,
    Scene3D,
    Plane3D,
}

enum Frame {
    Clip(Clip),
    Shape { outer_clip: Clip, mask: CoverageMask },
    Transform([f32; 6]),
    Opacity { layered: bool, hidden: bool },
    Filter { outer_clip: Clip, ops: Vec<FilterOp> },
    /// A masked group: its content layer once the mask source began, and how the mask is read.
    Mask { outer_clip: Clip, content: Option<Layer>, luminance: bool },
    /// The source of a mask that the depth cap left without layers: its draws are hidden.
    MaskHidden,
    Group { layered: bool, blend: BlendMode, backdrop_host: bool },
    /// An SVG `<filter>`, `<clipPath>` or `<mask>` named by an HTML box.
    Bridge(svg_defs_bridge::BridgeFrame),
    /// A 3D rendering context, or one of its planes.
    Space3d(transform_3d::Frame3d),
    Ignored(Kind),
}

impl Frame {
    fn kind(&self) -> Kind {
        match self {
            Frame::Clip(_) | Frame::Shape { .. } => Kind::Clip,
            Frame::Transform(_) => Kind::Transform,
            Frame::Opacity { .. } => Kind::Opacity,
            Frame::Filter { .. } => Kind::Filter,
            Frame::Mask { .. } | Frame::MaskHidden => Kind::Mask,
            Frame::Group { .. } => Kind::Group,
            Frame::Bridge(b) => b.kind(),
            Frame::Space3d(f) => f.kind(),
            Frame::Ignored(k) => *k,
        }
    }
}

struct Raster<'a> {
    layers: Vec<Layer>,
    /// Enclosing backdrop layer indices saved by `PushGroup { Normal, isolate: false }`, consumed once by the element's `BackdropFilter`.
    backdrop_hosts: Vec<Option<usize>>,
    /// Inline SVG currently being drawn, for fragment references into the containing document.
    inline_svg: Option<SvgHandle>,
    transform: [f32; 6],
    clip: Clip,
    frames: Vec<Frame>,
    hidden: usize,
    res: &'a SoftwareResources,
}

impl Raster<'_> {
    /// Blends `shade(cx, cy)` (premultiplied, coverage applied) over every
    /// pixel of `bounds` inside the clip.
    fn blit(&mut self, bounds: [i32; 4], shade: &dyn Fn(f32, f32) -> Px) {
        if self.hidden > 0 {
            return;
        }
        let layer = self.layers.last_mut().expect("base layer");
        let [x0, y0, x1, y1] = layer.include(intersect(bounds, self.clip.bounds));
        if x0 >= x1 || y0 >= y1 { return; }
        let stride = (layer.bounds[2] - layer.bounds[0]) as usize;
        for y in y0..y1 {
            let row = (y - layer.bounds[1]) as usize * stride;
            for x in x0..x1 {
                let (cx, cy) = (x as f32 + 0.5, y as f32 + 0.5);
                let mut src = shade(cx, cy);
                if src[3] <= 0.0 {
                    continue;
                }
                for s in &self.clip.shapes {
                    src = scale(src, s.coverage(cx, cy));
                }
                let dst = &mut layer.px[row + (x - layer.bounds[0]) as usize];
                let k = 1.0 - src[3];
                *dst = [src[0] + dst[0] * k, src[1] + dst[1] * k, src[2] + dst[2] * k, src[3] + dst[3] * k];
            }
        }
    }

    fn space(&self) -> Option<Space> {
        Space::new(self.transform)
    }

    fn fill(&mut self, rect: Rect, radii: BorderRadii, color: Color) {
        let Some(sp) = self.space() else { return };
        if color.a == 0 {
            return;
        }
        let c = premul(color);
        self.blit(pixel_bounds(sp.device_rect(rect), 1.0), &|x, y| scale(c, sp.coverage(rect, radii, x, y)));
    }

    fn push(&mut self, frame: Frame) {
        if self.frames.len() >= MAX_STATE_DEPTH {
            let kind = frame.kind();
            self.frames.push(Frame::Ignored(kind));
            return;
        }
        self.frames.push(frame);
    }

    /// At the depth cap a push records an ignored frame and changes no state.
    fn saturated(&mut self, kind: Kind) -> bool {
        let full = self.frames.len() >= MAX_STATE_DEPTH;
        if full {
            self.frames.push(Frame::Ignored(kind));
        }
        full
    }

    fn pop(&mut self, kind: Kind) {
        if self.frames.last().map(Frame::kind) != Some(kind) {
            return;
        }
        match self.frames.pop().expect("checked") {
            Frame::Clip(prev) => self.clip = prev,
            Frame::Shape { outer_clip, mask } => {
                let layer = self.layers.pop().expect("shape layer");
                self.clip = outer_clip;
                self.blit(layer.bounds, &|x, y| {
                    scale(layer.px[layer.index(x.floor() as i32, y.floor() as i32)], mask.coverage(x, y))
                });
            }
            Frame::Transform(prev) => self.transform = prev,
            Frame::Filter { outer_clip, ops } => self.finish_filter(outer_clip, &ops),
            Frame::Mask { outer_clip, content, luminance } => self.finish_mask(outer_clip, content, luminance),
            Frame::MaskHidden => self.hidden -= 1,
            Frame::Group { layered, blend, backdrop_host } => {
                if backdrop_host {
                    self.backdrop_hosts.pop();
                }
                if layered {
                    self.blend_top(blend);
                }
            }
            Frame::Opacity { layered, hidden } => {
                if hidden {
                    self.hidden -= 1;
                }
                if layered {
                    self.composite_top();
                }
            }
            Frame::Bridge(b) => self.finish_bridge(b),
            Frame::Space3d(f) => self.finish_3d(f),
            Frame::Ignored(_) => {}
        }
    }

    fn composite_top(&mut self) {
        let top = self.layers.pop().expect("opacity layer");
        let parent = self.layers.last_mut().expect("base layer");
        let [x0, y0, x1, y1] = parent.include(top.bounds);
        let (ts, ps) = ((top.bounds[2] - top.bounds[0]) as usize, (parent.bounds[2] - parent.bounds[0]) as usize);
        for y in y0..y1 {
            for x in x0..x1 {
                let src = scale(top.px[(y - top.bounds[1]) as usize * ts + (x - top.bounds[0]) as usize], top.alpha);
                if src[3] <= 0.0 {
                    continue;
                }
                let dst = &mut parent.px[(y - parent.bounds[1]) as usize * ps + (x - parent.bounds[0]) as usize];
                let k = 1.0 - src[3];
                *dst = [src[0] + dst[0] * k, src[1] + dst[1] * k, src[2] + dst[2] * k, src[3] + dst[3] * k];
            }
        }
    }

    fn item(&mut self, item: &DisplayItem) {
        match item {
            DisplayItem::PushClip { rect, radii } => {
                if self.saturated(Kind::Clip) {
                    return;
                }
                let prev = self.clip.clone();
                if let Some(sp) = self.space() {
                    // An axis-aligned clip cuts at whole pixels, as the boxes it clips are drawn.
                    let bounds = pixel_bounds(sp.snapped(*rect).unwrap_or_else(|| sp.device_rect(*rect)), 0.0);
                    self.clip.bounds = intersect(self.clip.bounds, bounds);
                    if !sp.axis || has_radii(*radii) {
                        self.clip.shapes.push(RoundedClip { space: sp, rect: *rect, radii: *radii });
                    }
                } else {
                    self.clip.bounds = [0, 0, 0, 0];
                }
                self.push(Frame::Clip(prev));
            }
            DisplayItem::PopClip => self.pop(Kind::Clip),
            DisplayItem::PushOpacity(a) => {
                let a = if a.is_finite() { a.clamp(0.0, 1.0) } else { 1.0 };
                if self.frames.len() >= MAX_STATE_DEPTH {
                    self.push(Frame::Opacity { layered: false, hidden: false });
                } else if a <= 0.0 {
                    self.hidden += 1;
                    self.push(Frame::Opacity { layered: false, hidden: true });
                } else if software_fx::establishes_backdrop_root(item) && self.hidden == 0 {
                    let parent = self.layers.last().expect("base layer");
                    let mut layer = Layer::new(intersect(parent.bounds, self.clip.bounds), [0.0; 4], a);
                    layer.domain = intersect(parent.domain, self.clip.bounds);
                    self.layers.push(layer);
                    self.push(Frame::Opacity { layered: true, hidden: false });
                } else {
                    self.push(Frame::Opacity { layered: false, hidden: false });
                }
            }
            DisplayItem::PopOpacity => self.pop(Kind::Opacity),
            DisplayItem::PushTransform(m) => {
                if self.saturated(Kind::Transform) {
                    return;
                }
                let prev = self.transform;
                self.transform = mul_affine(prev, *m);
                self.push(Frame::Transform(prev));
            }
            DisplayItem::PushScroll { offset, .. } => {
                if self.saturated(Kind::Transform) {
                    return;
                }
                let prev = self.transform;
                self.transform = mul_affine(prev, [1.0, 0.0, 0.0, 1.0, -offset.x, -offset.y]);
                self.push(Frame::Transform(prev));
            }
            DisplayItem::PopTransform | DisplayItem::PopScroll => self.pop(Kind::Transform),
            DisplayItem::FillRect { rect, color, radii } => self.fill(*rect, *radii, *color),
            DisplayItem::FillGradient { rect, radii, tile, pitch, fill } => self.fill_gradient(*rect, *radii, *tile, *pitch, fill),
            DisplayItem::PushClipShape(shape) => self.push_shape(shape),
            DisplayItem::PushFilter { ops, .. } => self.push_filter(ops),
            DisplayItem::PopFilter => self.pop(Kind::Filter),
            DisplayItem::PushSvgFilter { .. } | DisplayItem::PushSvgClipPath { .. } | DisplayItem::PushSvgMask { .. } => self.push_bridge(item),
            DisplayItem::PushTransform3D { .. } | DisplayItem::PopTransform3D | DisplayItem::PushScene3D
            | DisplayItem::BeginPlane3D { .. } | DisplayItem::EndPlane3D | DisplayItem::PopScene3D => self.item_3d(item),
            DisplayItem::PushMask { bounds } => self.push_mask(*bounds),
            DisplayItem::MaskSource { luminance } => self.mask_source(*luminance),
            DisplayItem::PopMask => self.pop(Kind::Mask),
            DisplayItem::PushGroup { blend, .. } => self.push_group(*blend, software_fx::establishes_backdrop_root(item)),
            DisplayItem::PopGroup => self.pop(Kind::Group),
            DisplayItem::BackdropFilter { rect, radii, ops } => self.backdrop(*rect, *radii, ops),
            DisplayItem::BoxShadow { rect, offset, blur, spread, color, radii, inset } => {
                self.shadow(*rect, *offset, *blur, *spread, *color, *radii, *inset)
            }
            DisplayItem::Border { rect, widths, colors, styles, radii } => self.border(*rect, *widths, colors, styles, *radii),
            DisplayItem::TextRun { pos, max_width, text, font, color, decoration } =>
                self.text(*pos, *max_width, text, font, *color, *decoration),
            DisplayItem::FillImage { rect, radii, tile, pitch, picture: PictureRef::Image(id) } => {
                if let Some(fb) = self.res.images.get(id).filter(|fb| fb.width > 0 && fb.height > 0 && !fb.rgba.is_empty()) {
                    self.fill_tiled(*rect, *radii, *tile, *pitch, |u, size| fb.sample_tile(u, Rect::new(0.0, 0.0, size.width, size.height)));
                }
            }
            DisplayItem::DrawImage { rect, image } => self.picture(*rect, self.res.images.get(image)),
            DisplayItem::DrawCanvas { rect, canvas } => self.picture(*rect, self.res.canvases.get(canvas)),
            DisplayItem::DrawVideo { rect, video } => self.picture(*rect, self.res.videos.get(video)),
            DisplayItem::DrawSvg { rect, svg } => self.draw_svg(*rect, *svg),
            DisplayItem::FillImage { rect, radii, tile, pitch, picture: PictureRef::Svg(id) } => {
                self.fill_svg(*rect, *radii, *tile, *pitch, *id);
            }
            DisplayItem::FormControl { rect, kind, font_size, face, accent, ink, .. } => {
                self.control(*rect, kind, *font_size, (*face, *accent, *ink));
            }
        }
    }
}

fn lerp_stops(stops: &[(f32, Px)], t: f32) -> Px {
    let Some(first) = stops.first() else { return [0.0; 4] };
    if t.is_nan() || (!first.0.is_nan() && t <= first.0) {
        return first.1;
    }
    for w in stops.windows(2) {
        let ((a, ca), (b, cb)) = (w[0], w[1]);
        if b.is_nan() || t <= b {
            if ca == cb {
                return ca;
            }
            let k = if a.is_nan() || b.is_nan() || !(b > a) {
                1.0
            } else {
                let span = b - a;
                if span.is_finite() {
                    ((t - a) / span).clamp(0.0, 1.0)
                } else if a.is_infinite() && b.is_infinite() {
                    0.5
                } else if a.is_infinite() {
                    1.0
                } else {
                    0.0
                }
            };
            return std::array::from_fn(|i| ca[i] + (cb[i] - ca[i]) * k);
        }
    }
    stops.last().expect("non-empty").1
}

/// Separable box blur of a `w x h` mask, `passes` times, edges reading zero.
fn box_blur(mask: &mut [f32], w: usize, h: usize, r: usize, passes: usize) {
    if r == 0 {
        return;
    }
    let mut line = Vec::new();
    let div = (2 * r + 1) as f32;
    for _ in 0..passes {
        for (len, count, step, stride) in [(w, h, 1, w), (h, w, w, 1)] {
            for j in 0..count {
                let base = j * stride;
                line.clear();
                line.extend((0..len).map(|i| mask[base + i * step]));
                let mut sum: f32 = line.iter().take(r + 1).sum();
                for i in 0..len {
                    mask[base + i * step] = sum / div;
                    if i + r + 1 < len {
                        sum += line[i + r + 1];
                    }
                    if i >= r {
                        sum -= line[i - r];
                    }
                }
            }
        }
    }
}

fn inset_rect(r: Rect, e: EdgeSizes) -> Rect {
    Rect::new(r.x + e.left, r.y + e.top, (r.width - e.horizontal()).max(0.0), (r.height - e.vertical()).max(0.0))
}

impl Raster<'_> {
    #[allow(clippy::too_many_arguments)]
    fn shadow(&mut self, rect: Rect, offset: Point, blur: f32, spread: f32, color: Color, radii: BorderRadii, inset: bool) {
        let Some(sp) = self.space() else { return };
        if color.a == 0 || (inset && (rect.width <= 0.0 || rect.height <= 0.0)) {
            return;
        }
        let r = (blur.max(0.0) * 0.5).round().min(MAX_SHADOW_BLUR_RADIUS as f32) as usize;
        // CSS Backgrounds 3 §7.1.1 / CSSWG #7103: cubic spread corner adjustment when
        // expanding small radii, while preserving full circular/pill arcs (`2*r >= min(w, h)`).
        let min_side = rect.width.min(rect.height);
        let grow = |v: f32, d: f32| {
            if v <= 0.0 {
                0.0
            } else if d > 0.0 && v < d && !(min_side > 0.0 && v * 2.0 >= min_side - 1e-3) {
                v + d * (1.0 + (v / d - 1.0).powi(3))
            } else {
                (v + d).max(0.0)
            }
        };
        let d = if inset { -spread } else { spread };
        let shape = Rect::new(rect.x + offset.x - d, rect.y + offset.y - d, rect.width + 2.0 * d, rect.height + 2.0 * d);
        if !inset && (shape.width <= 0.0 || shape.height <= 0.0) {
            return;
        }
        let shape_radii = BorderRadii { tl: grow(radii.tl, d), tr: grow(radii.tr, d), br: grow(radii.br, d), bl: grow(radii.bl, d) };
        let area = if inset { rect } else { shape };
        let bounds = intersect(
            pixel_bounds(sp.device_rect(area), 1.0 + 3.0 * r as f32),
            intersect(self.clip.bounds, self.layers.last().expect("base layer").domain),
        );
        let (w, h) = ((bounds[2] - bounds[0]).max(0) as usize, (bounds[3] - bounds[1]).max(0) as usize);
        if w == 0 || h == 0 {
            return;
        }
        // Blur needs the mask beyond the visible bounds, as far as it reaches.
        let pad = 3 * r as i32;
        let (mw, mh) = (w + 2 * pad as usize, h + 2 * pad as usize);
        let mut mask = vec![0.0f32; mw * mh];
        for y in 0..mh {
            for x in 0..mw {
                let (cx, cy) = ((bounds[0] - pad + x as i32) as f32 + 0.5, (bounds[1] - pad + y as i32) as f32 + 0.5);
                let cov = sp.coverage(shape, shape_radii, cx, cy);
                mask[y * mw + x] = if inset { 1.0 - cov } else { cov };
            }
        }
        box_blur(&mut mask, mw, mh, r, 3);
        let c = premul(color);
        let origin = (bounds[0] - pad, bounds[1] - pad);
        self.blit(bounds, &|x, y| {
            let (ix, iy) = ((x - 0.5) as i32 - origin.0, (y - 0.5) as i32 - origin.1);
            let m = mask[iy as usize * mw + ix as usize];
            let body = sp.coverage(rect, radii, x, y);
            scale(c, m * if inset { body } else { 1.0 - body })
        });
    }

    fn border(&mut self, rect: Rect, w: EdgeSizes, colors: &[Color; 4], styles: &[BorderStyle; 4], radii: BorderRadii) {
        let Some(sp) = self.space() else { return };
        let inner = inset_rect(rect, w);
        let outer_radii = fit_radii(rect, radii);
        let inner_radii = BorderRadii {
            tl: (outer_radii.tl - w.left.max(w.top)).max(0.0),
            tr: (outer_radii.tr - w.right.max(w.top)).max(0.0),
            br: (outer_radii.br - w.right.max(w.bottom)).max(0.0),
            bl: (outer_radii.bl - w.left.max(w.bottom)).max(0.0),
        };
        let widths = [w.top, w.right, w.bottom, w.left];
        let paint = styles.map(|s| !matches!(s, BorderStyle::None | BorderStyle::Hidden));
        let colors = colors.map(premul);
        let side_color = |s: usize, d_norm: f32, p: Point| -> Px {
            if !paint[s] {
                return [0.0; 4];
            }
            let bw = widths[s];
            let along = if s % 2 == 0 { p.x - rect.x } else { p.y - rect.y };
            let on = match styles[s] {
                BorderStyle::Double if bw >= 3.0 => !(1.0 / 3.0..2.0 / 3.0).contains(&d_norm),
                BorderStyle::Dashed => along.rem_euclid(6.0 * bw) < 3.0 * bw,
                BorderStyle::Dotted => along.rem_euclid(2.0 * bw) < bw,
                _ => true,
            };
            if on { colors[s] } else { [0.0; 4] }
        };
        self.blit(pixel_bounds(sp.device_rect(rect), 1.0), &|x, y| {
            let cov = sp.coverage(rect, outer_radii, x, y) * (1.0 - sp.coverage(inner, inner_radii, x, y));
            if cov <= 0.0 {
                return [0.0; 4];
            }
            let p = sp.local(x, y);
            // Depth into each side over its width: the least two compete at corner miters.
            let depth = [p.y - rect.y, rect.right() - p.x, rect.bottom() - p.y, p.x - rect.x];
            let (mut s1, mut b1) = (0usize, f32::MAX);
            let (mut s2, mut b2) = (0usize, f32::MAX);
            for s in 0..4 {
                if widths[s] > 0.0 {
                    let v = depth[s] / widths[s];
                    if v < b1 {
                        (s2, b2) = (s1, b1);
                        (s1, b1) = (s, v);
                    } else if v < b2 {
                        (s2, b2) = (s, v);
                    }
                }
            }
            if b1 == f32::MAX {
                return [0.0; 4];
            }
            let c1 = side_color(s1, b1, p);
            if b1 < 1.0
                && b2 < 1.0
                && s1 % 2 != s2 % 2
                && (paint[s1] != paint[s2] || colors[s1] != colors[s2] || styles[s1] != styles[s2])
            {
                let (w1, w2) = (widths[s1], widths[s2]);
                let dist = (depth[s2] * w1 - depth[s1] * w2) / w1.hypot(w2) * sp.scale;
                if dist < 0.5 {
                    let t = (0.5 + dist).clamp(0.0, 1.0);
                    let c2 = side_color(s2, b2, p);
                    let blended: Px = std::array::from_fn(|k| c1[k] * t + c2[k] * (1.0 - t));
                    return scale(blended, cov);
                }
            }
            scale(c1, cov)
        });
    }

    fn picture(&mut self, rect: Rect, fb: Option<&RgbaFramebuffer>) {
        let Some(fb) = fb else { return };
        let Some(sp) = self.space() else { return };
        if fb.width == 0 || fb.height == 0 || rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let rect = sp.snapped_local(rect);
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        self.blit(pixel_bounds(sp.device_rect(rect), 1.0), &|x, y| {
            let cov = sp.coverage(rect, BorderRadii::ZERO, x, y);
            if cov <= 0.0 {
                return [0.0; 4];
            }
            let p = sp.local(x, y);
            let u = Point::new(p.x - rect.x, p.y - rect.y);
            scale(fb.sample_tile(u, rect), cov)
        });
    }

    /// A form control. Without its `face` it is only its text, in `ink`: the box is its CSS box.
    fn control(&mut self, rect: Rect, kind: &FormControlKind, font_size: f32, (face, accent, ink): (bool, Option<Color>, Color)) {
        let gray = Color::rgb(118, 118, 118);
        if face {
            self.fill(rect, BorderRadii::ZERO, Color::WHITE);
            self.border(rect, EdgeSizes::all(1.0), &[gray; 4], &[BorderStyle::Solid; 4], BorderRadii::ZERO);
        }
        let inner = inset_rect(rect, EdgeSizes::all(3.0));
        let font = FontSpec { size_px: font_size, ..FontSpec::default() };
        let label = match kind {
            FormControlKind::Button { label, .. } => Some(label.as_str()),
            FormControlKind::TextInput { value, password: false, .. } => Some(value.as_str()),
            FormControlKind::Select { selected_label } => Some(selected_label.as_str()),
            FormControlKind::Checkbox { checked: true } | FormControlKind::Radio { checked: true } if face => {
                self.fill(inner, BorderRadii::ZERO, accent.unwrap_or(Color::rgb(0, 117, 255)));
                None
            }
            _ => None,
        };
        if let Some(label) = label {
            self.text(Point::new(inner.x, inner.y), inner.width, label, &font, if face { Color::BLACK } else { ink }, TextDecoration::default());
        }
    }
}

/// When a rounded box background (`FillRect`/`FillImage`/`FillGradient`) is immediately covered
/// by an opaque solid border on all four sides of the same box, returns a small inset behind the
/// outer border edge so background pixels never bleed or double-composite at antialiased corners.
fn opaque_border_inset(items: &[DisplayItem], idx: usize, rect: Rect, radii: BorderRadii) -> f32 {
    if !has_radii(radii) {
        return 0.0;
    }
    for next in items.get(idx + 1..).unwrap_or(&[]) {
        match next {
            DisplayItem::Border { rect: br, widths, colors, styles, radii: brad } => {
                if *br == rect && *brad == radii {
                    let ws = [widths.top, widths.right, widths.bottom, widths.left];
                    if (0..4).all(|k| ws[k] >= 2.0 && styles[k] == BorderStyle::Solid && colors[k].a == 255) {
                        return (ws.into_iter().fold(f32::INFINITY, f32::min) * 0.5).min(1.0);
                    }
                }
                break;
            }
            DisplayItem::FillRect { .. }
            | DisplayItem::FillImage { .. }
            | DisplayItem::FillGradient { .. }
            | DisplayItem::BoxShadow { inset: true, .. } => continue,
            _ => break,
        }
    }
    0.0
}

fn inset_rounded(rect: Rect, radii: BorderRadii, inset: f32) -> (Rect, BorderRadii) {
    let r = Rect::new(rect.x + inset, rect.y + inset, (rect.width - 2.0 * inset).max(0.0), (rect.height - 2.0 * inset).max(0.0));
    let rad = BorderRadii {
        tl: (radii.tl - inset).max(0.0), tr: (radii.tr - inset).max(0.0),
        br: (radii.br - inset).max(0.0), bl: (radii.bl - inset).max(0.0),
    };
    (r, rad)
}

/// Rasterizes `list` at its viewport size (each side clamped to
/// `1..=MAX_RASTER_DIM`) over its canvas background, composited on white.
pub fn rasterize_display_list(list: &DisplayList, resources: &SoftwareResources) -> RgbaFramebuffer {
    let dim = |v: f32| if v.is_finite() { (v.round() as i64).clamp(1, MAX_RASTER_DIM as i64) as i32 } else { 1 };
    let (w, h) = (dim(list.viewport.width), dim(list.viewport.height));
    debug_assert!(w as usize * h as usize <= MAX_RASTER_PIXELS);
    let bg = premul(list.background);
    let base = [bg[0] + 1.0 - bg[3], bg[1] + 1.0 - bg[3], bg[2] + 1.0 - bg[3], 1.0];
    let bounds = [0, 0, w, h];
    let mut r = Raster {
        layers: vec![Layer::new(bounds, base, 1.0)],
        backdrop_hosts: Vec::new(), inline_svg: None,
        transform: IDENTITY,
        clip: Clip { bounds, shapes: Vec::new() },
        frames: Vec::new(),
        hidden: 0,
        res: resources,
    };
    for (idx, item) in list.items.iter().enumerate() {
        match item {
            DisplayItem::FillRect { rect, color, radii } => {
                let ins = opaque_border_inset(&list.items, idx, *rect, *radii);
                let (rect, radii) = if ins > 0.0 { inset_rounded(*rect, *radii, ins) } else { (*rect, *radii) };
                r.fill(rect, radii, *color);
            }
            DisplayItem::FillGradient { rect, radii, tile, pitch, fill } => {
                let ins = opaque_border_inset(&list.items, idx, *rect, *radii);
                let (rect, radii) = if ins > 0.0 { inset_rounded(*rect, *radii, ins) } else { (*rect, *radii) };
                r.fill_gradient(rect, radii, *tile, *pitch, fill);
            }
            DisplayItem::FillImage { rect, radii, tile, pitch, picture: PictureRef::Image(id) } => {
                if let Some(fb) = r.res.images.get(id).filter(|fb| fb.width > 0 && fb.height > 0 && !fb.rgba.is_empty()) {
                    let ins = opaque_border_inset(&list.items, idx, *rect, *radii);
                    let (rect, radii) = if ins > 0.0 { inset_rounded(*rect, *radii, ins) } else { (*rect, *radii) };
                    r.fill_tiled(rect, radii, *tile, *pitch, |u, size| fb.sample_tile(u, Rect::new(0.0, 0.0, size.width, size.height)));
                }
            }
            DisplayItem::FillImage { rect, radii, tile, pitch, picture: PictureRef::Svg(id) } => {
                let ins = opaque_border_inset(&list.items, idx, *rect, *radii);
                let (rect, radii) = if ins > 0.0 { inset_rounded(*rect, *radii, ins) } else { (*rect, *radii) };
                r.fill_svg(rect, radii, *tile, *pitch, *id);
            }
            _ => r.item(item),
        }
    }
    while let Some(kind) = r.frames.last().map(Frame::kind) {
        r.pop(kind);
    }
    let mut fb = RgbaFramebuffer { width: w as u32, height: h as u32, rgba: Vec::with_capacity(w as usize * h as usize * 4) };
    for p in &r.layers[0].px {
        let a = p[3].clamp(0.0, 1.0);
        let to8 = |v: f32| if a > 0.0 { ((v / a).clamp(0.0, 1.0) * 255.0).round() as u8 } else { 0 };
        fb.rgba.extend_from_slice(&[to8(p[0]), to8(p[1]), to8(p[2]), (a * 255.0).round() as u8]);
    }
    fb
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_types::{Size, TextMeasurer};

    fn list(items: Vec<DisplayItem>) -> DisplayList {
        DisplayList { viewport: Size::new(40.0, 20.0), content_size: Size::ZERO, background: Color::WHITE, items }
    }

    #[test]
    fn opacity_group_composites_once_and_unbalanced_pops_are_ignored() {
        let red = Color::rgb(255, 0, 0);
        let fill = |x| DisplayItem::FillRect { rect: Rect::new(x, 0.0, 20.0, 10.0), color: red, radii: BorderRadii::ZERO };
        let fb = rasterize_display_list(
            &list(vec![DisplayItem::PopClip, DisplayItem::PushOpacity(0.5), fill(0.0), fill(10.0), DisplayItem::PopOpacity]),
            &SoftwareResources::default(),
        );
        assert_eq!(fb.pixel(15, 5), Color::rgb(255, 128, 128), "overlap blends the group once");
        assert_eq!(fb.pixel(35, 15), Color::WHITE);
        assert_eq!(encode_ppm(&fb)[..10], *b"P6\n40 20\n2");
    }

    #[test]
    fn box_edges_snap_to_whole_pixels_while_rectangles_stay_rectangles() {
        let green = Color::rgb(0, 128, 0);
        let fill = |x, y, w, h, r| DisplayItem::FillRect { rect: Rect::new(x, y, w, h), color: green, radii: BorderRadii::all(r) };
        let draw = |items| rasterize_display_list(&list(items), &SoftwareResources::default());
        let one = draw(vec![fill(2.0, 3.2, 10.0, 10.0, 0.0)]);
        assert_eq!([one.pixel(5, 2), one.pixel(5, 3), one.pixel(5, 12), one.pixel(5, 13)], [Color::WHITE, green, green, Color::WHITE],
            "a box at 3.2 fills the rows 3 to 12");
        let parts = draw(vec![fill(2.0, 3.2, 10.0, 5.3, 0.0), fill(2.0, 8.5, 10.0, 4.7, 0.0), fill(2.0, 3.2, 10.0, 10.0, 0.0)]);
        assert!(parts.rgba == one.rgba, "halves that share an edge, and a second layer, draw the same box");
        // A half turn about the centre of the box: its sine is about 1e-7, not zero.
        let (sin, cos) = std::f32::consts::PI.sin_cos();
        let turned = draw(vec![DisplayItem::PushTransform([cos, sin, -sin, cos, 14.0, 16.4]), fill(2.0, 3.2, 10.0, 10.0, 0.0), DisplayItem::PopTransform]);
        assert!(turned.rgba == one.rgba, "a half turn keeps the edges on whole pixels");
        let clipped = draw(vec![DisplayItem::PushClip { rect: Rect::new(2.0, 3.2, 10.0, 10.0), radii: BorderRadii::ZERO },
            fill(0.0, 0.0, 40.0, 20.0, 0.0), DisplayItem::PopClip]);
        assert!(clipped.rgba == one.rgba, "a clip cuts where the box it clips is drawn");
        let round = draw(vec![fill(2.0, 3.2, 10.0, 10.0, 3.0)]);
        assert_eq!([round.pixel(7, 2), round.pixel(7, 3), round.pixel(2, 7)], [Color::WHITE, green, green], "straight edges of a rounded box snap");
        assert!(![Color::WHITE, green].contains(&round.pixel(3, 3)), "its corners are antialiased");
        let skewed = draw(vec![DisplayItem::PushTransform([1.0, 0.0, 0.3, 1.0, 0.0, 0.0]), fill(2.0, 3.0, 10.0, 10.0, 0.0), DisplayItem::PopTransform]);
        assert!((3..13).any(|y| (0..20).any(|x| ![Color::WHITE, green].contains(&skewed.pixel(x, y)))), "a skewed edge is antialiased");
    }

    #[test]
    fn wide_glyphs_measure_and_draw_one_em() {
        let font = FontSpec { size_px: 10.0, ..FontSpec::default() };
        assert_eq!(AhemTextMeasurer.measure_width(&font, "a\u{4E2D}\u{FF08}\u{3001}b"), 42.0, "a letter is 0.6em, an ideograph or fullwidth form 1em");
        let run = |text: &str| DisplayItem::TextRun { pos: Point::new(0.0, 0.0), max_width: f32::INFINITY, text: text.into(), font: font.clone(),
            color: Color::BLACK, decoration: TextDecoration::default() };
        let fb = rasterize_display_list(&list(vec![run("\u{4E2D}\u{4E2D}a")]), &SoftwareResources::default());
        let inked = |x0: u32, x1: u32| (x0..x1).any(|x| (0..10).any(|y| fb.pixel(x, y) != Color::WHITE));
        assert!(inked(0, 10) && inked(10, 20) && inked(20, 26) && !inked(26, 40), "each glyph is drawn in the advance it measures");
    }

    #[test]
    fn fuzzy_ranges_parse_positional_keyed_and_per_reference() {
        let r = parse_fuzzy_meta("ref.html:0-1;0-5").unwrap();
        assert_eq!(r.ref_href.as_deref(), Some("ref.html"));
        assert_eq!(r.spec.total_pixels, FuzzyRange { min: 0, max: 5 });
        let k = parse_fuzzy_meta("totalPixels=10-100; maxDifference=0-3").unwrap().spec;
        assert_eq!(k.max_difference, FuzzyRange { min: 0, max: 3 });
        assert!(parse_fuzzy_meta("0-2").is_none());
        assert!(FuzzySpec::EXACT.matches(&PixelDiff::default()));
    }

    #[test]
    fn box_shadow_spread_cubic_circular_and_empty_box() {
        let green = Color::rgb(0, 128, 0);
        // Empty 0x0 box with positive spread still casts a solid shadow.
        let empty = rasterize_display_list(
            &list(vec![DisplayItem::BoxShadow {
                rect: Rect::new(10.0, 10.0, 0.0, 0.0),
                offset: Point::ZERO,
                blur: 0.0,
                spread: 4.0,
                color: green,
                radii: BorderRadii::ZERO,
                inset: false,
            }]),
            &SoftwareResources::default(),
        );
        assert_eq!(empty.pixel(10, 10), green);
        assert_eq!(empty.pixel(5, 10), Color::WHITE);
        // Full circular arc (2*r == min_side) expands linearly by spread without flattening.
        let circle = rasterize_display_list(
            &list(vec![DisplayItem::BoxShadow {
                rect: Rect::new(12.0, 6.0, 8.0, 8.0),
                offset: Point::ZERO,
                blur: 0.0,
                spread: 4.0,
                color: green,
                radii: BorderRadii::all(4.0),
                inset: false,
            }]),
            &SoftwareResources::default(),
        );
        assert_eq!(circle.pixel(9, 3), Color::WHITE, "expanded circle keeps radius 8 outside corner (8,2)");
    }

    #[test]
    fn border_miter_stays_inside_corner_and_full_turn_cleans_trig_noise() {
        let red = Color::rgb(255, 0, 0);
        let lime = Color::rgb(0, 255, 0);
        let fb = rasterize_display_list(
            &list(vec![DisplayItem::Border {
                rect: Rect::new(0.0, 0.0, 20.0, 20.0),
                widths: EdgeSizes::all(6.0),
                colors: [red, red, red, lime],
                styles: [BorderStyle::Solid; 4],
                radii: BorderRadii::ZERO,
            }]),
            &SoftwareResources::default(),
        );
        assert_eq!(fb.pixel(5, 6), lime, "straight left border past inner corner does not bleed top color");
        // 360-degree turn with tiny trig noise snaps identically to identity on half-pixel rects.
        let half = DisplayItem::FillRect { rect: Rect::new(2.5, 2.5, 6.0, 6.0), color: lime, radii: BorderRadii::ZERO };
        let plain = rasterize_display_list(&list(vec![half.clone()]), &SoftwareResources::default());
        let (s, c) = std::f32::consts::TAU.sin_cos();
        let turned = rasterize_display_list(
            &list(vec![DisplayItem::PushTransform([c, s, -s, c, -2e-5, 2e-5]), half, DisplayItem::PopTransform]),
            &SoftwareResources::default(),
        );
        assert_eq!(plain.rgba, turned.rgba);
    }
}
