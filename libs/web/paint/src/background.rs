//! Box backgrounds, gradient tiles, borders, shadows and outlines.

use crate::background_clip::{border_area_mask_item, ext_clip_at, has_special_bg_clip, text_mask_items, ExtBgClip, TextClipScope};
use crate::painter::visible;
use makepad_web_css::{
    BackgroundClip, BackgroundImage, BackgroundPosition, BackgroundRepeat, BackgroundSize, BgPicture, BoxStyle, ComputedStyle,
    CrossFade, CrossFadeSource, Direction, Display, FlexWrap, LengthPercentage, MaskStyle, PropId, RepeatAxis,
};
use makepad_web_types::{BorderRadii, BorderStyle, Color, DisplayItem, EdgeSizes, GradientFill, Point, Rect, ScrollId, Size};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BgAttachment {
    Scroll,
    Fixed,
    Local,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct LocalScroll {
    pub scroll_id: ScrollId,
    pub scroll_offset: Point,
    pub padding_box: Rect,
    pub padding_radii: BorderRadii,
    pub overflow_rect: Rect,
    pub content_box: Rect,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct BgContext<'a> {
    /// Viewport positioning area in local (pre-scroll) coordinates for `background-attachment: fixed`,
    /// or `None` when a transformed/filtered ancestor (or self) degrades `fixed` to `scroll`.
    pub fixed_origin: Option<Rect>,
    /// Scroll container geometry for `background-attachment: local`, or `None` when not a scroll container.
    pub local: Option<LocalScroll>,
    /// Text-mask scope for `background-clip: text` / `border-area text`.
    pub text_clip: Option<TextClipScope<'a>>,
}

pub(crate) fn attachment_at(bs: &BoxStyle, i: usize) -> BgAttachment {
    let Some(raw) = bs.ext.as_deref().and_then(|e| e.extra(PropId::BackgroundAttachment)) else {
        return BgAttachment::Scroll;
    };
    let count = raw.split(',').count().max(1);
    match raw.split(',').nth(i % count).unwrap_or("scroll").trim() {
        "fixed" => BgAttachment::Fixed,
        "local" => BgAttachment::Local,
        _ => BgAttachment::Scroll,
    }
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = a.right().max(b.right());
    let y1 = a.bottom().max(b.bottom());
    Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
}

fn local_scroll_boxes(style: &ComputedStyle, local: LocalScroll) -> (Rect, Rect, Rect) {
    let bs = &style.box_style;
    let is_flex = matches!(bs.display, Display::Flex | Display::InlineFlex);
    let row = bs.flex_direction.is_row();
    let main_reverse = bs.flex_direction.is_reverse();
    let wrap_reverse = bs.flex_wrap == FlexWrap::WrapReverse;
    let reverse_x = (style.inherited.direction == Direction::Rtl) ^ (is_flex && if row { main_reverse } else { wrap_reverse });
    let reverse_y = is_flex && if row { wrap_reverse } else { main_reverse };
    let px0 = if reverse_x { local.overflow_rect.x.min(local.padding_box.x) } else { local.padding_box.x };
    let py0 = if reverse_y { local.overflow_rect.y.min(local.padding_box.y) } else { local.padding_box.y };
    let px1 = if reverse_x { local.padding_box.right() } else { local.overflow_rect.right().max(local.padding_box.right()) };
    let py1 = if reverse_y { local.padding_box.bottom() } else { local.overflow_rect.bottom().max(local.padding_box.bottom()) };
    let scroll_pad = Rect::new(px0, py0, (px1 - px0).max(0.0), (py1 - py0).max(0.0));
    let pad_l = (local.content_box.x - local.padding_box.x).max(0.0);
    let pad_t = (local.content_box.y - local.padding_box.y).max(0.0);
    let pad_r = (local.padding_box.right() - local.content_box.right()).max(0.0);
    let pad_b = (local.padding_box.bottom() - local.content_box.bottom()).max(0.0);
    let scroll_content = Rect::new(
        scroll_pad.x + pad_l,
        scroll_pad.y + pad_t,
        (scroll_pad.width - pad_l - pad_r).max(0.0),
        (scroll_pad.height - pad_t - pad_b).max(0.0),
    );
    let w = bs.border_width;
    let scroll_border = Rect::new(
        scroll_pad.x - w.left,
        scroll_pad.y - w.top,
        scroll_pad.width + w.horizontal(),
        scroll_pad.height + w.vertical(),
    );
    (scroll_border, scroll_pad, scroll_content)
}

fn with_local_scroll(local: LocalScroll, out: &mut Vec<DisplayItem>, f: impl FnOnce(&mut Vec<DisplayItem>)) {
    out.push(DisplayItem::PushClip { rect: local.padding_box, radii: local.padding_radii });
    out.push(DisplayItem::PushScroll { id: local.scroll_id, offset: local.scroll_offset });
    f(out);
    out.push(DisplayItem::PopScroll);
    out.push(DisplayItem::PopClip);
}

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
    fades: &'a [Option<CrossFade>],
    sizes: &'a [BackgroundSize],
    positions: &'a [BackgroundPosition],
    repeats: &'a [BackgroundRepeat],
}

impl<'a> Layers<'a> {
    pub(crate) fn background(bs: &'a BoxStyle) -> Self {
        Self {
            images: &bs.background_images, pictures: &bs.background_pictures, sizes: &bs.background_sizes,
            fades: bs.ext.as_deref().and_then(|e| e.bg_cross_fades.as_deref()).unwrap_or_default(),
            positions: &bs.background_positions, repeats: &bs.background_repeats,
        }
    }

    pub(crate) fn mask(m: &'a MaskStyle) -> Self {
        Self { images: &m.images, fades: &[], pictures: &m.pictures, sizes: &m.sizes, positions: &m.positions, repeats: &m.repeats }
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
pub(crate) fn layer_tile(bs: Layers, i: usize, origin: Rect, natural: Option<Size>) -> Option<(Rect, Size)> {
    let area = Size::new(origin.width, origin.height);
    let initial = natural.unwrap_or(area);
    let ratio = natural.map(|s| s.width / s.height);
    let size = &bs.sizes[i % bs.sizes.len()];
    let (width, height, auto_w, auto_h) = match size {
        BackgroundSize::Auto => (initial.width, initial.height, true, true),
        BackgroundSize::Cover | BackgroundSize::Contain => {
            if let Some(n) = natural {
                let (aw, ah, nw, nh) = (area.width as f64, area.height as f64, n.width as f64, n.height as f64);
                let (sx, sy) = (aw / nw, ah / nh);
                let use_x = if *size == BackgroundSize::Cover { sx >= sy } else { sx <= sy };
                if use_x {
                    (area.width, (nh * aw / nw) as f32, false, false)
                } else {
                    ((nw * ah / nh) as f32, area.height, false, false)
                }
            } else { (area.width, area.height, false, false) }
        }
        BackgroundSize::Explicit(w, h) => {
            let (w, h) = (w.resolve(area.width), h.resolve(area.height));
            let width = w.unwrap_or_else(|| h.zip(natural).map_or(initial.width, |(h, n)| (h as f64 * n.width as f64 / n.height as f64) as f32));
            let height = h.unwrap_or_else(|| w.zip(natural).map_or(initial.height, |(w, n)| (w as f64 * n.height as f64 / n.width as f64) as f32));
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

/// CSS Images 4 distributes the unassigned percentage equally, normalizes an
/// overfull sum and leaves an underfull sum transparent. Nested blends use
/// their own percentages before contributing to the outer image.
fn fade_gradients(fade: &CrossFade, weight: f64, tile: Size, fills: &mut Vec<(GradientFill, f64)>) -> Option<()> {
    let specified: f64 = fade.items.iter().filter_map(|item| item.pct.map(f64::from)).sum();
    let omitted = fade.items.iter().filter(|item| item.pct.is_none()).count();
    let share = (100.0 - specified).max(0.0) / omitted.max(1) as f64;
    for item in &fade.items {
        let w = weight * item.pct.map_or(share, f64::from) / specified.max(100.0);
        if w == 0.0 { continue; }
        match &item.source {
            CrossFadeSource::Nested(nested) => fade_gradients(nested, w, tile, fills)?,
            CrossFadeSource::Image(BackgroundImage::Gradient(g)) => {
                let mut fill = g.resolve(tile);
                if g.repeating && !fill.repeating {
                    let color = g.stops.last()?.color;
                    for stop in &mut fill.stops { stop.color = color; }
                }
                fills.push((fill, w));
            }
            CrossFadeSource::Image(BackgroundImage::None) => {}
            _ => return None,
        }
    }
    Some(())
}

fn fade_layer(fade: &CrossFade, tile: Rect, pitch: Size, rect: Rect, radii: BorderRadii,
    out: &mut Vec<DisplayItem>) -> bool {
    let mut fills = Vec::new();
    if fade_gradients(fade, 1.0, Size::new(tile.width, tile.height), &mut fills).is_none() { return false; }
    if fills.is_empty() { return true; }
    let solid = |f: &GradientFill| f.stops.first().is_some_and(|s| f.stops.iter().all(|t| t.color == s.color));
    let template = fills.iter().find(|(f, _)| !solid(f)).unwrap_or(&fills[0]);
    let draw = |fill| DisplayItem::FillGradient { rect, radii, tile, pitch, fill };
    let aligned = fills.iter().all(|(f, _)| solid(f) || (f.kind == template.0.kind && f.repeating == template.0.repeating
        && f.stops.len() == template.0.stops.len() && f.stops.iter().zip(&template.0.stops).all(|(a,b)| a.offset == b.offset)));
    if aligned {
        // Premultiplied stop interpolation commutes with the weighted sum.
        let mut result = template.0.clone();
        let solids: Vec<_> = fills.iter().map(|(f, _)| solid(f)).collect();
        for (i, stop) in result.stops.iter_mut().enumerate() {
            let mut premul = [0.0; 4];
            for ((f, w), solid) in fills.iter().zip(&solids) {
                let c = f.stops[if *solid { 0 } else { i }].color;
                let alpha = f64::from(c.a) * w;
                for (j, v) in [c.r, c.g, c.b].into_iter().enumerate() { premul[j] += f64::from(v) * alpha; }
                premul[3] += alpha;
            }
            let ch = |n: usize| (premul[n] / premul[3]).round() as u8;
            stop.color = Color::rgba(ch(0), ch(1), ch(2), premul[3].round() as u8);
        }
        out.push(draw(result));
        return true;
    }
    // Constant-alpha images may have unrelated geometry. Within one isolated
    // group source-over with opacity w/(w + previous) gives a weighted mean.
    if fills.iter().any(|(f, _)| f.stops.first().is_none_or(|s| f.stops.iter().any(|t| t.color.a != s.color.a))) {
        return false;
    }
    let total: f64 = fills.iter().map(|(f, w)| f64::from(f.stops[0].color.a) * w / 255.0).sum();
    if total == 0.0 { return true; }
    out.push(DisplayItem::PushClip { rect, radii });
    out.push(DisplayItem::PushOpacity(total as f32));
    let mut sum = 0.0;
    for (mut fill, weight) in fills {
        let w = weight * f64::from(fill.stops[0].color.a) / 255.0;
        if w == 0.0 { continue; }
        for stop in &mut fill.stops { stop.color.a = 255; }
        sum += w;
        out.push(DisplayItem::PushOpacity((w / sum) as f32));
        out.push(DisplayItem::FillGradient { rect, radii: BorderRadii::ZERO, tile, pitch, fill });
        out.push(DisplayItem::PopOpacity);
    }
    out.push(DisplayItem::PopOpacity);
    out.push(DisplayItem::PopClip);
    true
}

/// One display item per layer, regardless of how many tiles it paints.
pub(crate) fn image_layer(bs: Layers, i: usize, origin: Rect, rect: Rect, radii: BorderRadii, out: &mut Vec<DisplayItem>) {
    if rect.width <= 0.0 || rect.height <= 0.0 { return; }
    if let Some(Some(fade)) = bs.fades.get(i) {
        if let Some((tile, pitch)) = layer_tile(bs, i, origin, None) {
            if fade_layer(fade, tile, pitch, rect, radii, out) { return; }
        }
    }
    let item = match &bs.images[i] {
        BackgroundImage::Gradient(g) => {
            let Some((tile, pitch)) = layer_tile(bs, i, origin, None) else { return };
            let mut fill = g.resolve(Size::new(tile.width, tile.height));
            // CSS Images 4 §3.6: a degenerate repeating gradient (zero-length period)
            // renders as a solid color equal to its last color stop.
            if g.repeating && !fill.repeating {
                if let Some(last) = g.stops.last() {
                    for s in &mut fill.stops {
                        s.color = last.color;
                    }
                }
            }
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

/// Propagated canvas background (CSS Backgrounds 3 §2.11.2): painted across `canvas`,
/// with images positioned relative to `root`'s box (or `viewport_origin` for `fixed`).
pub(crate) fn canvas_background(
    src: &makepad_web_layout::PaintNode,
    root: &makepad_web_layout::PaintNode,
    canvas: Rect,
    viewport_origin: Rect,
    include_color: bool,
    out: &mut Vec<DisplayItem>,
) {
    if canvas.width <= 0.0 || canvas.height <= 0.0 {
        return;
    }
    let bs = &src.style.box_style;
    if include_color && bs.background_color.a > 0 {
        out.push(DisplayItem::FillRect { rect: canvas, color: bs.background_color, radii: BorderRadii::ZERO });
    }
    for i in (0..bs.background_images.len()).rev() {
        let origin = if attachment_at(bs, i) == BgAttachment::Fixed {
            viewport_origin
        } else {
            layer_box(&root.style, bs.background_origins[i % bs.background_origins.len()], root.border_box, root.content_box).0
        };
        image_layer(Layers::background(bs), i, origin, canvas, BorderRadii::ZERO, out);
    }
}

/// Background color and image layers only, positioned relative to `rect`/`content`.
pub(crate) fn paint_background(style: &ComputedStyle, rect: Rect, content: Rect, ctx: BgContext<'_>, out: &mut Vec<DisplayItem>) {
    let bs = &style.box_style;
    let background_box = |edge| layer_box(style, edge, rect, content);
    let local_boxes = ctx.local.map(|l| (l, local_scroll_boxes(style, l)));
    let local_clip = |edge: BackgroundClip, l: LocalScroll, scroll_pad: Rect, scroll_content: Rect| -> Rect {
        match edge {
            BackgroundClip::ContentBox => scroll_content,
            BackgroundClip::BorderBox | BackgroundClip::PaddingBox => {
                let visible_pad = Rect::new(
                    l.padding_box.x + l.scroll_offset.x,
                    l.padding_box.y + l.scroll_offset.y,
                    l.padding_box.width,
                    l.padding_box.height,
                );
                union_rect(scroll_pad, visible_pad)
            }
        }
    };
    let emit_color = |clip_rect: Rect, clip_radii: BorderRadii, clip_edge: BackgroundClip, out: &mut Vec<DisplayItem>| {
        let bottom = bs.background_images.len().saturating_sub(1);
        if attachment_at(bs, bottom) == BgAttachment::Local {
            if let Some((l, (_, scroll_pad, scroll_content))) = local_boxes {
                let lr = local_clip(clip_edge, l, scroll_pad, scroll_content);
                if lr.width > 0.0 && lr.height > 0.0 {
                    with_local_scroll(l, out, |out| {
                        out.push(DisplayItem::FillRect { rect: lr, color: bs.background_color, radii: BorderRadii::ZERO });
                    });
                }
                return;
            }
        }
        if clip_rect.width > 0.0 && clip_rect.height > 0.0 {
            out.push(DisplayItem::FillRect { rect: clip_rect, color: bs.background_color, radii: clip_radii });
        }
    };
    let emit_layer = |i: usize, clip_rect: Rect, clip_radii: BorderRadii, clip_edge: BackgroundClip, out: &mut Vec<DisplayItem>| {
        let origin_edge = bs.background_origins[i % bs.background_origins.len()];
        match attachment_at(bs, i) {
            BgAttachment::Fixed => {
                let origin = ctx.fixed_origin.unwrap_or_else(|| background_box(origin_edge).0);
                image_layer(Layers::background(bs), i, origin, clip_rect, clip_radii, out);
            }
            BgAttachment::Local if local_boxes.is_some() => {
                let (l, (scroll_border, scroll_pad, scroll_content)) = local_boxes.unwrap();
                let origin = match origin_edge {
                    BackgroundClip::BorderBox => scroll_border,
                    BackgroundClip::PaddingBox => scroll_pad,
                    BackgroundClip::ContentBox => scroll_content,
                };
                let clip = local_clip(clip_edge, l, scroll_pad, scroll_content);
                with_local_scroll(l, out, |out| {
                    image_layer(Layers::background(bs), i, origin, clip, BorderRadii::ZERO, out);
                });
            }
            _ => {
                let (origin, _) = background_box(origin_edge);
                image_layer(Layers::background(bs), i, origin, clip_rect, clip_radii, out);
            }
        }
    };

    let paint_edge = |edge, out: &mut Vec<DisplayItem>, draw: &mut dyn FnMut(Rect, BorderRadii, &mut Vec<DisplayItem>)| {
        let (cr, r) = background_box(edge);
        if let Some(shape) = crate::background_clip::elliptical_clip(bs, rect, cr) {
            out.push(DisplayItem::PushClipShape(shape));
            draw(cr, BorderRadii::ZERO, out);
            out.push(DisplayItem::PopClip);
        } else {
            draw(cr, r, out);
        }
    };
    if !has_special_bg_clip(bs) {
        if bs.background_color.a > 0 {
            let clip_edge = bs.background_clip();
            paint_edge(clip_edge, out, &mut |cr, r, out| emit_color(cr, r, clip_edge, out));
        }
        for i in (0..bs.background_images.len()).rev() {
            let clip_edge = bs.background_clips[i % bs.background_clips.len()];
            paint_edge(clip_edge, out, &mut |cr, r, out| emit_layer(i, cr, r, clip_edge, out));
        }
        return;
    }

    #[derive(Clone, Copy)]
    enum Entry {
        Color,
        Layer(usize),
    }
    let mut entries: Vec<(ExtBgClip, Entry)> = Vec::with_capacity(bs.background_images.len() + 1);
    if bs.background_color.a > 0 {
        let bottom = bs.background_images.len().saturating_sub(1);
        entries.push((ext_clip_at(bs, bottom), Entry::Color));
    }
    for i in (0..bs.background_images.len()).rev() {
        entries.push((ext_clip_at(bs, i), Entry::Layer(i)));
    }
    let outer = radii(style, rect);
    let mut cached_text: Option<(Vec<DisplayItem>, Option<Rect>)> = None;
    let mut idx = 0;
    while idx < entries.len() {
        let clip = entries[idx].0;
        let mut end = idx + 1;
        while end < entries.len() && entries[end].0 == clip {
            end += 1;
        }
        match clip {
            ExtBgClip::Box(edge) => {
                let (cr, r) = background_box(edge);
                for &(_, entry) in &entries[idx..end] {
                    match entry {
                        Entry::Color => emit_color(cr, r, edge, out),
                        Entry::Layer(i) => emit_layer(i, cr, r, edge, out),
                    }
                }
            }
            ExtBgClip::BorderArea | ExtBgClip::Text | ExtBgClip::BorderAreaText => {
                let mut mask_items: Vec<DisplayItem> = Vec::new();
                let mut bounds = rect;
                let mut has_mask = false;
                if matches!(clip, ExtBgClip::BorderArea | ExtBgClip::BorderAreaText) {
                    if let Some(bm) = border_area_mask_item(style, rect, outer) {
                        mask_items.push(bm);
                        has_mask = true;
                    }
                }
                if matches!(clip, ExtBgClip::Text | ExtBgClip::BorderAreaText) {
                    let (t_items, t_bounds) = cached_text.get_or_insert_with(|| {
                        ctx.text_clip.map(text_mask_items).unwrap_or_default()
                    });
                    if let Some(tb) = *t_bounds {
                        if !t_items.is_empty() {
                            mask_items.extend(t_items.iter().cloned());
                            bounds = union_rect(bounds, tb);
                            has_mask = true;
                        }
                    }
                }
                if has_mask && bounds.width > 0.0 && bounds.height > 0.0 {
                    // Use `BorderRadii::ZERO` on the masked content because the border-area mask
                    // itself already carries `outer` radii (avoiding double-antialiased corners).
                    let paint_rect = if clip == ExtBgClip::BorderArea { rect } else { bounds };
                    let mark = out.len();
                    out.push(DisplayItem::PushMask { bounds });
                    let inner = out.len();
                    for &(_, entry) in &entries[idx..end] {
                        match entry {
                            Entry::Color => emit_color(paint_rect, BorderRadii::ZERO, BackgroundClip::BorderBox, out),
                            Entry::Layer(i) => emit_layer(i, paint_rect, BorderRadii::ZERO, BackgroundClip::BorderBox, out),
                        }
                    }
                    if out.len() == inner {
                        out.truncate(mark);
                    } else {
                        out.push(DisplayItem::MaskSource { luminance: false });
                        out.extend(mask_items);
                        out.push(DisplayItem::PopMask);
                    }
                }
            }
        }
        idx = end;
    }
}

pub(crate) fn outer_shadows(style: &ComputedStyle, rect: Rect, outer: BorderRadii, out: &mut Vec<DisplayItem>) {
    for s in style.box_style.box_shadow.iter().rev().filter(|s| !s.inset) {
        if rect.width + 2.0 * s.spread <= 0.0 || rect.height + 2.0 * s.spread <= 0.0 {
            continue;
        }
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
}

pub(crate) fn inset_shadows(style: &ComputedStyle, rect: Rect, outer: BorderRadii, out: &mut Vec<DisplayItem>) {
    let bs = &style.box_style;
    let w = bs.border_width;
    let padding_rect = Rect::new(
        rect.x + w.left,
        rect.y + w.top,
        (rect.width - w.horizontal()).max(0.0),
        (rect.height - w.vertical()).max(0.0),
    );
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
}

/// Shadows, background and borders of a box or inline box fragment.
pub(crate) fn decor(
    style: &ComputedStyle,
    rect: Rect,
    content: Rect,
    skip_background: bool,
    is_root: bool,
    ctx: BgContext<'_>,
    out: &mut Vec<DisplayItem>,
) {
    if !visible(style) {
        return;
    }
    let bs = &style.box_style;
    let empty = rect.width <= 0.0 && rect.height <= 0.0;
    let outer = if empty { BorderRadii::ZERO } else { radii(style, rect) };
    // The first shadow in the list is the topmost. An empty box can still cast a spread shadow.
    outer_shadows(style, rect, outer, out);
    if empty {
        return;
    }
    // Filter Effects 2 §3: backdrop-filter on the root element has no backdrop to filter.
    if !is_root {
        backdrop_with_color(bs, rect, outer, style.inherited.color, out);
    }
    if !skip_background {
        paint_background(style, rect, content, ctx, out);
    }
    inset_shadows(style, rect, outer, out);
    let w = bs.border_width;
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

/// CSS Break 3 §5.4 (`box-decoration-break: slice`) for a multi-line inline fragment:
/// shadows are computed on the unbroken virtual strip and sliced at fragment breaks.
pub(crate) fn inline_decor_sliced(
    style: &ComputedStyle,
    rect: Rect,
    content: Rect,
    virt: Rect,
    is_first: bool,
    is_last: bool,
    ctx: BgContext<'_>,
    out: &mut Vec<DisplayItem>,
) {
    if !visible(style) {
        return;
    }
    let bs = &style.box_style;
    if rect.width <= 0.0 && rect.height <= 0.0 {
        return;
    }
    let x0 = if is_first { -1.0e6 } else { rect.x };
    let x1 = if is_last { 1.0e6 } else { rect.right() };
    let slice_clip = Rect::new(x0, -1.0e6, (x1 - x0).max(0.0), 2.0e6);
    let virt_outer = radii(style, virt);
    if bs.box_shadow.iter().any(|s| !s.inset) {
        out.push(DisplayItem::PushClip { rect: slice_clip, radii: BorderRadii::ZERO });
        outer_shadows(style, virt, virt_outer, out);
        out.push(DisplayItem::PopClip);
    }
    backdrop_with_color(bs, rect, radii(style, rect), style.inherited.color, out);
    let virtual_content = Rect::new(virt.x + content.x - rect.x, content.y,
        (virt.width - (rect.width - content.width)).max(0.0), content.height);
    let start = out.len();
    out.push(DisplayItem::PushClip { rect, radii: BorderRadii::ZERO });
    paint_background(style, virt, virtual_content, ctx, out);
    inset_shadows(style, virt, virt_outer, out);
    let w = bs.border_width;
    let widths = [w.top, w.right, w.bottom, w.left];
    if (0..4).any(|i| widths[i] > 0.0 && !matches!(bs.border_style[i], BorderStyle::None | BorderStyle::Hidden)
        && bs.border_color[i].a > 0) {
        out.push(DisplayItem::Border { rect: virt, widths: w, colors: bs.border_color, styles: bs.border_style, radii: virt_outer });
    }
    if out.len() == start + 1 { out.pop(); } else { out.push(DisplayItem::PopClip); }
}

pub(crate) fn has_outline(style: &ComputedStyle) -> bool {
    let bs = &style.box_style;
    bs.outline_width > 0.0 && bs.outline_color.a > 0 && visible(style)
        && !matches!(bs.outline_style, BorderStyle::None | BorderStyle::Hidden)
}

pub(crate) fn backdrop(bs: &BoxStyle, rect: Rect, radii: BorderRadii, out: &mut Vec<DisplayItem>) {
    backdrop_with_color(bs, rect, radii, Color::BLACK, out);
}

pub(crate) fn backdrop_with_color(bs: &BoxStyle, rect: Rect, radii: BorderRadii, color: Color, out: &mut Vec<DisplayItem>) {
    if let Some(css) = bs.ext.as_deref().and_then(|ext| ext.backdrop_filter_css.as_ref()).filter(|s| s.contains("url(")) {
        // Capture the backdrop as SourceGraphic inside the SVG filter. Clip its result,
        // including pixels generated by a flood outside the original source.
        out.push(DisplayItem::PushGroup { blend: makepad_web_types::BlendMode::Normal, isolate: false });
        out.push(DisplayItem::PushClip { rect, radii });
        out.push(DisplayItem::PushSvgFilter { bounds: rect, bbox: rect, svg: makepad_web_types::SvgHandle::DOC_DEFS,
            filter: css.clone(), current_color: color });
        out.push(DisplayItem::BackdropFilter { rect, radii: BorderRadii::ZERO, ops: vec![makepad_web_types::FilterOp::Blur(0.0)] });
        out.push(DisplayItem::PopFilter);
        out.push(DisplayItem::PopClip);
        out.push(DisplayItem::PopGroup);
    } else if !bs.backdrop_filter.is_empty() {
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
        decor(&style, Rect::new(0.0, 0.0, 44.0, 24.0), content, false, false, BgContext::default(), &mut items);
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

    #[test]
    fn degenerate_repeating_gradient_uses_last_stop_and_attachment_positions() {
        let g = Gradient {
            shape: GradientShape::Linear { angle_deg: 180.0 },
            repeating: true,
            stops: vec![
                GradientStopSpec { color: Color::rgb(255, 165, 0), pos: Some(LengthPercentage::Percent(50.0)), hint: None },
                GradientStopSpec { color: Color::rgb(0, 0, 255), pos: Some(LengthPercentage::Percent(50.0)), hint: None },
            ],
        };
        let mut style = ComputedStyle::default();
        style.box_style.background_images = vec![BackgroundImage::Gradient(g)];
        style.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::BackgroundAttachment, Some("fixed".into()));
        let rect = Rect::new(20.0, 30.0, 40.0, 40.0);
        let vp = Rect::new(0.0, 0.0, 200.0, 100.0);
        let mut items = Vec::new();
        paint_background(&style, rect, rect, BgContext { fixed_origin: Some(vp), local: None, text_clip: None }, &mut items);
        let [DisplayItem::FillGradient { rect: r, tile, fill, .. }] = items.as_slice() else {
            panic!("expected one fixed gradient item: {items:?}");
        };
        assert_eq!(*r, rect, "fixed background stays clipped to the element");
        assert_eq!(*tile, vp, "fixed background positions against the viewport");
        assert!(!fill.repeating && fill.stops.iter().all(|s| s.color == Color::rgb(0, 0, 255)),
            "CSS Images 4 §3.6: zero-period repeating gradient paints the last stop color");
    }
}
