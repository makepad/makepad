//! Box backgrounds, gradient tiles, borders, shadows and outlines.

use crate::painter::visible;
use makepad_web_css::{
    BackgroundClip, BackgroundImage, BackgroundPosition, BackgroundRepeat, BackgroundSize, BgPicture, BoxStyle, ComputedStyle,
    LengthPercentage, MaskStyle, RepeatAxis,
};
use makepad_web_types::{BorderRadii, BorderStyle, DisplayItem, EdgeSizes, Point, Rect, Size};

pub(crate) fn radii(style: &ComputedStyle, rect: Rect) -> BorderRadii {
    let r = &style.box_style.border_radius;
    let mut v = [0.0f32; 4];
    for (out, len) in v.iter_mut().zip(r) {
        *out = len.resolve(rect.width).max(0.0);
    }
    // Corners that would overlap shrink together.
    let fit = |a: f32, b: f32, side: f32| if a + b > side && a + b > 0.0 { side / (a + b) } else { 1.0 };
    let f = fit(v[0], v[1], rect.width)
        .min(fit(v[3], v[2], rect.width))
        .min(fit(v[0], v[3], rect.height))
        .min(fit(v[1], v[2], rect.height));
    BorderRadii { tl: v[0] * f, tr: v[1] * f, br: v[2] * f, bl: v[3] * f }
}

/// The radii of the padding edge of a box with the given outer radii.
pub(crate) fn inner_radii(style: &ComputedStyle, outer: BorderRadii) -> BorderRadii {
    let w = style.box_style.border_width;
    BorderRadii {
        tl: (outer.tl - w.top.max(w.left)).max(0.0),
        tr: (outer.tr - w.top.max(w.right)).max(0.0),
        br: (outer.br - w.bottom.max(w.right)).max(0.0),
        bl: (outer.bl - w.bottom.max(w.left)).max(0.0),
    }
}

/// One axis of a background layer's tiling: where the first tile starts,
/// its size, and the distance between tile origins (0.0: a single tile).
struct TileAxis {
    start: f32,
    size: f32,
    pitch: f32,
}

/// Backgrounds 3 §3.4. `origin` and `area` are the positioning area's start
/// and size on this axis; `position` places a tile that is not spaced.
/// - `round`: `n = max(1, round(area / size))` tiles of `area / n`.
/// - `space`: `n = floor(area / size)` whole tiles; with two or more they
///   start at the area's edge with equal gaps, else one tile sits at the
///   background position and does not repeat.
fn tile_axis(origin: f32, area: f32, size: f32, position: &LengthPercentage, repeat: RepeatAxis) -> TileAxis {
    let placed = |size: f32| origin + position.resolve(area - size);
    match repeat {
        RepeatAxis::NoRepeat => TileAxis { start: placed(size), size, pitch: 0.0 },
        RepeatAxis::Repeat => TileAxis { start: placed(size), size, pitch: size },
        RepeatAxis::Round => {
            let size = area / (area / size).round().max(1.0);
            TileAxis { start: placed(size), size, pitch: size }
        }
        RepeatAxis::Space => {
            let n = (area / size).floor();
            if n < 2.0 {
                return TileAxis { start: placed(size), size, pitch: 0.0 };
            }
            TileAxis { start: origin, size, pitch: size + (area - n * size) / (n - 1.0) }
        }
    }
}

/// The image layers of a background or of a mask. Every list but the first two repeats to the
/// number of images.
#[derive(Clone, Copy)]
pub(crate) struct Layers<'a> {
    images: &'a [BackgroundImage],
    pictures: &'a [Option<BgPicture>],
    sizes: &'a [BackgroundSize],
    positions: &'a [BackgroundPosition],
    repeats: &'a [BackgroundRepeat],
}

impl<'a> Layers<'a> {
    pub(crate) fn background(bs: &'a BoxStyle) -> Self {
        Self {
            images: &bs.background_images, pictures: &bs.background_pictures, sizes: &bs.background_sizes,
            positions: &bs.background_positions, repeats: &bs.background_repeats,
        }
    }

    pub(crate) fn mask(m: &'a MaskStyle) -> Self {
        Self { images: &m.images, pictures: &m.pictures, sizes: &m.sizes, positions: &m.positions, repeats: &m.repeats }
    }
}

/// The box a background or mask layer is placed in or clipped to, with the radii of its corners.
pub(crate) fn layer_box(style: &ComputedStyle, edge: BackgroundClip, border: Rect, content: Rect) -> (Rect, BorderRadii) {
    let outer = radii(style, border);
    match edge {
        BackgroundClip::BorderBox => (border, outer),
        BackgroundClip::PaddingBox => {
            let w = style.box_style.border_width;
            let padding = Rect::new(border.x + w.left, border.y + w.top, (border.width - w.horizontal()).max(0.0),
                (border.height - w.vertical()).max(0.0));
            (padding, inner_radii(style, outer))
        }
        BackgroundClip::ContentBox => (content, content_radii_of(outer, border, content)),
    }
}

/// Resolve the tile against the positioning area. Gradients have no intrinsic ratio.
fn layer_tile(bs: Layers, i: usize, origin: Rect, natural: Option<Size>) -> Option<(Rect, Size)> {
    let area = Size::new(origin.width, origin.height);
    let initial = natural.unwrap_or(area);
    let ratio = natural.map(|s| s.width / s.height);
    let size = &bs.sizes[i % bs.sizes.len()];
    let (width, height, auto_w, auto_h) = match size {
        BackgroundSize::Auto => (initial.width, initial.height, true, true),
        BackgroundSize::Cover | BackgroundSize::Contain => {
            if let Some(n) = natural {
                let (sx, sy) = (area.width / n.width, area.height / n.height);
                let scale = if *size == BackgroundSize::Cover { sx.max(sy) } else { sx.min(sy) };
                (n.width * scale, n.height * scale, false, false)
            } else { (area.width, area.height, false, false) }
        }
        BackgroundSize::Explicit(w, h) => {
            let (w, h) = (w.resolve(area.width), h.resolve(area.height));
            let width = w.unwrap_or_else(|| h.zip(ratio).map_or(initial.width, |(h, r)| h * r));
            let height = h.unwrap_or_else(|| w.zip(ratio).map_or(initial.height, |(w, r)| w / r));
            (width, height, w.is_none(), h.is_none())
        }
    };
    if width <= 0.0 || height <= 0.0 { return None; }
    let position = &bs.positions[i % bs.positions.len()];
    let repeat = bs.repeats[i % bs.repeats.len()];
    let place_x = |w| tile_axis(origin.x, area.width, w, &position.x, repeat.x);
    let place_y = |h| tile_axis(origin.y, area.height, h, &position.y, repeat.y);
    let (mut x, mut y) = (place_x(width), place_y(height));
    if x.size <= 0.0 || y.size <= 0.0 { return None; }
    if let Some(ratio) = ratio {
        if repeat.x == RepeatAxis::Round && repeat.y != RepeatAxis::Round && auto_h {
            y = place_y(x.size / ratio);
        }
        if repeat.y == RepeatAxis::Round && repeat.x != RepeatAxis::Round && auto_w {
            x = place_x(y.size * ratio);
        }
    }
    Some((Rect::new(x.start, y.start, x.size, y.size), Size::new(x.pitch, y.pitch)))
}

/// One display item per layer, regardless of how many tiles it paints.
pub(crate) fn image_layer(bs: Layers, i: usize, origin: Rect, rect: Rect, radii: BorderRadii, out: &mut Vec<DisplayItem>) {
    if rect.width <= 0.0 || rect.height <= 0.0 { return; }
    let item = match &bs.images[i] {
        BackgroundImage::Gradient(g) => {
            let Some((tile, pitch)) = layer_tile(bs, i, origin, None) else { return };
            let fill = g.resolve(Size::new(tile.width, tile.height));
            DisplayItem::FillGradient { rect, radii, tile, pitch, fill }
        }
        BackgroundImage::Url(_) => {
            let Some(Some(bg)) = bs.pictures.get(i) else { return };
            if bg.natural.width <= 0.0 || bg.natural.height <= 0.0 { return; }
            let Some((tile, pitch)) = layer_tile(bs, i, origin, Some(bg.natural)) else { return };
            DisplayItem::FillImage { rect, radii, tile, pitch, picture: bg.picture }
        }
        BackgroundImage::None => return,
    };
    out.push(item);
}

/// Shadows, background and borders of a box or inline box fragment.
pub(crate) fn decor(style: &ComputedStyle, rect: Rect, content: Rect, skip_background: bool, out: &mut Vec<DisplayItem>) {
    if !visible(style) {
        return;
    }
    let bs = &style.box_style;
    if rect.width <= 0.0 && rect.height <= 0.0 {
        return;
    }
    let outer = radii(style, rect);
    // The first shadow in the list is the topmost.
    for s in bs.box_shadow.iter().rev().filter(|s| !s.inset) {
        out.push(DisplayItem::BoxShadow {
            rect,
            offset: Point::new(s.offset_x, s.offset_y),
            blur: s.blur,
            spread: s.spread,
            color: s.color,
            radii: outer,
            inset: false,
        });
    }
    backdrop(bs, rect, outer, out);
    // The canvas shows the colour it took; a gradient is still the box's own.
    let w = bs.border_width;
    let padding_rect = Rect::new(
        rect.x + w.left,
        rect.y + w.top,
        (rect.width - w.horizontal()).max(0.0),
        (rect.height - w.vertical()).max(0.0),
    );
    let background_box = |edge| layer_box(style, edge, rect, content);
    if !skip_background && bs.background_color.a > 0 {
        let (rect, radii) = background_box(bs.background_clip());
        if rect.width > 0.0 && rect.height > 0.0 {
            out.push(DisplayItem::FillRect { rect, color: bs.background_color, radii });
        }
    }
    for i in (0..bs.background_images.len()).rev() {
        let (origin, _) = background_box(bs.background_origins[i % bs.background_origins.len()]);
        let (clip, radii) = background_box(bs.background_clips[i % bs.background_clips.len()]);
        image_layer(Layers::background(bs), i, origin, clip, radii, out);
    }
    for s in bs.box_shadow.iter().rev().filter(|s| s.inset) {
        out.push(DisplayItem::BoxShadow {
            rect: padding_rect,
            offset: Point::new(s.offset_x, s.offset_y),
            blur: s.blur,
            spread: s.spread,
            color: s.color,
            radii: inner_radii(style, outer),
            inset: true,
        });
    }
    let widths = [w.top, w.right, w.bottom, w.left];
    let drawn = (0..4).any(|i| {
        widths[i] > 0.0
            && !matches!(bs.border_style[i], BorderStyle::None | BorderStyle::Hidden)
            && bs.border_color[i].a > 0
    });
    if drawn {
        out.push(DisplayItem::Border {
            rect,
            widths: w,
            colors: bs.border_color,
            styles: bs.border_style,
            radii: outer,
        });
    }
}

pub(crate) fn has_outline(style: &ComputedStyle) -> bool {
    let bs = &style.box_style;
    bs.outline_width > 0.0 && bs.outline_color.a > 0 && visible(style)
        && !matches!(bs.outline_style, BorderStyle::None | BorderStyle::Hidden)
}

pub(crate) fn backdrop(bs: &BoxStyle, rect: Rect, radii: BorderRadii, out: &mut Vec<DisplayItem>) {
    if !bs.backdrop_filter.is_empty() {
        out.push(DisplayItem::BackdropFilter { rect, radii, ops: crate::effects::filter_ops(&bs.backdrop_filter) });
    }
}

pub(crate) fn outline(style: &ComputedStyle, rect: Rect, out: &mut Vec<DisplayItem>) {
    let bs = &style.box_style;
    let outer = radii(style, rect);
    let outset = bs.outline_offset + bs.outline_width;
    let corner = |radius: f32| if radius > 0.0 { (radius + outset).max(0.0) } else { 0.0 };
    out.push(DisplayItem::Border {
        rect: Rect::new(rect.x - outset, rect.y - outset,
                        (rect.width + 2.0 * outset).max(0.0), (rect.height + 2.0 * outset).max(0.0)),
        widths: EdgeSizes::all(bs.outline_width),
        colors: [bs.outline_color; 4],
        styles: [bs.outline_style; 4],
        radii: BorderRadii { tl: corner(outer.tl), tr: corner(outer.tr), br: corner(outer.br), bl: corner(outer.bl) },
    });
}

pub(crate) fn content_radii_of(outer: BorderRadii, border: Rect, content: Rect) -> BorderRadii {
    let (left, top) = (content.x - border.x, content.y - border.y);
    let (right, bottom) = (border.right() - content.right(), border.bottom() - content.bottom());
    let inner = |r: f32, a: f32, b: f32| (r - a.max(b)).max(0.0);
    BorderRadii {
        tl: inner(outer.tl, top, left),
        tr: inner(outer.tr, top, right),
        br: inner(outer.br, bottom, right),
        bl: inner(outer.bl, bottom, left),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::{BackgroundPosition, BackgroundRepeat, Gradient, GradientShape, GradientStopSpec, LengthOrAuto};
    use makepad_web_types::Color;

    #[test]
    fn image_layers_size_and_tile_by_backgrounds_3() {
        use makepad_web_css::{BgPicture, BackgroundSize::*, RepeatAxis::*};
        use makepad_web_types::{ImageHandle, PictureRef};
        let mut style = ComputedStyle::default();
        let bs = &mut style.box_style;
        let picture = PictureRef::Image(ImageHandle(1));
        bs.background_images.push(BackgroundImage::Url("a.png".into()));
        bs.background_pictures.push(Some(BgPicture { picture, natural: Size::new(4.0, 2.0) }));
        bs.background_positions[0].x = LengthPercentage::Percent(100.0);
        let rect = Rect::new(1.0, 2.0, 9.0, 8.0);
        let px = LengthOrAuto::px;
        let auto = LengthOrAuto::Auto;
        let percent = |n| LengthOrAuto::Length(LengthPercentage::Percent(n));
        for (size, rx, ry, x, w, h, dx, dy) in [
            (Auto, NoRepeat, NoRepeat, 6., 4., 2., 0., 0.),
            (Cover, NoRepeat, NoRepeat, -6., 16., 8., 0., 0.),
            (Contain, NoRepeat, NoRepeat, 1., 9., 4.5, 0., 0.),
            (Explicit(px(6.), auto.clone()), Repeat, NoRepeat, 4., 6., 3., 6., 0.),
            (Explicit(auto.clone(), px(3.)), NoRepeat, Round, 10. - 16./3., 16./3., 8./3., 0., 8./3.),
            (Explicit(px(2.), percent(50.)), Repeat, Repeat, 8., 2., 4., 2., 4.),
            (Auto, Space, NoRepeat, 1., 4., 2., 5., 0.),
            (Auto, Round, Repeat, 5.5, 4.5, 2.25, 4.5, 2.25),
        ] {
            bs.background_sizes[0] = size;
            bs.background_repeats[0] = BackgroundRepeat { x: rx, y: ry };
            let mut items = Vec::new();
            image_layer(Layers::background(bs), 0, rect, rect, BorderRadii::ZERO, &mut items);
            assert_eq!(items, [DisplayItem::FillImage {
                rect, radii: BorderRadii::ZERO, tile: Rect::new(x, 2., w, h), pitch: Size::new(dx, dy), picture,
            }], "{rx:?}/{ry:?} {:?}", bs.background_sizes[0]);
        }
    }

    #[test]
    fn fill_image_samples_bilinear_per_tile() {
        use crate::{rasterize_display_list, RgbaFramebuffer, SoftwareResources};
        use makepad_web_types::{DisplayList, PictureRef, ImageHandle, SvgHandle};
        let image = ImageHandle(1);
        let mut res = SoftwareResources::default();
        res.images.insert(image, RgbaFramebuffer { width: 2, height: 1, rgba: vec![255,0,0,255, 0,0,255,255] });
        let translucent = ImageHandle(2);
        res.images.insert(translucent, RgbaFramebuffer {
            width: 2, height: 2,
            rgba: vec![255,0,0,255, 0,0,255,0, 0,255,0,255, 255,255,255,0],
        });
        let render = |picture| rasterize_display_list(&DisplayList {
            viewport: Size::new(6.0, 1.0), background: Color::WHITE, content_size: Size::ZERO,
            items: vec![DisplayItem::FillImage {
                rect: Rect::new(0.0, 0.0, 6.0, 1.0), radii: BorderRadii::ZERO, tile: Rect::new(0.0, 0.0, 3.0, 1.0),
                pitch: Size::new(3.0, 0.0), picture,
            }],
        }, &res);
        let fb = render(PictureRef::Image(image));
        assert_eq!(fb.pixel(0, 0), Color::rgb(255, 0, 0));
        assert_eq!(fb.pixel(1, 0), Color::rgb(128, 0, 128));
        assert_eq!(fb.pixel(2, 0), Color::rgb(0, 0, 255));
        assert_eq!(fb.pixel(3, 0), fb.pixel(0, 0), "tiles clamp independently");
        assert_eq!(render(PictureRef::Image(translucent)).pixel(1, 0), Color::rgb(191, 191, 191),
            "mix all four straight texels before compositing over white");
        assert_eq!(render(PictureRef::Image(ImageHandle(3))).rgba, vec![255; 24], "absent picture");
        assert_eq!(render(PictureRef::Svg(SvgHandle(1))).rgba, vec![255; 24]);
    }

    #[test]
    fn layers_clip_color_and_tile_from_the_positioned_tile() {
        let gradient = |color| BackgroundImage::Gradient(Gradient {
            shape: GradientShape::Linear { angle_deg: 90.0 },
            repeating: false,
            stops: vec![
                GradientStopSpec { color, pos: Some(LengthPercentage::Px(5.0)), hint: None },
                GradientStopSpec { color, pos: None, hint: None },
            ],
        });
        let mut style = ComputedStyle::default();
        let bs = &mut style.box_style;
        bs.border_width = EdgeSizes::all(2.0);
        bs.background_color = Color::WHITE;
        bs.background_images = vec![gradient(Color::BLACK), BackgroundImage::None, gradient(Color::WHITE)];
        bs.background_clips = vec![BackgroundClip::PaddingBox, BackgroundClip::BorderBox, BackgroundClip::ContentBox];
        bs.background_origins = vec![BackgroundClip::ContentBox, BackgroundClip::BorderBox];
        bs.background_sizes = vec![
            BackgroundSize::Explicit(LengthOrAuto::px(10.0), LengthOrAuto::Auto),
            BackgroundSize::Auto, BackgroundSize::Contain,
        ];
        bs.background_positions = vec![BackgroundPosition {
            x: LengthPercentage::Percent(50.0), y: LengthPercentage::ZERO,
        }];
        bs.background_repeats = vec![BackgroundRepeat { x: RepeatAxis::Repeat, y: RepeatAxis::NoRepeat }];
        let content = Rect::new(6.0, 6.0, 32.0, 12.0);
        let mut items = Vec::new();
        decor(&style, Rect::new(0.0, 0.0, 44.0, 24.0), content, false, &mut items);
        assert!(matches!(items[0], DisplayItem::FillRect { rect, .. } if rect == content), "bottom layer clips the color");
        assert!(matches!(&items[1], DisplayItem::FillGradient { rect, tile, fill, .. }
            if *rect == content && *tile == content && fill.stops[0].color == Color::WHITE),
            "bottom gradient uses the cyclic content-box origin");
        let DisplayItem::FillGradient { rect, tile, pitch, fill, .. } = &items[2] else { panic!("expected the top layer") };
        assert_eq!(*rect, Rect::new(2.0, 2.0, 40.0, 20.0), "one item covers the layer's padding-box clip");
        assert_eq!(*tile, Rect::new(17.0, 6.0, 10.0, 12.0), "the tile sits at 50% of the content-box origin");
        assert_eq!(*pitch, Size::new(10.0, 0.0), "repeat-x wraps by the tile width; no-repeat on y");
        assert_eq!(fill.stops[0].color, Color::BLACK);
        assert!((fill.stops[0].offset - 0.5).abs() < 1e-5, "stop lengths resolve against a tile");
        assert_eq!(items.len(), 3, "a layer is one item whatever its tile count");

        let lp = LengthPercentage::Percent(50.0);
        let a = tile_axis(10.0, 100.0, 30.0, &lp, RepeatAxis::Round);
        assert!((a.size - 100.0 / 3.0).abs() < 1e-4 && a.pitch == a.size, "round: 3 tiles rescaled to fill the area");
        let a = tile_axis(10.0, 100.0, 30.0, &lp, RepeatAxis::Space);
        assert_eq!((a.start, a.size), (10.0, 30.0), "space: tiles start at the area edge");
        assert!((a.pitch - 35.0).abs() < 1e-4, "space: 3 tiles, two gaps of 5");
        let a = tile_axis(10.0, 100.0, 60.0, &lp, RepeatAxis::Space);
        assert_eq!((a.start, a.pitch), (30.0, 0.0), "space with one tile: placed by background-position, no repeat");
        let a = tile_axis(0.0, 3000.0, 8.0, &LengthPercentage::ZERO, RepeatAxis::Repeat);
        assert_eq!((a.size, a.pitch), (8.0, 8.0), "no tile cap: 375 tiles are one wrapped item");
    }
}
