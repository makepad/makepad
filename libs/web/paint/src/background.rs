#![forbid(unsafe_code)]
//! Box backgrounds, gradient tiles, borders, shadows and outlines.

use crate::background_clip::{border_area_mask_item, ext_clip_at, has_special_bg_clip, ExtBgClip, TextMask};
use crate::painter::visible;
use makepad_web_css::{
    BackgroundClip, BackgroundImage, BackgroundPosition, BackgroundRepeat, BackgroundSize, BgPicture, BoxStyle, ComputedStyle,
    CrossFade, Direction, Display, FlexWrap, LengthPercentage, MaskStyle, PropId, RepeatAxis,
};
use crate::software::software_fx::filter_fn;
use makepad_web_types::{BlendMode, BorderRadii, BorderStyle, Color, DisplayItem, EdgeSizes, FillGradientData, FillImageData, PictureRef, Point, Rect, ScrollId, Size};

#[path = "background_fade.rs"]
mod fade;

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
    /// The text mask for `background-clip: text` / `border-area text`, emitted by whoever holds
    /// the list's text (see [`crate::painter::bg_context`]).
    pub text_mask: Option<&'a TextMask>,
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

pub(super) fn union_rect(a: Rect, b: Rect) -> Rect {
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
    let r = &style.box_style.paint.border_radius;
    let vertical = style.box_style.ext.as_deref().and_then(|e| e.border_radius_v.as_ref()).unwrap_or(r);
    let mut v = [0.0f32; 4];
    for ((out, len), other) in v.iter_mut().zip(r).zip(vertical) {
        // A corner with either radius zero is square (CSS Backgrounds 3 §4.1).
        if other.resolve(rect.height) > 0.0 {
            *out = len.resolve(rect.width).max(0.0);
        }
    }
    // Corners that would overlap shrink together.
    BorderRadii { tl: v[0], tr: v[1], br: v[2], bl: v[3] }.fit(rect.width, rect.height)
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
    /// The computed image list as text, when the style keeps one: it names `filter()` layers.
    extra_css: Option<&'a str>,
    current_color: Color,
    /// `image-rendering: pixelated | crisp-edges` on the box.
    pixelated: bool,
}

impl<'a> Layers<'a> {
    pub(crate) fn background(bs: &'a BoxStyle) -> Self {
        Self {
            images: &bs.paint.background_images, pictures: &bs.paint.background_pictures, sizes: &bs.paint.background_sizes,
            fades: bs.ext.as_deref().and_then(|e| e.bg_cross_fades.as_deref()).unwrap_or_default(),
            positions: &bs.paint.background_positions, repeats: &bs.paint.background_repeats,
            extra_css: bs.ext.as_deref().and_then(|e| e.extra(PropId::BackgroundImage)),
            current_color: Color::BLACK, pixelated: false,
        }
    }

    pub(crate) fn mask(m: &'a MaskStyle) -> Self {
        Self {
            images: &m.images, fades: &[], pictures: &m.pictures, sizes: &m.sizes, positions: &m.positions, repeats: &m.repeats,
            extra_css: None, current_color: Color::BLACK, pixelated: false,
        }
    }

    /// The layers of `style`'s box: `currentcolor` and `image-rendering` come from it, and a
    /// mask's image list text (`mask-image`) from its box extras.
    pub(crate) fn styled(mut self, style: &'a ComputedStyle, mask: bool) -> Self {
        self.current_color = style.inherited.color;
        self.pixelated = crate::painter_box::pixelated(style);
        if mask {
            self.extra_css = style.box_style.ext.as_deref().and_then(|e| e.extra(PropId::MaskImage));
        }
        self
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

/// One display item per layer, regardless of how many tiles it paints.
pub(crate) fn image_layer(bs: Layers, i: usize, origin: Rect, rect: Rect, radii: BorderRadii, out: &mut Vec<DisplayItem>) {
    if rect.width <= 0.0 || rect.height <= 0.0 { return; }
    if let Some(Some(fade)) = bs.fades.get(i) {
        if let Some((tile, pitch)) = layer_tile(bs, i, origin, None) {
            if fade::fade_layer(fade, tile, pitch, rect, radii, out) { return; }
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
            DisplayItem::from(FillGradientData { rect, radii, tile, pitch, fill })
        }
        BackgroundImage::Url(_) => {
            let Some(Some(bg)) = bs.pictures.get(i) else { return };
            if bg.natural.width <= 0.0 || bg.natural.height <= 0.0 { return; }
            let Some((tile, pitch)) = layer_tile(bs, i, origin, Some(bg.natural)) else { return };
            DisplayItem::from(FillImageData { rect, radii, tile, pitch, picture: bg.picture })
        }
        BackgroundImage::None => return,
    };
    let pixelated = bs.pixelated && matches!(&item, DisplayItem::FillImage(f) if matches!(f.picture, PictureRef::Image(_)));
    if pixelated {
        out.push(DisplayItem::SetImageRendering { pixelated: true });
    }
    match bs.extra_css.and_then(|css| filter_fn::layer_filters(css, i)) {
        Some(filters) => filter_fn::push_filtered(item, &filters, bs.current_color, out),
        None => out.push(item),
    }
    if pixelated {
        out.push(DisplayItem::SetImageRendering { pixelated: false });
    }
}

fn blend_mode_at(bs: &BoxStyle, i: usize) -> BlendMode {
    let Some(list) = bs.ext.as_deref().and_then(|e| e.extra(PropId::BackgroundBlendMode)) else {
        return BlendMode::Normal;
    };
    match list.split(',').cycle().nth(i).map(str::trim) {
        Some("multiply") => BlendMode::Multiply, Some("screen") => BlendMode::Screen,
        Some("overlay") => BlendMode::Overlay, Some("darken") => BlendMode::Darken,
        Some("lighten") => BlendMode::Lighten, Some("color-dodge") => BlendMode::ColorDodge,
        Some("color-burn") => BlendMode::ColorBurn, Some("hard-light") => BlendMode::HardLight,
        Some("soft-light") => BlendMode::SoftLight, Some("difference") => BlendMode::Difference,
        Some("exclusion") => BlendMode::Exclusion, Some("hue") => BlendMode::Hue,
        Some("saturation") => BlendMode::Saturation, Some("color") => BlendMode::Color,
        Some("luminosity") => BlendMode::Luminosity, _ => BlendMode::Normal,
    }
}

pub(crate) fn has_bg_blend(bs: &BoxStyle) -> bool {
    bs.ext.as_deref().and_then(|e| e.extra(PropId::BackgroundBlendMode)).is_some()
        && (0..bs.paint.background_images.len()).any(|i| blend_mode_at(bs, i) != BlendMode::Normal)
}

fn group(out: &mut Vec<DisplayItem>, blend: BlendMode, isolate: bool, paint: impl FnOnce(&mut Vec<DisplayItem>)) {
    if isolate || blend != BlendMode::Normal {
        out.push(DisplayItem::PushGroup { blend, isolate });
        paint(out);
        out.push(DisplayItem::PopGroup);
    } else {
        paint(out);
    }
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
    let blended = has_bg_blend(bs);
    group(out, BlendMode::Normal, blended, |out| {
        if (include_color || blended) && bs.paint.background_color.a > 0 {
            out.push(DisplayItem::FillRect { rect: canvas, color: bs.paint.background_color, radii: BorderRadii::ZERO });
        }
        for i in (0..bs.paint.background_images.len()).rev() {
            let origin = if attachment_at(bs, i) == BgAttachment::Fixed {
                viewport_origin
            } else {
                layer_box(&root.style, *bs.paint.background_origins.at(i), root.border_box, root.content_box).0
            };
            group(out, blend_mode_at(bs, i), false, |out| image_layer(Layers::background(bs).styled(&src.style, false), i, origin, canvas, BorderRadii::ZERO, out));
        }
    });
}

/// Background color and image layers only, positioned relative to `rect`/`content`.
pub(crate) fn paint_background(style: &ComputedStyle, rect: Rect, content: Rect, ctx: BgContext<'_>, out: &mut Vec<DisplayItem>) {
    group(out, BlendMode::Normal, has_bg_blend(&style.box_style), |out| {
        background_layers(style, rect, content, ctx, out)
    });
}

fn background_layers(style: &ComputedStyle, rect: Rect, content: Rect, ctx: BgContext<'_>, out: &mut Vec<DisplayItem>) {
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
        let bottom = bs.paint.background_images.len().saturating_sub(1);
        if attachment_at(bs, bottom) == BgAttachment::Local {
            if let Some((l, (_, scroll_pad, scroll_content))) = local_boxes {
                let lr = local_clip(clip_edge, l, scroll_pad, scroll_content);
                if lr.width > 0.0 && lr.height > 0.0 {
                    with_local_scroll(l, out, |out| {
                        out.push(DisplayItem::FillRect { rect: lr, color: bs.paint.background_color, radii: BorderRadii::ZERO });
                    });
                }
                return;
            }
        }
        if clip_rect.width > 0.0 && clip_rect.height > 0.0 {
            out.push(DisplayItem::FillRect { rect: clip_rect, color: bs.paint.background_color, radii: clip_radii });
        }
    };
    let emit_layer = |i: usize, clip_rect: Rect, clip_radii: BorderRadii, clip_edge: BackgroundClip, out: &mut Vec<DisplayItem>| {
        let origin_edge = *bs.paint.background_origins.at(i);
        match attachment_at(bs, i) {
            BgAttachment::Fixed => {
                let origin = ctx.fixed_origin.unwrap_or_else(|| background_box(origin_edge).0);
                image_layer(Layers::background(bs).styled(style, false), i, origin, clip_rect, clip_radii, out);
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
                    image_layer(Layers::background(bs).styled(style, false), i, origin, clip, BorderRadii::ZERO, out);
                });
            }
            _ => {
                let (origin, _) = background_box(origin_edge);
                image_layer(Layers::background(bs).styled(style, false), i, origin, clip_rect, clip_radii, out);
            }
        }
    };

    let paint_edge = |edge, out: &mut Vec<DisplayItem>, draw: &mut dyn FnMut(Rect, BorderRadii, &mut Vec<DisplayItem>)| {
        let (cr, r) = background_box(edge);
        if let Some(shape) = crate::background_clip::elliptical_clip(bs, rect, cr) {
            out.push(DisplayItem::push_clip_shape(shape));
            draw(cr, BorderRadii::ZERO, out);
            out.push(DisplayItem::PopClip);
        } else {
            draw(cr, r, out);
        }
    };
    if !has_special_bg_clip(bs) {
        if bs.paint.background_color.a > 0 {
            let clip_edge = bs.background_clip();
            paint_edge(clip_edge, out, &mut |cr, r, out| emit_color(cr, r, clip_edge, out));
        }
        for i in (0..bs.paint.background_images.len()).rev() {
            let clip_edge = *bs.paint.background_clips.at(i);
            group(out, blend_mode_at(bs, i), false, |out| paint_edge(clip_edge, out, &mut |cr, r, out| emit_layer(i, cr, r, clip_edge, out)));
        }
        return;
    }

    #[derive(Clone, Copy)]
    enum Entry {
        Color,
        Layer(usize),
    }
    let mut entries: Vec<(ExtBgClip, Entry)> = Vec::with_capacity(bs.paint.background_images.len() + 1);
    if bs.paint.background_color.a > 0 {
        let bottom = bs.paint.background_images.len().saturating_sub(1);
        entries.push((ext_clip_at(bs, bottom), Entry::Color));
    }
    for i in (0..bs.paint.background_images.len()).rev() {
        entries.push((ext_clip_at(bs, i), Entry::Layer(i)));
    }
    let outer = radii(style, rect);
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
                        Entry::Layer(i) => group(out, blend_mode_at(bs, i), false, |out| emit_layer(i, cr, r, edge, out)),
                    }
                }
            }
            ExtBgClip::BorderArea | ExtBgClip::Text | ExtBgClip::BorderAreaText => {
                let mut mask_items: Vec<DisplayItem> = Vec::new();
                let mut bounds = rect;
                let mut has_mask = false;
                if matches!(clip, ExtBgClip::BorderArea | ExtBgClip::BorderAreaText) {
                    if let Some(shape) = crate::border_shape::Shaped::of(style, rect, content) {
                        shape.border(Color::BLACK, &mut mask_items);
                        has_mask = !mask_items.is_empty();
                        if has_mask {
                            bounds = union_rect(bounds, shape.border_bounds());
                        }
                    } else if let Some(shape) = crate::corner_shape::Shaped::of(style, rect) {
                        let w = bs.border_width;
                        shape.border([0.0; 4], [w.top, w.right, w.bottom, w.left], [Color::BLACK; 4], bs.paint.border_style, &mut mask_items);
                        has_mask = !mask_items.is_empty();
                    } else if let Some(bm) = border_area_mask_item(style, rect, outer) {
                        mask_items.push(bm);
                        has_mask = true;
                    }
                }
                if matches!(clip, ExtBgClip::Text | ExtBgClip::BorderAreaText) {
                    if let Some((t_items, Some(tb))) = ctx.text_mask {
                        if !t_items.is_empty() {
                            mask_items.extend(t_items.iter().cloned());
                            bounds = union_rect(bounds, *tb);
                            has_mask = true;
                        }
                    }
                }
                if has_mask && bounds.width > 0.0 && bounds.height > 0.0 {
                    // Use `BorderRadii::ZERO` on the masked content because the border-area mask
                    // itself already carries `outer` radii (avoiding double-antialiased corners).
                    let paint_rect = bounds;
                    let masked = |entries: &[(ExtBgClip, Entry)], blend_inside: bool, out: &mut Vec<DisplayItem>| {
                        out.push(DisplayItem::PushMask { bounds });
                        for &(_, entry) in entries {
                            match entry {
                                Entry::Color => emit_color(paint_rect, BorderRadii::ZERO, BackgroundClip::BorderBox, out),
                                Entry::Layer(i) => {
                                    let mode = if blend_inside { blend_mode_at(bs, i) } else { BlendMode::Normal };
                                    group(out, mode, false, |out| emit_layer(i, paint_rect, BorderRadii::ZERO, BackgroundClip::BorderBox, out));
                                }
                            }
                        }
                        out.push(DisplayItem::MaskSource { luminance: false });
                        out.extend(mask_items.iter().cloned());
                        out.push(DisplayItem::PopMask);
                    };
                    // A shared bottom mask preserves edge coverage. Higher blended layers
                    // must see the already-painted backdrop when their mask is composited.
                    let mut start = idx;
                    if idx > 0 {
                        for k in idx..end {
                            if let Entry::Layer(i) = entries[k].1 {
                                let mode = blend_mode_at(bs, i);
                                if mode != BlendMode::Normal {
                                    if start < k { masked(&entries[start..k], false, out); }
                                    group(out, mode, false, |out| masked(&entries[k..=k], false, out));
                                    start = k + 1;
                                }
                            }
                        }
                    }
                    if start < end { masked(&entries[start..end], idx == 0, out); }
                }
            }
        }
        idx = end;
    }
}

#[path = "background_decor.rs"]
mod bg_decor;
pub(crate) use bg_decor::*;

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::{BackgroundPosition, BackgroundRepeat, Gradient, GradientShape, GradientStopSpec, LengthOrAuto};
    use makepad_web_types::Color;

    #[test]
    fn image_layers_size_and_tile_by_backgrounds_3() {
        use makepad_web_css::{BgPicture, BackgroundSize::*, RepeatAxis::*};
        use makepad_web_types::{FillImageData, ImageHandle, PictureRef};
        let mut style = ComputedStyle::default();
        let bs = &mut style.box_style;
        let picture = PictureRef::Image(ImageHandle(1));
        bs.paint_mut().background_images.push(BackgroundImage::Url("a.png".into()));
        bs.paint_mut().background_pictures.push(Some(BgPicture { picture, natural: Size::new(4.0, 2.0) }));
        bs.paint_mut().background_positions = vec![BackgroundPosition { x: LengthPercentage::Percent(100.0), y: LengthPercentage::Percent(0.0) }].into();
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
            bs.paint_mut().background_sizes = vec![size].into();
            bs.paint_mut().background_repeats = vec![BackgroundRepeat { x: rx, y: ry }].into();
            let mut items = Vec::new();
            image_layer(Layers::background(bs), 0, rect, rect, BorderRadii::ZERO, &mut items);
            assert_eq!(items, [DisplayItem::from(FillImageData {
                rect, radii: BorderRadii::ZERO, tile: Rect::new(x, 2., w, h), pitch: Size::new(dx, dy), picture,
            })], "{rx:?}/{ry:?} {:?}", bs.paint.background_sizes[0]);
        }
    }

    #[test]
    fn a_corner_with_either_radius_zero_is_square() {
        let mut style = ComputedStyle::default();
        style.box_style.paint_mut().border_radius = std::array::from_fn(|_| LengthPercentage::Px(25.0));
        let mut vertical = style.box_style.paint.border_radius.clone();
        vertical[0] = LengthPercentage::Px(0.0);
        style.box_style.ext.get_or_insert_with(Default::default).border_radius_v = Some(vertical);
        let used = radii(&style, Rect::new(0.0, 0.0, 200.0, 100.0));
        assert_eq!((used.tl, used.tr), (0.0, 25.0));
    }

    #[test]
    fn rounded_shadow_meets_the_background_without_a_halo() {
        use crate::{rasterize_display_list, SoftwareResources};
        use makepad_web_types::DisplayList;
        let mut style = ComputedStyle::default();
        let paint = style.box_style.paint_mut();
        paint.border_radius = std::array::from_fn(|_| LengthPercentage::Percent(50.0));
        paint.box_shadow.push(makepad_web_css::BoxShadow {
            offset_x: 0.0, offset_y: 0.0, blur: 0.0, spread: 5.0, color: Color::BLACK, inset: false,
        });
        for width in [16.0, 24.0] {
            let rect = Rect::new(6.0, 6.0, width, 16.0);
            let draw = |style: &ComputedStyle| {
                let mut list = DisplayList::new(Size::new(36.0, 28.0), Size::ZERO, Color::WHITE);
                decor(style, rect, rect, false, false, BgContext::default(), &mut list.items);
                rasterize_display_list(&list, &SoftwareResources::default())
            };
            style.box_style.paint_mut().background_color = Color::rgb(0, 128, 0);
            let opaque = draw(&style);
            for y in 6..22 {
                for x in 6..6 + width as u32 {
                    let p = opaque.pixel(x, y);
                    assert_eq!((p.r, p.b), (0, 0), "background and shadow cover the arc at {x},{y}");
                }
            }
            style.box_style.paint_mut().background_color = Color::rgba(0, 128, 0, 128);
            let translucent = draw(&style);
            assert_eq!(translucent.pixel(14, 14), Color::rgb(127, 191, 127));
        }
    }

    #[test]
    fn fill_image_samples_bilinear_per_tile() {
        use crate::{rasterize_display_list, RgbaFramebuffer, SoftwareResources};
        use makepad_web_types::{DisplayList, FillImageData, ImageHandle, PictureRef, SvgHandle};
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
            items: vec![DisplayItem::from(FillImageData {
                rect: Rect::new(0.0, 0.0, 6.0, 1.0), radii: BorderRadii::ZERO, tile: Rect::new(0.0, 0.0, 3.0, 1.0),
                pitch: Size::new(3.0, 0.0), picture,
            })],
            ..Default::default()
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
        bs.paint_mut().background_color = Color::WHITE;
        bs.paint_mut().background_images = vec![gradient(Color::BLACK), BackgroundImage::None, gradient(Color::WHITE)];
        bs.paint_mut().background_clips = vec![BackgroundClip::PaddingBox, BackgroundClip::BorderBox, BackgroundClip::ContentBox].into();
        bs.paint_mut().background_origins = vec![BackgroundClip::ContentBox, BackgroundClip::BorderBox].into();
        bs.paint_mut().background_sizes = vec![
            BackgroundSize::Explicit(LengthOrAuto::px(10.0), LengthOrAuto::Auto),
            BackgroundSize::Auto, BackgroundSize::Contain,
        ].into();
        bs.paint_mut().background_positions = vec![BackgroundPosition {
            x: LengthPercentage::Percent(50.0), y: LengthPercentage::ZERO,
        }].into();
        bs.paint_mut().background_repeats = vec![BackgroundRepeat { x: RepeatAxis::Repeat, y: RepeatAxis::NoRepeat }].into();
        let content = Rect::new(6.0, 6.0, 32.0, 12.0);
        let mut items = Vec::new();
        decor(&style, Rect::new(0.0, 0.0, 44.0, 24.0), content, false, false, BgContext::default(), &mut items);
        assert!(matches!(items[0], DisplayItem::FillRect { rect, .. } if rect == content), "bottom layer clips the color");
        assert!(matches!(&items[1], DisplayItem::FillGradient(g)
            if g.rect == content && g.tile == content && g.fill.stops[0].color == Color::WHITE),
            "bottom gradient uses the cyclic content-box origin");
        let DisplayItem::FillGradient(g) = &items[2] else { panic!("expected the top layer") };
        assert_eq!(g.rect, Rect::new(2.0, 2.0, 40.0, 20.0), "one item covers the layer's padding-box clip");
        assert_eq!(g.tile, Rect::new(17.0, 6.0, 10.0, 12.0), "the tile sits at 50% of the content-box origin");
        assert_eq!(g.pitch, Size::new(10.0, 0.0), "repeat-x wraps by the tile width; no-repeat on y");
        assert_eq!(g.fill.stops[0].color, Color::BLACK);
        assert!((g.fill.stops[0].offset - 0.5).abs() < 1e-5, "stop lengths resolve against a tile");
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
        style.box_style.paint_mut().background_images = vec![BackgroundImage::Gradient(g)];
        style.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::BackgroundAttachment, Some("fixed".into()));
        let rect = Rect::new(20.0, 30.0, 40.0, 40.0);
        let vp = Rect::new(0.0, 0.0, 200.0, 100.0);
        let mut items = Vec::new();
        paint_background(&style, rect, rect, BgContext { fixed_origin: Some(vp), local: None, text_mask: None }, &mut items);
        let [DisplayItem::FillGradient(g)] = items.as_slice() else {
            panic!("expected one fixed gradient item: {items:?}");
        };
        assert_eq!(g.rect, rect, "fixed background stays clipped to the element");
        assert_eq!(g.tile, vp, "fixed background positions against the viewport");
        assert!(!g.fill.repeating && g.fill.stops.iter().all(|s| s.color == Color::rgb(0, 0, 255)),
            "CSS Images 4 §3.6: zero-period repeating gradient paints the last stop color");
    }

    /// A `local` background's positioning area is the scrollable overflow area, which grows
    /// toward the start of a reversed axis: leftward in RTL or a row-reverse flex box (the two
    /// cancel), upward in a column-reverse one.
    #[test]
    fn background_attachment_local_rtl_and_flex_reverse_scroll_origin() {
        use makepad_web_css::FlexDirection;
        let boxes = |direction: Direction, display: Display, flex: FlexDirection, overflow: Rect| {
            let mut style = ComputedStyle::default();
            std::sync::Arc::make_mut(&mut style.inherited).direction = direction;
            style.box_style.display = display;
            style.box_style.flex_direction = flex;
            style.box_style.border_width = EdgeSizes::all(5.0);
            local_scroll_boxes(&style, LocalScroll {
                scroll_id: ScrollId(1), scroll_offset: Point::ZERO, padding_box: Rect::new(0.0, 0.0, 100.0, 100.0),
                padding_radii: BorderRadii::ZERO, overflow_rect: overflow, content_box: Rect::new(10.0, 10.0, 80.0, 80.0),
            })
        };
        let (ltr, rtl) = (Direction::Ltr, Direction::Rtl);
        let (block, flex) = (Display::Block, Display::Flex);
        let right = Rect::new(0.0, 0.0, 200.0, 100.0);
        let left = Rect::new(-100.0, 0.0, 200.0, 100.0);
        let (border, pad, content) = boxes(ltr, block, FlexDirection::Row, right);
        assert_eq!((pad, content, border), (right, Rect::new(10.0, 10.0, 180.0, 80.0), Rect::new(-5.0, -5.0, 210.0, 110.0)),
            "LTR overflow grows to the right; padding and border wrap the scrolled area");
        assert_eq!(boxes(rtl, block, FlexDirection::Row, left).1, left, "RTL overflow grows to the left");
        assert_eq!(boxes(rtl, block, FlexDirection::Row, left).2, Rect::new(-90.0, 10.0, 180.0, 80.0), "the content box follows it");
        assert_eq!(boxes(ltr, flex, FlexDirection::RowReverse, left).1, left, "row-reverse starts at the right like RTL");
        assert_eq!(boxes(rtl, flex, FlexDirection::RowReverse, right).1, right, "RTL and row-reverse cancel");
        assert_eq!(boxes(rtl, block, FlexDirection::RowReverse, right).1, Rect::new(0.0, 0.0, 100.0, 100.0),
            "row-reverse only reverses a flex box: RTL ignores overflow to the right");
        let up = Rect::new(0.0, -100.0, 100.0, 200.0);
        assert_eq!(boxes(ltr, flex, FlexDirection::ColumnReverse, up).1, up, "column-reverse overflow grows upward");
    }
}
