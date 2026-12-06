//! Used box edges, min/max sizes and aspect-ratio constraints.

use crate::bfc::{intrinsic_content_widths, Ctx};
use crate::box_tree::BoxNode;
use crate::paintable::{Frag, FragText};
use makepad_web_css::{BorderCollapse, BoxSizing, ComputedStyle, Display, LengthOrAuto, LengthPercentage};
use makepad_web_types::{EdgeSizes, Rect, TextDecoration};

/// Align an outside marker to the item's first baseline, measuring the marker
/// in its own font. Only a default list marker gets the inter-box gap.
pub(crate) fn make_marker(ctx: &mut Ctx, b: &BoxNode<'_>, frag: &mut Frag<'_>) {
    let Some(marker) = b.marker else { return };
    let style = marker.style.as_ref().unwrap_or(&b.style);
    let font = style.inherited.font();
    let metrics = ctx.measurer.font_metrics(&font);
    let width = ctx.measurer.measure_width(&font, &marker.text);
    let height = metrics.ascent + metrics.descent;
    let baseline = frag.first_baseline.unwrap_or_else(|| {
        let line = style.inherited.line_height_px(metrics.line_height);
        frag.border.top + frag.padding.top + (line - height) / 2.0 + metrics.ascent
    });
    let gap = if marker.from_content { 0.0 } else { font.size_px * 0.4 };
    let x = frag.border.left + frag.padding.left - width - gap;
    frag.marker = Some(FragText {
        node: None,
        owner: None,
        rect: Rect::new(x, baseline - metrics.ascent, width, height),
        text: marker.text.clone(),
        font,
        color: style.inherited.color,
        decoration: TextDecoration::default(),
    });
}

/// Used margins, padding and borders. `auto` flags the auto margins (top,
/// right, bottom, left), which are zero in `margin` until something
/// distributes space to them.
#[derive(Clone, Copy)]
pub(crate) struct BoxEdges {
    pub margin: EdgeSizes,
    pub auto: [bool; 4],
    pub padding: EdgeSizes,
    pub border: EdgeSizes,
}

impl BoxEdges {
    pub fn pb_width(&self) -> f32 {
        self.padding.horizontal() + self.border.horizontal()
    }

    pub fn pb_height(&self) -> f32 {
        self.padding.vertical() + self.border.vertical()
    }
}

/// A table whose used borders come from the edge grid (CSS 2 §17.6.2).
pub(crate) fn collapsed_table(style: &ComputedStyle) -> bool {
    matches!(style.box_style.display, Display::Table | Display::InlineTable)
        && style.inherited.border_collapse == BorderCollapse::Collapse
}

pub(crate) fn box_edges(style: &ComputedStyle, cb_width: f32) -> BoxEdges {
    let bs = &style.box_style;
    let m = |v: &LengthOrAuto| v.resolve(cb_width).unwrap_or(0.0);
    let p = |v: &LengthPercentage| v.resolve(cb_width).max(0.0);
    BoxEdges {
        margin: EdgeSizes {
            top: m(&bs.margin.top),
            right: m(&bs.margin.right),
            bottom: m(&bs.margin.bottom),
            left: m(&bs.margin.left),
        },
        auto: [
            bs.margin.top.is_auto(),
            bs.margin.right.is_auto(),
            bs.margin.bottom.is_auto(),
            bs.margin.left.is_auto(),
        ],
        padding: EdgeSizes {
            top: p(&bs.padding.top),
            right: p(&bs.padding.right),
            bottom: p(&bs.padding.bottom),
            left: p(&bs.padding.left),
        },
        border: if collapsed_table(style) { EdgeSizes::ZERO } else { bs.border_width },
    }
}

/// The content-box size a `width`/`height`-like property asks for; `None`
/// for `auto` and for a percentage of an indefinite base. `pb` is the
/// padding plus border on that axis.
pub(crate) fn content_size(
    v: &LengthOrAuto,
    base: Option<f32>,
    pb: f32,
    sizing: BoxSizing,
) -> Option<f32> {
    let s = v.resolve_opt(base)?;
    Some(match sizing {
        BoxSizing::ContentBox => s,
        BoxSizing::BorderBox => s - pb,
    }
    .max(0.0))
}

/// Content-box minimum and maximum (0 and infinity when unset).
pub(crate) fn min_max(
    min: &LengthOrAuto,
    max: &LengthOrAuto,
    base: Option<f32>,
    pb: f32,
    sizing: BoxSizing,
) -> (f32, f32) {
    (
        content_size(min, base, pb, sizing).unwrap_or(0.0),
        content_size(max, base, pb, sizing).unwrap_or(f32::INFINITY),
    )
}

/// Clamps with the minimum winning over the maximum, as CSS asks.
pub(crate) fn clamp(v: f32, min: f32, max: f32) -> f32 {
    v.min(max).max(min)
}

/// The content-box width a `width`-like value asks for, the intrinsic
/// keywords included (CSS Sizing 3 §3.2); `None` for `auto` and for a
/// percentage of an indefinite base. `avail` is the content-box space
/// `fit-content` fills; `intrinsic` gives the content box's min-content and
/// max-content widths and runs only for a keyword.
pub(crate) fn resolve_width_value(
    v: &LengthOrAuto,
    cb_w: Option<f32>,
    avail: f32,
    pb_w: f32,
    sizing: BoxSizing,
    intrinsic: &mut dyn FnMut() -> (f32, f32),
) -> Option<f32> {
    match v {
        LengthOrAuto::Length(_) => content_size(v, cb_w, pb_w, sizing),
        LengthOrAuto::MinContent => Some(intrinsic().0),
        LengthOrAuto::MaxContent => Some(intrinsic().1),
        LengthOrAuto::FitContent(limit) => {
            let (lo, hi) = intrinsic();
            let cap = limit
                .as_ref()
                .and_then(|l| l.resolve_opt(cb_w))
                .map(|l| match sizing {
                    BoxSizing::ContentBox => l,
                    BoxSizing::BorderBox => l - pb_w,
                })
                .unwrap_or(avail);
            Some(hi.min(cap.max(lo)).max(0.0))
        }
        LengthOrAuto::Auto | LengthOrAuto::Content => None,
    }
}

/// The used content-box `width`, `min-width` and `max-width` of a
/// non-replaced box, with the intrinsic keywords resolved against its content.
pub(crate) fn width_limits(
    ctx: &mut Ctx,
    b: &BoxNode<'_>,
    cb_w: Option<f32>,
    avail: f32,
    pb_w: f32,
) -> (Option<f32>, f32, f32) {
    let bs = &b.style.box_style;
    let mut intrinsic = || intrinsic_content_widths(ctx, b);
    let mut value = |v: &LengthOrAuto| resolve_width_value(v, cb_w, avail, pb_w, bs.box_sizing, &mut intrinsic);
    let width = value(&bs.width);
    let min = value(&bs.min_width).unwrap_or(0.0);
    let max = value(&bs.max_width).unwrap_or(f32::INFINITY);
    (width, min, max)
}

/// The content height `aspect-ratio` (w / h) gives a content width; the
/// ratio sizes the border box under `box-sizing: border-box`.
pub(crate) fn ratio_h(w: f32, r: f32, pb_w: f32, pb_h: f32, sizing: BoxSizing) -> f32 {
    match sizing {
        BoxSizing::ContentBox => w / r,
        BoxSizing::BorderBox => ((w + pb_w) / r - pb_h).max(0.0),
    }
}

/// The content width `aspect-ratio` gives a content height.
pub(crate) fn ratio_w(h: f32, r: f32, pb_w: f32, pb_h: f32, sizing: BoxSizing) -> f32 {
    match sizing {
        BoxSizing::ContentBox => h * r,
        BoxSizing::BorderBox => ((h + pb_h) * r - pb_w).max(0.0),
    }
}

/// CSS 2.1 §10.4: an `auto`-sized replaced box with a ratio meets its
/// min/max constraints with that ratio kept where the table allows.
pub(crate) fn constrain_with_ratio(w: f32, h: f32, min_w: f32, max_w: f32, min_h: f32, max_h: f32) -> (f32, f32) {
    let (max_w, max_h) = (max_w.max(min_w), max_h.max(min_h));
    if w <= 0.0 || h <= 0.0 {
        return (clamp(w, min_w, max_w), clamp(h, min_h, max_h));
    }
    match (w > max_w, w < min_w, h > max_h, h < min_h) {
        (true, _, true, _) if max_w / w <= max_h / h => (max_w, (max_w * h / w).max(min_h)),
        (true, _, true, _) => ((max_h * w / h).max(min_w), max_h),
        (_, true, _, true) if min_w / w <= min_h / h => ((min_h * w / h).min(max_w), min_h),
        (_, true, _, true) => (min_w, (min_w * h / w).min(max_h)),
        (_, true, true, _) => (min_w, max_h),
        (true, _, _, true) => (max_w, min_h),
        (true, ..) => (max_w, (max_w * h / w).max(min_h)),
        (_, true, ..) => (min_w, (min_w * h / w).min(max_h)),
        (_, _, true, _) => ((max_h * w / h).max(min_w), max_h),
        (_, _, _, true) => ((min_h * w / h).min(max_w), min_h),
        _ => (w, h),
    }
}
