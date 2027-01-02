#![forbid(unsafe_code)]
//! The CSS `filter(<image>, <filter-value-list>)` image function (Filter Effects 1 §9) for
//! background and mask image layers.
//!
//! The style keeps the unwrapped inner image of a `filter()` layer as that layer's image and
//! the computed image list, `filter(...)` text included, as the property's extra value. A
//! filtered layer is drawn with existing items only, so it works on every backend: its fill
//! (`FillGradient` / `FillImage`) is wrapped in a `PushFilter` (or `PushSvgFilter` when the
//! chain names `url()` references) at the tile size it is drawn at, so the filter applies after
//! the image is scaled. Pointwise chains filter the whole tiled layer at once. A chain that
//! moves or spreads pixels (`blur`, `drop-shadow`, `url()`) filters each visible tile on its
//! own, clipped to that tile, as the filtered image keeps the input image's size.
//!
//! Cost: O(1) items per layer, or five per visible tile for spreading chains; past
//! `MAX_SEPARATE_TILES` tiles the whole layer is filtered at once (one layer, its seams blurred
//! together) rather than emitting an unbounded list.

use makepad_svg::filter::{parse_filter_list, CssFilterOp, SvgFilterStep};
use makepad_web_css::Filter;
use makepad_web_types::{BorderRadii, Color, DisplayItem, PushFilterData, Rect, Size, SvgFilterData, SvgHandle};

/// Tiles filtered one by one before a spreading chain filters the whole layer instead.
const MAX_SEPARATE_TILES: usize = 256;

/// The top-level comma-separated parts of `s`, trimmed; commas inside parentheses or quotes
/// do not split.
fn split_top(s: &str) -> Vec<&str> {
    let (mut parts, mut depth, mut quote, mut start) = (Vec::new(), 0usize, None, 0usize);
    for (i, c) in s.char_indices() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, ',') if depth == 0 => {
                parts.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(s[start..].trim());
    parts
}

/// The argument text of `s` when it is the whole function call `name(...)`, ASCII
/// case-insensitive.
fn call<'s>(s: &'s str, name: &str) -> Option<&'s str> {
    let open = s.find('(')?;
    if !s[..open].trim().eq_ignore_ascii_case(name) || !s.ends_with(')') {
        return None;
    }
    Some(&s[open + 1..s.len() - 1])
}

/// The filter chain of image layer `i` of the computed image list `css`, applied innermost
/// first and joined by spaces; `None` when that layer is not a `filter()` image.
pub(crate) fn layer_filters(css: &str, i: usize) -> Option<String> {
    let mut image = *split_top(css).get(i)?;
    let mut chains = Vec::new();
    while let Some(args) = call(image, "filter") {
        let parts = split_top(args);
        let (inner, filters) = (parts.first()?, parts.get(1..).unwrap_or_default().join(", "));
        chains.push(filters);
        image = inner;
    }
    if chains.is_empty() {
        return None;
    }
    chains.reverse();
    Some(chains.join(" ").trim().to_owned())
}

fn css_filter(op: CssFilterOp) -> Filter {
    match op {
        CssFilterOp::Blur(v) => Filter::Blur(v),
        CssFilterOp::Brightness(v) => Filter::Brightness(v),
        CssFilterOp::Contrast(v) => Filter::Contrast(v),
        CssFilterOp::Grayscale(v) => Filter::Grayscale(v),
        CssFilterOp::Invert(v) => Filter::Invert(v),
        CssFilterOp::Opacity(v) => Filter::Opacity(v),
        CssFilterOp::Saturate(v) => Filter::Saturate(v),
        CssFilterOp::Sepia(v) => Filter::Sepia(v),
        CssFilterOp::HueRotate(v) => Filter::HueRotate(v),
        CssFilterOp::DropShadow { x, y, blur, color: (r, g, b, a) } => {
            let to8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            Filter::DropShadow { x, y, blur, color: Color::rgba(to8(r), to8(g), to8(b), to8(a)) }
        }
    }
}

/// The geometry of a background fill: its painted rectangle and corners, one tile, its pitch.
fn fill_geometry(item: &DisplayItem) -> Option<(Rect, BorderRadii, Rect, Size)> {
    match item {
        DisplayItem::FillGradient(g) => Some((g.rect, g.radii, g.tile, g.pitch)),
        DisplayItem::FillImage(f) => Some((f.rect, f.radii, f.tile, f.pitch)),
        _ => None,
    }
}

/// `item` painting only the one tile `t`.
fn single_tile(item: &DisplayItem, t: Rect) -> DisplayItem {
    let mut one = item.clone();
    match &mut one {
        DisplayItem::FillGradient(g) => (g.rect, g.radii, g.tile, g.pitch) = (t, BorderRadii::ZERO, t, Size::ZERO),
        DisplayItem::FillImage(f) => (f.rect, f.radii, f.tile, f.pitch) = (t, BorderRadii::ZERO, t, Size::ZERO),
        _ => {}
    }
    one
}

/// The tile origins along one axis that reach `[lo, hi)`: one when the axis does not repeat.
fn tile_starts(start: f32, size: f32, pitch: f32, lo: f32, hi: f32) -> Vec<f32> {
    if !(pitch > 0.0) || !pitch.is_finite() {
        return vec![start];
    }
    let first = ((lo - start - size) / pitch).floor() + 1.0;
    let last = ((hi - start) / pitch).ceil() - 1.0;
    let count = (last - first + 1.0).max(0.0);
    if count > MAX_SEPARATE_TILES as f32 {
        return Vec::new();
    }
    (0..count as usize).map(|k| start + (first + k as f32) * pitch).collect()
}

/// Pushes the background fill `item` filtered by the `filter()` chain `filters` (computed
/// CSS, `currentcolor` resolving to `current`).
pub(crate) fn push_filtered(item: DisplayItem, filters: &str, current: Color, out: &mut Vec<DisplayItem>) {
    let Some((rect, radii, tile, pitch)) = fill_geometry(&item) else { return out.push(item) };
    let cur = (current.r as f32 / 255.0, current.g as f32 / 255.0, current.b as f32 / 255.0, current.a as f32 / 255.0);
    let steps = parse_filter_list(filters, cur);
    if steps.is_empty() {
        return out.push(item);
    }
    let references = steps.iter().any(|s| !matches!(s, SvgFilterStep::Css { .. }));
    let css: Vec<Filter> = steps.iter().filter_map(|s| match s {
        SvgFilterStep::Css { op, .. } => Some(css_filter(*op)),
        _ => None,
    }).collect();
    let spreads = references || css.iter().any(|f| matches!(f, Filter::Blur(_) | Filter::DropShadow { .. }));
    let ops = crate::effects::filter_ops(&css);
    let push = |bounds: Rect| if references {
        DisplayItem::from(SvgFilterData { bounds, bbox: bounds, svg: SvgHandle::DOC_DEFS, filter: filters.to_owned(), current_color: current })
    } else {
        DisplayItem::from(PushFilterData { bounds, ops: ops.clone() })
    };
    let xs = tile_starts(tile.x, tile.width, pitch.width, rect.x, rect.right());
    let ys = tile_starts(tile.y, tile.height, pitch.height, rect.y, rect.bottom());
    if !spreads || xs.is_empty() || ys.is_empty() || xs.len() * ys.len() > MAX_SEPARATE_TILES {
        out.extend([push(rect), item, DisplayItem::PopFilter]);
        return;
    }
    out.push(DisplayItem::PushClip { rect, radii });
    for &y in &ys {
        for &x in &xs {
            let t = Rect::new(x, y, tile.width, tile.height);
            if t.right() <= rect.x || t.x >= rect.right() || t.bottom() <= rect.y || t.y >= rect.bottom() {
                continue;
            }
            out.extend([DisplayItem::PushClip { rect: t, radii: BorderRadii::ZERO }, push(t), single_tile(&item, t),
                DisplayItem::PopFilter, DisplayItem::PopClip]);
        }
    }
    out.push(DisplayItem::PopClip);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_filters_unwraps_nested_filter_images_per_layer() {
        let css = "url(\"a.png\"), filter(filter(linear-gradient(rgb(255, 0, 0), rgb(0, 0, 255)), invert(1)), blur(2px) sepia(1))";
        assert_eq!(layer_filters(css, 0), None, "a plain url() layer has no filter");
        assert_eq!(layer_filters(css, 1).as_deref(), Some("invert(1) blur(2px) sepia(1)"), "innermost chain first");
        assert_eq!(layer_filters(css, 2), None, "past the last layer");
        assert_eq!(layer_filters("FILTER(url(x), drop-shadow(rgb(0, 128, 0) 50px 0px 0px))", 0).as_deref(),
            Some("drop-shadow(rgb(0, 128, 0) 50px 0px 0px)"), "commas in a color stay in the chain");
    }

    #[test]
    fn spreading_chains_filter_each_visible_tile_on_its_own() {
        assert_eq!(tile_starts(5.0, 10.0, 0.0, 0.0, 100.0), vec![5.0], "no repeat: the one tile");
        assert_eq!(tile_starts(5.0, 10.0, 20.0, 0.0, 50.0), vec![5.0, 25.0, 45.0], "tiles reaching [0, 50)");
        assert!(tile_starts(0.0, 1.0, 1.0, 0.0, 1.0e6).is_empty(), "too many tiles fall back to the whole layer");
    }

    /// `filter(linear-gradient(red, red), ...)` end to end: the style's computed image list
    /// names the chain, the painter wraps the gradient fill, the rasterizer filters it.
    #[test]
    fn filter_css_image_function_applies_filter_to_gradient_layer() {
        use crate::background::{paint_background, BgContext};
        use crate::{rasterize_display_list, SoftwareResources};
        use makepad_web_css::{
            BackgroundImage, BackgroundRepeat, BackgroundSize, ComputedStyle, Gradient, GradientShape, GradientStopSpec,
            LengthOrAuto, PropId, RepeatAxis,
        };
        use makepad_web_types::DisplayList;
        let red = GradientStopSpec { color: Color::rgb(255, 0, 0), pos: None, hint: None };
        let paint = |css: &str, size: Option<f32>| {
            let mut style = ComputedStyle::default();
            let bs = &mut style.box_style;
            bs.paint_mut().background_images = vec![BackgroundImage::Gradient(Gradient {
                shape: GradientShape::Linear { angle_deg: 180.0 }, repeating: false, stops: vec![red.clone(), red.clone()],
            })];
            if let Some(w) = size {
                bs.paint_mut().background_sizes = vec![BackgroundSize::Explicit(LengthOrAuto::px(w), LengthOrAuto::px(8.0))].into();
                bs.paint_mut().background_repeats = vec![BackgroundRepeat { x: RepeatAxis::NoRepeat, y: RepeatAxis::NoRepeat }].into();
            }
            bs.ext.get_or_insert_with(Default::default).set_extra(PropId::BackgroundImage, Some(css.into()));
            let rect = Rect::new(0.0, 0.0, 8.0, 8.0);
            let mut items = Vec::new();
            paint_background(&style, rect, rect, BgContext { fixed_origin: None, local: None, text_mask: None }, &mut items);
            let list = DisplayList { viewport: Size::new(8.0, 8.0), background: Color::WHITE, content_size: Size::ZERO, items: items.clone(), ..Default::default() };
            (items, rasterize_display_list(&list, &SoftwareResources::default()))
        };
        let (items, fb) = paint("filter(linear-gradient(rgb(255, 0, 0), rgb(255, 0, 0)), invert(1))", None);
        assert!(matches!(items.as_slice(), [DisplayItem::PushFilter(_), DisplayItem::FillGradient(_), DisplayItem::PopFilter]),
            "a pointwise chain wraps the whole layer once: {items:?}");
        assert_eq!(fb.pixel(4, 4), Color::rgb(0, 255, 255), "invert(1) turns the red gradient cyan");
        let (items, fb) = paint("filter(linear-gradient(red, red), drop-shadow(4px 0px 0px blue))", Some(4.0));
        assert!(items.iter().any(|i| matches!(i, DisplayItem::PushClip { rect, .. } if *rect == Rect::new(0.0, 0.0, 4.0, 8.0))),
            "a spreading chain is clipped to its tile: {items:?}");
        assert_eq!(fb.pixel(1, 4), Color::rgb(255, 0, 0), "the tile keeps its own colour");
        assert_eq!(fb.pixel(6, 4), Color::WHITE, "the shadow stays inside the filtered image's 4px tile");
        let (items, _) = paint("linear-gradient(red, red)", None);
        assert!(matches!(items.as_slice(), [DisplayItem::FillGradient(_)]), "a plain gradient is not wrapped: {items:?}");
    }
}
