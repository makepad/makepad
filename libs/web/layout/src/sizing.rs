//! Used box edges, min/max sizes and aspect-ratio constraints.

#[path = "sizing_intrinsic.rs"]
mod intrinsic;
pub(crate) use intrinsic::{contained_size_with_ratio, intrinsic_content_widths_with_own_h, outer_intrinsic_widths_with_height, replaced_min_max_w};
pub(crate) use intrinsic::contained_width;

use crate::bfc::{intrinsic_content_widths, Ctx, WidthMode, EPS};
use crate::box_tree::{BoxKind, BoxNode, Replaced};
use crate::paintable::{Frag, FragText, PaintContent};
use crate::sizing_l4::stretch_axis;
use makepad_web_css::{
    AlignItems, BorderCollapse, BoxStyle, BoxSizing, ComputedStyle, Display, FlexWrap,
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
    let valid_preferred = bs.aspect_ratio.ratio.is_some_and(|(w, h)| {
        let r = w / h;
        r.is_finite() && r > 0.0
    });
    if bs.aspect_ratio.auto || !valid_preferred { BoxSizing::ContentBox } else { bs.box_sizing }
}

#[derive(Clone, Copy)]
pub(crate) struct NaturalSize {
    pub width: f32,
    pub height: f32,
    ratio: Option<f32>,
}

pub(crate) fn natural_size(ctx: &mut Ctx, b: &BoxNode<'_>, r: &Replaced) -> NaturalSize {
    let bs = &b.style.box_style;
    let pb = if bs.box_sizing == BoxSizing::BorderBox && bs.aspect_ratio.effective(None).is_some() {
        let edges = box_edges(&b.style, 0.0);
        [edges.pb_width(), edges.pb_height()]
    } else { [0.0; 2] };
    natural_size_in(ctx, b, r, [None; 2], pb)
}

fn natural_size_in(ctx: &mut Ctx, b: &BoxNode<'_>, r: &Replaced, cb: [Option<f32>; 2], pb: [f32; 2]) -> NaturalSize {
    let mut overrides = contained_size_with_ratio(b, cb, pb, true);
    let bs = &b.style.box_style;
    let contained = overrides.iter().any(Option::is_some);
    if let (true, PaintContent::Form(kind)) = (contained, &r.content) {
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
    let natural = if overrides.iter().all(Option::is_some) { Size::ZERO } else { intrinsic_replaced_size(ctx, b, r) };
    // A handle-less replacement has no element kind or HTML dimension hints.
    // Retain its supplied ratio for bare size containment until the caller can
    // distinguish an HTML presentational hint from a resource's natural ratio.
    let ratio_source = if !contained {
        Some(natural)
    } else if matches!(r.content, PaintContent::Replaced) && !bs.is_query_container()
        && bs.aspect_ratio.ratio.is_none() && overrides.iter().all(Option::is_some)
        && [true, false].iter().all(|&width| bs.contain_intrinsic(width) == makepad_web_css::ContainIntrinsicAxis::None)
    {
        r.intrinsic
    } else { None };
    NaturalSize {
        width: overrides[0].unwrap_or(natural.width),
        height: overrides[1].unwrap_or(natural.height),
        ratio: ratio_source.filter(|s| s.width > 0.0 && s.height > 0.0).map(|s| s.width / s.height),
    }
}

/// A substitute dimension does not itself establish a new aspect ratio.
pub(crate) fn natural_ratio(r: &Replaced, natural: NaturalSize) -> Option<f32> {
    if r.has_natural_ratio { natural.ratio } else { None }
}

fn intrinsic_replaced_size(ctx: &mut Ctx, b: &BoxNode<'_>, r: &Replaced) -> Size {
    if let Some(s) = r.intrinsic {
        return s;
    }
    match &r.content {
        PaintContent::Form(kind) => {
            let font = b.style.inherited.font();
            let metrics = ctx.measurer.font_metrics(&font);
            let line = b.style.inherited.line_height_px(metrics.line_height);
            match kind {
                FormControlKind::Range { .. } => Size::new(129.0, 16.0),
                FormControlKind::Button { label, .. } => {
                    Size::new(ctx.measurer.measure_width(&font, label), line)
                }
                FormControlKind::TextInput { .. } => {
                    Size::new(ctx.measurer.measure_width(&font, "0") * 20.0, line)
                }
                FormControlKind::Checkbox { .. } | FormControlKind::Radio { .. } => {
                    Size::new(13.0, 13.0)
                }
                FormControlKind::Select { selected_label } => Size::new(
                    ctx.measurer.measure_width(&font, selected_label) + font.size_px * 1.5,
                    line,
                ),
            }
        }
        PaintContent::Svg(_) | PaintContent::Canvas(_) => Size::new(300.0, 150.0),
        _ => Size::ZERO,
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
    let bs = &b.style.box_style;
    let e = box_edges(&b.style, cb_w.unwrap_or(0.0));
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());
    let natural = natural_size_in(ctx, b, r, [cb_w, cb_h], [pb_w, pb_h]);
    let nr = natural_ratio(r, natural);
    let ratio = effective_ratio(&bs.aspect_ratio, nr);
    let rbox = ratio_box(bs);
    let w = content_size(&bs.width, cb_w, pb_w, bs.box_sizing);
    let h = content_size(&bs.height, cb_h, pb_h, bs.box_sizing);
    let is_intr = |v: &LengthOrAuto| {
        matches!(v, LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_))
    };
    let (min_w, max_w) = min_max(&bs.min_width, &bs.max_width, cb_w, pb_w, bs.box_sizing);
    let (min_h, max_h) = min_max(&bs.min_height, &bs.max_height, cb_h, pb_h, bs.box_sizing);
    let (w, mut min_w, mut max_w) = stretch_axis([&bs.width, &bs.min_width, &bs.max_width], cb_w, e.margin.horizontal(), pb_w, (w, min_w, max_w));
    let (h, mut min_h, mut max_h) = stretch_axis([&bs.height, &bs.min_height, &bs.max_height], cb_h, crate::sizing_l4::block_margins(b, &e.margin), pb_h, (h, min_h, max_h));
    let compressible = matches!(
        r.content,
        PaintContent::Form(FormControlKind::TextInput { .. } | FormControlKind::Range { .. })
    );
    let eff_w_for_h = clamp(w.unwrap_or(natural.width), min_w, max_w);
    let intr_h = if w.is_some() || is_intr(&bs.width) || eff_w_for_h != natural.width {
        ratio.map_or(natural.height, |r| ratio_h(eff_w_for_h, r, pb_w, pb_h, rbox))
    } else {
        natural.height
    };
    if is_intr(&bs.min_height) {
        min_h = if compressible
            && matches!(bs.min_height, LengthOrAuto::MinContent)
            && (bs.height.has_percent() || bs.max_height.has_percent())
        {
            0.0
        } else {
            intr_h
        };
    }
    if is_intr(&bs.max_height) {
        max_h = intr_h;
    }
    let eff_h_for_w = clamp(h.unwrap_or(natural.height), min_h, max_h);
    let intr_w = if h.is_some() || is_intr(&bs.height) || eff_h_for_w != natural.height {
        ratio.map_or(natural.width, |r| ratio_w(eff_h_for_w, r, pb_w, pb_h, rbox))
    } else {
        natural.width
    };
    if is_intr(&bs.min_width) {
        min_w = if compressible
            && matches!(bs.min_width, LengthOrAuto::MinContent)
            && (bs.width.has_percent() || bs.max_width.has_percent())
        {
            0.0
        } else {
            intr_w
        };
    }
    if is_intr(&bs.max_width) {
        max_w = intr_w;
    }
    let (mut width, mut height) = match (w, h) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (w, ratio.map_or(natural.height, |r| ratio_h(w, r, pb_w, pb_h, rbox))),
        (None, Some(h)) => (ratio.map_or(natural.width, |r| ratio_w(h, r, pb_w, pb_h, rbox)), h),
        (None, None) => {
            let height = ratio
                .filter(|_| natural.width > 0.0)
                .map_or(natural.height, |r| ratio_h(natural.width, r, pb_w, pb_h, rbox));
            if ratio.is_some() && rbox == BoxSizing::ContentBox {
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
    let font = style.inherited.font();
    let metrics = ctx.measurer.font_metrics(&font);
    let width = ctx.measurer.measure_width(&font, &marker.text);
    let height = metrics.ascent + metrics.descent;
    let baseline = frag.first_baseline.unwrap_or_else(|| {
        let line = style.inherited.line_height_px(metrics.line_height);
        frag.border.top + frag.padding.top + (line - height) / 2.0 + metrics.ascent
    });
    if frag.first_baseline.is_none() {
        frag.first_baseline = Some(baseline);
        frag.last_baseline = frag.last_baseline.or(Some(baseline));
    }
    let gap = if marker.from_content { 0.0 } else { font.size_px * 0.4 };
    let x = if b.style.inherited.direction == makepad_web_css::Direction::Rtl {
        frag.size.width + gap
    } else if float_left > EPS {
        frag.border.left + frag.padding.left + float_left - width - gap
    } else {
        -width - gap
    };
    frag.marker = Some(FragText {
        node: None,
        owner: None,
        rect: Rect::new(x, baseline - metrics.ascent, width, height),
        text: marker.text.clone(),
        font_id: ctx.fonts.intern(&font),
        color: style.inherited.color,
        decoration: TextDecoration::default(),
        logical_idx: 0,
        rtl_visual: false,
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
    let (w_lo, w_hi) = min_max(&bs.min_width, &bs.max_width, Some(cb_w), pb_w, bs.box_sizing);
    let mut intrinsic = || {
        if let Some(w) = contained_width(b) {
            (w, w)
        } else {
            crate::grid::intrinsic_grid_with_bounds(ctx, b, own_h, (w_lo, w_hi), (min_h, max_h))
        }
    };
    let mut value = |v: &LengthOrAuto| resolve_width_value(v, Some(cb_w), avail, pb_w, m_h, bs.box_sizing, &mut intrinsic);
    let width = value(&bs.width);
    let min_val = value(&bs.min_width);
    let max_val = value(&bs.max_width);
    let min = min_val.unwrap_or_else(|| {
        if matches!(bs.min_width, LengthOrAuto::FitContent(Some(_))) { intrinsic().0 } else { 0.0 }
    });
    let max = max_val.unwrap_or_else(|| {
        if matches!(bs.max_width, LengthOrAuto::FitContent(Some(_))) { intrinsic().1 } else { f32::INFINITY }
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
    let bs = &b.style.box_style;
    let m_h = box_edges(&b.style, cb_w.unwrap_or(0.0)).margin.horizontal();
    let contained = contained_width(b);
    let mut intrinsic = || contained.map_or_else(|| intrinsic_content_widths(ctx, b), |w| (w, w));
    let mut value = |v: &LengthOrAuto| resolve_width_value(v, cb_w, avail, pb_w, m_h, bs.box_sizing, &mut intrinsic);
    let width = value(&bs.width);
    let min_val = value(&bs.min_width);
    let max_val = value(&bs.max_width);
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
        if matches!(bs.min_width, LengthOrAuto::FitContent(Some(_))) {
            intrinsic().0
        } else {
            0.0
        }
    });
    let max = max_val.unwrap_or_else(|| {
        if matches!(bs.max_width, LengthOrAuto::FitContent(Some(_))) {
            intrinsic().1
        } else {
            f32::INFINITY
        }
    });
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

/// Min-content and max-content widths of a flex container's content box (Flexbox §9.9.1).
pub(crate) fn intrinsic_flex(ctx: &mut Ctx, b: &BoxNode<'_>) -> (f32, f32) {
    let bs = &b.style.box_style;
    let e = box_edges(&b.style, 0.0);
    let pb_h = e.pb_height();
    let (min_h, max_h) = min_max(&bs.min_height, &bs.max_height, None, pb_h, bs.box_sizing);
    let own_h = content_size(&bs.height, None, pb_h, bs.box_sizing).map(|h| clamp(h, min_h, max_h));
    intrinsic_flex_with_height(ctx, b, own_h)
}

pub(crate) fn intrinsic_flex_with_height(ctx: &mut Ctx, b: &BoxNode<'_>, own_h: Option<f32>) -> (f32, f32) {
    intrinsic_flex_with_cb(ctx, b, own_h, None)
}

pub(crate) fn intrinsic_flex_with_cb(
    ctx: &mut Ctx,
    b: &BoxNode<'_>,
    own_h: Option<f32>,
    cb_h: Option<f32>,
) -> (f32, f32) {
    let bs = &b.style.box_style;
    let row = bs.flex_direction.is_row();
    let wrap = bs.flex_wrap != FlexWrap::NoWrap;
    let col_gap = bs.column_gap.resolve(0.0).max(0.0);
    let row_gap = bs.row_gap.resolve(own_h.unwrap_or(0.0)).max(0.0);
    let mut children: Vec<&BoxNode<'_>> = b
        .children
        .iter()
        .filter(|c| !c.is_out_of_flow() && c.style.inherited.visibility != makepad_web_css::Visibility::Collapse)
        .collect();
    if children.is_empty() {
        return (0.0, 0.0);
    }
    children.sort_by_key(|c| c.style.box_style.order);

    if !row && wrap {
        let e = box_edges(&b.style, 0.0);
        let (_, max_h) = min_max(&bs.min_height, &bs.max_height, cb_h, e.pb_height(), bs.box_sizing);
        if let Some(limit) = own_h.or(Some(max_h).filter(|v| v.is_finite())) {
            let (mut min_single, mut max_total) = (0.0f32, 0.0f32);
            let (mut col_min, mut col_max) = (0.0f32, 0.0f32);
            let (mut f_above, mut f_below, mut has_first) = (f32::NEG_INFINITY, f32::NEG_INFINITY, false);
            let (mut l_above, mut l_below, mut has_last) = (f32::NEG_INFINITY, f32::NEG_INFINITY, false);
            let (mut used, mut in_col, mut cols) = (0.0f32, 0usize, 0usize);
            let col_cross = |cm: f32, fa: f32, fb: f32, hf: bool, la: f32, lb: f32, hl: bool| {
                let mut v = cm;
                if hf { v = v.max(fa + fb); }
                if hl { v = v.max(la + lb); }
                v
            };
            for child in &children {
                let cs = &child.style.box_style;
                let ce = box_edges(&child.style, 0.0);
                let (pb_w, pb_h) = (ce.pb_width(), ce.pb_height());
                let (lo, hi) = outer_intrinsic_widths_with_height(ctx, child, own_h, None);
                let basis = if cs.flex_basis.is_auto() { &cs.height } else { &cs.flex_basis };
                let (min_ch, max_ch) = min_max(&cs.min_height, &cs.max_height, own_h, pb_h, cs.box_sizing);
                let h = content_size(basis, own_h, pb_h, cs.box_sizing).unwrap_or_else(|| {
                    let hi_border = (hi - ce.margin.horizontal()).max(0.0);
                    let hi_content = (hi_border - pb_w).max(0.0);
                    if let Some(r) = cs.aspect_ratio.effective(None).filter(|_| !matches!(child.kind, BoxKind::Replaced(_))) {
                        ratio_h(hi_content, r, pb_w, pb_h, cs.box_sizing)
                    } else {
                        (crate::flex::measure_height(ctx, child, WidthMode::Forced(hi_border), hi_border, own_h, false) - pb_h).max(0.0)
                    }
                });
                let outer_h = clamp(h, min_ch, max_ch) + pb_h + ce.margin.vertical();
                let gap = if in_col > 0 { row_gap } else { 0.0 };
                if in_col > 0 && used + gap + outer_h > limit + EPS {
                    min_single = min_single.max(col_min);
                    max_total += col_cross(col_max, f_above, f_below, has_first, l_above, l_below, has_last);
                    cols += 1;
                    (col_min, col_max, used, in_col) = (lo, hi, outer_h, 1);
                    (f_above, f_below, has_first) = (f32::NEG_INFINITY, f32::NEG_INFINITY, false);
                    (l_above, l_below, has_last) = (f32::NEG_INFINITY, f32::NEG_INFINITY, false);
                } else {
                    col_min = col_min.max(lo);
                    col_max = col_max.max(hi);
                    used += gap + outer_h;
                    in_col += 1;
                }
                if !ce.auto[3] && !ce.auto[1] {
                    match crate::align_util::resolve_align_self(cs, bs).kw {
                        crate::align_util::SelfKw::FirstBaseline => {
                            f_above = f_above.max(ce.margin.left);
                            f_below = f_below.max(hi - ce.margin.left);
                            has_first = true;
                        }
                        crate::align_util::SelfKw::LastBaseline => {
                            l_below = l_below.max(ce.margin.right);
                            l_above = l_above.max(hi - ce.margin.right);
                            has_last = true;
                        }
                        _ => {}
                    }
                }
            }
            if in_col > 0 {
                min_single = min_single.max(col_min);
                max_total += col_cross(col_max, f_above, f_below, has_first, l_above, l_below, has_last);
                cols += 1;
            }
            let gaps = col_gap * cols.saturating_sub(1) as f32;
            return (min_single, max_total + gaps);
        }
    }

    if !row {
        let (mut min, mut max) = (0.0f32, 0.0f32);
        let (mut f_above, mut f_below, mut has_first) = (f32::NEG_INFINITY, f32::NEG_INFINITY, false);
        let (mut l_above, mut l_below, mut has_last) = (f32::NEG_INFINITY, f32::NEG_INFINITY, false);
        for child in &children {
            let cs = &child.style.box_style;
            let ce = box_edges(&child.style, 0.0);
            let (lo, hi) = outer_intrinsic_widths_with_height(ctx, child, own_h, None);
            min = min.max(lo);
            max = max.max(hi);
            if !ce.auto[3] && !ce.auto[1] {
                match crate::align_util::resolve_align_self(cs, bs).kw {
                    crate::align_util::SelfKw::FirstBaseline => {
                        f_above = f_above.max(ce.margin.left);
                        f_below = f_below.max(hi - ce.margin.left);
                        has_first = true;
                    }
                    crate::align_util::SelfKw::LastBaseline => {
                        l_below = l_below.max(ce.margin.right);
                        l_above = l_above.max(hi - ce.margin.right);
                        has_last = true;
                    }
                    _ => {}
                }
            }
        }
        if has_first { max = max.max(f_above + f_below); }
        if has_last { max = max.max(l_above + l_below); }
        return (min, max);
    }

    // Row flex container (Flexbox 1 §9.9.1): (lo, hi, raw_fb, min_outer, max_outer, grow, shrink)
    let gaps = col_gap * children.len().saturating_sub(1) as f32;
    let mut row_items: Vec<(f32, f32, f32, f32, f32, f32, f32)> = Vec::with_capacity(children.len());
    for child in &children {
        let cs = &child.style.box_style;
        let ce = box_edges(&child.style, 0.0);
        let pb_w = ce.pb_width();
        let outer = pb_w + ce.margin.horizontal();
        let fixed_stretch = crate::sizing_l4::stretch_size(&cs.height, own_h, ce.margin.vertical(), ce.pb_height());
        let forced_h = fixed_stretch.or_else(|| own_h.filter(|_| {
            let align = cs.align_self.resolve(bs.align_items);
            !wrap
                && matches!(align, AlignItems::Normal | AlignItems::Stretch)
                && !matches!(cs.height, LengthOrAuto::Length(_))
                && !ce.auto[0]
                && !ce.auto[2]
        }).map(|h| {
            let (lo_h, hi_h) = min_max(&cs.min_height, &cs.max_height, own_h, ce.pb_height(), cs.box_sizing);
            clamp((h - ce.margin.vertical() - ce.pb_height()).max(0.0), lo_h, hi_h)
        }));
        let (outer_lo, outer_hi) = outer_intrinsic_widths_with_height(ctx, child, own_h, forced_h);
        let (mut min_w, max_w) = min_max(&cs.min_width, &cs.max_width, None, pb_w, cs.box_sizing);
        let main_value = |v| crate::sizing_l4::stretch_size(v, None, ce.margin.horizontal(), pb_w)
            .or_else(|| content_size(v, None, pb_w, cs.box_sizing));
        let spec_w = main_value(&cs.width);
        let spec_basis = if matches!(cs.flex_basis, LengthOrAuto::Auto) {
            spec_w
        } else {
            main_value(&cs.flex_basis)
        };
        let (cl, ch) = if !matches!(child.kind, BoxKind::Replaced(_)) {
            if let Some(h) = forced_h {
                intrinsic_content_widths_with_own_h(ctx, child, h)
            } else {
                intrinsic_content_widths(ctx, child)
            }
        } else {
            ((outer_lo - outer).max(0.0), (outer_hi - outer).max(0.0))
        };
        let main_scrolls = matches!(
            cs.overflow_x,
            makepad_web_css::Overflow::Hidden | makepad_web_css::Overflow::Scroll | makepad_web_css::Overflow::Auto
        );
        if matches!(cs.min_width, LengthOrAuto::Auto) && !main_scrolls {
            let auto_min = cl.min(spec_w.unwrap_or(f32::INFINITY)).min(max_w);
            min_w = min_w.max(auto_min);
        }
        let (mut lo, mut hi) = if !cs.flex_basis.is_auto() && !matches!(child.kind, BoxKind::Replaced(_)) {
            let sw = spec_w.unwrap_or(0.0);
            (clamp(cl.max(sw), min_w, max_w) + outer, clamp(ch.max(sw), min_w, max_w) + outer)
        } else {
            (outer_lo.max(min_w + outer), outer_hi.max(min_w + outer))
        };
        let min_o = min_w + outer;
        let max_o = if max_w.is_finite() { max_w + outer } else { f32::INFINITY };
        if let Some(basis) = spec_basis {
            let clamped_fb = clamp(basis, min_w, max_w) + outer;
            if cs.flex_grow == 0.0 {
                lo = lo.min(clamped_fb);
                hi = hi.min(clamped_fb);
            }
            if cs.flex_shrink == 0.0 {
                lo = lo.max(clamped_fb);
                hi = hi.max(clamped_fb);
            }
            hi = hi.max(lo);
            let raw_fb = if cs.flex_grow > 0.0 { basis + outer } else { clamped_fb };
            row_items.push((lo, hi, raw_fb, min_o, max_o, cs.flex_grow, cs.flex_shrink));
        } else {
            row_items.push((lo, hi, hi, min_o, max_o, cs.flex_grow, cs.flex_shrink));
        }
    }

    if wrap {
        let min = row_items.iter().map(|it| it.0).fold(0.0f32, f32::max);
        let max = row_items.iter().map(|it| it.1).sum::<f32>() + gaps;
        return (min, max.max(min));
    }

    let solve = |use_max: bool| -> f32 {
        let sum_grow: f32 = row_items.iter().map(|it| it.5).sum();
        let mut max_frac = 0.0f32;
        for &(lo, hi, fb, _, _, grow, _) in &row_items {
            let contrib = if use_max { hi } else { lo };
            let diff = contrib - fb;
            if diff > 0.0 && grow > 0.0 {
                let f = if grow < 1.0 { diff * grow } else { diff / grow };
                max_frac = max_frac.max(f);
            }
        }
        if max_frac > 0.0 {
            let scale = if sum_grow < 1.0 && sum_grow > 0.0 { 1.0 / sum_grow } else { 1.0 };
            let mut sum = gaps;
            for &(_, _, fb, min_o, max_o, grow, _) in &row_items {
                let sz = if grow > 0.0 {
                    clamp(fb + max_frac * grow * scale, min_o, max_o)
                } else {
                    clamp(fb, min_o, max_o)
                };
                sum += sz;
            }
            sum
        } else {
            row_items.iter().map(|&(lo, hi, _, _, _, _, _)| if use_max { hi } else { lo }).sum::<f32>() + gaps
        }
    };
    let min = solve(false);
    let max = solve(true).max(min);
    (min, max)
}
