#![forbid(unsafe_code)]
//! CSS Backgrounds 3 §5 border images: the source is cut into nine parts by
//! `border-image-slice` and each is stretched or tiled into its part of the border image area,
//! the border box grown by `border-image-outset`. One display item per tile, so the cost is
//! linear in the number of tiles; tiles under [`MIN_TILE`] are stretched instead.
//!
//! A raster or SVG source arrives as the URL the runtime writes once the picture has loaded,
//! `makepad-picture:<i|s>:<handle>:<width>:<height>:<density>` (a zero side: the picture has
//! no natural size there). Until then the ordinary border is drawn.

use makepad_web_css::style::{BorderImage, BorderImageSide as Side};
use makepad_web_css::{BackgroundImage, ComputedStyle, LengthPercentage, RepeatAxis};
use makepad_web_types::{BorderRadii, DisplayItem, FillGradientData, FillImageData, GradientFill, ImageHandle, PictureRef, Rect, Size, SvgHandle};

/// Tiles narrower than this cannot be told apart.
const MIN_TILE: f32 = 2.0;

enum Source {
    Picture(PictureRef),
    Gradient(GradientFill),
}

/// The part of the source one region shows.
struct Image {
    source: Source,
    size: Size,
    density: f32,
}

fn image(border_image: &BorderImage, area: Size) -> Option<Image> {
    match &border_image.source {
        // A gradient has no natural size: it takes the border image area's.
        BackgroundImage::Gradient(g) => Some(Image { source: Source::Gradient(g.resolve(area)), size: area, density: 1.0 }),
        BackgroundImage::Url(url) => {
            let mut parts = url.strip_prefix("makepad-picture:")?.split(':');
            let kind = parts.next()?;
            let handle: u64 = parts.next()?.parse().ok()?;
            let mut number = || parts.next()?.parse::<f32>().ok();
            let (width, height, density) = (number()?, number()?, number()?);
            let picture = if kind == "s" { PictureRef::Svg(SvgHandle(handle)) } else { PictureRef::Image(ImageHandle(handle)) };
            let size = Size::new(if width > 0.0 { width } else { area.width }, if height > 0.0 { height } else { area.height });
            Some(Image { source: Source::Picture(picture), size, density })
        }
        BackgroundImage::None => None,
    }
}

/// The tiles of one axis of a region `length` long from `start`, each `tile` long before
/// `repeat` adjusts it: their origins and size.
fn tiles(start: f32, length: f32, tile: f32, repeat: RepeatAxis) -> (Vec<f32>, f32) {
    if repeat == RepeatAxis::NoRepeat || !(tile >= MIN_TILE) {
        return (vec![start], length);
    }
    match repeat {
        RepeatAxis::Round => {
            let n = (length / tile).round().max(1.0);
            let tile = length / n;
            ((0..n as usize).map(|i| start + i as f32 * tile).collect(), tile)
        }
        RepeatAxis::Space => {
            let n = (length / tile + 1e-4).floor();
            let gap = (length - n * tile) / (n + 1.0);
            ((0..n as usize).map(|i| start + gap + i as f32 * (tile + gap)).collect(), tile)
        }
        // `repeat`: one tile is centred and the rest continue from it both ways.
        _ => {
            let mut first = start + (length - tile) / 2.0;
            first -= ((first - start) / tile).ceil().max(0.0) * tile;
            let n = ((start + length - first) / tile - 1e-4).ceil().max(0.0);
            ((0..n as usize).map(|i| first + i as f32 * tile).collect(), tile)
        }
    }
}

/// Fills `region` with the part `from` of `image`, in tiles of `tile` px.
fn region(image: &Image, from: Rect, region: Rect, tile: Size, repeat: [RepeatAxis; 2], out: &mut Vec<DisplayItem>) {
    if from.width <= 0.0 || from.height <= 0.0 || region.width <= 0.0 || region.height <= 0.0 {
        return;
    }
    let (xs, width) = tiles(region.x, region.width, tile.width, repeat[0]);
    let (ys, height) = tiles(region.y, region.height, tile.height, repeat[1]);
    let (sx, sy) = (width / from.width, height / from.height);
    // Smoothing an enlarged part would bleed its neighbours' pixels over its edges.
    let pixelated = matches!(image.source, Source::Picture(PictureRef::Image(_))) && (sx > 1.0 || sy > 1.0);
    if pixelated {
        out.push(DisplayItem::SetImageRendering { pixelated: true });
    }
    for &y in &ys {
        for &x in &xs {
            // A tile's edges are on whole pixels before the source is placed by them: the
            // rasterizer snaps both, and apart they would sample the neighbouring part.
            let (left, top) = (x.round(), y.round());
            let (sx, sy) = (((x + width).round() - left) / from.width, ((y + height).round() - top) / from.height);
            let (x0, y0) = (x.max(region.x).round(), y.max(region.y).round());
            let (x1, y1) = ((x + width).min(region.right()).round(), (y + height).min(region.bottom()).round());
            if x1 <= x0 || y1 <= y0 || sx <= 0.0 || sy <= 0.0 {
                continue;
            }
            let rect = Rect::new(x0, y0, x1 - x0, y1 - y0);
            // Where the whole source lies when `from` lands on this tile.
            let whole = Rect::new(left - from.x * sx, top - from.y * sy, image.size.width * sx, image.size.height * sy);
            if let Source::Picture(picture @ PictureRef::Image(_)) = image.source {
                out.push(DisplayItem::from(FillImageData { rect, radii: BorderRadii::ZERO, tile: whole, pitch: Size::ZERO, picture }));
                continue;
            }
            // A gradient or SVG is scaled as a picture of it would be, not laid out again (which
            // would keep its angles or aspect ratio): drawn at its own size under a transform.
            out.push(DisplayItem::PushTransform([sx, 0.0, 0.0, sy, whole.x, whole.y]));
            let rect = Rect::new((rect.x - whole.x) / sx, (rect.y - whole.y) / sy, rect.width / sx, rect.height / sy);
            let tile = Rect::new(0.0, 0.0, image.size.width, image.size.height);
            out.push(match &image.source {
                Source::Picture(picture) => DisplayItem::from(FillImageData { rect, radii: BorderRadii::ZERO, tile, pitch: Size::ZERO, picture: *picture }),
                Source::Gradient(fill) => DisplayItem::from(FillGradientData { rect, radii: BorderRadii::ZERO, tile, pitch: Size::ZERO, fill: fill.clone() }),
            });
            out.push(DisplayItem::PopTransform);
        }
    }
    if pixelated {
        out.push(DisplayItem::SetImageRendering { pixelated: false });
    }
}

/// The border image area: `rect` grown by the outsets.
fn outset_area(border_image: &BorderImage, border: [f32; 4], rect: Rect, zoom: f32) -> Rect {
    let [top, right, bottom, left]: [f32; 4] = std::array::from_fn(|i| match &border_image.outset[i] {
        Side::Num(n) => n * border[i],
        Side::Lp(l) => l.resolve(0.0) * zoom,
        Side::Auto => 0.0,
    });
    Rect::new(rect.x - left, rect.y - top, rect.width + left + right, rect.height + top + bottom)
}

/// Where the border image of the box with border box `rect` may paint, when it has one.
pub(crate) fn area(style: &ComputedStyle, rect: Rect) -> Option<Rect> {
    let w = style.box_style.border_width;
    style.border_image().map(|b| outset_area(&b, [w.top, w.right, w.bottom, w.left], rect, style.inherited.effective_zoom() as f32))
}

/// Draws the border image of the box with border box `rect`. False when it has none that can
/// be drawn, and the border styles apply.
pub(crate) fn paint(style: &ComputedStyle, rect: Rect, out: &mut Vec<DisplayItem>) -> bool {
    let Some(border_image) = style.border_image() else { return false };
    let w = style.box_style.border_width;
    let border = [w.top, w.right, w.bottom, w.left];
    let zoom = (style.inherited.effective_zoom() as f32).clamp(f32::MIN_POSITIVE, f32::MAX);
    let area = outset_area(&border_image, border, rect, zoom);
    let Some(image) = image(&border_image, Size::new(area.width, area.height)) else { return false };
    if area.width <= 0.0 || area.height <= 0.0 || image.size.width <= 0.0 || image.size.height <= 0.0 {
        return true;
    }
    let natural = |i: usize| if i % 2 == 0 { image.size.height } else { image.size.width };
    let slice: [f32; 4] = std::array::from_fn(|i| match &border_image.slice[i] {
        Side::Num(n) => *n,
        Side::Lp(l @ LengthPercentage::Percent(_)) => l.resolve(natural(i)),
        _ => natural(i),
    }.clamp(0.0, natural(i)));
    let mut width: [f32; 4] = std::array::from_fn(|i| match &border_image.width[i] {
        Side::Num(n) => n * border[i],
        Side::Lp(l) => l.resolve((if i % 2 == 0 { area.height } else { area.width }) / zoom) * zoom,
        Side::Auto => slice[i] * zoom / image.density,
    }.max(0.0));
    // Opposite parts that would overlap shrink all four widths together.
    let fit = |length: f32, sum: f32| if sum > length { length / sum } else { 1.0 };
    let f = fit(area.width, width[1] + width[3]).min(fit(area.height, width[0] + width[2]));
    width = width.map(|v| v * f);

    let [st, sr, sb, sl] = slice;
    let [wt, wr, wb, wl] = width;
    let (iw, ih) = (image.size.width, image.size.height);
    // Source and destination columns and rows: start and length.
    let from_x = [(0.0, sl), (sl, iw - sl - sr), (iw - sr, sr)];
    let from_y = [(0.0, st), (st, ih - st - sb), (ih - sb, sb)];
    let to_x = [(area.x, wl), (area.x + wl, area.width - wl - wr), (area.right() - wr, wr)];
    let to_y = [(area.y, wt), (area.y + wt, area.height - wt - wb), (area.bottom() - wb, wb)];
    // The factor each edge is scaled by, to fit its thickness.
    let scale = |to: f32, from: f32| (from > 0.0 && to > 0.0).then(|| to / from);
    let (top_scale, right_scale, bottom_scale, left_scale) = (scale(wt, st), scale(wr, sr), scale(wb, sb), scale(wl, sl));
    let middle = (top_scale.or(bottom_scale).unwrap_or(1.0), left_scale.or(right_scale).unwrap_or(1.0));
    for row in 0..3 {
        for column in 0..3 {
            if row == 1 && column == 1 && !border_image.fill {
                continue;
            }
            let from = Rect::new(from_x[column].0, from_y[row].0, from_x[column].1, from_y[row].1);
            let to = Rect::new(to_x[column].0, to_y[row].0, to_x[column].1, to_y[row].1);
            // A corner stretches; an edge tiles along its length, the middle both ways.
            let along_x = (column == 1).then(|| match row {
                0 => top_scale,
                2 => bottom_scale,
                _ => Some(middle.0),
            });
            let along_y = (row == 1).then(|| match column {
                0 => left_scale,
                2 => right_scale,
                _ => Some(middle.1),
            });
            let tile = Size::new(
                along_x.map_or(to.width, |s| from.width * s.unwrap_or(0.0)),
                along_y.map_or(to.height, |s| from.height * s.unwrap_or(0.0)),
            );
            let repeat = [
                if along_x.is_some() { border_image.repeat[0] } else { RepeatAxis::NoRepeat },
                if along_y.is_some() { border_image.repeat[1] } else { RepeatAxis::NoRepeat },
            ];
            region(&image, from, to, tile, repeat, out);
        }
    }
    true
}
