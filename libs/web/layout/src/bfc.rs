//! Block layout: box sizing, auto margins, vertical margin collapse,
//! replaced elements and intrinsic widths. [`layout_box`] is the entry every
//! formatting context lays a child out through.

use crate::box_tree::{BoxKind, BoxNode, InlineItem, Replaced};
use crate::paintable::{AbsPending, Collapse, CollapsedSeg, Frag, FragItem, FragLine, PaintContent};
use crate::{flex, grid, ifc, table};
pub(crate) use crate::floats::{beside_floats, place_inline_float, FloatContext};
pub(crate) use crate::sizing::{
    box_edges, clamp, collapsed_table, content_size, min_max, ratio_h, ratio_w, resolve_width_value, width_limits, BoxEdges,
};
use crate::sizing::{constrain_with_ratio, make_marker};
use makepad_web_css::{Clear, ComputedStyle, ContainerType, Direction, Display, LengthOrAuto};
use makepad_web_types::{
    EdgeSizes, FormControlKind, Point, Rect, Size, TextMeasurer,
};

/// Slack for float rounding when testing whether something fits.
pub(crate) const EPS: f32 = 0.01;

pub(crate) struct Ctx<'m> {
    pub measurer: &'m mut dyn TextMeasurer,
    pub viewport: Size,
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

pub(crate) fn natural_size(ctx: &mut Ctx, b: &BoxNode<'_>, r: &Replaced) -> Size {
    match b.style.box_style.container_type {
        ContainerType::Normal => intrinsic_replaced_size(ctx, b, r),
        ContainerType::InlineSize => Size::new(0., intrinsic_replaced_size(ctx, b, r).height),
        ContainerType::Size => Size::ZERO,
    }
}

/// The natural aspect ratio of a replaced box. A form control has natural
/// dimensions but no ratio: a wider text field is not a taller one.
pub(crate) fn natural_ratio(r: &Replaced, natural: Size) -> Option<f32> {
    (!matches!(r.content, PaintContent::Form(_)) && natural.width > 0.0 && natural.height > 0.0)
        .then(|| natural.width / natural.height)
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
    let bs = &b.style.box_style;
    let e = box_edges(&b.style, cb_w.unwrap_or(0.0));
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());
    let natural = natural_size(ctx, b, r);
    let ratio = bs.aspect_ratio.effective(natural_ratio(r, natural));
    let w = content_size(&bs.width, cb_w, pb_w, bs.box_sizing);
    let h = content_size(&bs.height, cb_h, pb_h, bs.box_sizing);
    let (min_w, max_w) = min_max(&bs.min_width, &bs.max_width, cb_w, pb_w, bs.box_sizing);
    let (min_h, max_h) = min_max(&bs.min_height, &bs.max_height, cb_h, pb_h, bs.box_sizing);
    let (mut width, mut height) = match (w, h) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (w, ratio.map_or(natural.height, |r| w / r)),
        (None, Some(h)) => (ratio.map_or(natural.width, |r| h * r), h),
        (None, None) => {
            let height = ratio.filter(|_| natural.width > 0.0).map_or(natural.height, |r| natural.width / r);
            if ratio.is_some() {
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
            height = clamped_w / r;
        }
    }
    width = clamped_w;
    let clamped_h = clamp(height, min_h, max_h);
    if clamped_h != height && w.is_none() {
        if let Some(r) = ratio {
            width = clamp(clamped_h * r, min_w, max_w);
        }
    }
    height = clamped_h;
    Size::new(width, height)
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
        _ if b.inline_content => crate::inline_segs::intrinsic_inline(ctx, b),
        _ => {
            let mut widths = (0.0f32, 0.0f32);
            for child in b.children.iter().filter(|c| !c.is_out_of_flow()) {
                let (lo, hi) = outer_intrinsic_widths(ctx, child);
                widths = (widths.0.max(lo), widths.1.max(hi));
            }
            widths
        }
    };
    b.intrinsic.set(Some(v));
    v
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
        let (min_w, max_w) = min_max(&bs.min_width, &bs.max_width, None, pb, bs.box_sizing);
        let (lo, hi) = intrinsic_content_widths(ctx, b);
        (lo, hi, min_w, max_w)
    } else {
        // `fit-content` contributes its content's two widths; the other
        // keywords size the box the same in any space.
        let (specified, min_w, max_w) = width_limits(ctx, b, None, f32::INFINITY, pb);
        let (lo, hi) = match (&bs.width, specified) {
            (LengthOrAuto::FitContent(None), _) | (_, None) => intrinsic_content_widths(ctx, b),
            (_, Some(w)) => (w, w),
        };
        (lo, hi, min_w, max_w)
    };
    let outer = pb + e.margin.horizontal();
    (clamp(lo, min_w, max_w) + outer, clamp(hi, min_w, max_w) + outer)
}

/// True when the box must be laid out again if its height changes after
/// layout: its children read that height.
pub(crate) fn height_sensitive(b: &BoxNode<'_>) -> bool {
    let reads_height = |s: &ComputedStyle| {
        let bs = &s.box_style;
        bs.height.has_percent() || bs.min_height.has_percent() || bs.max_height.has_percent()
    };
    matches!(b.kind, BoxKind::Flex | BoxKind::Grid | BoxKind::Table)
        || b.children.iter().any(|c| reads_height(&c.style))
        || b.inline.iter().any(|i| matches!(i, InlineItem::Atomic(a) if reads_height(&a.style)))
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
    if let WidthMode::Forced(w) = c.width {
        let forced = (w - pb_w).max(0.0);
        let natural = natural_size(ctx, b, r);
        if bs.height.is_auto() && size.width > 0.0 && size.height > 0.0
            && bs.aspect_ratio.effective(natural_ratio(r, natural)).is_some() {
            size.height *= forced / size.width;
        }
        size.width = forced;
    }
    if let Some(h) = c.forced_height {
        size.height = (h - pb_h).max(0.0);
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
    make_marker(ctx, b, &mut frag);
    frag
}

/// What a formatting context hands back for the contents of a box.
/// Positions are relative to the content box.
pub(crate) struct Inner<'a> {
    pub collapsed_edges: Vec<CollapsedSeg>,
    pub grid_tracks: Option<(Vec<f32>, Vec<f32>)>,
    pub children: Vec<Frag<'a>>,
    pub lines: Vec<FragLine>,
    /// The content height when the box's height is `auto`.
    pub height: f32,
    pub first_baseline: Option<f32>,
    pub last_baseline: Option<f32>,
    pub abs: Vec<AbsPending<'a>>,
    /// Child margins that collapse through the box's top and bottom edges.
    pub mt: Collapse,
    pub mb: Collapse,
    /// Nothing inside separates the box's top and bottom margins.
    pub collapse_through: bool,
}

impl<'a> Inner<'a> {
    pub fn empty() -> Self {
        Inner {
            collapsed_edges: Vec::new(),
            grid_tracks: None,
            children: Vec::new(),
            lines: Vec::new(),
            height: 0.0,
            first_baseline: None,
            last_baseline: None,
            abs: Vec::new(),
            mt: Collapse::default(),
            mb: Collapse::default(),
            collapse_through: true,
        }
    }
}

fn independent_box(b: &BoxNode<'_>) -> bool {
    matches!(b.kind, BoxKind::Flex | BoxKind::Grid | BoxKind::Table | BoxKind::TableCell { .. })
        || matches!(b.style.box_style.display, Display::FlowRoot | Display::InlineBlock)
        || b.style.box_style.is_scroll_container() || b.style.box_style.is_query_container() || b.is_float()
}

/// Lays out the block-level children of a block container, top to bottom,
/// collapsing adjoining vertical margins.
fn layout_block_children<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    content_w: f32,
    definite_h: Option<f32>,
    collapse_top: bool,
    collapse_bottom: bool,
    floats: &mut FloatContext,
    origin: Point,
) -> Inner<'a> {
    let mut inner = Inner::empty();
    let mut y = 0.0f32;
    // The margins waiting between the content placed so far and what follows.
    let mut pending = Collapse::default();
    // Nothing is placed yet: what comes still adjoins the top edge.
    let mut at_top = true;
    for child in &b.children {
        if child.is_out_of_flow() {
            let static_pos = Point::new(0.0, y + pending.value());
            inner.abs.push(AbsPending { b: child, static_pos, stacking_parent_order: None });
            continue;
        }
        if child.is_float() {
            let f = place_inline_float(ctx, child, floats, origin, content_w, definite_h,
                                       y + pending.value(), 0.0, 0.0);
            inner.children.push(f);
            continue;
        }
        let clear_y = floats.clear_y(child.style.box_style.clear) - origin.y;
        let edge = box_edges(&child.style, content_w);
        let mut top_margin = if at_top && collapse_top { 0.0 } else { pending.join(Collapse::of(edge.margin.top)).value() };
        let mut top = (y + top_margin).max(clear_y);
        let c = Constraint {
            cb_width: content_w, cb_height: definite_h, width: WidthMode::Stretch,
            forced_height: None, independent: false,
        };
        let (left, mut f) = if (independent_box(child) || matches!(child.kind, BoxKind::Replaced(_))) && !floats.shelves.is_empty() {
            beside_floats(ctx, child, c, floats, origin, &mut top, &edge)
        } else {
            let at = Point::new(origin.x, origin.y + top);
            // A descendant's top margin may collapse through this child's
            // border. Its BFC coordinates must use the final, collapsed top.
            let adjoining = !child.children.is_empty() && !independent_box(child)
                && !(at_top && collapse_top) && edge.border.top == 0.0 && edge.padding.top == 0.0;
            let previous = (adjoining && !floats.shelves.is_empty()).then(|| floats.clone());
            let mut frag = layout_box_in_bfc(ctx, child, &c, floats, at, edge, false);
            if adjoining {
                top_margin = pending.join(frag.mt).value();
                let actual = (y + top_margin).max(clear_y);
                if (actual - top).abs() > EPS {
                    if let Some(snapshot) = previous {
                        *floats = snapshot;
                        let at = Point::new(origin.x, origin.y + actual);
                        frag = layout_box_in_bfc(ctx, child, &c, floats, at, edge, false);
                    } else {
                        // This was an empty shelf. All the new exclusions
                        // move with the child and its lines keep their breaks.
                        let delta = actual - top;
                        for (_, rect) in &mut floats.shelves { rect.y += delta }
                        floats.last_top += delta;
                        floats.cleared.x += delta;
                        floats.cleared.y += delta;
                    }
                    top = actual;
                }
            }
            let free = content_w - frag.size.width - edge.margin.horizontal();
            if b.style.inherited.direction == Direction::Rtl && !(free > 0.0 && (edge.auto[1] || edge.auto[3])) {
                frag.margin.left = content_w - frag.size.width - edge.margin.right;
                frag.margin.right = edge.margin.right;
            }
            (0.0, frag)
        };
        // Clearance (CSS 2.1 §9.5.2) separates the child's margins from
        // what comes before and from its own bottom margin.
        let cleared = clear_y > y + top_margin + EPS;
        if cleared {
            f.collapse_through = false;
        }
        if top > y + top_margin {
            y = top - top_margin;
            if at_top && collapse_top { y -= f.mt.value() }
            at_top = false;
        }
        let x = left + f.margin.left;
        if f.collapse_through {
            let both = f.mt.join(f.mb);
            if at_top && collapse_top {
                inner.mt = inner.mt.join(both);
                f.pos = Point::new(x, 0.0);
            } else {
                // Its top border edge sits where a following box's would.
                f.pos = Point::new(x, y + pending.join(f.mt).value());
                pending = pending.join(both);
            }
            inner.children.push(f);
            continue;
        }
        if at_top && collapse_top {
            inner.mt = inner.mt.join(f.mt);
        } else {
            y += pending.join(f.mt).value();
        }
        at_top = false;
        f.pos = Point::new(x, y);
        if inner.first_baseline.is_none() {
            inner.first_baseline = f.first_baseline.map(|v| v + y);
        }
        if let Some(v) = f.last_baseline {
            inner.last_baseline = Some(v + y);
        }
        y += f.size.height;
        pending = f.mb;
        inner.children.push(f);
    }
    if at_top && collapse_top {
        // Only margins inside: they all went up through the top edge.
    } else if collapse_bottom {
        inner.mb = pending;
    } else {
        y += pending.value();
    }
    inner.height = y.max(0.0);
    inner.collapse_through = at_top;
    inner
}

/// Lays out one box and everything in normal flow inside it. The returned
/// fragment's position is the caller's to set; its out-of-flow descendants
/// wait in `abs` for [`crate::positioned::finish_positioned`].
pub(crate) fn layout_box<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint) -> Frag<'a> {
    layout_box_in_bfc(ctx, b, c, &mut FloatContext::default(), Point::ZERO, box_edges(&b.style, c.cb_width), false)
}

/// Table cell layout uses the winning half borders for all sizing, including
/// percentages on descendants and border-box width and height constraints.
pub(crate) fn layout_box_with_border<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint, border: EdgeSizes) -> Frag<'a> {
    let mut e = box_edges(&b.style, c.cb_width);
    e.border = border;
    layout_box_in_bfc(ctx, b, c, &mut FloatContext::default(), Point::ZERO, e, false)
}

/// A column flex item's content suggestion measures the contents without
/// imposing the item's preferred height or transferring its preferred ratio.
pub(crate) fn measure_intrinsic_height(ctx: &mut Ctx, b: &BoxNode<'_>, c: &Constraint) -> f32 {
    let e = box_edges(&b.style, c.cb_width);
    layout_box_in_bfc(ctx, b, c, &mut FloatContext::default(), Point::ZERO, e, true).size.height
}

fn layout_box_in_bfc<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint,
                         inherited: &mut FloatContext, at: Point, mut e: BoxEdges, intrinsic_height: bool) -> Frag<'a> {
    if let BoxKind::Replaced(_) = b.kind {
        return layout_replaced(ctx, b, c);
    }
    let style = &*b.style;
    let bs = &style.box_style;
    let table = matches!(b.kind, BoxKind::Table).then(|| table::Table::new(b));
    if let Some(t) = &table {
        if let Some(border) = t.outer_border() { e.border = border }
        table::intrinsic_table(ctx, b, t);
    }
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());

    let available = (c.cb_width - e.margin.horizontal() - pb_w).max(0.0);
    let (mut specified_w, min_w, max_w) = width_limits(ctx, b, Some(c.cb_width), available, pb_w);
    let specified_h = if intrinsic_height { None } else { content_size(&bs.height, c.cb_height, pb_h, bs.box_sizing) };
    let (min_h, max_h) = min_max(&bs.min_height, &bs.max_height, c.cb_height, pb_h, bs.box_sizing);
    let ratio = if intrinsic_height { None } else { bs.aspect_ratio.effective(None) };
    if let (Some(r), None, false) = (ratio, specified_w, matches!(c.width, WidthMode::Forced(_))) {
        // A definite height gives an auto width through the ratio.
        let h = c.forced_height.map(|h| (h - pb_h).max(0.0)).or(specified_h.map(|h| clamp(h, min_h, max_h)));
        specified_w = h.map(|h| ratio_w(h, r, pb_w, pb_h, bs.box_sizing));
    }
    let auto_width = |preferred| {
        let w = specified_w.unwrap_or_else(|| ratio.map_or(preferred, |r| {
            let transfer = |h| ratio_w(h, r, pb_w, pb_h, bs.box_sizing);
            clamp(preferred, transfer(min_h), transfer(max_h))
        }));
        clamp(w, min_w, max_w)
    };
    let content_w = match c.width {
        WidthMode::Forced(w) => (w - pb_w).max(0.0),
        WidthMode::Stretch if matches!(b.kind, BoxKind::Table) => {
            let (lo, hi) = intrinsic_content_widths(ctx, b);
            clamp(specified_w.unwrap_or(hi.min(available)).max(lo), min_w, max_w)
        }
        WidthMode::Stretch => auto_width(available),
        WidthMode::FitContent if specified_w.is_some() => auto_width(available),
        WidthMode::FitContent => {
            let (lo, hi) = intrinsic_content_widths(ctx, b);
            auto_width(hi.min(available.max(lo)))
        }
    };
    if matches!(c.width, WidthMode::Stretch) {
        center_with_auto_margins(&mut e, c.cb_width, content_w + pb_w);
    }

    let ratio_height = match (c.forced_height, specified_h, ratio) {
        (None, None, Some(r)) => Some(clamp(ratio_h(content_w, r, pb_w, pb_h, bs.box_sizing), min_h, max_h)),
        _ => None,
    };
    let definite_h = match c.forced_height {
        Some(h) => Some((h - pb_h).max(0.0)),
        None => specified_h.map(|h| clamp(h, min_h, max_h)).or(ratio_height)
            .or_else(|| (bs.container_type == ContainerType::Size).then(|| clamp(0., min_h, max_h))),
    };

    let independent = c.independent || independent_box(b);
    let origin = Point::new(e.border.left + e.padding.left, e.border.top + e.padding.top);
    let mut own_floats = FloatContext::default();
    let (floats, bfc_origin) = if independent { (&mut own_floats, Point::ZERO) }
        else { (inherited, Point::new(at.x + e.margin.left + origin.x, at.y + origin.y)) };
    let collapse_top = !independent && e.border.top == 0.0 && e.padding.top == 0.0;
    let collapse_bottom = !independent
        && e.border.bottom == 0.0
        && e.padding.bottom == 0.0
        && definite_h.is_none()
        && min_h == 0.0;

    let mut inner = if matches!(b.kind, BoxKind::Grid) {
        grid::layout_grid(ctx, b, content_w, definite_h, min_h, max_h)
    } else if let Some(table) = table {
        table::layout_table(ctx, b, table, content_w, definite_h, min_h, max_h)
    } else if matches!(b.kind, BoxKind::Flex) {
        flex::layout_flex(ctx, b, content_w, definite_h, min_h, max_h)
    } else if b.inline_content {
        ifc::layout_inline(ctx, b, content_w, definite_h, floats, bfc_origin)
    } else {
        layout_block_children(ctx, b, content_w, definite_h, collapse_top, collapse_bottom, floats, bfc_origin)
    };
    if let Some(clamp) = bs.clamp_lines() {
        // An `auto` clamp fills the height the box may take: its height, or the larger of
        // its minimum and maximum heights.
        let limit = definite_h.unwrap_or(max_h.max(min_h));
        if let Some(h) = crate::line_clamp::apply_line_clamp(ctx, &mut inner, style, content_w, &clamp, limit) {
            inner.height = h;
        }
    }
    // A line-clamp container does not grow to hold its floats (Overflow 4 §5.4).
    if independent && bs.standard_clamp().is_none() { inner.height = inner.height.max(floats.clear_y(Clear::Both)) }
    let content_h = match ratio_height {
        // The automatic minimum size keeps the content from overflowing a
        // ratio-sized box (CSS Sizing 4 §5.2), unless the box clips.
        Some(h) if matches!(bs.min_height, LengthOrAuto::Auto) && !bs.clips_overflow()
            && bs.container_type != ContainerType::Size => {
            h.max(inner.height.min(max_h))
        }
        _ => definite_h.unwrap_or_else(|| clamp(inner.height, min_h, max_h)),
    };

    let content_h = if matches!(b.kind, BoxKind::Table) && bs.container_type != ContainerType::Size {
        content_h.max(inner.height)
    } else { content_h };

    // Move the contents from content-box to border-box coordinates.
    let moved = |r: Rect| Rect::new(r.x + origin.x, r.y + origin.y, r.width, r.height);
    for child in &mut inner.children {
        child.pos = Point::new(child.pos.x + origin.x, child.pos.y + origin.y);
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
    for a in &mut inner.abs {
        a.static_pos = Point::new(a.static_pos.x + origin.x, a.static_pos.y + origin.y);
    }

    let mut frag = Frag::new(b);
    frag.definite_height = definite_h.is_some();
    frag.size = Size::new(content_w + pb_w, content_h + pb_h);
    frag.mt = Collapse::of(e.margin.top).join(inner.mt);
    frag.mb = Collapse::of(e.margin.bottom).join(inner.mb);
    frag.collapse_through =
        !independent && pb_h == 0.0 && content_h == 0.0 && inner.collapse_through;
    frag.margin = e.margin;
    frag.padding = e.padding;
    frag.border = e.border;
    frag.first_baseline = inner.first_baseline.map(|v| v + origin.y);
    frag.last_baseline = inner.last_baseline.map(|v| v + origin.y);
    frag.children = inner.children;
    frag.lines = inner.lines;
    frag.abs = inner.abs;
    frag.grid_tracks = inner.grid_tracks;
    if collapsed_table(style) {
        let bs = &mut std::sync::Arc::make_mut(&mut frag.style).box_style;
        bs.border_style = [makepad_web_types::BorderStyle::None; 4];
        bs.border_width = frag.border;
        frag.collapsed_edges = inner.collapsed_edges;
    }
    make_marker(ctx, b, &mut frag);
    frag
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
    use makepad_web_css::{AspectRatio, ComputedStyle, Direction, Display, LengthOrAuto, Overflow, Position};
    use makepad_web_types::{FixedTextMeasurer, Rect, Size};
    use std::sync::Arc;

    fn div(id: u32, set: impl FnOnce(&mut ComputedStyle), kids: Vec<LayoutInputNode>) -> LayoutInputNode {
        let mut s = ComputedStyle::default();
        s.box_style.display = Display::Block;
        set(&mut s);
        LayoutInputNode::element(id, "div", s, kids)
    }

    fn boxes(root: LayoutInputNode) -> impl Fn(u32) -> Rect {
        let tree = compute_layout(&root, Size::new(400.0, 400.0), &mut FixedTextMeasurer);
        move |id| tree.border_box(LayoutNodeId(id)).unwrap()
    }

    #[test]
    fn query_containers_isolate_floats_margins_and_intrinsic_sizes() {
        use makepad_web_css::{ContainerType, Float, LengthPercentage};
        let px = LengthOrAuto::px;
        let float = |id, w, h| div(id, |s| {
            s.box_style.float = Float::Left;
            s.box_style.width = px(w);
            s.box_style.height = px(h);
        }, vec![]);
        let inline = div(2, |s| s.box_style.container_type = ContainerType::InlineSize,
                         vec![float(3, 10., 50.)]);
        let mut kids = vec![float(1, 25., 20.), inline];
        for (i, display) in [Display::Block, Display::Flex, Display::Grid].into_iter().enumerate() {
            let id = 4 + 2 * i as u32;
            kids.push(div(id, |s| {
                s.box_style.display = display;
                s.box_style.container_type = ContainerType::Size;
                s.box_style.width = LengthOrAuto::MaxContent;
                s.box_style.padding.left = LengthPercentage::Px(4.);
                s.box_style.border_width.top = 2.;
            }, vec![div(id + 1, |s| {
                s.box_style.width = px(80.);
                s.box_style.height = px(60.);
            }, vec![])]));
        }
        kids.push(div(10, |s| {
            s.box_style.width = LengthOrAuto::MinContent;
            s.box_style.container_type = ContainerType::InlineSize;
        }, vec![div(11, |s| {
            s.box_style.margin.top = px(12.);
            s.box_style.width = px(90.);
            s.box_style.height = px(5.);
        }, vec![])]));
        let r = boxes(div(0, |_| {}, kids));
        assert_eq!((r(2).x, r(2).height), (25., 50.), "avoids the sibling float and encloses its own");
        for id in [4, 6, 8] {
            assert_eq!((r(id).width, r(id).height), (4., 2.), "empty intrinsic axes include the edges");
            assert_eq!(r(id + 1).height, 60., "the contained child still has its own layout");
        }
        assert_eq!(r(10).width, 0., "content cannot widen a min-content query container");
        assert_eq!(r(11).y - r(10).y, 12., "the child's margin stays inside the independent context");
    }

    /// Intrinsic width keywords, `aspect-ratio`, rtl overconstraint and the
    /// position of a self-collapsing block, in one 400 px wide tree. "aaaa
    /// bb" is 38.4 px wide at min-content and 67.2 px at max-content.
    #[test]
    fn keywords_ratio_rtl_and_self_collapsing_block() {
        let px = LengthOrAuto::px;
        let words = |id| vec![LayoutInputNode::text(id, "aaaa bb")];
        let ratio = AspectRatio { auto: false, ratio: Some((2.0, 1.0)) };
        let kids = vec![
            div(1, |s| s.box_style.width = LengthOrAuto::MinContent, words(101)),
            div(2, |s| s.box_style.width = LengthOrAuto::MaxContent, words(102)),
            div(3, |s| s.box_style.width = px(50.0), vec![div(4, |s| s.box_style.width = LengthOrAuto::FitContent(None), words(104))]),
            div(5, |s| { s.box_style.width = px(100.0); s.box_style.aspect_ratio = ratio; }, vec![]),
            // The content (three lines) outgrows the ratio unless the box clips.
            div(6, |s| { s.box_style.width = px(40.0); s.box_style.aspect_ratio = ratio; }, words(106)),
            div(7, |s| { s.box_style.width = px(40.0); s.box_style.aspect_ratio = ratio; s.box_style.overflow_y = Overflow::Hidden; }, words(107)),
            div(12, |s| { s.box_style.width = px(300.0); Arc::make_mut(&mut s.inherited).direction = Direction::Rtl; }, vec![
                div(8, |s| { s.box_style.width = px(100.0); s.box_style.margin.right = px(10.0); }, vec![]),
            ]),
            div(9, |s| s.box_style.height = px(10.0), vec![]),
            div(10, |s| { s.box_style.margin.top = px(20.0); s.box_style.margin.bottom = px(30.0); }, vec![]),
            div(11, |s| s.box_style.height = px(10.0), vec![]),
            div(13, |s| s.box_style.overflow_x = Overflow::Clip, vec![
                div(14, |s| { s.box_style.float = makepad_web_css::Float::Left; s.box_style.height = px(20.0); }, vec![]),
            ]),
        ];
        let r = boxes(div(0, |_| {}, kids));
        assert!((r(1).width - 38.4).abs() < 0.01, "min-content width {}", r(1).width);
        assert!((r(2).width - 67.2).abs() < 0.01, "max-content width {}", r(2).width);
        assert_eq!(r(4).width, 50.0, "fit-content fills the space between its two content widths");
        assert_eq!(r(5).height, 50.0, "aspect-ratio gives an auto height");
        assert!(r(6).height > 20.0, "the automatic minimum keeps the content in: {}", r(6).height);
        assert_eq!(r(7).height, 20.0, "a clipping box keeps the ratio");
        assert_eq!(r(12).x, 0.0, "an rtl box in an ltr block keeps its left margin");
        assert_eq!(r(8).x, 190.0, "an rtl block puts the overconstraint on margin-left");
        assert_eq!(r(10).y - r(9).bottom(), 20.0, "a self-collapsing block sits below its own top margin");
        assert_eq!(r(11).y - r(9).bottom(), 30.0, "and the margins through it collapse to the largest");
        assert_eq!(r(13).height, 0.0, "overflow: clip does not establish a BFC enclosing the float");
    }

    #[test]
    fn ratio_transfers_between_axes_for_floats_flex_and_grid() {
        use makepad_web_css::{AlignItems, FlexDirection, Float, JustifyItems};
        let ratio = AspectRatio { auto: false, ratio: Some((2.0, 1.0)) };
        let px = LengthOrAuto::px;
        let floats = div(1, |s| s.box_style.display = Display::FlowRoot, vec![
            div(2, |s| {
                s.box_style.float = Float::Left;
                s.box_style.aspect_ratio = ratio;
                s.box_style.min_height = px(25.0);
            }, vec![]),
            div(3, |s| {
                s.box_style.float = Float::Left;
                s.box_style.aspect_ratio = ratio;
                s.box_style.max_height = px(15.0);
            }, vec![div(4, |s| s.box_style.width = px(80.0), vec![])]),
        ]);
        let flex = div(5, |s| {
            s.box_style.display = Display::Flex;
            s.box_style.flex_direction = FlexDirection::Column;
        }, vec![div(6, |s| {
            s.box_style.width = px(80.0);
            s.box_style.aspect_ratio = ratio;
        }, vec![div(7, |s| s.box_style.height = px(90.0), vec![])])]);
        let grid = div(8, |s| {
            s.box_style.display = Display::Grid;
            s.box_style.height = px(35.0);
            s.box_style.justify_items = JustifyItems::Start;
        }, vec![div(9, |s| s.box_style.aspect_ratio = ratio, vec![])]);
        let block = div(10, |s| s.box_style.width = px(25.), vec![div(11, |s| {
            s.box_style.aspect_ratio = ratio;
            s.box_style.min_height = px(30.);
        }, vec![]), div(12, |s| {
            s.box_style.aspect_ratio = ratio;
            s.box_style.max_width = px(20.);
        }, vec![])]);
        let row = |id, content| div(id, |s| {
            s.box_style.display = Display::Flex;
            s.box_style.width = px(10.);
        }, vec![div(id + 1, |s| {
            s.box_style.aspect_ratio = ratio;
            s.box_style.height = px(80.);
            s.box_style.max_height = px(30.);
        }, vec![div(id + 2, |s| s.box_style.width = px(content), vec![])])]);
        let stretch_grid = |id, justify, align| div(id, |s| {
            s.box_style.display = Display::Grid;
            s.box_style.width = px(100.);
            s.box_style.height = px(80.);
            s.box_style.justify_items = justify;
            s.box_style.align_items = align;
        }, vec![div(id + 1, |s| s.box_style.aspect_ratio = ratio, vec![])]);
        let mut image = div(23, |s| {
            s.box_style.width = px(90.);
            s.box_style.aspect_ratio = AspectRatio { auto: true, ..ratio };
        }, vec![]);
        if let LayoutInputNode::Element { intrinsic_size, .. } = &mut image {
            *intrinsic_size = Some(Size::new(30., 20.));
        }
        let r = boxes(div(0, |_| {}, vec![floats, flex, grid, block, row(13, 100.), row(16, 24.),
            stretch_grid(19, JustifyItems::Stretch, AlignItems::Normal),
            stretch_grid(21, JustifyItems::Normal, AlignItems::Stretch), image]));
        assert_eq!(r(2).width, 50.0, "min-height raises the float's fit-content width");
        assert_eq!(r(3).width, 30.0, "max-height caps the float's fit-content width");
        assert_eq!(r(6).height, 40.0, "a column item's definite width gives its flex base and caps its auto minimum");
        assert_eq!(r(9).width, 70.0, "the stretched grid row gives the fit-content item its width");
        assert_eq!((r(11).width, r(11).height), (60., 30.), "min-height transfers to auto width");
        assert_eq!((r(12).width, r(12).height), (20., 10.), "max-width caps the ratio height");
        assert_eq!(r(14).width, 60., "flex minimum transfers the constrained cross size");
        assert_eq!(r(17).width, 60., "narrower content does not lower the ratio's min-content size");
        assert_eq!(r(20).height, 50., "the stretched width determines height");
        assert_eq!(r(22).width, 160., "the stretched height determines width");
        assert_eq!(r(23).height, 60., "auto ratio uses the image's natural proportions");
    }

    /// Relative `%` offsets against an auto height resolve to 0; two auto
    /// vertical margins of an overflowing abspos box go negative.
    #[test]
    fn relative_percent_offsets_and_negative_abspos_centering() {
        let px = LengthOrAuto::px;
        let half = LengthOrAuto::Length(makepad_web_css::LengthPercentage::Percent(50.0));
        let rel = |id, h: Option<f32>| div(id, |s| if let Some(h) = h { s.box_style.height = px(h) }, vec![div(id + 1, |s| {
            s.box_style.position = Position::Relative;
            s.box_style.inset.top = half.clone();
            s.box_style.height = px(10.0);
        }, vec![])]);
        let abs = div(5, |s| { s.box_style.position = Position::Relative; s.box_style.height = px(100.0); }, vec![div(6, |s| {
            s.box_style.position = Position::Absolute;
            s.box_style.inset.top = px(0.0);
            s.box_style.inset.bottom = px(0.0);
            s.box_style.height = px(200.0);
            s.box_style.margin.top = LengthOrAuto::Auto;
            s.box_style.margin.bottom = LengthOrAuto::Auto;
        }, vec![])]);
        let r = boxes(div(0, |_| {}, vec![rel(1, None), rel(3, Some(100.0)), abs]));
        assert_eq!(r(2).y, r(1).y, "50% of an auto height is 0");
        assert_eq!(r(4).y - r(3).y, 50.0, "50% of a definite height");
        assert_eq!(r(6).y - r(5).y, -50.0, "vertical auto margins center even when negative");
    }

    #[test]
    fn out_of_flow_boxes_keep_the_nearest_stacking_context() {
        let negative = |s: &mut ComputedStyle| {
            s.box_style.position = Position::Absolute;
            s.box_style.z_index = Some(-1);
        };
        let opacity = div(2, |s| {
            s.box_style.opacity = 0.999;
            s.box_style.display = Display::Grid;
        }, vec![
            div(3, negative, vec![]),
            div(4, |s| s.box_style.z_index = Some(0), vec![div(5, negative, vec![])]),
            div(6, |s| s.box_style.position = Position::Absolute, vec![
                div(7, |s| s.box_style.position = Position::Fixed, vec![]),
            ]),
        ]);
        let cb = div(1, |s| s.box_style.position = Position::Relative, vec![opacity, div(8, negative, vec![])]);
        let filtered = |id, backdrop| div(id, |s| {
            let bs = &mut s.box_style;
            let ops = if backdrop { &mut bs.backdrop_filter } else { &mut bs.filter };
            ops.push(makepad_web_css::Filter::Blur(1.0));
            bs.margin.left = LengthOrAuto::px(30.0);
            bs.border_width.left = 4.0;
        }, [Position::Absolute, Position::Fixed].into_iter().enumerate().map(|(i, pos)| {
            div(id + 1 + i as u32, |s| {
                s.box_style.position = pos;
                s.box_style.inset.left = LengthOrAuto::px(2.0);
            }, vec![])
        }).collect());
        let tree = compute_layout(&div(0, |_| {}, vec![cb, filtered(9, false), filtered(12, true)]),
                                  Size::new(200.0, 100.0), &mut FixedTextMeasurer);
        let idx = |id| tree.index_of(LayoutNodeId(id)).unwrap();
        let parents = |id| (tree.nodes[idx(id)].parent, tree.nodes[idx(id)].stacking_parent);
        assert_eq!(parents(3), (Some(idx(1)), Some(idx(2))), "opacity supplies the stacking parent");
        assert_eq!(parents(5), (Some(idx(1)), Some(idx(4))), "the static grid item's nearer context wins");
        assert_eq!(parents(7), (Some(idx(0)), Some(idx(2))), "fixed descendant crosses the positioned ancestors");
        assert_eq!(parents(8), (Some(idx(1)), None), "capturing a direct child needs no stacking parent override");
        for id in [9, 12] {
            for child in [id + 1, id + 2] {
                assert_eq!(parents(child), (Some(idx(id)), None));
                assert_eq!(tree.nodes[idx(child)].border_box.x, 36., "inset uses the filter's padding box");
            }
            assert!(!tree.is_viewport_fixed(idx(id + 2)));
        }
    }
}
