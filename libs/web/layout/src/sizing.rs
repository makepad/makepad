#![forbid(unsafe_code)]
//! Used box edges, min/max sizes and aspect-ratio constraints.

#[path = "sizing_intrinsic.rs"]
mod intrinsic;
pub(crate) use intrinsic::{contained_by_tracks, contained_size_with_ratio, intrinsic_content_widths_with_own_h, outer_intrinsic_widths_with_height, replaced_min_max_w};
pub(crate) use intrinsic::{contained_width, cyclic_min_size, outer_intrinsic_widths_in, replaced_flex_constraint, replaced_flex_main};

use crate::bfc::{intrinsic_content_widths, Ctx, EPS};
use crate::box_tree::{BoxKind, BoxNode, Replaced};
use crate::paintable::{Frag, FragText, PaintContent};
use makepad_web_css::{
    BorderCollapse, BoxStyle, BoxSizing, ComputedStyle, Display,
    LengthOrAuto, LengthPercentage, Overflow,
};
use makepad_web_types::{EdgeSizes, FormControlKind, Rect, Size, TextDecoration};

/// True when `overflow` on a single axis makes that axis a scroll container
/// (suppressing `aspect-ratio` automatic minimum size on that axis per CSS Sizing 4 §5.2).
pub(crate) fn axis_scrolls(o: Overflow) -> bool {
    matches!(o, Overflow::Hidden | Overflow::Scroll | Overflow::Auto)
}

/// Effective preferred/natural aspect ratio (CSS Sizing 4 §2.1 & CSSWG #4572):
/// a degenerate `<ratio>` (0 or ∞) behaves as `auto`, falling back to `natural`.
pub(crate) fn effective_ratio(ar: &makepad_web_css::AspectRatio, natural: Option<f32>) -> Option<f32> {
    ar.effective(natural).or_else(|| natural.filter(|r| r.is_finite() && *r > 0.0))
}

/// Box-sizing basis used when transferring through `aspect-ratio`: if `auto`
/// is present (or the ratio is degenerate and behaves as `auto`), CSS Sizing 4
/// §2.1 applies the ratio to the content box; otherwise to `box-sizing`.
pub(crate) fn ratio_box(bs: &BoxStyle) -> BoxSizing {
    let valid_preferred = bs.limits.aspect_ratio.ratio.is_some_and(|(w, h)| {
        let r = w / h;
        r.is_finite() && r > 0.0
    });
    if bs.limits.aspect_ratio.auto || !valid_preferred { BoxSizing::ContentBox } else { bs.limits.box_sizing }
}

#[derive(Clone, Copy)]
pub(crate) struct NaturalSize {
    pub width: f32,
    pub height: f32,
    ratio: Option<f32>,
    ratio_only: bool,
}

impl NaturalSize {
    /// A ratio with neither a natural width nor a natural height.
    pub(crate) fn is_ratio_only(&self) -> bool {
        self.ratio_only
    }
}

pub(crate) fn natural_size(ctx: &mut Ctx, b: &BoxNode<'_>, r: &Replaced) -> NaturalSize {
    let bs = &b.style.box_style;
    let pb = if bs.limits.box_sizing == BoxSizing::BorderBox && bs.limits.aspect_ratio.effective(None).is_some() {
        let edges = box_edges(&b.style, 0.0);
        [edges.pb_width(), edges.pb_height()]
    } else { [0.0; 2] };
    natural_size_in(ctx, b, r, [None; 2], pb)
}

fn natural_size_in(ctx: &mut Ctx, b: &BoxNode<'_>, r: &Replaced, cb: [Option<f32>; 2], pb: [f32; 2]) -> NaturalSize {
    let mut overrides = contained_size_with_ratio(b, cb, pb, true);
    let bs = &b.style.box_style;
    let contained = overrides.iter().any(Option::is_some);
    if let (true, Some(kind)) = (contained, r.content.form()) {
        // Controls with an intrinsic UI retain its empty-control dimension
        // on axes with no explicit substitute size.
        if !matches!(kind, FormControlKind::Button { .. }) {
            for (i, value) in overrides.iter_mut().enumerate() {
                if matches!(b.style.box_style.contain_intrinsic(i == 0), makepad_web_css::ContainIntrinsicAxis::None) {
                    *value = None;
                }
            }
        }
    }
    if let Some(dims) = r.natural {
        let ratio = dims.ratio.filter(|r| r.is_finite() && *r > 0.0);
        let width = dims.width.or_else(|| Some(dims.height? * ratio?));
        let height = dims.height.or_else(|| Some(dims.width? / ratio?));
        let ratio_only = width.is_none() && height.is_none() && ratio.is_some();
        let zoom = b.style.inherited.effective_zoom() as f32;
        let fallback = if ratio_only { Size::ZERO } else { Size::new(300.0 * zoom, 150.0 * zoom) };
        return NaturalSize {
            width: overrides[0].or(width).unwrap_or(fallback.width),
            height: overrides[1].or(height).unwrap_or(fallback.height),
            ratio: ratio.filter(|_| !contained),
            ratio_only: ratio_only && !contained,
        };
    }
    let natural = if overrides.iter().all(Option::is_some) { Size::ZERO } else {
        // A size-contained select is as wide as one with no options.
        let contained_select = bs.contained_intrinsic_size(!b.style.inherited.writing_mode().is_vertical(), true).is_some()
            && matches!(r.content.form(), Some(FormControlKind::Select { .. }));
        match contained_select {
            true => intrinsic_select_size(ctx, b, ""),
            false => intrinsic_replaced_size(ctx, b, r),
        }
    };
    // A handle-less replacement has no element kind or HTML dimension hints.
    // Retain its supplied ratio for bare size containment until the caller can
    // distinguish an HTML presentational hint from a resource's natural ratio.
    let ratio_source = if !contained {
        Some(natural)
    } else if matches!(r.content, PaintContent::Replaced) && !bs.is_size_container()
        && bs.limits.aspect_ratio.ratio.is_none() && overrides.iter().all(Option::is_some)
        && [true, false].iter().all(|&width| bs.contain_intrinsic(width) == makepad_web_css::ContainIntrinsicAxis::None)
    {
        r.intrinsic
    } else { None };
    NaturalSize {
        width: overrides[0].unwrap_or(natural.width),
        height: overrides[1].unwrap_or(natural.height),
        ratio_only: false,
        ratio: ratio_source.filter(|s| s.width > 0.0 && s.height > 0.0).map(|s| s.width / s.height),
    }
}

/// A substitute dimension does not itself establish a new aspect ratio.
pub(crate) fn natural_ratio(r: &Replaced, natural: NaturalSize) -> Option<f32> {
    if r.natural.is_some() || r.has_natural_ratio { natural.ratio } else { None }
}

pub(crate) fn compressible_control(r: &Replaced) -> bool {
    matches!(r.content.form(), Some(FormControlKind::TextInput { .. } | FormControlKind::Range { .. }))
}

fn intrinsic_replaced_size(ctx: &mut Ctx, b: &BoxNode<'_>, r: &Replaced) -> Size {
    if let Some(s) = r.intrinsic {
        return s;
    }
    let zoom = b.style.inherited.effective_zoom() as f32;
    match &r.content {
        PaintContent::Form(kind) => {
            let font = b.style.inherited.font();
            let metrics = ctx.measurer.font_metrics(&font);
            let line = b.style.inherited.line_height_px(metrics.line_height);
            let logical = match &**kind {
                FormControlKind::Range { .. } => Size::new(129.0 * zoom, 16.0 * zoom),
                FormControlKind::Button { label, .. } => {
                    // A button value can contain hard breaks. Measure each line
                    // independently before mapping the logical axes below.
                    let mut size = Size::ZERO;
                    for part in label.split('\n') {
                        let text = part.strip_suffix('\r').unwrap_or(part);
                        size.width = size.width.max(ctx.measurer.measure_width(&font, text));
                        size.height += line;
                    }
                    size
                }
                FormControlKind::TextInput { .. } => {
                    Size::new(ctx.measurer.measure_width(&font, "0") * 20.0, line)
                }
                FormControlKind::Checkbox { .. } | FormControlKind::Radio { .. } => {
                    Size::new(13.0 * zoom, 13.0 * zoom)
                }
                FormControlKind::Select { selected_label } => return intrinsic_select_size(ctx, b, selected_label),
            };
            if b.style.inherited.writing_mode().is_vertical() {
                Size::new(logical.height, logical.width)
            } else { logical }
        }
        PaintContent::Svg(_) | PaintContent::Canvas(_) => Size::new(300.0 * zoom, 150.0 * zoom),
        _ => Size::ZERO,
    }
}

/// A drop-down's content size: its selected label and the arrow, one line tall.
fn intrinsic_select_size(ctx: &mut Ctx, b: &BoxNode<'_>, label: &str) -> Size {
    let font = b.style.inherited.font();
    let metrics = ctx.measurer.font_metrics(&font);
    let line = b.style.inherited.line_height_px(metrics.line_height);
    let inline = ctx.measurer.measure_width(&font, label) + font.size_px * 1.5;
    if b.style.inherited.writing_mode().is_vertical() {
        Size::new(line, inline)
    } else {
        Size::new(inline, line)
    }
}

/// The used content-box size of a replaced box: its `width` and `height`,
/// its natural size and ratio, then `min-*` and `max-*`.
pub(crate) fn replaced_used_size(
    ctx: &mut Ctx,
    b: &BoxNode<'_>,
    cb_w: Option<f32>,
    cb_h: Option<f32>,
) -> Size {
    let BoxKind::Replaced(r) = &b.kind else {
        return Size::ZERO;
    };
    replaced_used_size_in(ctx, b, r, cb_w, cb_h)
}

fn replaced_used_size_in(
    ctx: &mut Ctx, b: &BoxNode<'_>, r: &Replaced, cb_w: Option<f32>, cb_h: Option<f32>,
) -> Size {
    let edges = box_edges(&b.style, cb_w.unwrap_or(0.0));
    let cb = [cb_w, cb_h];
    replaced_size_with_edges(ctx, b, r, cb, cb, edges, [None; 2], false)
}

/// Physical sizes resolve against their respective containing-block dimensions;
/// the margin and padding percentages in `e` use its logical inline size.
pub(crate) fn replaced_size_with_edges(
    ctx: &mut Ctx, b: &BoxNode<'_>, r: &Replaced, [cb_w, cb_h]: [Option<f32>; 2],
    available: [Option<f32>; 2], e: BoxEdges, forced: [Option<f32>; 2], resolve_calculations: bool,
) -> Size {
    let bs = &b.style.box_style;
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());
    let natural = natural_size_in(ctx, b, r, [cb_w, cb_h], [pb_w, pb_h]);
    let nr = natural_ratio(r, natural);
    let ratio = effective_ratio(&bs.limits.aspect_ratio, nr);
    let rbox = ratio_box(bs);
    let text = intrinsic::text_control_max_content(ctx, b, r);
    let w = content_size(&bs.width, cb_w, pb_w, bs.limits.box_sizing).or(text[0]);
    let h = content_size(&bs.height, cb_h, pb_h, bs.limits.box_sizing).or(text[1]);
    let is_intr = |v: &LengthOrAuto| {
        matches!(v, LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_))
    };
    let (min_w, max_w) = min_max(&bs.limits.min_width, &bs.limits.max_width, cb_w, pb_w, bs.limits.box_sizing);
    let (min_h, max_h) = min_max(&bs.limits.min_height, &bs.limits.max_height, cb_h, pb_h, bs.limits.box_sizing);
    let replaced_axis = |props: crate::sizing_l4::AxisProps<'_>, cb, space, metrics: crate::sizing_l4::AxisMetrics, pb, values| {
        let [pref, min, max] = props;
        let (w, lo, hi) = values;
        let stretch = |v: &LengthOrAuto| {
            let basis = if matches!(v, LengthOrAuto::Stretch(None)) { space } else { cb };
            metrics.stretch(v, basis, pb)
        };
        (stretch(pref).or(w), stretch(min).unwrap_or(lo), stretch(max).unwrap_or(hi))
    };
    let (w, mut min_w, mut max_w) = replaced_axis([&bs.width, &bs.limits.min_width, &bs.limits.max_width], cb_w,
        available[0], e.margin.horizontal().into(), pb_w, (w, min_w, max_w));
    let (h, mut min_h, mut max_h) = replaced_axis([&bs.height, &bs.limits.min_height, &bs.limits.max_height], cb_h,
        available[1], crate::sizing_l4::block_margins(b, &e.margin), pb_h, (h, min_h, max_h));
    // The block formatting context applies its own calculations after measuring
    // this size. Flex, grid and positioned layout resolve them before transferring
    // a definite dimension through the preferred ratio.
    let mut preferred = [w, h];
    if resolve_calculations && bs.ext.is_some() {
        use makepad_web_css::PropId as P;
        let cb = [cb_w, cb_h];
        let pb = [pb_w, pb_h];
        let calculated = crate::sizing_l4::definite_calc_sizes(bs, cb, pb, forced, ratio);
        for (i, pref, min, max, lo, hi, intrinsic) in [
            (0, P::Width, P::MinWidth, P::MaxWidth, &mut min_w, &mut max_w, natural.width),
            (1, P::Height, P::MinHeight, P::MaxHeight, &mut min_h, &mut max_h, natural.height),
        ] {
            let resolve = |id, auto| crate::sizing_l4::calc_with_intrinsics(bs, id, cb[i],
                pb[i], available[i].unwrap_or(intrinsic), auto, || (intrinsic, intrinsic));
            preferred[i] = calculated[i].or_else(|| resolve(pref, intrinsic)).or(preferred[i]);
            *lo = resolve(min, *lo).unwrap_or(*lo);
            *hi = resolve(max, *hi).unwrap_or(*hi);
        }
    }
    let compressible = compressible_control(r);
    let (w, h) = (forced[0].or(preferred[0]), forced[1].or(preferred[1]));
    let eff_w_for_h = clamp(w.unwrap_or(natural.width), min_w, max_w);
    let intr_h = if w.is_some() || is_intr(&bs.width) || eff_w_for_h != natural.width {
        ratio.map_or(natural.height, |r| ratio_h(eff_w_for_h, r, pb_w, pb_h, rbox))
    } else {
        natural.height
    };
    if is_intr(&bs.limits.min_height) {
        min_h = if compressible
            && matches!(bs.limits.min_height, LengthOrAuto::MinContent)
            && (bs.height.has_percent() || bs.limits.max_height.has_percent())
        {
            0.0
        } else {
            intr_h
        };
    }
    if is_intr(&bs.limits.max_height) {
        max_h = intr_h;
    }
    let eff_h_for_w = clamp(h.unwrap_or(natural.height), min_h, max_h);
    let intr_w = if h.is_some() || is_intr(&bs.height) || eff_h_for_w != natural.height {
        ratio.map_or(natural.width, |r| ratio_w(eff_h_for_w, r, pb_w, pb_h, rbox))
    } else {
        natural.width
    };
    if is_intr(&bs.limits.min_width) {
        min_w = if compressible
            && matches!(bs.limits.min_width, LengthOrAuto::MinContent)
            && (bs.width.has_percent() || bs.limits.max_width.has_percent())
        {
            0.0
        } else {
            intr_w
        };
    }
    if is_intr(&bs.limits.max_width) {
        max_w = intr_w;
    }
    // External constraints are final content sizes in the flex item’s axes.
    if let Some(v) = forced[0] { (min_w, max_w) = (v, v); }
    if let Some(v) = forced[1] { (min_h, max_h) = (v, v); }
    let (mut width, mut height) = match (w, h) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (w, ratio.map_or(natural.height, |r| ratio_h(w, r, pb_w, pb_h, rbox))),
        (None, Some(h)) => (ratio.map_or(natural.width, |r| ratio_w(h, r, pb_w, pb_h, rbox)), h),
        (None, None) => {
            if natural.ratio_only {
                let vertical = b.style.inherited.writing_mode().is_vertical();
                if let (Some(space), Some(r)) = (available[usize::from(vertical)], ratio) {
                    let (w, h) = if vertical {
                        let h = (space - e.margin.vertical() - pb_h).max(0.0);
                        (ratio_w(h, r, pb_w, pb_h, rbox), h)
                    } else {
                        let w = (space - e.margin.horizontal() - pb_w).max(0.0);
                        (w, ratio_h(w, r, pb_w, pb_h, rbox))
                    };
                    if w > 0.0 || h > 0.0 {
                        let (w, h) = constrain_with_ratio(w, h, min_w, max_w, min_h, max_h);
                        return Size::new(w, h);
                    }
                }
            }
            let height = ratio
                .filter(|_| natural.width > 0.0)
                .map_or(natural.height, |r| ratio_h(natural.width, r, pb_w, pb_h, rbox));
            if let Some(r) = ratio.filter(|_| rbox == BoxSizing::ContentBox) {
                if natural.width == 0.0 && height == 0.0 {
                    return Size::new(clamp(min_h * r, min_w, max_w), clamp(min_w / r, min_h, max_h));
                }
                let (w, h) = constrain_with_ratio(natural.width, height, min_w, max_w, min_h, max_h);
                return Size::new(w, h);
            }
            (natural.width, height)
        }
    };
    // A constraint on one axis carries over to the other through the ratio
    // when that other axis is `auto`.
    let clamped_w = clamp(width, min_w, max_w);
    if clamped_w != width && h.is_none() {
        if let Some(r) = ratio {
            height = ratio_h(clamped_w, r, pb_w, pb_h, rbox);
        }
    }
    width = clamped_w;
    let clamped_h = clamp(height, min_h, max_h);
    if clamped_h != height && w.is_none() {
        if let Some(r) = ratio {
            width = clamp(ratio_w(clamped_h, r, pb_w, pb_h, rbox), min_w, max_w);
        }
    }
    height = clamped_h;
    Size::new(width, height)
}

/// Align an outside marker to the item's first baseline, measuring the marker
/// in its own font. Only a default list marker gets the inter-box gap.
pub(crate) fn make_marker(ctx: &mut Ctx, b: &BoxNode<'_>, frag: &mut Frag<'_>, float_left: f32) {
    let Some(marker) = b.marker else { return };
    let style = marker.style.as_ref().unwrap_or(&b.style);
    let font_id = ctx.fonts.intern_style(style);
    let font = ctx.fonts.get(font_id);
    let metrics = ctx.measurer.font_metrics(font);
    let run = marker.style.as_deref().map(crate::text_transform::RunTransform::for_style).unwrap_or_default();
    let transformed = if run != Default::default() {
        let mut text = String::with_capacity(marker.text.len());
        let mut capitalize = true;
        for ch in marker.text.chars() {
            crate::text_transform::apply_text_transform(&mut text, ch, run, &mut capitalize);
        }
        Some(text)
    } else {
        None
    };
    // Outside markers form their own bidi paragraph. Keep cursive spans in
    // logical order for shaping at their resolved position in the marker.
    let rtl = style.inherited.direction == makepad_web_css::Direction::Rtl;
    let mut text = crate::bidi::reorder_string(transformed.as_deref().unwrap_or(&marker.text), u8::from(rtl));
    if !text.is_ascii() && text.chars().any(crate::inline_segs::shapes_cursively) {
        text = crate::paintable::marker_logical(&text);
    }
    let width = ctx.measurer.measure_width(font, &text);
    let height = metrics.ascent + metrics.descent;
    let line = style.inherited.line_height_px(metrics.line_height);
    frag.marker_leading = [((line - height) * 0.5).max(0.0); 2];
    let baseline = frag.first_baseline.unwrap_or_else(|| {
        frag.border.top + frag.padding.top + (line - height) / 2.0 + metrics.ascent
    });
    if frag.first_baseline.is_none() {
        frag.first_baseline = Some(baseline);
        frag.last_baseline = frag.last_baseline.or(Some(baseline));
    }
    // Counter styles have a space after the period, measured in the marker font.
    use makepad_web_css::ListStyleType as List;
    let gap = if marker.from_content { 0.0 } else if matches!(b.style.inherited.list_style_type,
        List::Disc | List::Circle | List::Square | List::DisclosureOpen | List::DisclosureClosed)
    {
        font.size_px * 0.4
    } else {
        ctx.measurer.measure_width(font, " ")
    };
    let x = if b.style.inherited.direction == makepad_web_css::Direction::Rtl {
        frag.size.width + gap
    } else if float_left > EPS {
        frag.border.left + frag.padding.left + float_left - width - gap
    } else {
        -width - gap
    };
    frag.marker = Some(Box::new(FragText {
        node: None,
        owner: None,
        rect: Rect::new(x, baseline - metrics.ascent, width, height),
        text,
        font_id,
        color: style.inherited.color,
        decoration: TextDecoration::default(),
        logical_idx: 0,
        rtl_visual: false,
        combined: false,
        trimmed: false,
    }));
}

/// Used margins, padding and borders. `auto` flags the auto margins (top,
/// right, bottom, left), which are zero in `margin` until something
/// distributes space to them.
#[derive(Clone, Copy, PartialEq)]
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
        padding: if collapsed_table(style) {
            EdgeSizes::ZERO
        } else {
            EdgeSizes {
                top: p(&bs.padding.top),
                right: p(&bs.padding.right),
                bottom: p(&bs.padding.bottom),
                left: p(&bs.padding.left),
            }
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
        // Cyclic percentages in a minimum contribute their fixed term.
        content_size(min, Some(base.unwrap_or(0.0)), pb, sizing).unwrap_or(0.0),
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
/// `fit-content` fills; `m_h` is the horizontal margin sum subtracted from
/// a definite `fit-content(<length-percentage>)` margin-box limit (CSS Sizing 4 §4.1);
/// `intrinsic` gives the content box's min-content and max-content widths and runs only for a keyword.
pub(crate) fn resolve_width_value(
    v: &LengthOrAuto,
    cb_w: Option<f32>,
    avail: f32,
    pb_w: f32,
    m_h: f32,
    sizing: BoxSizing,
    intrinsic: &mut dyn FnMut() -> (f32, f32),
) -> Option<f32> {
    match v {
        LengthOrAuto::Length(_) => content_size(v, cb_w, pb_w, sizing),
        LengthOrAuto::MinContent => Some(intrinsic().0),
        LengthOrAuto::MaxContent => Some(intrinsic().1),
        LengthOrAuto::FitContent(limit) => {
            let cap = match limit {
                Some(l) if cb_w.is_none() && l.has_percent() => return None,
                Some(l) => l.resolve_opt(cb_w)? - m_h - pb_w,
                None => avail,
            };
            let (lo, hi) = intrinsic();
            Some(hi.min(cap.max(lo)).max(0.0))
        }
        LengthOrAuto::Stretch(Some(_)) => crate::sizing_l4::stretch_size(v, cb_w, m_h, pb_w),
        LengthOrAuto::Stretch(None) => cb_w.map(|_| avail.max(0.0)),
        LengthOrAuto::Auto | LengthOrAuto::Content => None,
    }
}

/// Intrinsic widths of a block container's children: consecutive floated
/// children (unless separated by matching `clear` or an in-flow block) sit
/// side by side for `max-content` while `min-content` takes the maximum.
pub(crate) fn intrinsic_block_children_widths(ctx: &mut Ctx, b: &BoxNode<'_>) -> (f32, f32) {
    use makepad_web_css::{Clear, Float};
    if let Some(w) = contained_width(b) { return (w, w); }
    let (mut min_w, mut max_w) = (0.0f32, 0.0f32);
    let (mut run_w, mut has_left, mut has_right) = (0.0f32, false, false);
    for child in b.children.iter().filter(|c| !c.is_out_of_flow()) {
        let (lo, hi) = outer_intrinsic_widths_with_height(ctx, child, None, None);
        min_w = min_w.max(lo);
        if child.is_float() {
            let clr = child.style.box_style.clear;
            if clr == Clear::Both || (clr == Clear::Left && has_left) || (clr == Clear::Right && has_right) {
                max_w = max_w.max(run_w);
                (run_w, has_left, has_right) = (0.0, false, false);
            }
            run_w += hi;
            has_left |= child.style.box_style.float == Float::Left;
            has_right |= child.style.box_style.float == Float::Right;
        } else {
            max_w = max_w.max(run_w).max(hi);
            (run_w, has_left, has_right) = (0.0, false, false);
        }
    }
    (min_w, max_w.max(run_w))
}

/// Grid-aware `width_limits`: resolves `min-width`/`max-width` against `cb_w`
/// and passes those bounds into `intrinsic_grid_with_bounds` so auto-repeat
/// counts honor definite percentage `min-width`/`max-width` and `min-height`/`max-height`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn grid_width_limits(
    ctx: &mut Ctx,
    b: &BoxNode<'_>,
    cb_w: f32,
    own_h: Option<f32>,
    avail: f32,
    pb_w: f32,
    min_h: f32,
    max_h: f32,
) -> (Option<f32>, f32, f32) {
    let bs = &b.style.box_style;
    let m_h = box_edges(&b.style, cb_w).margin.horizontal();
    let (w_lo, w_hi) = min_max(&bs.limits.min_width, &bs.limits.max_width, Some(cb_w), pb_w, bs.limits.box_sizing);
    let mut intrinsic = || {
        if let Some(w) = contained_width(b) {
            (w, w)
        } else {
            crate::grid::intrinsic_grid_with_bounds(ctx, b, own_h, (w_lo, w_hi), (min_h, max_h))
        }
    };
    let mut value = |v: &LengthOrAuto| resolve_width_value(v, Some(cb_w), avail, pb_w, m_h, bs.limits.box_sizing, &mut intrinsic);
    let width = value(&bs.width);
    let min_val = value(&bs.limits.min_width);
    let max_val = value(&bs.limits.max_width);
    let min = min_val.unwrap_or_else(|| {
        if matches!(bs.limits.min_width, LengthOrAuto::FitContent(Some(_))) { intrinsic().0 } else { 0.0 }
    });
    let max = max_val.unwrap_or_else(|| {
        if matches!(bs.limits.max_width, LengthOrAuto::FitContent(Some(_))) { intrinsic().1 } else { f32::INFINITY }
    });
    (width, min, max)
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
    let m_h = box_edges(&b.style, cb_w.unwrap_or(0.0)).margin.horizontal();
    width_limits_with_margin(ctx, b, cb_w, avail, pb_w, m_h)
}

pub(crate) fn width_limits_with_margin(
    ctx: &mut Ctx, b: &BoxNode<'_>, cb_w: Option<f32>, avail: f32, pb_w: f32, m_h: f32,
) -> (Option<f32>, f32, f32) {
    let bs = &b.style.box_style;
    let contained = contained_width(b);
    let mut intrinsic = || contained.map_or_else(|| intrinsic_content_widths(ctx, b), |w| (w, w));
    let mut value = |v: &LengthOrAuto| resolve_width_value(v, cb_w, avail, pb_w, m_h, bs.limits.box_sizing, &mut intrinsic);
    let width = value(&bs.width);
    // Cyclic percentages in a minimum size resolve against zero while
    // calculating the intrinsic contribution, retaining the fixed term.
    let min_val = value(&bs.limits.min_width).or_else(|| content_size(&bs.limits.min_width, Some(0.0), pb_w, bs.limits.box_sizing));
    let max_val = value(&bs.limits.max_width);
    let width = width.or_else(|| {
        if matches!(bs.width, LengthOrAuto::Auto) && matches!(b.kind, BoxKind::Flex)
            && b.style.inherited.writing_mode().is_vertical() {
            // The orthogonal flow root's auto block size comes from its
            // contents. A forced physical width still wins at the caller.
            Some(intrinsic().1)
        } else {
            contained.filter(|_| cb_w.is_none() || b.inline_level || b.is_float())
        }
    });
    // CSS Sizing 3 §5.2: cyclic `fit-content(%)` behaves as `fit-content(0)` = `min-content`
    // on `min-width`, and as `fit-content(∞)` = `max-content` on `max-width`.
    let min = min_val.unwrap_or_else(|| {
        if matches!(bs.limits.min_width, LengthOrAuto::FitContent(Some(_))) {
            intrinsic().0
        } else {
            0.0
        }
    });
    let max = max_val.unwrap_or_else(|| {
        if matches!(bs.limits.max_width, LengthOrAuto::FitContent(Some(_))) {
            intrinsic().1
        } else {
            f32::INFINITY
        }
    });
    (width, min, max)
}

#[path = "sizing_flex.rs"]
mod sizing_flex;
pub(crate) use sizing_flex::{constrain_with_ratio, intrinsic_flex, intrinsic_flex_with_cb, intrinsic_flex_with_height, ratio_h, ratio_w};
