#![forbid(unsafe_code)]

//! Block layout: box sizing, auto margins, vertical margin collapse,
//! replaced elements and intrinsic widths. [`layout_box`] is the entry every
//! formatting context lays a child out through.

use crate::box_tree::{BoxKind, BoxNode};
use crate::paintable::{AbsPending, Collapse, CollapsedSeg, Frag, FragItem, FragLine};
use crate::{flex, grid, ifc, table};
pub(crate) use crate::floats::{beside_floats, place_inline_float, FloatContext};
pub(crate) use crate::sizing::{
    box_edges, clamp, collapsed_table, content_size, intrinsic_content_widths_with_own_h, min_max,
    natural_ratio, natural_size, ratio_box, ratio_h, ratio_w, replaced_used_size, resolve_width_value,
    width_limits, BoxEdges,
};
use crate::sizing::make_marker;
use crate::bfc_intrinsic::{block_height_limits, intrinsic_with_own_h, resolve_block_calc};
use makepad_web_css::{Clear, ContainerType, Display, LengthOrAuto};
use makepad_web_types::{EdgeSizes, Point, Rect, Size, TextMeasurer};

/// Slack for float rounding when testing whether something fits.
pub(crate) const EPS: f32 = 0.01;

#[derive(Clone, Copy, Default)]
pub(crate) struct ClampContext {
    /// Horizontal layout balances the retained lines after clamping.
    pub defer_balance: bool,
    /// Keep word separators positionable for justification beside a block ellipsis.
    pub split_spaces: bool,
}

pub(crate) struct Ctx<'m> {
    pub measurer: &'m mut dyn TextMeasurer,
    pub viewport: Size,
    pub clamp: ClampContext,
    pub named_scopes: crate::anchor_pos::NamedScopes,
    /// What an orthogonal child fits its lines in when its containing block's height is
    /// indefinite: that block's `max-height`, or the height of the nearest scrollport
    /// (CSS Writing Modes 4 §7.3.1). The flag marks a scrollport's, which descendants keep.
    pub orthogonal_limit: Option<(f32, bool)>,
    /// The fonts of this layout, interned once each (see [`crate::font_cache`]).
    pub fonts: crate::font_cache::FontSpecCache,
    pub frame: Option<Box<crate::frag_cache::Frame<'m>>>,
    pub counter: crate::frag_cache::WorkCounter,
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

pub(crate) use crate::bfc_intrinsic::{center_with_auto_margins, height_sensitive,
    intrinsic_content_widths, outer_intrinsic_widths, ratio_applies};

fn layout_replaced<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint, e: BoxEdges, pass: Pass) -> Frag<'a> {
    let BoxKind::Replaced(r) = &b.kind else {
        return Frag::new(b);
    };
    let mut e = if pass.keep_edges { e } else { box_edges(&b.style, c.cb_width) };
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());
    let cb = [pass.cb_width_definite.then_some(c.cb_width), c.cb_height];
    let forced_w = match c.width { WidthMode::Forced(w) => Some((w - pb_w).max(0.0)), _ => None };
    let bs = &b.style.box_style;
    let forced_h = c.forced_height.map(|h| (h - pb_h).max(0.0));
    let has_calc = crate::bfc_intrinsic::has_calculated_size(bs);
    let forced = [
        forced_w.filter(|_| has_calc || content_size(&bs.height, cb[1], pb_h, bs.limits.box_sizing).is_none()),
        forced_h.filter(|_| has_calc || content_size(&bs.width, cb[0], pb_w, bs.limits.box_sizing).is_none()),
    ];
    let mut size = crate::sizing::replaced_size_with_edges(ctx, b, r, cb, cb, e, forced, true);
    if let Some(w) = forced_w { size.width = w; }
    if let Some(h) = forced_h { size.height = h; }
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
    make_marker_or_image(ctx, b, &mut frag, 0.0);
    frag
}
pub(crate) fn make_marker_or_image(ctx: &mut Ctx, b: &BoxNode<'_>, frag: &mut Frag<'_>, float_left: f32) {
    let picture = b.style.box_style.ext.as_deref().and_then(|e| e.marker_picture);
    let Some(pic) = picture.filter(|p| p.natural.width > 0.0 && p.natural.height > 0.0) else {
        return make_marker(ctx, b, frag, float_left);
    };
    let style = b.marker.and_then(|m| m.style.as_ref()).unwrap_or(&b.style);
    let strut = crate::inline_segs::font_info(ctx, style);
    let baseline = *frag.first_baseline.get_or_insert(frag.border.top + frag.padding.top + strut.above);
    frag.last_baseline.get_or_insert(baseline);
    let gap = strut.font.size_px * 0.4;
    let (w, h) = (pic.natural.width, pic.natural.height);
    frag.marker_leading = [(strut.above - h).max(0.0), strut.below.max(0.0)];
    let x = if b.style.inherited.direction == makepad_web_css::Direction::Rtl { frag.size.width + gap }
        else if float_left > EPS { frag.border.left + frag.padding.left + float_left - w - gap }
        else { -w - gap };
    frag.marker_image = Some((pic.picture, Rect::new(x, baseline - h, w, h)));
}

/// What a formatting context hands back for the contents of a box.
/// Positions are relative to the content box.
pub(crate) struct Inner<'a> {
    pub collapsed_edges: Vec<CollapsedSeg>,
    pub gap_rules: Vec<CollapsedSeg>,
    pub grid_tracks: Option<Box<(Vec<f32>, Vec<f32>)>>,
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
            gap_rules: Vec::new(),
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
    crate::bfc_floats::layout_children(ctx, b, &b.children, crate::margin_trim::block_trim(b),
        content_w, definite_h, None, collapse_top, include_bottom_margin,
        mt_base, floats, origin, true)
}

pub(crate) fn effective_clamp(bs: &makepad_web_css::BoxStyle) -> Option<makepad_web_css::LineClamp> {
    bs.clamp_lines().or_else(|| {
        (bs.misc.legacy_box && bs.misc.box_orient_vertical)
            .then(|| bs.misc.std_line_clamp.clone())
            .flatten()
    })
}

/// CSS Align 3 §5.2 establishes an independent formatting context for
/// block containers with non-normal content alignment.
fn aligned_block(bs: &makepad_web_css::BoxStyle) -> bool {
    matches!(bs.display, Display::Block | Display::ListItem | Display::TableCaption)
        && crate::align_util::has_block_align_content(bs)
}

/// Style-only portion of [`independent_box`].
pub fn style_establishes_bfc(style: &makepad_web_css::ComputedStyle) -> bool {
    let bs = &style.box_style;
    matches!(
        bs.display,
        Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
            | Display::Table | Display::InlineTable | Display::TableCell
            | Display::FlowRoot | Display::InlineBlock
    )
        || bs.ext.as_deref().and_then(|e| e.display_css).is_some_and(|s| s.contains("flow-root"))
        || bs.ext.as_deref().is_some_and(|ext| {
            [makepad_web_css::PropId::ColumnWidth, makepad_web_css::PropId::ColumnCount]
                .iter()
                .any(|id| ext.extra(*id).is_some_and(|v| v != "auto"))
        })
        || bs.is_scroll_container()
        || bs.is_size_container()
        || effective_clamp(bs).is_some()
        || bs.float != makepad_web_css::Float::None
        || bs.has_layout_containment()
        || bs.has_paint_containment()
        || bs.has_block_step()
        || aligned_block(bs)
}

pub(crate) fn independent_box(b: &BoxNode<'_>) -> bool {
    let bs = &b.style.box_style;
    matches!(b.kind, BoxKind::Flex | BoxKind::Grid | BoxKind::Table | BoxKind::TableCell { .. } | BoxKind::Fieldset)
        || matches!(bs.display, Display::FlowRoot | Display::InlineBlock)
        || bs.ext.as_deref().and_then(|e| e.display_css).is_some_and(|s| s.contains("flow-root"))
        || crate::multicol::is_multicol(b)
        || bs.is_scroll_container()
        || bs.is_size_container()
        || effective_clamp(bs).is_some()
        || b.is_float()
        || bs.has_layout_containment()
        || bs.has_paint_containment()
        || bs.has_block_step()
        || aligned_block(bs)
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
/// Cached per constraint on the box (see [`crate::measure_cache`]).
pub(crate) fn measure_intrinsic_height(ctx: &mut Ctx, b: &BoxNode<'_>, c: &Constraint, ignore_ratio: bool) -> f32 {
    let pass = Pass { intrinsic_height: true, ignore_ratio, measure_only: true, ..Pass::default() };
    crate::measure_cache::layout_cached(ctx, b, c, crate::measure_cache::Entry::Bfc, None, pass, |ctx, pass| {
        layout_box_with_pass(ctx, b, c, box_edges(&b.style, c.cb_width), pass)
    }).size.height
}

/// Lays out a box that starts its own formatting context, with the edges its caller resolved.
pub(crate) fn layout_box_with_pass<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint, e: BoxEdges, pass: Pass) -> Frag<'a> {
    layout_box_traced(ctx, b, c, &mut FloatContext::default(), Point::ZERO, e, pass, (0.0, Collapse::default(), 0))
}

/// Every box is laid out through here. Outside a profiled pass (`compute_layout_profiled`
/// with a profile) the profiler costs this one thread-local flag test per box and nothing else.
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_box_in_bfc<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint,
                         inherited: &mut FloatContext, at: Point, e: BoxEdges, intrinsic_height: bool, ignore_ratio: bool, mt_base: (f32, Collapse, usize)) -> Frag<'a> {
    let pass = Pass { intrinsic_height, ignore_ratio, ..Pass::default() };
    layout_box_traced(ctx, b, c, inherited, at, e, pass, mt_base)
}

/// [`crate::sizing::grid_width_limits`] for a grid whose containing block has no definite width (an
/// atom of a vertical line with an indefinite block size): a percentage width or maximum behaves as
/// `auto` or `none`, and a percentage minimum keeps its fixed term (CSS Sizing 3 §5.2.1).
fn grid_width_limits_without_basis<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, own_h: Option<f32>, avail: f32, pb_w: f32,
    h_bounds: (f32, f32)) -> (Option<f32>, f32, f32) {
    let bs = &b.style.box_style;
    let m_h = box_edges(&b.style, 0.0).margin.horizontal();
    let w_bounds = min_max(&bs.limits.min_width, &bs.limits.max_width, None, pb_w, bs.limits.box_sizing);
    let mut intrinsic = || crate::sizing::contained_width(b)
        .map_or_else(|| crate::grid::intrinsic_grid_with_bounds(ctx, b, own_h, w_bounds, h_bounds), |w| (w, w));
    let mut value = |v: &LengthOrAuto| resolve_width_value(v, None, avail, pb_w, m_h, bs.limits.box_sizing, &mut intrinsic);
    let (width, min_val, max_val) = (value(&bs.width), value(&bs.limits.min_width), value(&bs.limits.max_width));
    let fit = |v: &LengthOrAuto| matches!(v, LengthOrAuto::FitContent(Some(_)));
    let min = min_val.or_else(|| content_size(&bs.limits.min_width, Some(0.0), pb_w, bs.limits.box_sizing))
        .unwrap_or_else(|| if fit(&bs.limits.min_width) { intrinsic().0 } else { 0.0 });
    let max = max_val.unwrap_or_else(|| if fit(&bs.limits.max_width) { intrinsic().1 } else { f32::INFINITY });
    (width, min, max)
}

/// How a caller asks for a box beyond its [`Constraint`].
#[derive(Clone, Copy)]
pub(crate) struct Pass {
    /// Ignore the box's own `height`, `min-height` and `max-height`.
    pub intrinsic_height: bool,
    pub ignore_ratio: bool,
    /// A forced width gives the box's descendants a percentage basis (Flexbox §9.8).
    pub forced_width_definite: bool,
    /// `cb_width` is a percentage basis, not only the available width (CSS Sizing 3 §5.2.1).
    pub cb_width_definite: bool,
    /// A replaced box keeps the edges its caller resolved instead of resolving them on `cb_width`.
    pub keep_edges: bool,
    /// The caller reads only the measurement: size, margins, definite height, and baselines
    /// when `needs_baselines`. A grid or flex container may then skip placing its items.
    pub measure_only: bool,
    pub needs_baselines: bool,
}

impl Default for Pass {
    fn default() -> Self {
        Self { intrinsic_height: false, ignore_ratio: false, forced_width_definite: true, cb_width_definite: true,
            keep_edges: false, measure_only: false, needs_baselines: false }
    }
}

/// Lays out an atomic inline of a vertical line with the edges its caller resolved on the line's
/// inline size. `cb_width` is the line box's block size: a percentage basis only when
/// `cb_width_definite`, else just the space available.
pub(crate) fn layout_atom_box<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint, e: BoxEdges,
    cb_width_definite: bool) -> Frag<'a> {
    let pass = Pass { cb_width_definite, keep_edges: true, ..Pass::default() };
    layout_box_traced(ctx, b, c, &mut FloatContext::default(), Point::ZERO, e, pass, (0.0, Collapse::default(), 0))
}

/// Lays out a flex item whose edges `e` resolve on `cb_inline`. With `pass.intrinsic_height` it
/// ignores its own `height`, `min-height`, `max-height` and `aspect-ratio` (a column item whose
/// main size is indefinite and overridden by `flex-basis`) and resolves its edges on `cb_width`.
/// A forced width is the item's post-flex or stretched size, and gives its descendants a
/// percentage basis only when `pass.forced_width_definite` (Flexbox §9.8). Cached per constraint
/// on the box (see [`crate::measure_cache`]): a `pass.measure_only` probe may be answered from it.
pub(crate) fn layout_flex_item_box<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint, e: BoxEdges,
    cb_inline: f32, pass: Pass) -> Frag<'a> {
    let (e, basis) = if pass.intrinsic_height { (box_edges(&b.style, c.cb_width), c.cb_width) } else { (e, cb_inline) };
    debug_assert!({
        let exp = box_edges(&b.style, basis);
        let eq_edges = |a: EdgeSizes, d: EdgeSizes| {
            a.top.to_bits() == d.top.to_bits() && a.right.to_bits() == d.right.to_bits()
                && a.bottom.to_bits() == d.bottom.to_bits() && a.left.to_bits() == d.left.to_bits()
        };
        eq_edges(e.margin, exp.margin) && e.auto == exp.auto
            && eq_edges(e.padding, exp.padding) && eq_edges(e.border, exp.border)
    }, "the measure cache keys the edges by their basis");
    let cb_inline = (basis.to_bits() != c.cb_width.to_bits()).then_some(basis);
    crate::measure_cache::layout_cached(ctx, b, c, crate::measure_cache::Entry::Bfc, cb_inline, pass,
        |ctx, pass| layout_box_with_pass(ctx, b, c, e, pass))
}

#[allow(clippy::too_many_arguments)]
fn layout_box_traced<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint,
    inherited: &mut FloatContext, at: Point, e: BoxEdges, pass: Pass, mt_base: (f32, Collapse, usize)) -> Frag<'a> {
    match start_box(ctx, b, c, inherited, at, e, pass, mt_base, false) {
        Step::Ready(f) => f,
        Step::Descend(_) => unreachable!("only a block flow cursor suspends a box"),
    }
}

pub(crate) fn start_box<'a>(
    ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint, inherited: &mut FloatContext, at: Point,
    e: BoxEdges, pass: Pass, mt_base: (f32, Collapse, usize), suspend: bool,
) -> Step<'a> {
    let record = if ctx.frame.is_some() {
        let unobstructed = inherited.shelves.is_empty() && inherited.exclusions.is_empty();
        match crate::frag_cache::lookup(ctx, b, c, e, pass, unobstructed) {
            crate::frag_cache::Lookup::Ready(frag) => return Step::Ready(frag),
            crate::frag_cache::Lookup::Layout(record) => record,
        }
    } else {
        None
    };
    if crate::profile::active() {
        use crate::profile::LayoutContextKind as Kind;
        let kind = match b.kind {
            BoxKind::Replaced(_) => Kind::Replaced,
            BoxKind::Flex => Kind::Flex,
            BoxKind::Grid => Kind::Grid,
            BoxKind::Table => Kind::Table,
            _ if b.inline_content => Kind::Inline,
            _ => Kind::Block,
        };
        crate::profile::enter(kind, b.id);
    }
    ctx.counter.begin_box(b.style.is_out_of_flow());
    let step = prepare_box(ctx, b, c, inherited, at, e, pass, mt_base, suspend);
    match step {
        Step::Ready(f) => Step::Ready(finish_traced(ctx, b, f, record)),
        Step::Descend(mut block) => {
            block.record = record;
            Step::Descend(block)
        }
    }
}

fn finish_traced<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, frag: Frag<'a>, record: Option<crate::frag_cache::Record>) -> Frag<'a> {
    ctx.counter.end_box(b.style.is_out_of_flow());
    if crate::profile::active() { crate::profile::exit(); }
    let mut frag = crate::text_box_trim::apply(ctx, b, frag);
    // A layout-contained box has no baseline (Containment 2 §3.2).
    if b.style.box_style.has_layout_containment() {
        (frag.first_baseline, frag.last_baseline, frag.vertical_baselines) = (None, None, None);
    }
    if let Some(record) = record { record.store(ctx, &mut frag); }
    frag
}

pub(crate) enum Step<'a> {
    Ready(Frag<'a>),
    Descend(Block<'a>),
}

/// Dimensions known before a block's children are laid out. Suspending
/// here lets all ordinary descendants share one float context and one
/// traversal stack. Independent formatting contexts still own their flows.
pub(crate) struct Block<'a> {
    pub b: &'a BoxNode<'a>,
    pub content_w: f32,
    pub child_cb_h: Option<f32>,
    pub percent_quirk: Option<f32>,
    pub collapse_top: bool,
    pub include_bottom_margin: bool,
    pub block_mt_base: (f32, Collapse, usize),
    pub bfc_origin: Point,
    pub independent: bool,
    record: Option<crate::frag_cache::Record>,
    enclosing_clamp: ClampContext,
    enclosing_limit: Option<(f32, bool)>,
    c: Constraint,
    e: BoxEdges,
    min_w: f32,
    max_w: f32,
    min_h: f32,
    max_h: f32,
    specified_h: Option<f32>,
    definite_h: Option<f32>,
    layout_h: Option<f32>,
    cb_h: Option<f32>,
    stretch_h: Option<f32>,
    ratio_height: Option<f32>,
    width_definite: bool,
    intrinsic_height: bool,
    min_h_intr: bool,
    max_h_intr: bool,
    calculated: bool,
    col_wrap_flex_spec_h: bool,
    block_align_active: bool,
    measure_only: bool,
}

fn prepare_box<'a>(
    ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint, inherited: &mut FloatContext, at: Point,
    mut e: BoxEdges, pass: Pass, mt_base: (f32, Collapse, usize), suspend: bool,
) -> Step<'a> {
    let Pass { intrinsic_height, ignore_ratio, forced_width_definite, .. } = pass;
    if let BoxKind::Replaced(_) = b.kind {
        return Step::Ready(layout_replaced(ctx, b, c, e, pass));
    }
    if matches!(b.kind, BoxKind::RubyColumn(_)) {
        return Step::Ready(crate::ruby::layout_column(ctx, b, c, None));
    }
    if matches!(b.kind, BoxKind::Table) && table::vertical::Flow::of(&b.style).vertical() {
        return Step::Ready(table::vertical::layout_vertical_table(ctx, b, c, &e, pass.cb_width_definite));
    }
    if crate::bfc_wm::handles(b) {
        if let Some(f) = crate::bfc_wm::layout_root(ctx, b, c, &e, pass) { return Step::Ready(f) }
    }
    // The percentage basis of the width; `cb_width` stays the space available.
    let cb_w = pass.cb_width_definite.then_some(c.cb_width);
    let style = &*b.style;
    let bs = &style.box_style;
    let table = matches!(b.kind, BoxKind::Table).then(|| table::Table::new(b));
    if let Some(t) = &table {
        if let Some(border) = t.outer_border() { e.border = border }
        table::intrinsic_table(ctx, b, t);
    }
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());

    let available = (c.cb_width - e.margin.horizontal() - pb_w).max(0.0);
    let specified_h = if intrinsic_height { None } else { content_size(&bs.height, c.cb_height, pb_h, bs.limits.box_sizing) };
    let table_cell = matches!(b.kind, BoxKind::TableCell { .. });
    let (min_height, max_height) = if intrinsic_height || table_cell {
        (&LengthOrAuto::Auto, &LengthOrAuto::Auto)
    } else {
        (&bs.limits.min_height, &bs.limits.max_height)
    };
    let (min_h, max_h) = min_max(min_height, max_height, c.cb_height, pb_h, bs.limits.box_sizing);
    use makepad_web_css::PropId as P;
    let ratio = if ignore_ratio || !ratio_applies(&b.kind) { None } else { bs.limits.aspect_ratio.effective(None) };
    use crate::sizing_l4::{definite_calc_sizes, calc_size_with_ratio};
    let forced_w = match c.width { WidthMode::Forced(w) => Some((w - pb_w).max(0.0)), _ => None };
    let cb_h = c.cb_height.filter(|_| !intrinsic_height);
    let forced_h = c.forced_height.filter(|_| !intrinsic_height).map(|h| (h - pb_h).max(0.0));
    // Most boxes have no calc-size() values. Skip the repeated per-axis
    // property lookups in both the definite and intrinsic sizing passes.
    let calculated = crate::bfc_intrinsic::has_calculated_size(bs);
    let is_calc = |id| calculated && crate::bfc_intrinsic::has_calc(bs, id);
    let def_calc = if calculated {
        definite_calc_sizes(bs, [cb_w, cb_h], [pb_w, pb_h], [forced_w, forced_h], ratio)
    } else { [None; 2] };
    let (specified_h, min_h, max_h, stretch_h) = block_height_limits(b, &e, cb_h, pb_h,
        intrinsic_height, table_cell, calculated, def_calc[1], (specified_h, min_h, max_h));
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
    let rbox = ratio_box(bs);
    let (specified_w, min_w, max_w) = if let Some(h) = own_h {
        let mut intrinsic = || {
            if let Some(r) = ratio {
                let w = ratio_w(h, r, pb_w, pb_h, rbox);
                (w, w)
            } else {
                intrinsic_with_own_h(ctx, b, h)
            }
        };
        let m_h = e.margin.horizontal();
        let mut val = |v: &LengthOrAuto| resolve_width_value(v, cb_w, available, pb_w, m_h, bs.limits.box_sizing, &mut intrinsic);
        (val(&bs.width), val(&bs.limits.min_width).unwrap_or(0.0), val(&bs.limits.max_width).unwrap_or(f32::INFINITY))
    } else if matches!(b.kind, BoxKind::Grid) && cb_w.is_some() {
        crate::sizing::grid_width_limits(ctx, b, c.cb_width, own_h, available, pb_w, min_h, max_h)
    } else if matches!(b.kind, BoxKind::Grid) {
        grid_width_limits_without_basis(ctx, b, own_h, available, pb_w, (min_h, max_h))
    } else {
        width_limits(ctx, b, cb_w, available, pb_w)
    };
    let min_w = if vertical && table_block_keyword(&bs.limits.min_width) { 0.0 } else { min_w };
    let max_w = if vertical && table_block_keyword(&bs.limits.max_width) { f32::INFINITY } else { max_w };
    let sizes = crate::sizing_l4::stretch_axis([&bs.width, &bs.limits.min_width, &bs.limits.max_width], cb_w, crate::sizing_l4::width_margins(b, &e.margin), pb_w, (specified_w, min_w, max_w));
    let (mut specified_w, min_w, max_w) = if calculated {
        crate::bfc_intrinsic::calculated_widths(ctx, b, c, pb_w, available, own_h, ratio, def_calc[0], sizes)
    } else { sizes };
    let width_is_length = matches!(bs.width, LengthOrAuto::Length(_) | LengthOrAuto::Stretch(_))
        || (is_calc(P::Width) && specified_w.is_some());
    if let (Some(r), false, false) = (ratio, width_is_length, matches!(c.width, WidthMode::Forced(_))) {
        // A definite height gives an auto/intrinsic-keyword width through the ratio.
        if let Some(h) = own_h {
            let mut w = ratio_w(h, r, pb_w, pb_h, rbox);
            if !is_calc(P::MinWidth) && bs.limits.min_width.is_auto() && !crate::sizing::axis_scrolls(bs.overflow_x) && bs.fx.container_type == ContainerType::Normal {
                let min_c = intrinsic_with_own_h(ctx, b, h).0;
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
    let table_min_floor = table.is_some();
    // Measure auto sizes with gutters before applying min/max. A definite
    // preferred size already includes them.
    let g = b.gutters.inset(style, &mut e.border);
    let content_w = match c.width {
        WidthMode::Forced(w) => {
            let w = (w - pb_w).max(0.0);
            let w = if b.is_out_of_flow() && is_calc(P::Width) {
                clamp(specified_w.unwrap_or(w), min_w, max_w)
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
            auto_width(preferred + g.horizontal())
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
                    Some(h) => intrinsic_with_own_h(ctx, b, h),
                    None => intrinsic_content_widths(ctx, b),
                }
            };
            let w = auto_width((hi + g.horizontal()).min(available.max(lo + g.horizontal())));
            if table_min_floor { w.max(lo) } else { w }
        }
    };
    if matches!(c.width, WidthMode::Stretch) {
        center_with_auto_margins(&mut e, c.cb_width, content_w + pb_w);
    }
    // The width is a vertical box's block size: definite when the branch above took it from a
    // definite preferred width, a ratio over a definite height, a stretch into the containing
    // block, or a definite forced size; not when it came from the contents (CSS Sizing 3
    // §3.1, Flexbox §9.2, §9.8). A horizontal box's width is its inline size.
    let preferred_definite = specified_w.is_some() && (!(matches!(bs.width, LengthOrAuto::Auto
        | LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_))
        && !is_calc(P::Width)) || (ratio.is_some() && own_h.is_some()));
    let width_definite = !vertical || match c.width {
        WidthMode::Forced(_) => forced_width_definite,
        WidthMode::Stretch if matches!(b.kind, BoxKind::Table) => preferred_definite,
        WidthMode::Stretch if !c.independent && specified_w.is_none() => false,
        WidthMode::Stretch => specified_w.is_none() || preferred_definite,
        WidthMode::FitContent => preferred_definite,
    };
    let specified_h = if matches!(b.kind, BoxKind::Fieldset) && style.inherited.writing_mode().is_vertical()
        && !intrinsic_height && c.forced_height.is_none() && is_intr_h(&bs.height) {
        let avail = c.cb_height.unwrap_or(ctx.viewport.height) - e.margin.vertical() - pb_h;
        resolve_width_value(&bs.height, c.cb_height, avail, pb_h, e.margin.vertical(), bs.limits.box_sizing,
            &mut || crate::bfc_wm::inline_intrinsic(ctx, b, Some(content_w)))
    } else { specified_h };
    let specified_h = specified_h.or_else(|| (!intrinsic_height && is_calc(P::Height)).then(||
        calc_size_with_ratio(bs, P::Height, c.cb_height, [pb_w, pb_h], Some(content_w), ratio, |_| None)).flatten());
    let ratio_height = match (c.forced_height, specified_h, ratio) {
        (None, None, Some(r)) => Some(clamp(ratio_h(content_w, r, pb_w, pb_h, rbox), min_h, max_h)),
        _ => None,
    };
    let definite_h = match c.forced_height {
        Some(h) => Some((h - pb_h).max(0.0)),
        None => specified_h.map(|h| clamp(h, min_h, max_h)).or(ratio_height)
            .or_else(|| (bs.fx.container_type == ContainerType::Size && !table_cell && table.is_none())
                .then(|| clamp(0., min_h, max_h))),
    };
    let content_w = if g.horizontal() == 0. || (matches!(c.width, WidthMode::FitContent)
        && specified_w.is_some() && !width_is_length) {
        content_w
    } else { (content_w - g.horizontal()).max(0.) };
    let definite_h = if g.vertical() == 0. || (c.forced_height.is_none() && bs.height.is_auto()
        && crate::sizing_l4::contained_axis(bs, false, vertical).is_some()) {
        definite_h
    } else { definite_h.map(|h| (h - g.vertical()).max(0.)) };
    let (min_h, max_h) = if g.vertical() == 0. { (min_h, max_h) }
        else { ((min_h - g.vertical()).max(0.), (max_h - g.vertical()).max(0.)) };
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());
    let flex_space = |height: Option<f32>| flex::FlexSpace {
        used_width: content_w, percent_width: width_definite.then_some(content_w), percent_height: height,
        width_limits: (min_w, max_w),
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
    let multicol = crate::multicol::is_multicol(b);
    // CSS Align 3 §5.2: a block container's `align-content` aligns its contents as one
    // subject, so child margins stay inside it rather than collapse through (CSSWG #9951).
    // Vertical boxes align in `bfc_wm`, table cells in `table`.
    let block_align_active = !vertical
        && !multicol
        && matches!(b.kind, BoxKind::Block | BoxKind::TableCaption)
        && crate::align_util::has_block_align_content(bs);
    let collapse_top = !independent && !block_align_active && e.border.top == 0.0 && e.padding.top == 0.0;
    let include_bottom_margin = independent || block_align_active || e.border.bottom > 0.0 || e.padding.bottom > 0.0;
    // The height size containment gives an automatically sized box is not one an
    // orthogonal child fills (Writing Modes 3 §7.3): it takes the fallback instead.
    let contained_only = !vertical && bs.height.is_auto() && c.forced_height.is_none() && ratio_height.is_none()
        && b.children.iter().any(|ch| ch.style.inherited.writing_mode().is_vertical())
        && crate::sizing_l4::contained_axis(bs, false, false).is_some();
    let child_cb_h = layout_h.filter(|_| !contained_only).or_else(|| {
        (b.id.is_none() && bs.height.is_auto() && c.forced_height.is_none() && matches!(b.kind, BoxKind::Block))
            .then_some(c.cb_height)
            .flatten()
    });
    // The percentage height quirk skips auto block ancestors. It does not
    // make their height definite for stretch, insets or orthogonal flows.
    let percent_quirk = c.cb_height.filter(|_| b.height_quirk && child_cb_h.is_none())
        .map(|h| if b.quirky_body { (h - e.margin.vertical() - pb_h).max(0.) } else { h });
    let block_mt_base = if collapse_top { mt_base } else { (bfc_origin.y, Collapse::default(), floats.shelves.len()) };

    let active_clamp = if multicol || matches!(b.kind, BoxKind::Fieldset) { None } else { effective_clamp(bs) };
    let enclosing_clamp = ctx.clamp;
    let enclosing_limit = ctx.orthogonal_limit;
    // An orthogonal flow with no definite containing height fills up to the containing
    // block's maximum one, or to the nearest scrollport's (CSS Writing Modes 4 §7.3.1).
    let maximum = (child_cb_h.is_none() && max_h.is_finite()).then_some(max_h.max(min_h));
    ctx.orthogonal_limit = if bs.is_scroll_container() {
        child_cb_h.or(maximum).map(|height| (height, true))
    } else {
        maximum.map(|height| (height, false)).or(enclosing_limit.filter(|limit| limit.1))
    };
    if active_clamp.is_some() {
        ctx.clamp = ClampContext { defer_balance: true, split_spaces: true };
    } else if independent
        || bs.is_scroll_container()
        || bs.is_size_container()
        || matches!(b.kind, BoxKind::Flex | BoxKind::Grid | BoxKind::Table | BoxKind::Fieldset)
    {
        ctx.clamp = ClampContext::default();
    }
    let outer_exclusions = (!floats.exclusions.is_empty()
        && bs.ext.as_ref().and_then(|e| e.extra(makepad_web_css::PropId::WrapThrough)) == Some("none"))
        .then(|| std::mem::take(&mut floats.exclusions));
    let mark = floats.exclusions.len();
    if b.has_exclusions && !vertical {
        let (at, w, h) = if bs.positioned_containing_block() || bs.establishes_abs_cb() {
            (Point::new(bfc_origin.x - e.padding.left, bfc_origin.y - e.padding.top),
                content_w + e.padding.horizontal(), child_cb_h.map(|v| v + e.padding.vertical()))
        } else {
            (Point::ZERO, ctx.viewport.width, Some(ctx.viewport.height))
        };
        crate::floats::Exclusion::collect(b, at, w, h, &mut floats.exclusions);
    }
    let saved_floats_for_balance = (active_clamp.is_some()
        && ((b.inline_content && b.style.inherited.text_wrap == makepad_web_css::TextWrap::Balance)
            || (!b.inline_content
                && b.children.iter().any(|ch| {
                    ch.inline_content
                        && ch.style.inherited.text_wrap == makepad_web_css::TextWrap::Balance
                }))))
        .then(|| floats.clone());
    // Line clamping reads the laid-out children, so a clamp container lays them all out.
    let measure_only = pass.measure_only && !pass.needs_baselines && active_clamp.is_none();
    let mut columns = crate::multicol::ColumnGeometry::default();
    let mut collapsed_rows = false;
    let custom = b.worklet.and_then(|_| {
        let block = if b.quirky_body { child_cb_h.or(percent_quirk) } else { layout_h };
        crate::custom_layout::layout(ctx, b, e, content_w, block, (min_h, max_h))
    });
    let content_w = custom.as_ref().and_then(|(_, size)| *size).filter(|_| forced_w.is_none() && specified_w.is_none())
        .map_or(content_w, |w| clamp(w, min_w, max_w));
    let block = Block {
        b, c: *c, e, content_w, child_cb_h, percent_quirk, collapse_top, include_bottom_margin,
        enclosing_clamp, record: None,
        block_mt_base, bfc_origin, enclosing_limit, min_w, max_w, min_h, max_h, specified_h,
        definite_h, layout_h, cb_h, stretch_h, ratio_height, width_definite, intrinsic_height,
        min_h_intr, max_h_intr, calculated, col_wrap_flex_spec_h, block_align_active, independent, measure_only,
    };
    if suspend && !multicol && active_clamp.is_none() {
        debug_assert!(custom.is_none() && !b.inline_content && !b.has_exclusions && outer_exclusions.is_none());
        return Step::Descend(block);
    }
    let mut inner = if let Some((inner, _)) = custom { inner } else if multicol {
        if vertical {
            let frag = crate::multicol::layout_vertical_multicol(ctx,b,layout_h.unwrap_or(ctx.viewport.height),
                specified_w.or(forced_w),min_w,max_w,e);
            ctx.clamp = enclosing_clamp;
            ctx.orthogonal_limit = enclosing_limit;
            return Step::Ready(frag);
        }
        let cap = (layout_h.is_none() && max_h.is_finite()).then_some(max_h);
        let rows = crate::multicol::layout_rows(ctx,b,content_w,layout_h,cap);
        columns = rows.geometry;
        rows.inner
    } else if matches!(b.kind, BoxKind::Fieldset) {
        crate::fieldset::layout_fieldset(ctx, b, content_w, layout_h, &e)
    } else if matches!(b.kind, BoxKind::Grid) {
        grid::layout_grid_probe(ctx, b, content_w, layout_h, min_h, max_h, e.padding, measure_only)
    } else if let Some(table) = table {
        collapsed_rows = table.rows.iter().any(|r| r.collapsed);
        table::layout_table(ctx, b, table, content_w, content_w + pb_w, layout_h, min_h, max_h, c.forced_height.is_some())
    } else if matches!(b.kind, BoxKind::Flex) {
        flex::layout_flex(ctx, b, flex_space(layout_h), min_h, max_h, measure_only)
    } else if b.inline_content {
        ifc::layout_inline(ctx, b, content_w, child_cb_h, floats, bfc_origin)
    } else {
        crate::bfc_floats::layout_children(ctx, b, &b.children, crate::margin_trim::block_trim(b),
            content_w, child_cb_h, percent_quirk, collapse_top, include_bottom_margin,
            block_mt_base, floats, bfc_origin, independent)
    };
    ctx.clamp = enclosing_clamp;
    ctx.orthogonal_limit = enclosing_limit;
    let marker_image = bs.ext.as_deref().and_then(|e| e.marker_picture);
    let has_marker = b.marker.is_some() || marker_image.is_some();
    // An outside marker still establishes a first baseline on an otherwise empty item.
    // Include the line strut and the marker's ascent before constraining the auto height.
    if has_marker && inner.first_baseline.is_none() && inner.height == 0.0 && !vertical {
        let strut = crate::inline_segs::font_info(ctx, style);
        let mut above = strut.above;
        let mut below = strut.below;
        if let Some(pic) = marker_image {
            above = above.max(pic.natural.height);
        } else if let Some(own) = b.marker.and_then(|m| m.style.as_ref()) {
            let font = crate::inline_segs::font_info(ctx, own);
            above = above.max(font.above);
            below = below.max(font.below);
        }
        inner.first_baseline = Some(above);
        inner.last_baseline = Some(above);
        inner.height = above + below;
        inner.collapse_through = false;
    }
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
            if (clamp.lines.is_none() || bs.line_clamp_auto()) && limit.is_finite() && inner.height > limit + EPS {
                if let Some(height) = crate::line_clamp::apply_line_clamp(ctx, &mut inner, style, content_w, clamp, limit) {
                    inner.height = height;
                }
            }
        }
    }
    floats.exclusions.truncate(mark);
    if let Some(outer) = outer_exclusions { floats.exclusions = outer; }
    // A line-clamp container does not grow to hold its floats (Overflow 4 §5.4).
    let std_clamped = !multicol && (bs.standard_clamp().is_some()
        || (bs.misc.legacy_box && bs.misc.box_orient_vertical && bs.misc.std_line_clamp.is_some()));
    if independent && !std_clamped { inner.height = inner.height.max(floats.clear_y(Clear::Both)) }
    Step::Ready(finish_box(ctx, block, floats, inner, columns, collapsed_rows, std_clamped))
}

pub(crate) fn resume_box<'a>(ctx: &mut Ctx, mut block: Block<'a>, floats: &FloatContext, mut inner: Inner<'a>) -> Frag<'a> {
    ctx.clamp = block.enclosing_clamp;
    ctx.orthogonal_limit = block.enclosing_limit;
    if block.independent { inner.height = inner.height.max(floats.clear_y(Clear::Both)); }
    let b = block.b;
    let record = block.record.take();
    let frag = finish_box(ctx, block, floats, inner, Default::default(), false, false);
    finish_traced(ctx, b, frag, record)
}

fn finish_box<'a>(ctx: &mut Ctx, block: Block<'a>, floats: &FloatContext, mut inner: Inner<'a>,
    columns: crate::multicol::ColumnGeometry, collapsed_rows: bool, std_clamped: bool) -> Frag<'a> {
    use makepad_web_css::PropId as P;
    let Block {
        b, c, e, content_w, include_bottom_margin, bfc_origin, min_w, max_w, min_h, max_h, specified_h,
        definite_h, layout_h, cb_h, stretch_h, ratio_height, width_definite, intrinsic_height,
        min_h_intr, max_h_intr, calculated, col_wrap_flex_spec_h, block_align_active, independent, measure_only, ..
    } = block;
    let style = &*b.style;
    let bs = &style.box_style;
    let table_cell = matches!(b.kind, BoxKind::TableCell { .. });
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());
    let origin = Point::new(e.border.left + e.padding.left, e.border.top + e.padding.top);
    let is_calc = |id| calculated && crate::bfc_intrinsic::has_calc(bs, id);
    let has_marker = b.marker.is_some() || bs.ext.as_deref().is_some_and(|e| e.marker_picture.is_some());
    let intr_h = if col_wrap_flex_spec_h && layout_h.is_some() {
        inner.content_min_height
    } else {
        inner.height
    };
    let eff_min_h = if min_h_intr { ratio_height.unwrap_or(intr_h) } else { min_h };
    let eff_max_h = if max_h_intr { ratio_height.unwrap_or(intr_h) } else { max_h };
    let (definite_h, eff_min_h, eff_max_h, calc_min_h) = if calculated {
        resolve_block_calc(bs, cb_h, pb_h, stretch_h, intr_h, inner.height.max(inner.content_min_height),
            ratio_height, intrinsic_height, table_cell, c.forced_height.is_some(), definite_h, eff_min_h, eff_max_h)
    } else { (definite_h, eff_min_h, eff_max_h, None) };
    let collapses_bottom_out = !include_bottom_margin
        && definite_h.is_none()
        && inner.height >= eff_min_h - EPS && inner.height <= eff_max_h + EPS;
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
            Some(h) if calc_min_h.is_none() && matches!(bs.limits.min_height, LengthOrAuto::Auto) && !crate::sizing::axis_scrolls(bs.overflow_y)
                && bs.fx.container_type != ContainerType::Size => {
                clamp(h.max(inner.height.max(inner.content_min_height)), eff_min_h, eff_max_h)
            }
            Some(h) if calc_min_h.is_some() || (!intrinsic_height && !table_cell && is_calc(P::MaxHeight)) => clamp(h, eff_min_h, eff_max_h),
            _ => definite_h.unwrap_or_else(|| clamp(inner.height, eff_min_h, eff_max_h)),
        }
    };

    // A cell height is a minimum for the first row measurement (CSS 2.1 §17.5.3).
    let table_height_floor = matches!(b.kind, BoxKind::Table)
        || matches!(b.kind, BoxKind::TableCell { .. }) && c.forced_height.is_none();
    let content_h = if collapsed_rows && c.forced_height.is_none() {
        // Collapsed rows leave the table shorter than the height that spaced its rows.
        inner.height
    } else if table_height_floor {
        content_h.max(inner.height)
    } else { content_h };

    // CSS Sizing 4 §5.2: if automatic minimum size expanded a ratio-sized Grid or Flex
    // container beyond the height passed into its inner layout, re-run with the final
    // content height so `align-content` and stretched/percentage children see the real size.
    // The size is final already: a measurement reads nothing the re-run changes.
    if matches!(b.kind, BoxKind::Grid | BoxKind::Flex) && !measure_only {
        if let Some(rh) = ratio_height {
            if content_h > rh + EPS {
                inner = if matches!(b.kind, BoxKind::Grid) {
                    grid::layout_grid(ctx, b, content_w, Some(content_h), min_h, max_h, e.padding)
                } else {
                    flex::layout_flex(ctx, b, flex::FlexSpace {
                        used_width: content_w, percent_width: width_definite.then_some(content_w),
                        percent_height: Some(content_h), width_limits: (min_w, max_w),
                    }, min_h, max_h, false)
                };
            }
        }
    }

    if std_clamped {
        crate::line_clamp::clip_floats_at_block_end(&mut inner.children, &mut inner.abs, 0.0, content_h, definite_h);
    }

    // Move the contents from content-box to border-box coordinates, shifted along the
    // block axis by `align-content`. Tables with captions shift only the inner table box
    // in `finalize_table_frag`.
    let align_dy = if block_align_active {
        crate::align_util::block_align_content_offset(bs, content_h, inner.height)
    } else {
        0.0
    };
    let content_origin = Point::new(origin.x, origin.y + align_dy);
    let flow_tail = inner.children.last().map_or(0., |child| child.pos.y);
    let moved = |r: Rect| Rect::new(r.x + content_origin.x, r.y + content_origin.y, r.width, r.height);
    if inner.table_caps.0 == 0 {
        for child in &mut inner.children {
            child.pos = Point::new(child.pos.x + content_origin.x, child.pos.y + content_origin.y);
        }
    }
    for line in &mut inner.lines {
        line.rect = moved(line.rect);
        line.baseline += content_origin.y;
        for item in &mut line.items {
            match item {
                FragItem::Text(t) => t.rect = moved(t.rect),
                FragItem::InlineBox { rect, .. } => *rect = moved(*rect),
                FragItem::Atomic { .. } => {}
            }
        }
    }
    let abs_y_off = content_origin.y + if inner.table_caps.0 > 0 { inner.table_caps.1 } else { 0.0 };
    for a in &mut inner.abs {
        a.static_pos = Point::new(a.static_pos.x + content_origin.x, a.static_pos.y + abs_y_off);
        if let Some(sa) = &mut a.static_align {
            sa.rect = moved(sa.rect);
        }
    }

    let mut frag = Frag::new(b);
    frag.column_boxes = columns.boxes;
    frag.column_rules = if inner.gap_rules.is_empty() { columns.rules } else { inner.gap_rules };
    frag.definite_height = definite_h.is_some();
    frag.size = Size::new(content_w + pb_w, content_h + pb_h);
    frag.flow_height = flow_h;
    frag.flow_tail = flow_tail;
    frag.mt = Collapse::of(e.margin.top).join(inner.mt);
    frag.mb = Collapse::of(e.margin.bottom).join(inner.mb);
    frag.collapse_through =
        !independent && !block_align_active && pb_h == 0.0 && content_h == 0.0 && inner.collapse_through;
    frag.mb_has_clearance = inner.mb_has_clearance;
    frag.margin = e.margin;
    frag.padding = e.padding;
    frag.border = e.border;
    frag.first_baseline = inner.first_baseline.map(|v| v + content_origin.y);
    frag.last_baseline = inner.last_baseline.map(|v| v + content_origin.y);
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
    let marker_float_left = if has_marker && !independent {
        floats.band(bfc_origin, 0.0, 0.0, content_w).0
    } else {
        0.0
    };
    make_marker_or_image(ctx, b, &mut frag, marker_float_left);
    frag
}

#[cfg(test)]
#[path = "bfc_vertical_tests.rs"]
mod vertical_tests;
