#![forbid(unsafe_code)]

//! Block layout: box sizing, auto margins, vertical margin collapse,
//! replaced elements and intrinsic widths. [`layout_box`] is the entry every
//! formatting context lays a child out through.

use crate::box_tree::{BoxKind, BoxNode, InlineItem};
use crate::paintable::{AbsPending, Collapse, CollapsedSeg, Frag, FragItem, FragLine};
use crate::{flex, grid, ifc, table};
pub(crate) use crate::floats::{beside_floats, place_inline_float, FloatContext};
pub(crate) use crate::sizing::{
    box_edges, clamp, collapsed_table, content_size, intrinsic_content_widths_with_own_h, min_max,
    natural_ratio, natural_size, ratio_box, ratio_h, ratio_w, replaced_used_size, resolve_width_value,
    width_limits, BoxEdges,
};
use crate::sizing::make_marker;
use crate::bfc_floats::layout_block_children_in_bfc;
use makepad_web_css::{Clear, ComputedStyle, ContainerType, Display, LengthOrAuto};
use makepad_web_types::{EdgeSizes, Point, Rect, Size, TextMeasurer};

/// Slack for float rounding when testing whether something fits.
pub(crate) const EPS: f32 = 0.01;

pub(crate) struct Ctx<'m> {
    pub measurer: &'m mut dyn TextMeasurer,
    pub viewport: Size,
    /// True while laying out descendants of an active `line-clamp` container so
    /// `text-wrap: balance` runs after clamping rather than before (CSS Overflow 4 §5).
    pub in_line_clamp: bool,
    /// The fonts of this layout, interned once each (see [`crate::font_cache`]).
    pub fonts: crate::font_cache::FontSpecCache,
}

/// How a box with `width: auto` takes its width.
#[derive(Clone, Copy, Debug)]
pub(crate) enum WidthMode {
    /// Fill the containing block (a block in normal flow).
    Stretch,
    /// Shrink to fit (inline-block, float, absolutely positioned).
    FitContent,
    /// The border-box width is given (a flex item); min and max are
    /// already applied.
    Forced(f32),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Constraint {
    pub cb_width: f32,
    /// The containing block's height when it is definite.
    pub cb_height: Option<f32>,
    pub width: WidthMode,
    /// The border-box height, when the parent imposes one.
    pub forced_height: Option<f32>,
    /// The box's margins do not collapse with its children's (flex item,
    /// atomic inline, absolutely positioned box, root).
    pub independent: bool,
}

/// CSS Sizing 4 §2.1: `aspect-ratio` does not apply to internal table boxes.
pub(crate) fn ratio_applies(kind: &BoxKind) -> bool {
    !matches!(
        kind,
        BoxKind::TableCell { .. }
            | BoxKind::TableRow
            | BoxKind::TableRowGroup
            | BoxKind::TableColumn { .. }
            | BoxKind::TableColumnGroup { .. }
    )
}

/// Min-content and max-content widths of the content box, cached on the box.
pub(crate) fn intrinsic_content_widths(ctx: &mut Ctx, b: &BoxNode<'_>) -> (f32, f32) {
    if b.style.box_style.is_query_container() && !matches!(b.kind, BoxKind::Replaced(_)) {
        return (0., 0.);
    }
    if let Some(v) = b.intrinsic.get() {
        return v;
    }
    let v = match &b.kind {
        BoxKind::Replaced(_) => {
            let s = replaced_used_size(ctx, b, None, None);
            (s.width, s.width)
        }
        BoxKind::Flex => flex::intrinsic_flex(ctx, b),
        BoxKind::Grid => grid::intrinsic_grid(ctx, b),
        BoxKind::Table => table::intrinsic_table(ctx, b, &table::Table::new(b)),
        BoxKind::Fieldset => crate::fieldset::intrinsic_fieldset(ctx, b),
        _ if crate::bfc_wm::handles(b) => crate::bfc_wm::intrinsic_widths(ctx, b, None),
        _ if b.inline_content => crate::inline_segs::intrinsic_inline(ctx, b),
        _ => crate::sizing::intrinsic_block_children_widths(ctx, b),
    };
    let lo = v.0.max(0.0);
    let v = (lo, v.1.max(lo));
    b.intrinsic.set(Some(v));
    v
}

// A keyword basis is measured in the property's box-sizing space. The
// calculation is evaluated there and the result converted back to content size.
pub(crate) fn calculated_size(bs: &makepad_web_css::BoxStyle, id: makepad_web_css::PropId,
    cb: Option<f32>, pb: f32, keyword: Option<f32>) -> Option<f32> {
    let calc = bs.calc_size_expression(id)?;
    let inset = if bs.box_sizing == makepad_web_css::BoxSizing::BorderBox { pb } else { 0.0 };
    let value = calc.resolve(cb, &|_| keyword.map(|n| n + inset))?;
    Some((value - inset).max(0.0))
}

/// What a box contributes to its container's intrinsic widths: its
/// min-content and max-content border-box widths plus its fixed margins.
/// Percentages count as `auto`.
pub(crate) fn outer_intrinsic_widths(ctx: &mut Ctx, b: &BoxNode<'_>) -> (f32, f32) {
    let bs = &b.style.box_style;
    let mut e = box_edges(&b.style, 0.0);
    if collapsed_table(&b.style) && matches!(b.kind, BoxKind::Table) {
        let table = table::Table::new(b);
        e.border = table.outer_border().unwrap_or_default();
        table::intrinsic_table(ctx, b, &table);
    }
    let pb = e.pb_width();
    let (lo, hi, min_w, max_w) = if matches!(b.kind, BoxKind::Replaced(_)) {
        let (mut lo, hi) = intrinsic_content_widths(ctx, b);
        let (min_w, max_w) = crate::sizing::replaced_min_max_w(bs, pb, hi);
        if bs.width.has_percent() || bs.max_width.has_percent() {
            lo = 0.0;
        }
        (lo, hi, min_w, max_w)
    } else {
        let pb_h = e.pb_height();
        let (min_h, max_h) = min_max(&bs.min_height, &bs.max_height, None, pb_h, bs.box_sizing);
        let own_h = content_size(&bs.height, None, pb_h, bs.box_sizing).map(|h| clamp(h, min_h, max_h));
        let eff_ar = ratio_applies(&b.kind).then(|| bs.aspect_ratio.effective(None)).flatten();
        let m_h = e.margin.horizontal();
        let (specified, min_w, max_w) = if let (Some(r), Some(h)) = (eff_ar, own_h) {
            let rw = ratio_w(h, r, pb, pb_h, ratio_box(bs));
            let mut intr = || (rw, rw);
            let mut val = |v: &LengthOrAuto| resolve_width_value(v, None, f32::INFINITY, pb, m_h, bs.box_sizing, &mut intr);
            let w = val(&bs.width);
            let mn = val(&bs.min_width).unwrap_or_else(|| if matches!(bs.min_width, LengthOrAuto::FitContent(Some(_))) { rw } else { 0.0 });
            let mx = val(&bs.max_width).unwrap_or_else(|| if matches!(bs.max_width, LengthOrAuto::FitContent(Some(_))) { rw } else { f32::INFINITY });
            (w, mn, mx)
        } else {
            width_limits(ctx, b, None, f32::INFINITY, pb)
        };
        let (lo, hi) = match (&bs.width, specified) {
            (LengthOrAuto::FitContent(None), _) | (_, None) => {
                if let (Some(r), Some(h)) = (eff_ar, own_h) {
                    let w = ratio_w(h, r, pb, pb_h, ratio_box(bs));
                    if bs.min_width.is_auto() && !crate::sizing::axis_scrolls(bs.overflow_x) && bs.container_type == ContainerType::Normal {
                        let min_c = intrinsic_content_widths_with_own_h(ctx, b, h).0;
                        let eff = w.max(min_c.min(max_w));
                        (eff, eff)
                    } else {
                        (w, w)
                    }
                } else if let Some(h) = own_h {
                    intrinsic_content_widths_with_own_h(ctx, b, h)
                } else {
                    intrinsic_content_widths(ctx, b)
                }
            }
            (_, Some(w)) => (w, w),
        };
        // CSS Sizing 3 §5.2.1 (CSSWG #10721): `min-width: fit-content` and
        // `max-width: fit-content` act as `min-content` for the min-content
        // contribution and `max-content` for the max-content contribution.
        let min_fit = matches!(bs.min_width, LengthOrAuto::FitContent(None));
        let max_fit = matches!(bs.max_width, LengthOrAuto::FitContent(None));
        let (min_lo, max_lo) = if min_fit || max_fit {
            let ic_min = if let (Some(r), Some(h)) = (eff_ar, own_h) {
                ratio_w(h, r, pb, pb_h, ratio_box(bs))
            } else if let Some(h) = own_h {
                intrinsic_content_widths_with_own_h(ctx, b, h).0
            } else {
                intrinsic_content_widths(ctx, b).0
            };
            (if min_fit { ic_min } else { min_w }, if max_fit { ic_min } else { max_w })
        } else {
            (min_w, max_w)
        };
        use makepad_web_css::PropId as P;
        let calc = |id, size| calculated_size(bs, id, None, pb, Some(size)).unwrap_or(size);
        let mut lo = clamp(calc(P::Width, lo), calc(P::MinWidth, min_lo), calc(P::MaxWidth, max_lo));
        let mut hi = clamp(calc(P::Width, hi), calc(P::MinWidth, min_w), calc(P::MaxWidth, max_w));
        if let (Some(r), None) = (eff_ar, own_h) {
            if !matches!(bs.width, LengthOrAuto::Length(_)) && (min_h > 0.0 || max_h.is_finite()) {
                let rbox = ratio_box(bs);
                let t_min = if min_h > 0.0 { ratio_w(min_h, r, pb, pb_h, rbox) } else { 0.0 };
                let t_max = if max_h.is_finite() { ratio_w(max_h, r, pb, pb_h, rbox) } else { f32::INFINITY };
                let cap_max = if matches!(bs.max_width, LengthOrAuto::Length(_)) { max_w } else { f32::INFINITY };
                let eff_t_min = t_min.min(cap_max);
                lo = clamp(lo, eff_t_min, t_max).max(min_w);
                hi = clamp(hi, eff_t_min, t_max).max(min_w);
            }
        }
        return (lo + pb + e.margin.horizontal(), hi + pb + e.margin.horizontal());
    };
    use makepad_web_css::PropId as P;
    let calc = |id, size| calculated_size(bs, id, None, pb, Some(size)).unwrap_or(size);
    let (lo, hi) = (calc(P::Width, lo), calc(P::Width, hi));
    let (min_w, max_w) = (calc(P::MinWidth, min_w), calc(P::MaxWidth, max_w));
    let outer = pb + e.margin.horizontal();
    (clamp(lo, min_w, max_w) + outer, clamp(hi, min_w, max_w) + outer)
}

/// True when the box must be laid out again if its height changes after
/// layout: its children read that height.
pub(crate) fn height_sensitive(b: &BoxNode<'_>) -> bool {
    let reads_height = |s: &ComputedStyle| {
        let bs = &s.box_style;
        bs.height.has_percent()
            || bs.min_height.has_percent()
            || bs.max_height.has_percent()
            || bs.inset.top.has_percent()
            || bs.inset.bottom.has_percent()
    };
    matches!(b.kind, BoxKind::Flex | BoxKind::Grid | BoxKind::Table)
        || b.children.iter().any(|c| reads_height(&c.style) || (c.style.box_style.height.is_auto() && height_sensitive(c)))
        || b.inline.iter().any(|i| match i {
            InlineItem::Atomic(a) => reads_height(&a.style) || height_sensitive(a),
            InlineItem::Open { style, .. } => reads_height(style),
            _ => false,
        })
}

/// Gives auto margins the free space (CSS 2.1 §10.3.3). When none takes
/// it, or there is none, the box is overconstrained and `margin-right`
/// absorbs it; [`layout_block_children`] gives it to `margin-left` instead
/// when the containing block is `direction: rtl`.
pub(crate) fn center_with_auto_margins(e: &mut BoxEdges, cb_width: f32, border_box_width: f32) {
    let free = cb_width - border_box_width - e.margin.horizontal();
    if free > 0.0 && (e.auto[3] || e.auto[1]) {
        let share = if e.auto[3] && e.auto[1] { free / 2.0 } else { free };
        if e.auto[3] { e.margin.left = share }
        if e.auto[1] { e.margin.right = share }
    } else {
        e.margin.right = cb_width - border_box_width - e.margin.left;
    }
}

fn layout_replaced<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint) -> Frag<'a> {
    let BoxKind::Replaced(r) = &b.kind else {
        return Frag::new(b);
    };
    let bs = &b.style.box_style;
    let mut e = box_edges(&b.style, c.cb_width);
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());
    let mut size = replaced_used_size(ctx, b, Some(c.cb_width), c.cb_height);
    let natural = natural_size(ctx, b, r);
    let nr = natural_ratio(r, natural);
    let eff_ratio = crate::sizing::effective_ratio(&bs.aspect_ratio, nr);
    let rbox = ratio_box(bs);
    use makepad_web_css::PropId as P;
    let calc_w = calculated_size(bs, P::Width, Some(c.cb_width), pb_w, Some(size.width));
    let calc_h = calculated_size(bs, P::Height, c.cb_height, pb_h, Some(size.height));
    if let Some(w) = calc_w {
        let (lo, hi) = min_max(&bs.min_width, &bs.max_width, Some(c.cb_width), pb_w, bs.box_sizing);
        size.width = clamp(w, lo, hi);
        if calc_h.is_none() && matches!(bs.height, LengthOrAuto::Auto) {
            if let Some(r) = eff_ratio {
                let (lo, hi) = min_max(&bs.min_height, &bs.max_height, c.cb_height, pb_h, bs.box_sizing);
                size.height = clamp(ratio_h(size.width, r, pb_w, pb_h, rbox), lo, hi);
            }
        }
    }
    if let Some(h) = calc_h {
        let (lo, hi) = min_max(&bs.min_height, &bs.max_height, c.cb_height, pb_h, bs.box_sizing);
        size.height = clamp(h, lo, hi);
        if calc_w.is_none() && matches!(bs.width, LengthOrAuto::Auto) {
            if let Some(r) = eff_ratio {
                let (lo, hi) = min_max(&bs.min_width, &bs.max_width, Some(c.cb_width), pb_w, bs.box_sizing);
                size.width = clamp(ratio_w(size.height, r, pb_w, pb_h, rbox), lo, hi);
            }
        }
    }
    let forced_w = matches!(c.width, WidthMode::Forced(_));
    if let WidthMode::Forced(w) = c.width {
        let forced = (w - pb_w).max(0.0);
        if c.forced_height.is_none() && bs.height.is_auto() {
            if let Some(rat) = eff_ratio {
                let (min_h, max_h) = min_max(&bs.min_height, &bs.max_height, c.cb_height, pb_h, bs.box_sizing);
                size.height = clamp(ratio_h(forced, rat, pb_w, pb_h, rbox), min_h, max_h);
            }
        }
        size.width = forced;
    }
    if let Some(h) = c.forced_height {
        let forced = (h - pb_h).max(0.0);
        if !forced_w && bs.width.is_auto() {
            if let Some(rat) = eff_ratio {
                let (min_w, max_w) = min_max(&bs.min_width, &bs.max_width, Some(c.cb_width), pb_w, bs.box_sizing);
                size.width = clamp(ratio_w(forced, rat, pb_w, pb_h, rbox), min_w, max_w);
            }
        }
        size.height = forced;
    }
    if matches!(c.width, WidthMode::Stretch) && !b.inline_level {
        center_with_auto_margins(&mut e, c.cb_width, size.width + pb_w);
    }
    let mut frag = Frag::new(b);
    frag.size = Size::new(size.width + pb_w, size.height + pb_h);
    frag.mt = Collapse::of(e.margin.top);
    frag.mb = Collapse::of(e.margin.bottom);
    frag.margin = e.margin;
    frag.padding = e.padding;
    frag.border = e.border;
    frag.content = r.content.clone();
    frag.intrinsic_size = r.intrinsic;
    make_marker(ctx, b, &mut frag, 0.0);
    frag
}
/// What a formatting context hands back for the contents of a box.
/// Positions are relative to the content box.
pub(crate) struct Inner<'a> {
    pub collapsed_edges: Vec<CollapsedSeg>,
    pub grid_tracks: Option<(Vec<f32>, Vec<f32>)>,
    pub grid_abspos: Option<Box<crate::grid_place::GridAbsInfo>>,
    pub children: Vec<Frag<'a>>,
    pub lines: Vec<FragLine>,
    /// The content height when the box's height is `auto`.
    pub height: f32,
    /// Unclamped natural content height (used by CSS Sizing 4 §5.2 automatic minimum
    /// size when `aspect-ratio` sets a definite height on a flex/grid container).
    pub content_min_height: f32,
    pub first_baseline: Option<f32>,
    pub last_baseline: Option<f32>,
    pub abs: Vec<AbsPending<'a>>,
    /// Child margins that collapse through the box's top and bottom edges.
    pub mt: Collapse,
    pub mb: Collapse,
    /// Nothing inside separates the box's top and bottom margins.
    pub collapse_through: bool,
    /// True when `mb` collapsed with a cleared child's top margin (CSS 2.1 §8.3.1).
    pub mb_has_clearance: bool,
    /// For tables with in-flow captions: `(caption_count, total_caption_height)`.
    pub table_caps: (usize, f32),
    /// Number of emergency mid-word splits (`overflow-wrap`) made during inline layout.
    pub balance_splits: usize,
}

impl<'a> Inner<'a> {
    pub fn empty() -> Self {
        Inner {
            collapsed_edges: Vec::new(),
            grid_tracks: None,
            grid_abspos: None,
            children: Vec::new(),
            lines: Vec::new(),
            height: 0.0,
            content_min_height: 0.0,
            first_baseline: None,
            last_baseline: None,
            abs: Vec::new(),
            mt: Collapse::default(),
            mb: Collapse::default(),
            collapse_through: true,
            mb_has_clearance: false,
            table_caps: (0, 0.0),
            balance_splits: 0,
        }
    }
}

/// Reflows a clamp container's block children for a balancing probe. Every
/// clamp container establishes its own block formatting context.
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_block_children<'a>(
    ctx: &mut Ctx, b: &'a BoxNode<'a>, content_w: f32, definite_h: Option<f32>,
    collapse_top: bool, include_bottom_margin: bool, mt_base: (f32, Collapse, usize),
    floats: &mut FloatContext, origin: Point,
) -> Inner<'a> {
    layout_block_children_in_bfc(ctx, b, content_w, definite_h, collapse_top, include_bottom_margin,
        mt_base, floats, origin, true)
}

pub(crate) fn effective_clamp(bs: &makepad_web_css::BoxStyle) -> Option<makepad_web_css::LineClamp> {
    bs.clamp_lines().or_else(|| {
        (bs.legacy_box && bs.box_orient_vertical)
            .then(|| bs.std_line_clamp.clone())
            .flatten()
    })
}

pub(crate) fn independent_box(b: &BoxNode<'_>) -> bool {
    let bs = &b.style.box_style;
    matches!(b.kind, BoxKind::Flex | BoxKind::Grid | BoxKind::Table | BoxKind::TableCell { .. } | BoxKind::Fieldset)
        || matches!(bs.display, Display::FlowRoot | Display::InlineBlock)
        || bs.ext.as_deref().and_then(|e| e.display_css).is_some_and(|s| s.contains("flow-root"))
        || bs.is_scroll_container()
        || bs.is_query_container()
        || effective_clamp(bs).is_some()
        || b.is_float()
}

/// Lays out one box and everything in normal flow inside it. The returned
/// fragment's position is the caller's to set; its out-of-flow descendants
/// wait in `abs` for [`crate::positioned::finish_positioned`].
pub(crate) fn layout_box<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint) -> Frag<'a> {
    layout_box_in_bfc(ctx, b, c, &mut FloatContext::default(), Point::ZERO, box_edges(&b.style, c.cb_width), false, false, (0.0, Collapse::default(), 0))
}

/// Table cell layout uses the winning half borders for all sizing, including
/// percentages on descendants and border-box width and height constraints.
pub(crate) fn layout_box_with_border<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint, border: EdgeSizes) -> Frag<'a> {
    let mut e = box_edges(&b.style, c.cb_width);
    e.border = border;
    layout_box_in_bfc(ctx, b, c, &mut FloatContext::default(), Point::ZERO, e, false, false, (0.0, Collapse::default(), 0))
}

/// A column flex item's content suggestion or flex base size measures the
/// contents without imposing the item's preferred height; `ignore_ratio` also
/// omits its preferred ratio when measuring the content size suggestion.
pub(crate) fn measure_intrinsic_height(ctx: &mut Ctx, b: &BoxNode<'_>, c: &Constraint, ignore_ratio: bool) -> f32 {
    let e = box_edges(&b.style, c.cb_width);
    layout_box_in_bfc(ctx, b, c, &mut FloatContext::default(), Point::ZERO, e, true, ignore_ratio, (0.0, Collapse::default(), 0)).size.height
}

/// Lays out `b` ignoring its own `height`, `min-height`, `max-height` and
/// `aspect-ratio` (used for column flex items whose main size is indefinite
/// and overridden by `flex-basis`).
pub(crate) fn layout_box_intrinsic_height<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint) -> Frag<'a> {
    let e = box_edges(&b.style, c.cb_width);
    layout_box_in_bfc(ctx, b, c, &mut FloatContext::default(), Point::ZERO, e, true, true, (0.0, Collapse::default(), 0))
}

/// Every box is laid out through here. Outside a profiled pass (`compute_layout_profiled`
/// with a profile) the profiler costs this one thread-local flag test per box and nothing else.
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_box_in_bfc<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint,
                         inherited: &mut FloatContext, at: Point, e: BoxEdges, intrinsic_height: bool, ignore_ratio: bool, mt_base: (f32, Collapse, usize)) -> Frag<'a> {
    if !crate::profile::active() {
        return layout_box_unprofiled(ctx, b, c, inherited, at, e, intrinsic_height, ignore_ratio, mt_base);
    }
    use crate::profile::LayoutContextKind as Kind;
    let kind = match b.kind {
        BoxKind::Replaced(_) => Kind::Replaced,
        BoxKind::Flex => Kind::Flex,
        BoxKind::Grid => Kind::Grid,
        BoxKind::Table => Kind::Table,
        // Any other box is a block container: of lines, or of blocks.
        _ if b.inline_content => Kind::Inline,
        _ => Kind::Block,
    };
    crate::profile::enter(kind, b.id);
    let frag = layout_box_unprofiled(ctx, b, c, inherited, at, e, intrinsic_height, ignore_ratio, mt_base);
    crate::profile::exit();
    frag
}

#[allow(clippy::too_many_arguments)]
fn layout_box_unprofiled<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint,
                         inherited: &mut FloatContext, at: Point, mut e: BoxEdges, intrinsic_height: bool, ignore_ratio: bool, mt_base: (f32, Collapse, usize)) -> Frag<'a> {
    if let BoxKind::Replaced(_) = b.kind {
        return layout_replaced(ctx, b, c);
    }
    if let Some(f) = crate::bfc_wm::layout_root(ctx, b, c, &e, intrinsic_height) { return f }
    let style = &*b.style;
    let bs = &style.box_style;
    let table = matches!(b.kind, BoxKind::Table).then(|| table::Table::new(b));
    if let Some(t) = &table {
        if let Some(border) = t.outer_border() { e.border = border }
        table::intrinsic_table(ctx, b, t);
    }
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());

    let available = (c.cb_width - e.margin.horizontal() - pb_w).max(0.0);
    let specified_h = if intrinsic_height { None } else { content_size(&bs.height, c.cb_height, pb_h, bs.box_sizing) };
    let table_cell = matches!(b.kind, BoxKind::TableCell { .. });
    let (min_height, max_height) = if intrinsic_height || table_cell {
        (&LengthOrAuto::Auto, &LengthOrAuto::Auto)
    } else {
        (&bs.min_height, &bs.max_height)
    };
    let (min_h, max_h) = min_max(min_height, max_height, c.cb_height, pb_h, bs.box_sizing);
    let (specified_h, min_h, max_h) = if intrinsic_height { (specified_h, min_h, max_h) } else {
        crate::sizing_l4::stretch_axis([&bs.height, min_height, max_height], c.cb_height, crate::sizing_l4::block_margins(b, &e.margin), pb_h, (specified_h, min_h, max_h))
    };
    use makepad_web_css::PropId as P;
    let height_calc = |id, basis| if intrinsic_height || (table_cell && id != P::Height) { None }
        else { calculated_size(bs, id, c.cb_height, pb_h, basis) };
    let specified_h = height_calc(P::Height, specified_h).or(specified_h);
    let is_intr_h = |v: &LengthOrAuto| {
        matches!(v, LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_))
    };
    // On the table's block axis the intrinsic keywords behave as the
    // automatic size. Rows can still grow the grid beyond its preferred size.
    let vertical = style.inherited.writing_mode().is_vertical();
    let table_block_keyword = |v: &LengthOrAuto| table.is_some()
        && matches!(v, LengthOrAuto::MinContent | LengthOrAuto::MaxContent);
    let min_h_intr = is_intr_h(min_height) && (vertical || !table_block_keyword(min_height));
    let max_h_intr = is_intr_h(max_height) && (vertical || !table_block_keyword(max_height));
    let col_wrap_flex_spec_h = matches!(b.kind, BoxKind::Flex)
        && !bs.flex_direction.is_row()
        && bs.flex_wrap != makepad_web_css::FlexWrap::NoWrap
        && specified_h.is_some();
    let own_h = c.forced_height.map(|h| (h - pb_h).max(0.0)).or_else(|| {
        if (min_h_intr || max_h_intr) && !col_wrap_flex_spec_h {
            None
        } else {
            specified_h.map(|h| clamp(h, min_h, max_h))
        }
    });
    let ratio = if ignore_ratio || !ratio_applies(&b.kind) { None } else { bs.aspect_ratio.effective(None) };
    let rbox = ratio_box(bs);
    let (specified_w, min_w, max_w) = if let Some(h) = own_h {
        let mut intrinsic = || {
            if let Some(r) = ratio {
                let w = ratio_w(h, r, pb_w, pb_h, rbox);
                (w, w)
            } else {
                intrinsic_content_widths_with_own_h(ctx, b, h)
            }
        };
        let m_h = e.margin.horizontal();
        let mut val = |v: &LengthOrAuto| resolve_width_value(v, Some(c.cb_width), available, pb_w, m_h, bs.box_sizing, &mut intrinsic);
        (val(&bs.width), val(&bs.min_width).unwrap_or(0.0), val(&bs.max_width).unwrap_or(f32::INFINITY))
    } else if matches!(b.kind, BoxKind::Grid) {
        crate::sizing::grid_width_limits(ctx, b, c.cb_width, own_h, available, pb_w, min_h, max_h)
    } else {
        width_limits(ctx, b, Some(c.cb_width), available, pb_w)
    };
    let min_w = if vertical && table_block_keyword(&bs.min_width) { 0.0 } else { min_w };
    let max_w = if vertical && table_block_keyword(&bs.max_width) { f32::INFINITY } else { max_w };
    let sizes = crate::sizing_l4::stretch_axis([&bs.width, &bs.min_width, &bs.max_width], Some(c.cb_width), e.margin.horizontal(), pb_w, (specified_w, min_w, max_w));
    let (mut specified_w, min_w, max_w) = sizes;
    let auto_basis = || match c.width {
        WidthMode::FitContent => { let (lo, hi) = intrinsic_content_widths(ctx, b); hi.min(available.max(lo)) }
        _ => available,
    };
    if bs.ext.as_deref().and_then(|e| e.extra(P::Width)).is_some() {
        let basis = specified_w.unwrap_or_else(auto_basis);
        specified_w = calculated_size(bs, P::Width, Some(c.cb_width), pb_w, Some(basis)).or(specified_w);
    }
    let min_w = calculated_size(bs, P::MinWidth, Some(c.cb_width), pb_w, Some(min_w)).unwrap_or(min_w);
    let max_w = calculated_size(bs, P::MaxWidth, Some(c.cb_width), pb_w, Some(max_w)).unwrap_or(max_w);
    let width_is_length = matches!(bs.width, LengthOrAuto::Length(_) | LengthOrAuto::Stretch(_));
    if let (Some(r), false, false) = (ratio, width_is_length, matches!(c.width, WidthMode::Forced(_))) {
        // A definite height gives an auto/intrinsic-keyword width through the ratio.
        if let Some(h) = own_h {
            let mut w = ratio_w(h, r, pb_w, pb_h, rbox);
            if bs.min_width.is_auto() && !crate::sizing::axis_scrolls(bs.overflow_x) && bs.container_type == ContainerType::Normal {
                let min_c = intrinsic_content_widths_with_own_h(ctx, b, h).0;
                w = w.max(min_c.min(max_w));
            }
            specified_w = Some(w);
        }
    }
    let apply_ratio_limits = |w: f32| {
        if !width_is_length && own_h.is_none() {
            if let Some(r) = ratio {
                let t_min = if min_h > 0.0 { ratio_w(min_h, r, pb_w, pb_h, rbox) } else { 0.0 };
                let t_max = if max_h.is_finite() { ratio_w(max_h, r, pb_w, pb_h, rbox) } else { f32::INFINITY };
                return clamp(w, t_min, t_max);
            }
        }
        w
    };
    let auto_width = |preferred| {
        let w = apply_ratio_limits(specified_w.unwrap_or(preferred));
        clamp(w, min_w, max_w)
    };
    let table_min_floor = matches!(b.kind, BoxKind::Table) && bs.container_type == ContainerType::Normal;
    let content_w = match c.width {
        WidthMode::Forced(w) => {
            let w = (w - pb_w).max(0.0);
            let w = if b.is_out_of_flow() {
                calculated_size(bs, P::Width, Some(c.cb_width), pb_w, Some(w)).map_or(w, |w| clamp(w, min_w, max_w))
            } else { w };
            if table_min_floor { w.max(intrinsic_content_widths(ctx, b).0) } else { w }
        }
        WidthMode::Stretch if matches!(b.kind, BoxKind::Table) => {
            let (lo, hi) = intrinsic_content_widths(ctx, b);
            let w = auto_width(hi.min(available));
            if table_min_floor { w.max(lo) } else { w }
        }
        // A vertical flow root's automatic block size comes from its contents.
        WidthMode::Stretch if !c.independent
            && b.style.inherited.writing_mode().is_vertical() && specified_w.is_none() => {
            let preferred = match b.kind {
                BoxKind::Flex => crate::writing_flex_pos::intrinsic_widths(ctx, b, own_h).1,
                BoxKind::Grid if crate::grid_wm::vertical_grid(b).is_some() =>
                    grid::intrinsic_grid_with_bounds(ctx, b, own_h, (min_w, max_w), (min_h, max_h)).1,
                BoxKind::Fieldset => crate::fieldset::intrinsic_fieldset_with_height(ctx, b, own_h).1,
                _ if crate::bfc_wm::handles(b) => crate::bfc_wm::intrinsic_widths(ctx, b, own_h).1,
                _ => available,
            };
            auto_width(preferred)
        }
        WidthMode::Stretch => auto_width(available),
        WidthMode::FitContent if specified_w.is_some() => {
            let w = auto_width(available);
            if table_min_floor { w.max(intrinsic_content_widths(ctx, b).0) } else { w }
        }
        WidthMode::FitContent => {
            let (lo, hi) = if matches!(b.kind, BoxKind::Grid) {
                grid::intrinsic_grid_with_bounds(ctx, b, own_h, (min_w, max_w), (min_h, max_h))
            } else {
                match own_h {
                    Some(h) => intrinsic_content_widths_with_own_h(ctx, b, h),
                    None => intrinsic_content_widths(ctx, b),
                }
            };
            let w = auto_width(hi.min(available.max(lo)));
            if table_min_floor { w.max(lo) } else { w }
        }
    };
    if matches!(c.width, WidthMode::Stretch) {
        center_with_auto_margins(&mut e, c.cb_width, content_w + pb_w);
    }

    let specified_h = if matches!(b.kind, BoxKind::Fieldset) && style.inherited.writing_mode().is_vertical()
        && !intrinsic_height && c.forced_height.is_none() && is_intr_h(&bs.height) {
        let avail = c.cb_height.unwrap_or(ctx.viewport.height) - e.margin.vertical() - pb_h;
        resolve_width_value(&bs.height, c.cb_height, avail, pb_h, e.margin.vertical(), bs.box_sizing,
            &mut || crate::bfc_wm::inline_intrinsic(ctx, b, Some(content_w)))
    } else { specified_h };
    let ratio_height = match (c.forced_height, specified_h, ratio) {
        (None, None, Some(r)) => Some(clamp(ratio_h(content_w, r, pb_w, pb_h, rbox), min_h, max_h)),
        _ => None,
    };
    let definite_h = match c.forced_height {
        Some(h) => Some((h - pb_h).max(0.0)),
        None => specified_h.map(|h| clamp(h, min_h, max_h)).or(ratio_height)
            .or_else(|| (bs.container_type == ContainerType::Size).then(|| clamp(0., min_h, max_h))),
    };
    let layout_h = if c.forced_height.is_none() && (min_h_intr || max_h_intr) && !col_wrap_flex_spec_h {
        None
    } else {
        definite_h
    };

    let independent = c.independent || independent_box(b);
    let origin = Point::new(e.border.left + e.padding.left, e.border.top + e.padding.top);
    let mut own_floats = FloatContext::default();
    let (floats, bfc_origin) = if independent { (&mut own_floats, Point::ZERO) }
        else { (inherited, Point::new(at.x + e.margin.left + origin.x, at.y + origin.y)) };
    let collapse_top = !independent && e.border.top == 0.0 && e.padding.top == 0.0;
    let include_bottom_margin = independent || e.border.bottom > 0.0 || e.padding.bottom > 0.0;
    let child_cb_h = layout_h.or_else(|| {
        (b.id.is_none() && bs.height.is_auto() && c.forced_height.is_none() && matches!(b.kind, BoxKind::Block))
            .then_some(c.cb_height)
            .flatten()
    });
    let block_mt_base = if collapse_top { mt_base } else { (bfc_origin.y, Collapse::default(), floats.shelves.len()) };

    let active_clamp = if matches!(b.kind, BoxKind::Fieldset) { None } else { effective_clamp(bs) };
    let saved_in_clamp = ctx.in_line_clamp;
    if active_clamp.is_some() {
        ctx.in_line_clamp = true;
    } else if independent
        || bs.is_scroll_container()
        || bs.is_query_container()
        || matches!(b.kind, BoxKind::Flex | BoxKind::Grid | BoxKind::Table | BoxKind::Fieldset)
    {
        ctx.in_line_clamp = false;
    }
    let saved_floats_for_balance = (active_clamp.is_some()
        && ((b.inline_content && b.style.inherited.text_wrap == makepad_web_css::TextWrap::Balance)
            || (!b.inline_content
                && b.children.iter().any(|ch| {
                    ch.inline_content
                        && ch.style.inherited.text_wrap == makepad_web_css::TextWrap::Balance
                }))))
        .then(|| floats.clone());
    let mut inner = if matches!(b.kind, BoxKind::Fieldset) {
        crate::fieldset::layout_fieldset(ctx, b, content_w, layout_h, e.border.top, e.padding.top)
    } else if matches!(b.kind, BoxKind::Grid) {
        grid::layout_grid(ctx, b, content_w, layout_h, min_h, max_h, e.padding)
    } else if let Some(table) = table {
        table::layout_table(ctx, b, table, content_w, content_w + pb_w, layout_h, min_h, max_h, c.forced_height.is_some())
    } else if matches!(b.kind, BoxKind::Flex) {
        flex::layout_flex(ctx, b, content_w, layout_h, min_h, max_h)
    } else if b.inline_content {
        ifc::layout_inline(ctx, b, content_w, child_cb_h, floats, bfc_origin)
    } else {
        layout_block_children_in_bfc(ctx, b, content_w, child_cb_h, collapse_top, include_bottom_margin,
            block_mt_base, floats, bfc_origin, independent)
    };
    ctx.in_line_clamp = saved_in_clamp;
    if let Some(clamp) = active_clamp.as_ref() {
        // An `auto` clamp fills the height the box may take: its height, or the larger of
        // its minimum and maximum heights.
        let limit = definite_h.unwrap_or(max_h.max(min_h));
        let was_clamped = if let Some(h) = crate::line_clamp::apply_line_clamp(ctx, &mut inner, style, content_w, clamp, limit) {
            inner.height = h;
            true
        } else {
            false
        };
        if let Some(init_floats) = saved_floats_for_balance {
            crate::ifc_balance::balance_after_clamp(
                ctx,
                b,
                style,
                &mut inner,
                content_w,
                child_cb_h,
                collapse_top,
                include_bottom_margin,
                block_mt_base,
                floats,
                init_floats,
                bfc_origin,
                clamp,
                limit,
                was_clamped,
            );
            if clamp.lines.is_none() && limit.is_finite() && inner.height > limit + EPS {
                if let Some(height) = crate::line_clamp::apply_line_clamp(ctx, &mut inner, style, content_w, clamp, limit) {
                    inner.height = height;
                }
            }
        }
    }
    // A line-clamp container does not grow to hold its floats (Overflow 4 §5.4).
    let std_clamped = bs.standard_clamp().is_some()
        || (bs.legacy_box && bs.box_orient_vertical && bs.std_line_clamp.is_some());
    if independent && !std_clamped { inner.height = inner.height.max(floats.clear_y(Clear::Both)) }
    let intr_h = if col_wrap_flex_spec_h && layout_h.is_some() {
        inner.content_min_height
    } else {
        inner.height
    };
    let eff_min_h = if min_h_intr { ratio_height.unwrap_or(intr_h) } else { min_h };
    let eff_max_h = if max_h_intr { ratio_height.unwrap_or(intr_h) } else { max_h };
    let eff_min_h = height_calc(P::MinHeight, Some(eff_min_h)).unwrap_or(eff_min_h);
    let eff_max_h = height_calc(P::MaxHeight, Some(eff_max_h)).unwrap_or(eff_max_h);
    let definite_h = definite_h.or_else(|| height_calc(P::Height, Some(intr_h)).map(|h| clamp(h, eff_min_h, eff_max_h)));
    let collapses_bottom_out = !include_bottom_margin
        && definite_h.is_none()
        && inner.height >= eff_min_h - EPS;
    let flow_h = if !collapses_bottom_out {
        inner.height + inner.mb.value().max(0.0)
    } else {
        inner.height
    };
    if !collapses_bottom_out {
        inner.mb = Collapse::default();
    }
    let content_h = if c.forced_height.is_none() && (min_h_intr || max_h_intr) {
        let base_h = specified_h.or(ratio_height).unwrap_or(inner.height);
        clamp(base_h, eff_min_h, eff_max_h)
    } else {
        match ratio_height {
            // The automatic minimum size keeps the content from overflowing a
            // ratio-sized box (CSS Sizing 4 §5.2), unless the block axis scrolls.
            Some(h) if matches!(bs.min_height, LengthOrAuto::Auto) && !crate::sizing::axis_scrolls(bs.overflow_y)
                && bs.container_type != ContainerType::Size => {
                h.max(inner.height.max(inner.content_min_height).min(eff_max_h))
            }
            _ => definite_h.unwrap_or_else(|| clamp(inner.height, eff_min_h, eff_max_h)),
        }
    };

    // A cell height is a minimum for the first row measurement (CSS 2.1 §17.5.3).
    let table_height_floor = matches!(b.kind, BoxKind::Table)
        || matches!(b.kind, BoxKind::TableCell { .. }) && c.forced_height.is_none();
    let content_h = if table_height_floor && bs.container_type != ContainerType::Size {
        content_h.max(inner.height)
    } else { content_h };

    // CSS Sizing 4 §5.2: if automatic minimum size expanded a ratio-sized Grid or Flex
    // container beyond the height passed into its inner layout, re-run with the final
    // content height so `align-content` and stretched/percentage children see the real size.
    if matches!(b.kind, BoxKind::Grid | BoxKind::Flex) {
        if let Some(rh) = ratio_height {
            if content_h > rh + EPS {
                inner = if matches!(b.kind, BoxKind::Grid) {
                    grid::layout_grid(ctx, b, content_w, Some(content_h), min_h, max_h, e.padding)
                } else {
                    flex::layout_flex(ctx, b, content_w, Some(content_h), min_h, max_h)
                };
            }
        }
    }

    if std_clamped {
        crate::line_clamp::clip_floats_at_block_end(&mut inner.children, &mut inner.abs, 0.0, content_h, definite_h);
    }

    // Move the contents from content-box to border-box coordinates.
    // Tables with captions shift only the inner table box in `finalize_table_frag`.
    let moved = |r: Rect| Rect::new(r.x + origin.x, r.y + origin.y, r.width, r.height);
    if inner.table_caps.0 == 0 {
        for child in &mut inner.children {
            child.pos = Point::new(child.pos.x + origin.x, child.pos.y + origin.y);
        }
    }
    for line in &mut inner.lines {
        line.rect = moved(line.rect);
        line.baseline += origin.y;
        for item in &mut line.items {
            match item {
                FragItem::Text(t) => t.rect = moved(t.rect),
                FragItem::InlineBox { rect, .. } => *rect = moved(*rect),
                FragItem::Atomic { .. } => {}
            }
        }
    }
    let abs_y_off = origin.y + if inner.table_caps.0 > 0 { inner.table_caps.1 } else { 0.0 };
    for a in &mut inner.abs {
        a.static_pos = Point::new(a.static_pos.x + origin.x, a.static_pos.y + abs_y_off);
        if let Some(sa) = &mut a.static_align {
            sa.rect = moved(sa.rect);
        }
    }

    let mut frag = Frag::new(b);
    frag.definite_height = definite_h.is_some();
    frag.size = Size::new(content_w + pb_w, content_h + pb_h);
    frag.flow_height = flow_h;
    frag.mt = Collapse::of(e.margin.top).join(inner.mt);
    frag.mb = Collapse::of(e.margin.bottom).join(inner.mb);
    frag.collapse_through =
        !independent && pb_h == 0.0 && content_h == 0.0 && inner.collapse_through;
    frag.mb_has_clearance = inner.mb_has_clearance;
    frag.margin = e.margin;
    frag.padding = e.padding;
    frag.border = e.border;
    frag.first_baseline = inner.first_baseline.map(|v| v + origin.y);
    frag.last_baseline = inner.last_baseline.map(|v| v + origin.y);
    if bs.is_scroll_container() {
        frag.first_baseline = frag.first_baseline.map(|v| v.clamp(0.0, frag.size.height));
        frag.last_baseline = frag.last_baseline.map(|v| v.clamp(0.0, frag.size.height));
    }
    frag.children = inner.children;
    frag.lines = inner.lines;
    frag.abs = inner.abs;
    frag.grid_tracks = inner.grid_tracks;
    frag.grid_abspos = inner.grid_abspos;
    if matches!(b.kind, BoxKind::Table) {
        crate::table_borders::finalize_table_frag(
            b,
            &mut frag,
            inner.table_caps,
            inner.collapsed_edges,
            origin,
            collapsed_table(style),
        );
    }
    let marker_float_left = if b.marker.is_some() && !independent {
        floats.band(bfc_origin, 0.0, 0.0, content_w).0
    } else {
        0.0
    };
    make_marker(ctx, b, &mut frag, marker_float_left);
    frag
}

#[cfg(test)]
#[path = "bfc_vertical_tests.rs"]
mod vertical_tests;
