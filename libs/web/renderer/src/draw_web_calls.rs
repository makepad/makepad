//! Draw-call helpers for CSS boxes, gradients, shadows and textures.

use crate::affine::Affine;
use crate::draw_web_box::{DrawWebBox, DrawWebSvg, DrawWebTexture, LightBox, RoundedClip};
use crate::wt;
use makepad_widgets::*;

const MODE_FILL: f32 = 0.0;
const MODE_GRADIENT: f32 = 1.0;
const MODE_BORDER: f32 = 2.0;
const MODE_SHADOW: f32 = 3.0;
const MODE_SHADOW_INSET: f32 = 4.0;
const MODE_WAVY: f32 = 5.0;

/// The smallest Gaussian sigma the shadow integral is evaluated at, which is under a device pixel.
/// A shadow without blur is not integrated: it has the edges of its shape.
const MIN_SHADOW_SIGMA: f32 = 0.25;

struct GradientGeometry {
    tile: Vec4f,
    geometry: Vec4f,
    params: Vec4f,
}

impl GradientGeometry {
    fn new(rect: wt::Rect, tile: wt::Rect, pitch: wt::Size, kind: wt::GradientKind) -> Self {
        let (mode, geometry) = match kind {
            wt::GradientKind::Linear { angle_deg } => {
                let (dx, cos) = angle_deg.to_radians().sin_cos();
                let length = (tile.width * dx).abs() + (tile.height * cos).abs();
                (0.0, vec4(dx, -cos, length, 0.0))
            }
            wt::GradientKind::Radial { center, radii } =>
                (1.0, vec4(center.x, center.y, radii.width, radii.height)),
            wt::GradientKind::Conic { center, from_deg } =>
                (2.0, vec4(center.x, center.y, from_deg / 360.0, 0.0)),
        };
        Self { tile: vec4(tile.x - rect.x, tile.y - rect.y, tile.width, tile.height),
            geometry, params: vec4(MODE_GRADIENT, mode, pitch.width, pitch.height) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_widgets::makepad_draw::cx_draw::CxDraw;
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};

    #[test]
    fn gradient_instances_keep_tile_relative_geometry() {
        let rect = wt::Rect::new(30.0, 10.0, 100.0, 50.0);
        let tile = wt::Rect::new(25.0, 15.0, 20.0, 12.0);
        let pitch = wt::Size::new(24.0, 0.0);
        let pack = |kind| GradientGeometry::new(rect, tile, pitch, kind);
        let linear = pack(wt::GradientKind::Linear { angle_deg: 0.0 });
        assert_eq!(linear.tile, vec4(-5.0, 5.0, 20.0, 12.0));
        assert_eq!(linear.params, vec4(MODE_GRADIENT, 0.0, 24.0, 0.0));
        assert_eq!(linear.geometry, vec4(0.0, -1.0, 12.0, 0.0));
        let center = wt::Point::new(2.0, 4.0);
        let radial = pack(wt::GradientKind::Radial { center, radii: wt::Size::new(5.0, 3.0) });
        assert_eq!(radial.params.y, 1.0);
        assert_eq!(radial.geometry, vec4(2.0, 4.0, 5.0, 3.0));
        let conic = pack(wt::GradientKind::Conic { center, from_deg: -90.0 });
        assert_eq!(conic.params.y, 2.0);
        assert_eq!(conic.geometry, vec4(2.0, 4.0, -0.25, 0.0));
    }

    #[test]
    fn decoration_uses_the_run_baseline_and_author_thickness() {
        use wt::DecorationStyle::*;
        check_decoration_instances(&[Solid, Dotted, Dashed, Double]);
    }

    #[test]
    fn wavy_instance_is_the_software_sine() {
        check_decoration_instances(&[wt::DecorationStyle::Wavy]);
    }

    fn check_decoration_instances(styles: &'static [wt::DecorationStyle]) {
        use wt::DecorationStyle::*;
        on_test_cx(move || {
            let mut cx = checkout_test_cx(|vm| { makepad_widgets::script_mod(vm); crate::script_mod(vm); });
            let mut painter = cx.with_vm(crate::DisplayListPainter::script_new_with_default);
            let mut store = crate::WebResourceStore::new();
            let font = wt::FontSpec::default();
            let layout = painter.fonts.layout_with(&mut cx, &font, "A", &store);
            let ascent = layout.rows[0].ascender_in_lpxs;
            let width = layout.rows[0].width_without_hanging_in_lpxs();
            let pass = DrawPass::new(&mut cx);
            let size = dvec2(80.0, 80.0);
            pass.set_size(&mut cx, size);
            let event = DrawEvent::default();
            let mut list = DrawList2d::new(&mut cx);
            let mut draw = CxDraw::new(&mut cx, &event);
            let mut drawing = Cx2d::new(&mut draw);
            drawing.begin_pass(&pass, None);
            list.begin_always(&mut drawing);
            drawing.begin_root_turtle(size, Layout::flow_down());
            let pos = wt::Point::new(4.25, 8.0);
            for &style in styles {
                let overline = style == Double;
                let offset = if style == Wavy { 35.5 } else { -3.0 };
                let decoration = wt::TextDecoration { overline, underline: !overline, underline_offset: Some(offset),
                    thickness: Some(2.0), color: wt::Color::WHITE, style, ..Default::default() };
                let mut page = wt::DisplayList::default();
                page.push_text_run(pos, 40.0, "A", &font, wt::Color::TRANSPARENT, decoration);
                painter.paint(&mut drawing, dvec2(0.0, 0.0), &page, &mut store);
                let stroke = &painter.draw_box;
                let top = if overline { pos.y - 4.0 } else { pos.y + ascent + offset };
                // A plain line starts on a device pixel; a pattern keeps its place under the glyphs.
                let top = if matches!(style, Solid | Double) { (top + 0.5).floor() } else { top };
                let band_top = if style == Wavy { top - 2.0 } else { top };
                assert_eq!(stroke.rect_pos.y + stroke.box_rect.y, band_top, "{style:?} stroke position");
                match style {
                    Dotted | Dashed => {
                        assert_eq!(stroke.params.x, MODE_BORDER);
                        assert_eq!(stroke.vec_a.x, 2.0);
                        assert_eq!(stroke.vec_b.x, if style == Dotted { 3.0 } else { 2.0 });
                    }
                    Wavy => {
                        assert_eq!(stroke.params, vec4(MODE_WAVY, 2.0, 12.0, 0.0), "thickness and wavelength");
                        assert_eq!(stroke.rect_pos.x + stroke.box_rect.x, pos.x, "phase begins at the run left");
                        assert_eq!(stroke.box_rect.z, width, "samples are cut to the run width");
                        assert_eq!(band_top + stroke.box_rect.w, top + 4.0, "bottom of the sine band");
                        assert!(stroke.rect_pos.x < pos.x && stroke.rect_pos.x + stroke.rect_size.x > pos.x + width,
                            "edge pixels can contribute subsamples on both ends");
                        let bounds = crate::paint_plan::item_bounds_in(&page, &page.items[0]).unwrap();
                        assert!(bounds.x <= pos.x && bounds.right() >= pos.x + width &&
                            bounds.y <= band_top && bounds.bottom() >= band_top + stroke.box_rect.w,
                            "culling bounds {bounds:?} must include the offset wave");
                    }
                    _ => assert_eq!((stroke.params.x, stroke.rect_size.y), (MODE_FILL, 2.0)),
                }
            }
            drawing.end_pass_sized_turtle();
            list.end(&mut drawing);
            drawing.end_pass(&pass);
        });
    }
}

/// `color` premultiplied, with `opacity` folded in.
pub fn premultiplied(color: wt::Color, opacity: f32) -> Vec4f {
    let a = color.a as f32 / 255.0 * opacity.clamp(0.0, 1.0);
    vec4(color.r as f32 / 255.0 * a, color.g as f32 / 255.0 * a, color.b as f32 / 255.0 * a, a)
}

/// CSS caps corner radii so that two on one side never overlap: all four scale down together.
pub fn fit_radii(radii: wt::BorderRadii, width: f32, height: f32) -> wt::BorderRadii {
    radii.fit(width, height)
}

fn radii_vec(r: wt::BorderRadii) -> Vec4f {
    vec4(r.tl, r.tr, r.br, r.bl)
}

fn grow_radii(r: wt::BorderRadii, rect: wt::Rect, by: f32) -> wt::BorderRadii {
    // CSS Backgrounds 3 §7.1.1 / CSSWG #7103: a square corner stays square, and expanding a
    // radius smaller than the spread distance uses the cubic shape-preserving adjustment,
    // while preserving full circular/pill arcs (`2*r >= min(w, h)`).
    let min_side = rect.width.min(rect.height);
    let grow = |v: f32| {
        if v <= 0.0 {
            0.0
        } else if by > 0.0 && v < by && !(min_side > 0.0 && v * 2.0 >= min_side - 1e-3) {
            v + by * (1.0 + (v / by - 1.0).powi(3))
        } else {
            (v + by).max(0.0)
        }
    };
    wt::BorderRadii { tl: grow(r.tl), tr: grow(r.tr), br: grow(r.br), bl: grow(r.bl) }
}

fn border_style_code(style: wt::BorderStyle) -> f32 {
    match style {
        wt::BorderStyle::None | wt::BorderStyle::Hidden => 0.0,
        wt::BorderStyle::Solid => 1.0,
        wt::BorderStyle::Dashed => 2.0,
        wt::BorderStyle::Dotted => 3.0,
        wt::BorderStyle::Double => 4.0,
    }
}

/// Expand one device pixel along both local axes for the oblique edges' AA fringes.
fn padded_quad(cx: &Cx2d, xf: Affine, r: wt::Rect, pad_upright: bool) -> (wt::Rect, f32) {
    let pad = if !pad_upright && xf.is_axis_aligned() { 0.0 } else {
        let (sx, sy) = xf.scale_axes();
        sx.max(sy) / ((xf.a * xf.d - xf.b * xf.c).abs() * cx.current_dpi_factor() as f32)
    };
    (wt::Rect::new(r.x - pad, r.y - pad, r.width + pad * 2.0, r.height + pad * 2.0), pad)
}

pub(crate) fn clip_vectors(clip: Option<RoundedClip>) -> (Vec4f, Vec4f) {
    if let Some(RoundedClip { rect, radii }) = clip {
        (vec4(rect.x, rect.y, rect.width, rect.height), radii_vec(fit_radii(radii, rect.width, rect.height)))
    } else {
        (Vec4f::default(), Vec4f::default())
    }
}

pub(crate) fn relative_clip(clip: Option<RoundedClip>, origin: Vec2f) -> (Vec4f, Vec4f) {
    let (mut rect, radii) = clip_vectors(clip);
    rect.x -= origin.x;
    rect.y -= origin.y;
    (rect, radii)
}

/// Put the origin through the CSS axes before Makepad aligns the quad. The shader
/// transforms only the local edges, keeping the parent shift in viewport pixels.
pub(crate) fn place_quad(xf: Affine, quad: wt::Rect, clip: Option<RoundedClip>) -> (Rect, Vec4f, Vec4f) {
    let origin = vec2(xf.a * quad.x + xf.c * quad.y, xf.b * quad.x + xf.d * quad.y);
    let (rect, radii) = relative_clip(clip, origin);
    (Rect { pos: dvec2(origin.x as f64, origin.y as f64), size: dvec2(quad.width as f64, quad.height as f64) }, rect, radii)
}

impl DrawWebSvg {
    /// The SVG sample plane starts at the tile origin and uses scaled layout pixels. The tile is
    /// the document's viewport: geometry outside it is clipped, also when no background clips it.
    pub(crate) fn set_background_clip(&mut self, cx: &Cx, tile: wt::Rect, scale: f32, clip: Option<RoundedClip>) {
        self.draw_vars.set_uniform(cx, id!(view_size), &[tile.width * scale, tile.height * scale]);
        let (mut rect, radii) = clip_vectors(clip);
        rect.x -= tile.x;
        rect.y -= tile.y;
        let rect = rect * scale;
        let radii = radii * scale;
        self.draw_vars.set_uniform(cx, id!(bg_rect), &[rect.x, rect.y, rect.z, rect.w]);
        self.draw_vars.set_uniform(cx, id!(bg_radii), &[radii.x, radii.y, radii.z, radii.w]);
    }
}

impl DrawWebTexture {
    pub fn draw_texture(&mut self, cx: &mut Cx2d, xf: Affine, rect: wt::Rect, opacity: f32, clip: Option<RoundedClip>) {
        self.tile = Vec4f::default();
        self.submit(cx, xf, rect, opacity, clip);
    }

    pub(crate) fn draw_tiled(&mut self, cx: &mut Cx2d, xf: Affine, rect: wt::Rect, radii: wt::BorderRadii,
        tile: wt::Rect, pitch: wt::Size, src: wt::Size, opacity: f32, clip: Option<RoundedClip>) {
        if tile.width <= 0.0 || tile.height <= 0.0 { return; }
        self.tile = vec4(tile.x - rect.x, tile.y - rect.y, tile.width, tile.height);
        self.pitch = vec2(pitch.width, pitch.height);
        self.src_size = vec2(src.width, src.height);
        self.radii = radii_vec(fit_radii(radii, rect.width, rect.height));
        self.submit(cx, xf, rect, opacity, clip);
    }

    fn submit(&mut self, cx: &mut Cx2d, xf: Affine, rect: wt::Rect, opacity: f32, clip: Option<RoundedClip>) {
        let (quad, pad) = padded_quad(cx, xf, rect, self.tile.z > 0.0);
        self.xf_abcd = vec4(xf.a, xf.b, xf.c, xf.d);
        self.xf_txty_op = vec4(xf.tx, xf.ty, opacity, pad);
        self.box_rect = vec4(pad, pad, rect.width, rect.height);
        let placed;
        (placed, self.clip_rect, self.clip_radii) = place_quad(xf, quad, clip);
        self.draw_abs(cx, placed);
    }
}

/// `rect` in the pass's layout pixels when the upright `xf` puts its edges on device pixels.
pub(crate) fn on_pixels(xf: Affine, dpi: f32, rect: wt::Rect) -> Option<wt::Rect> {
    if xf.b != 0.0 || xf.c != 0.0 || !(xf.a > 0.0 && xf.d > 0.0) { return None; }
    let edge = |v: f32, scale: f32, offset: f32| {
        let px = (f64::from(v) * f64::from(scale) + f64::from(offset)) * f64::from(dpi);
        let whole = px.round();
        // Written so that a NaN is off the grid.
        ((px - whole).abs() < 1.0 / 256.0).then_some((whole / f64::from(dpi)) as f32)
    };
    let (x, y) = (edge(rect.x, xf.a, xf.tx)?, edge(rect.y, xf.d, xf.ty)?);
    let (right, bottom) = (edge(rect.right(), xf.a, xf.tx)?, edge(rect.bottom(), xf.d, xf.ty)?);
    (right > x && bottom > y).then(|| wt::Rect::new(x, y, right - x, bottom - y))
}

/// Whether no pixel of `rect` is one that `clip` antialiases or cuts.
pub(crate) fn clip_misses(clip: Option<RoundedClip>, dpi: f32, rect: wt::Rect) -> bool {
    let Some(RoundedClip { rect: c, radii }) = clip else { return true };
    let r = fit_radii(radii, c.width, c.height);
    let inset = r.tl.max(r.tr).max(r.br).max(r.bl) + 1.0 / dpi;
    rect.x >= c.x + inset && rect.y >= c.y + inset && rect.right() <= c.right() - inset && rect.bottom() <= c.bottom() - inset
}

impl LightBox {
    /// The fill of `rect`, if a light shader covers the same part of every pixel as `DrawWebBox`.
    fn fill(xf: Affine, dpi: f32, rect: wt::Rect, radii: wt::BorderRadii, color: Vec4f, clip: Option<RoundedClip>) -> Option<Self> {
        let r = fit_radii(radii, rect.width, rect.height);
        let most = r.tl.max(r.tr).max(r.br).max(r.bl);
        let placed = if most <= 0.0 {
            on_pixels(xf, dpi, rect)?
        } else {
            let round = xf.b == 0.0 && xf.c == 0.0 && xf.a > 0.0 && (xf.a - xf.d).abs() <= 1e-4 * xf.a
                && most <= rect.width.min(rect.height) * 0.5 + 1e-3;
            let placed = xf.map_bounds(rect);
            if !round || !crate::draw_order::finite(placed) { return None; }
            placed
        };
        clip_misses(clip, dpi, placed).then(|| Self { rect: placed, radii: radii_vec(r) * (xf.a * dpi), color })
    }

    /// The sides of a solid border without radii, as strips that do not overlap. Two sides of
    /// different colours meet in a mitre, which only `DrawWebBox` draws.
    fn border(xf: Affine, dpi: f32, rect: wt::Rect, w: [f32; 4], colors: [Vec4f; 4], clip: Option<RoundedClip>) -> Option<[Option<Self>; 4]> {
        let [top, right, bottom, left] = w;
        if top + bottom > rect.height || left + right > rect.width { return None; }
        if (0..4).any(|i| w[i] > 0.0 && w[(i + 1) % 4] > 0.0 && colors[i] != colors[(i + 1) % 4]) { return None; }
        let (y, height) = (rect.y + top, rect.height - top - bottom);
        let strips = [
            wt::Rect { height: top, ..rect },
            wt::Rect::new(rect.right() - right, y, right, height),
            wt::Rect { y: rect.bottom() - bottom, height: bottom, ..rect },
            wt::Rect::new(rect.x, y, left, height),
        ];
        let mut boxes = [None; 4];
        for i in 0..4 {
            if w[i] > 0.0 && strips[i].height > 0.0 {
                boxes[i] = Some(Self::fill(xf, dpi, strips[i], wt::BorderRadii::ZERO, colors[i], clip)?);
            }
        }
        Some(boxes)
    }
}

impl DrawWebBox {
    /// Notes `boxes` for the light shaders, when those are asked for and draw all of them.
    fn note_light<const N: usize>(&mut self, boxes: impl FnOnce() -> Option<[Option<LightBox>; N]>) -> bool {
        let Some(probe) = &mut self.probe else { return false };
        let Some(light) = &mut probe.light else { return false };
        let Some(boxes) = boxes() else { return false };
        for b in boxes.into_iter().flatten() {
            probe.ink = Some(probe.ink.map_or(b.rect, |seen| crate::draw_order::union(seen, b.rect)));
            light.push(b);
        }
        true
    }

    /// Draws the quad `quad` with the box `rect` inside it; both in absolute layout pixels.
    fn submit(&mut self, cx: &mut Cx2d, xf: Affine, quad: wt::Rect, rect: wt::Rect, radii: wt::BorderRadii, clip: Option<RoundedClip>) {
        // A wave's subpixel samples can reach the run even when the pixel centre is outside it.
        let (quad, pad) = padded_quad(cx, xf, quad, self.params.x == MODE_WAVY);
        if let Some(probe) = &mut self.probe {
            // The vertex shader places the quad through `xf` as it is.
            let ink = if xf.is_finite() && crate::draw_order::finite(quad) { xf.map_bounds(quad) } else { crate::draw_order::UNKNOWN };
            probe.ink = Some(probe.ink.map_or(ink, |seen| crate::draw_order::union(seen, ink)));
            probe.light = None;
            return;
        }
        self.xf_abcd = vec4(xf.a, xf.b, xf.c, xf.d);
        self.xf_txty_aa = vec4(xf.tx, xf.ty, pad, 0.0);
        if self.params.x == MODE_SHADOW || self.params.x == MODE_SHADOW_INSET {
            self.aux_rect.x += pad;
            self.aux_rect.y += pad;
        }
        self.box_rect = vec4(rect.x - quad.x, rect.y - quad.y, rect.width, rect.height);
        self.radii = radii_vec(fit_radii(radii, rect.width, rect.height));
        let placed;
        (placed, self.clip_rect, self.clip_radii) = place_quad(xf, quad, clip);
        self.draw_super.draw_abs(cx, placed);
    }

    /// A filled rounded rectangle. `color` is premultiplied.
    pub fn draw_fill(&mut self, cx: &mut Cx2d, xf: Affine, rect: wt::Rect, radii: wt::BorderRadii, color: Vec4f, clip: Option<RoundedClip>) {
        if self.note_light(|| Some([Some(LightBox::fill(xf, cx.current_dpi_factor() as f32, rect, radii, color, clip)?)])) { return; }
        self.params = vec4(MODE_FILL, 0.0, 0.0, 0.0);
        self.color0 = color;
        self.submit(cx, xf, rect, rect, radii, clip);
    }

    /// `rect.y` is the top edge of the decoration, and `rect.height` is its stroke thickness.
    pub(crate) fn draw_decoration(&mut self, cx: &mut Cx2d, xf: Affine, rect: wt::Rect, style: wt::DecorationStyle, overline: bool,
        color: Vec4f, clip: Option<RoundedClip>) {
        use wt::DecorationStyle::*;
        let radii = wt::BorderRadii::ZERO;
        match style {
            Solid | Double => {
                self.draw_fill(cx, xf, rect, radii, color, clip);
                if style == Double {
                    let offset = if overline { -2.0 } else { 2.0 };
                    let second = wt::Rect { y: rect.y + offset * rect.height, ..rect };
                    self.draw_fill(cx, xf, second, radii, color, clip);
                }
            }
            Dotted | Dashed => {
                let border = if style == Dotted { wt::BorderStyle::Dotted } else { wt::BorderStyle::Dashed };
                let widths = wt::EdgeSizes { top: rect.height, ..wt::EdgeSizes::default() };
                self.draw_border(cx, xf, rect, radii, widths, [color; 4], [border; 4], clip);
            }
            Wavy => {
                let t = rect.height;
                let band = wt::Rect { y: rect.y - t, height: 3.0 * t, ..rect };
                self.params = vec4(MODE_WAVY, t, 6.0 * t, 0.0);
                self.color0 = color;
                self.submit(cx, xf, band, band, radii, clip);
            }
        }
    }

    /// Four stops fit one instance. Adjacent windows share their end stops and tile geometry.
    pub(crate) fn draw_gradient(
        &mut self,
        cx: &mut Cx2d,
        xf: Affine,
        rect: wt::Rect,
        radii: wt::BorderRadii,
        tile: wt::Rect,
        pitch: wt::Size,
        fill: &wt::GradientFill,
        stops: &[(f32, Vec4f)],
        clip: Option<RoundedClip>,
    ) {
        if stops.is_empty() || tile.width <= 0.0 || tile.height <= 0.0 { return; }
        let packed = GradientGeometry::new(rect, tile, pitch, fill.kind);
        self.params = packed.params;
        self.vec_b = packed.geometry;
        self.gradient_tile = packed.tile;
        let stops = match fill.kind {
            wt::GradientKind::Radial { radii, .. } if radii.width <= 0.0 || radii.height <= 0.0 => &stops[stops.len() - 1..],
            _ if fill.repeating && stops[stops.len() - 1].0 - stops[0].0 <= 0.0 => &stops[stops.len() - 1..],
            _ => stops,
        };
        let last = stops.len() - 1;
        let first = stops[0].0;
        let period = if fill.repeating { stops[last].0 - first } else { -1.0 };
        let mut start = 0;
        loop {
            let end = (start + 3).min(last);
            let at = |i: usize| stops[(start + i).min(end)];
            self.color0 = at(0).1;
            self.color1 = at(1).1;
            self.color2 = at(2).1;
            self.color3 = at(3).1;
            self.vec_a = vec4(at(0).0, at(1).0, at(2).0, at(3).0);
            let from = if start == 0 { -1e38 } else { stops[start].0 };
            let to = if end == last { 1e38 } else { stops[end].0 };
            self.aux_rect = vec4(from, to, first, period);
            self.submit(cx, xf, rect, rect, radii, clip);
            if end == last { break; }
            start = end;
        }
    }

    /// A border inside `rect`. `widths` of sides whose style is `None` or `Hidden` do not draw.
    /// `colors` are premultiplied: top, right, bottom, left.
    pub fn draw_border(
        &mut self,
        cx: &mut Cx2d,
        xf: Affine,
        rect: wt::Rect,
        radii: wt::BorderRadii,
        widths: wt::EdgeSizes,
        colors: [Vec4f; 4],
        styles: [wt::BorderStyle; 4],
        clip: Option<RoundedClip>,
    ) {
        let codes = styles.map(border_style_code);
        let width = |w: f32, code: f32| if code > 0.0 && w.is_finite() { w.max(0.0) } else { 0.0 };
        let w = [
            width(widths.top, codes[0]),
            width(widths.right, codes[1]),
            width(widths.bottom, codes[2]),
            width(widths.left, codes[3]),
        ];
        if w.iter().all(|w| *w <= 0.0) {
            return;
        }
        let plain = radii == wt::BorderRadii::ZERO && (0..4).all(|i| w[i] <= 0.0 || styles[i] == wt::BorderStyle::Solid);
        if plain && self.note_light(|| LightBox::border(xf, cx.current_dpi_factor() as f32, rect, w, colors, clip)) { return; }
        self.params = vec4(MODE_BORDER, 0.0, 0.0, 0.0);
        self.vec_a = vec4(w[0], w[1], w[2], w[3]);
        self.vec_b = vec4(codes[0], codes[1], codes[2], codes[3]);
        let side = |i: usize| if w[i] > 0.0 { colors[i] } else { vec4(0.0, 0.0, 0.0, 0.0) };
        [self.color0, self.color1, self.color2, self.color3] = [side(0), side(1), side(2), side(3)];
        self.submit(cx, xf, rect, rect, radii, clip);
    }

    /// A box shadow of the box `rect`, as CSS draws it: `blur` is the blur radius (twice the
    /// Gaussian sigma), `spread` grows the shadow (or, inset, shrinks the lit area). An outer
    /// shadow is not drawn under the box; an inset one only inside it. `color` is premultiplied.
    pub fn draw_shadow(
        &mut self,
        cx: &mut Cx2d,
        xf: Affine,
        rect: wt::Rect,
        radii: wt::BorderRadii,
        offset: wt::Point,
        blur: f32,
        spread: f32,
        color: Vec4f,
        inset: bool,
        clip: Option<RoundedClip>,
    ) {
        let sigma = (blur.max(0.0) * 0.5).max(MIN_SHADOW_SIGMA);
        let grow = if inset { -spread } else { spread };
        let caster = wt::Rect {
            x: rect.x + offset.x - grow,
            y: rect.y + offset.y - grow,
            width: (rect.width + grow * 2.0).max(0.0),
            height: (rect.height + grow * 2.0).max(0.0),
        };
        let caster_radii = fit_radii(grow_radii(radii, rect, grow), caster.width, caster.height);
        if !inset && (caster.width <= 0.0 || caster.height <= 0.0) {
            return;
        }
        // Pass all four corner radii in `vec_a` for exact per-corner Gaussian shadows,
        // and keep the max corner radius in `params.z`.
        let corner = caster_radii.tl.max(caster_radii.tr).max(caster_radii.br).max(caster_radii.bl);
        let quad = if inset {
            rect
        } else {
            let reach = sigma * 3.0;
            wt::Rect {
                x: caster.x - reach,
                y: caster.y - reach,
                width: caster.width + reach * 2.0,
                height: caster.height + reach * 2.0,
            }
        };
        if quad.width <= 0.0 || quad.height <= 0.0 {
            return;
        }
        let sharp = if blur > 0.0 { 0.0 } else { 1.0 };
        self.params = vec4(if inset { MODE_SHADOW_INSET } else { MODE_SHADOW }, sigma, corner, sharp);
        self.color0 = color;
        self.vec_a = radii_vec(caster_radii);
        self.aux_rect = vec4(caster.x - quad.x, caster.y - quad.y, caster.width, caster.height);
        self.submit(cx, xf, quad, rect, radii, clip);
    }
}

#[cfg(test)]
mod shadow_spread_tests {
    use super::*;

    #[test]
    fn grow_radii_matches_css_backgrounds_cubic_and_circular_arc() {
        let box_rect = wt::Rect::new(0.0, 0.0, 100.0, 100.0);
        // Zero stays zero; small radius uses cubic formula r + d*(1 + (r/d - 1)^3).
        let small = grow_radii(wt::BorderRadii { tl: 0.0, tr: 5.0, br: 10.0, bl: 20.0 }, box_rect, 10.0);
        assert_eq!(small.tl, 0.0);
        assert!((small.tr - (5.0 + 10.0 * (1.0 - 0.125))).abs() < 1e-4);
        assert!((small.br - 20.0).abs() < 1e-4);
        assert!((small.bl - 30.0).abs() < 1e-4);
        // Full circle (`2*r >= min(w, h)`) expands linearly so it stays circular.
        let circle = grow_radii(wt::BorderRadii::all(10.0), wt::Rect::new(0.0, 0.0, 20.0, 20.0), 20.0);
        assert!((circle.tl - 30.0).abs() < 1e-4);
    }
}
