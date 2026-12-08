//! Flexbox layout (CSS Flexible Box Layout section 9): ordering, flex base
//! sizes, line collection, resolving flexible lengths, cross sizing and
//! alignment on both axes.

#[path = "flex_balance.rs"]
mod balance;

use crate::align_util::{
    flex_abspos_cross, flex_abspos_main, flex_align_content_dist, flex_item_cross_offset,
    flex_justify_dist, resolve_align_self, FlexDist, SelfKw,
};
use crate::bfc::{
    box_edges, clamp, content_size, height_sensitive, intrinsic_content_widths,
    min_max, natural_ratio, natural_size, ratio_h, ratio_w,
    resolve_width_value, Constraint, Ctx, Inner, WidthMode, EPS,
};
use crate::box_tree::{BoxKind, BoxNode, Replaced};
use crate::flex_align::{
    distribute_flex, item_baseline, measure_line_cross, resolve_flexible, FlexItem as Item,
};
use crate::sizing_l4::{stretch_min_max, stretch_size};
use crate::paintable::{AbsPending, StaticAlign};
use crate::writing_flex_pos::{item_cross_baseline, layout_item, widths_with_height, FlexAxes, VerticalItem};
use makepad_web_css::{
    AlignContent, AlignItems, BoxStyle, ContainerType, FlexWrap, LengthOrAuto,
    Overflow, TableLayout, Visibility,
};
use makepad_web_types::{Point, Rect};

/// The border-box intrinsic height of `child` laid out with the given width
/// and main size treated as `auto`. Cached for one set of constraints.
pub(crate) fn measure_height(
    ctx: &mut Ctx,
    child: &BoxNode<'_>,
    mode: WidthMode,
    cb_w: f32,
    cb_h: Option<f32>,
    ignore_ratio: bool,
) -> f32 {
    let key = [
        match mode {
            WidthMode::Forced(w) => w,
            WidthMode::FitContent => -1.0,
            WidthMode::Stretch => -2.0,
        },
        cb_w,
        if ignore_ratio { -cb_h.unwrap_or(1.0) - 1000.0 } else { cb_h.unwrap_or(-1.0) },
    ];
    if let Some((k, h)) = child.measured.get() {
        if k == key {
            return h;
        }
    }
    let c = Constraint { cb_width: cb_w, cb_height: cb_h, width: mode, forced_height: None, independent: true };
    let h = crate::bfc::measure_intrinsic_height(ctx, child, &c, ignore_ratio);
    child.measured.set(Some((key, h)));
    h
}

/// Content-box main size of a replaced flex item ignoring its main-axis size
/// and min/max properties (Flexbox §9.2.3.E and §4.5 content size suggestion).
fn replaced_flex_main(
    ctx: &mut Ctx,
    child: &BoxNode<'_>,
    r: &Replaced,
    main_x: bool,
    pb_main: f32,
    pb_cross: f32,
    m_cross: f32,
    cross_base: Option<f32>,
    definite_cross: Option<f32>,
) -> f32 {
    let cs = &child.style.box_style;
    let natural = natural_size(ctx, child, r);
    let nr = natural_ratio(r, natural);
    let ratio = crate::sizing::effective_ratio(&cs.aspect_ratio, nr);
    let (min_c_prop, max_c_prop) = if main_x { (&cs.min_height, &cs.max_height) } else { (&cs.min_width, &cs.max_width) };
    let (min_c, max_c) = stretch_min_max(min_c_prop, max_c_prop, cross_base, m_cross, pb_cross, cs.box_sizing);
    let rbox = crate::sizing::ratio_box(cs);
    let transfer = |c: f32, rat: f32| {
        if main_x {
            ratio_w(c, rat, pb_main, pb_cross, rbox)
        } else {
            ratio_h(c, rat, pb_cross, pb_main, rbox)
        }
    };
    if let (Some(c), Some(rat)) = (definite_cross, ratio) {
        return transfer(clamp(c, min_c, max_c), rat);
    }
    let nat_main = if main_x { natural.width } else { natural.height };
    let nat_cross = if main_x { natural.height } else { natural.width };
    if let Some(rat) = ratio {
        let clamped_c = clamp(nat_cross, min_c, max_c);
        if clamped_c != nat_cross {
            return transfer(clamped_c, rat);
        }
    }
    nat_main
}

fn make_item<'a>(
    ctx: &mut Ctx,
    child: &'a BoxNode<'a>,
    main_x: bool,
    container_bs: &BoxStyle,
    content_w: f32,
    definite_h: Option<f32>,
    wrap: bool,
) -> Item<'a> {
    let cs = &child.style.box_style;
    let e = box_edges(&child.style, content_w);
    let (pb_main, pb_cross) = if main_x { (e.pb_width(), e.pb_height()) } else { (e.pb_height(), e.pb_width()) };
    let (m_main, m_cross) =
        if main_x { (e.margin.horizontal(), e.margin.vertical()) } else { (e.margin.vertical(), e.margin.horizontal()) };
    let (size, min_prop, max_prop) = if main_x {
        (&cs.width, &cs.min_width, &cs.max_width)
    } else {
        (&cs.height, &cs.min_height, &cs.max_height)
    };
    let main_base = if main_x { Some(content_w) } else { definite_h };
    // Legacy `-webkit-box` ignores CSS Align `align-self` and overflow keywords (safe/unsafe).
    let (align, self_align) = if container_bs.legacy_box {
        let mut a = crate::align_util::align_items(container_bs);
        a.safe = false;
        (container_bs.align_items, a)
    } else {
        (cs.align_self.resolve(container_bs.align_items), resolve_align_self(cs, container_bs))
    };

    let (cross, min_cross, max_cross, cross_base) = if main_x {
        (&cs.height, &cs.min_height, &cs.max_height, definite_h)
    } else {
        (&cs.width, &cs.min_width, &cs.max_width, Some(content_w))
    };
    // Block-axis sizing keywords act as auto during stretch.
    let cross_stretch = stretch_size(cross, cross_base, m_cross, pb_cross);
    let stretches = cross_stretch.is_none() && matches!(align, AlignItems::Normal | AlignItems::Stretch) && if main_x {
        !matches!(cross, LengthOrAuto::Length(_)) && !e.auto[0] && !e.auto[2]
    } else {
        cross.is_auto() && !e.auto[1] && !e.auto[3]
    };
    // A single definite line supplies a stretched content size before flexing (§9.8).
    let stretch_cross = cross_base.filter(|_| !wrap && stretches)
        .map(|line| (line - m_cross - pb_cross).max(0.0));
    let vertical = VerticalItem::measure(ctx, child, &e, definite_h, definite_h.unwrap_or(ctx.viewport.height), stretch_cross.filter(|_| main_x));
    let clamp_cross = |ctx: &mut Ctx, v: f32| {
        let (lo, hi) = if main_x {
            stretch_min_max(min_cross, max_cross, cross_base, m_cross, pb_cross, cs.box_sizing)
        } else {
            let mut intr = || intrinsic_content_widths(ctx, child);
            let avail_c = (content_w - m_cross - pb_cross).max(0.0);
            (
                resolve_width_value(min_cross, cross_base, avail_c, pb_cross, m_cross, cs.box_sizing, &mut intr).unwrap_or(0.0),
                resolve_width_value(max_cross, cross_base, avail_c, pb_cross, m_cross, cs.box_sizing, &mut intr).unwrap_or(f32::INFINITY),
            )
        };
        clamp(v, lo, hi)
    };
    let width_mode = match cross_stretch.or(stretch_cross) {
        Some(w) if !main_x => WidthMode::Forced(clamp_cross(ctx, w) + pb_cross),
        _ => WidthMode::FitContent,
    };

    // A ratio turns a definite cross size into the main size (CSS Sizing 4 §5.1).
    let cross_value = cross_stretch.or_else(|| content_size(cross, cross_base, pb_cross, cs.box_sizing));
    let definite_cross = cross_value.or(stretch_cross);
    let clamped_definite_cross = definite_cross.map(|c| clamp_cross(ctx, c));
    // Intrinsic keywords resolve along the item's inline axis. Vertical text
    // also supplies the physical width of its laid-out lines on the block axis.
    let avail = (main_base.unwrap_or(ctx.viewport.height) - m_main - pb_main).max(0.0);
    let main_value = |ctx: &mut Ctx, prop: &LengthOrAuto| {
        if let Some(v) = stretch_size(prop, main_base, m_main, pb_main) { return Some(v); }
        if let Some(v) = vertical {
            let metrics = if main_x { (v.block, v.block) } else { (v.min_inline, v.max_inline) };
            resolve_width_value(prop, main_base, avail, pb_main, m_main, cs.box_sizing, &mut || metrics)
        } else if main_x {
            let mut intrinsic = || match clamped_definite_cross {
                Some(dc) => widths_with_height(ctx, child, dc),
                None => intrinsic_content_widths(ctx, child),
            };
            resolve_width_value(prop, main_base, avail, pb_main, m_main, cs.box_sizing, &mut intrinsic)
        } else {
            content_size(prop, main_base, pb_main, cs.box_sizing)
        }
    };
    // `flex-basis: content` (and `auto` over an auto size) takes the content size.
    let basis = if matches!(cs.flex_basis, LengthOrAuto::Auto) { size } else { &cs.flex_basis };
    // CSS Tables 3 §3.1: for a column-axis table flex item, `height`/`flex-basis`
    // sizes the table grid box, so the flex item (wrapper box) adds captions.
    let table_cap_h = if !main_x && matches!(child.kind, BoxKind::Table) {
        let cap_w = match width_mode {
            WidthMode::Forced(w) => (w - pb_cross).max(0.0),
            _ => clamped_definite_cross.unwrap_or(content_w),
        };
        crate::table::captions_height(ctx, child, cap_w, main_base)
    } else {
        0.0
    };
    let specified = main_value(ctx, basis).map(|v| v + table_cap_h);
    let natural = match &child.kind {
        BoxKind::Replaced(r) => Some(natural_size(ctx, child, r)),
        _ => None,
    };
    let natural_ratio = match &child.kind {
        BoxKind::Replaced(r) => natural.and_then(|s| natural_ratio(r, s)),
        _ => None,
    };
    let from_ratio = crate::sizing::effective_ratio(&cs.aspect_ratio, natural_ratio).zip(clamped_definite_cross).map(|(ratio, cross)| {
        let rbox = crate::sizing::ratio_box(cs);
        if main_x { ratio_w(cross, ratio, pb_main, pb_cross, rbox) }
        else { ratio_h(cross, ratio, pb_cross, pb_main, rbox) }
    });
    // The main size the content asks for, in the content box.
    let content_main = |ctx: &mut Ctx, ignore_ratio: bool| {
        if !matches!(child.kind, BoxKind::Replaced(_)) {
            let sizes = crate::sizing::contained_size_with_ratio(child, [Some(content_w), definite_h], [e.pb_width(), e.pb_height()], false);
            if let Some(size) = sizes[usize::from(!main_x)] { return size; }
        }
        if let BoxKind::Replaced(r) = &child.kind {
            replaced_flex_main(ctx, child, r, main_x, pb_main, pb_cross, m_cross, cross_base, definite_cross)
        } else if let Some(v) = vertical {
            if main_x { v.block } else { v.max_inline }
        } else if main_x {
            if let Some(c) = clamped_definite_cross {
                widths_with_height(ctx, child, c).1
            } else {
                intrinsic_content_widths(ctx, child).1
            }
        } else {
            (measure_height(ctx, child, width_mode, content_w, definite_h, ignore_ratio) - pb_main).max(0.0)
        }
    };
    let mut base = match specified.or(from_ratio) {
        Some(v) => v,
        None => content_main(ctx, false),
    };
    let basis_id = if cs.ext.as_ref().and_then(|e| e.extra(makepad_web_css::PropId::FlexBasis)).is_some() {
        Some(makepad_web_css::PropId::FlexBasis)
    } else if cs.flex_basis.is_auto() {
        Some(if main_x { makepad_web_css::PropId::Width } else { makepad_web_css::PropId::Height })
    } else { None };
    if let Some(value) = basis_id.and_then(|id| crate::bfc::calculated_size(cs, id, main_base, pb_main, Some(base))) {
        base = value;
    }
    let mut transferred_min = 0.0f32;
    let mut transferred_max = f32::INFINITY;
    if let Some(r) = crate::sizing::effective_ratio(&cs.aspect_ratio, natural_ratio) {
        let (min_c, max_c) = if main_x {
            stretch_min_max(min_cross, max_cross, cross_base, m_cross, pb_cross, cs.box_sizing)
        } else {
            let mut intr = || intrinsic_content_widths(ctx, child);
            let avail_c = (content_w - m_cross - pb_cross).max(0.0);
            (
                resolve_width_value(min_cross, cross_base, avail_c, pb_cross, m_cross, cs.box_sizing, &mut intr).unwrap_or(0.0),
                resolve_width_value(max_cross, cross_base, avail_c, pb_cross, m_cross, cs.box_sizing, &mut intr).unwrap_or(f32::INFINITY),
            )
        };
        let rbox = crate::sizing::ratio_box(cs);
        let transfer = |c: f32| {
            if main_x { ratio_w(c, r, pb_main, pb_cross, rbox) } else { ratio_h(c, r, pb_cross, pb_main, rbox) }
        };
        let t_min = if min_c > 0.0 { transfer(min_c) } else { 0.0 };
        let t_max = if max_c.is_finite() { transfer(max_c) } else { f32::INFINITY };
        if specified.is_none() && definite_cross.is_none() {
            base = clamp(base, t_min, t_max);
        }
        transferred_min = t_min;
        transferred_max = t_max;
    }
    let is_intr_kw = |v: &LengthOrAuto| {
        matches!(v, LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_))
    };
    let mut min = if !main_x && vertical.is_none() && is_intr_kw(min_prop) {
        content_main(ctx, false)
    } else {
        main_value(ctx, min_prop).map(|v| v + table_cap_h).unwrap_or(0.0)
    };
    let max = if !main_x && vertical.is_none() && is_intr_kw(max_prop) {
        content_main(ctx, false)
    } else {
        main_value(ctx, max_prop).map(|v| v + table_cap_h).unwrap_or(f32::INFINITY)
    };
    // Only a scroll container on the main axis loses the automatic minimum (§4.5).
    // Explicit `min-height: min-content/max-content/fit-content` is NOT `auto`.
    let main_scrolls = matches!(
        if main_x { cs.overflow_x } else { cs.overflow_y },
        Overflow::Hidden | Overflow::Scroll | Overflow::Auto
    );
    if matches!(min_prop, LengthOrAuto::Auto) && !main_scrolls {
        if let BoxKind::Replaced(r) = &child.kind {
            // CSS Sizing 3 §5.2.1: compressible replaced form controls (`<input>` text/range)
            // resolve percentages in their preferred main size to 0 for automatic minimum size.
            let compressible_pct = main_x
                && size.has_percent()
                && matches!(
                    r.content,
                    crate::paintable::PaintContent::Form(
                        makepad_web_types::FormControlKind::TextInput { .. }
                            | makepad_web_types::FormControlKind::Range { .. }
                    )
                );
            if compressible_pct {
                let zero_pct = content_size(size, Some(0.0), pb_main, cs.box_sizing).unwrap_or(0.0);
                min = zero_pct.min(max).min(transferred_max);
            } else {
                let content_min = replaced_flex_main(ctx, child, r, main_x, pb_main, pb_cross, m_cross, cross_base, definite_cross);
                min = content_min
                    .min(main_value(ctx, size).map(|v| v + table_cap_h).unwrap_or(f32::INFINITY))
                    .min(from_ratio.unwrap_or(f32::INFINITY))
                    .min(max)
                    .min(transferred_max);
            }
        } else {
            // CSSWG #6794: for a non-replaced flex item with a preferred aspect-ratio and
            // definite cross size, the content size suggestion is max(transferred, intrinsic).
            let intr_min = if let Some(v) = vertical {
                if main_x { v.block } else { v.min_inline }
            } else if !main_x {
                content_main(ctx, from_ratio.is_some())
            } else if let Some(c) = clamped_definite_cross {
                widths_with_height(ctx, child, c).0
            } else {
                intrinsic_content_widths(ctx, child).0
            };
            let content_min = intr_min.max(from_ratio.unwrap_or(0.0)).max(transferred_min);
            min = content_min
                .min(main_value(ctx, size).map(|v| v + table_cap_h).unwrap_or(f32::INFINITY))
                .min(max)
                .min(transferred_max);
        }
    }
    if matches!(child.kind, BoxKind::Table) && cs.container_type == ContainerType::Normal {
        if main_x {
            if !(cs.table_layout == TableLayout::Fixed && main_value(ctx, size).is_some()) {
                min = min.max(intrinsic_content_widths(ctx, child).0);
            }
        } else {
            min = min.max((measure_height(ctx, child, width_mode, content_w, definite_h, true) - pb_main).max(0.0));
        }
    }
    Item {
        b: child,
        e,
        pb_main,
        pb_cross,
        m_main,
        m_cross,
        base,
        min,
        max,
        definite_basis: specified.is_some(),
        target: 0.0,
        frozen: false,
        violation: 0.0,
        self_align,
        stretches,
        cross_stretch: cross_stretch.map(|v| clamp_cross(ctx, v) + pb_cross),
        width_mode,
        vertical,
        frag: None,
        main_pos: 0.0,
        cross_pos: 0.0,
        collapsed_strut: None,
    }
}

/// Lays out the items of a flex container whose content box is `content_w`
/// wide. `min_h` and `max_h` bound the content height when it is not definite.
pub(crate) fn layout_flex<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    content_w: f32,
    definite_h: Option<f32>,
    min_h: f32,
    max_h: f32,
) -> Inner<'a> {
    let bs = &b.style.box_style;
    let axes = FlexAxes::new(&b.style);
    let main_x = axes.main_x;
    let wrap = bs.flex_wrap != FlexWrap::NoWrap;
    let (main_basis, cross_basis) = if main_x { (Some(content_w), definite_h) } else { (definite_h, Some(content_w)) };
    let (main_gap, cross_gap) = if bs.flex_direction.is_row() {
        (&bs.column_gap, &bs.row_gap)
    } else {
        (&bs.row_gap, &bs.column_gap)
    };
    let main_gap = main_gap.resolve(main_basis.unwrap_or(0.0)).max(0.0);
    let cross_gap = cross_gap.resolve(cross_basis.unwrap_or(0.0)).max(0.0);

    let mut inner = Inner::empty();
    inner.collapse_through = false;
    let mut order: Vec<&'a BoxNode<'a>> = Vec::new();
    for child in &b.children {
        if child.is_out_of_flow() {
            inner.abs.push(AbsPending::new(child, Point::ZERO));
        } else {
            order.push(child);
        }
    }
    order.sort_by_key(|c| c.style.box_style.order);
    let mut items: Vec<Item<'a>> = order
        .into_iter()
        .map(|child| make_item(ctx, child, main_x, bs, content_w, definite_h, wrap))
        .collect();

    // Collect the items into lines; a column wraps at its definite height
    // or else at a finite `max-height`.
    let main_definite = main_basis;
    let wrap_limit = main_definite.or(Some(max_h).filter(|v| v.is_finite()));
    // CSS Flexbox 1 §4.4: if any item has `visibility: collapse`, first determine
    // lines and each line's cross-size strut (after align-content: stretch),
    // then replace collapsed items with 0-main-size struts carrying their initial
    // line cross size and re-run line wrapping & flexing so struts can migrate.
    let has_collapsed = items.iter().any(|it| it.b.style.inherited.visibility == Visibility::Collapse);
    let balanced = wrap && bs.ext.as_ref().and_then(|e| e.extra(makepad_web_css::PropId::FlexWrap))
        .is_some_and(|s| s.split_ascii_whitespace().any(|w| w == "balance"));
    let min_lines = bs.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::FlexLineCount))
        .and_then(|count| count.parse::<usize>().ok()).unwrap_or(1);
    let collect_lines = |items: &[Item<'a>]| -> Vec<(usize, usize)> {
        if balanced && (wrap_limit.is_some() || min_lines > 1) {
            let mut active = Vec::new();
            let mut widths = Vec::new();
            for (i, item) in items.iter().enumerate() {
                if item.collapsed_strut.is_none() {
                    active.push(i);
                    widths.push(item.outer_main(item.hypothetical()));
                }
            }
            if !active.is_empty() {
                active[0] = 0;
                active.push(items.len());
                return balance::collect_balanced_lines(&widths, wrap_limit.unwrap_or(f32::INFINITY), main_gap, min_lines)
                    .into_iter().map(|line| (active[line.start], active[line.end])).collect();
            }
        }
        let mut out = Vec::new();
        if !items.is_empty() {
            match wrap_limit {
                Some(limit) if wrap => {
                    let (mut start, mut used, mut active_in_line) = (0, 0.0, 0usize);
                    for (i, it) in items.iter().enumerate() {
                        if it.collapsed_strut.is_some() {
                            continue;
                        }
                        let w = it.outer_main(it.hypothetical());
                        let gap = if active_in_line > 0 { main_gap } else { 0.0 };
                        if active_in_line > 0 && used + gap + w > limit + EPS {
                            out.push((start, i));
                            (start, used, active_in_line) = (i, w, 1);
                        } else {
                            used += gap + w;
                            active_in_line += 1;
                        }
                    }
                    out.push((start, items.len()));
                }
                _ => out.push((0, items.len())),
            }
        }
        out
    };
    let compute_main_size = |items: &[Item<'a>], lines: &[(usize, usize)]| -> f32 {
        match main_definite {
            Some(v) => v,
            None => {
                let natural = lines
                    .iter()
                    .map(|&(s, e)| {
                        let active = items[s..e].iter().filter(|it| it.collapsed_strut.is_none()).count();
                        items[s..e].iter().map(|it| it.outer_main(it.hypothetical())).sum::<f32>()
                            + main_gap * active.saturating_sub(1) as f32
                    })
                    .fold(0.0, f32::max);
                clamp(natural, min_h, max_h)
            }
        }
    };
    let cross_definite = cross_basis;
    let single_definite = if wrap { None } else { cross_definite };
    let stretched_cross = |it: &Item, line_cross: f32| {
        let cs = &it.b.style.box_style;
        let (lo, hi) = if main_x {
            stretch_min_max(&cs.min_height, &cs.max_height, definite_h, it.m_cross, it.pb_cross, cs.box_sizing)
        } else {
            stretch_min_max(&cs.min_width, &cs.max_width, Some(content_w), it.m_cross, it.pb_cross, cs.box_sizing)
        };
        clamp(line_cross - it.m_cross - it.pb_cross, lo, hi).max(0.0) + it.pb_cross
    };
    let lay_items = |ctx: &mut Ctx, items: &mut [Item<'a>]| {
        for it in items.iter_mut() {
            if it.collapsed_strut.is_some() {
                it.frag = None;
                continue;
            }
            if main_x {
                let known = single_definite.filter(|_| it.stretches);
                let c = Constraint {
                    cb_width: content_w,
                    cb_height: definite_h,
                    width: WidthMode::Forced(it.target + it.pb_main),
                    forced_height: it.cross_stretch.or_else(|| known.map(|cross| stretched_cross(it, cross))),
                    independent: true,
                };
                it.frag = Some(layout_item(ctx, it, c, false));
            } else {
                let item_definite = main_definite.is_some()
                    || it.definite_basis
                    || (it.b.style.box_style.flex_grow > 0.0 && it.target > it.hypothetical() + EPS);
                let c = Constraint {
                    cb_width: content_w,
                    cb_height: main_definite,
                    width: it.width_mode,
                    forced_height: item_definite.then_some(it.target + it.pb_main),
                    independent: true,
                };
                let intrinsic = !item_definite && !it.b.style.box_style.flex_basis.is_auto();
                let mut f = layout_item(ctx, it, c, intrinsic);
                if !item_definite {
                    f.size.height = it.target + it.pb_main;
                }
                it.frag = Some(f);
            }
        }
    };
    if has_collapsed {
        let init_lines = collect_lines(&items);
        let init_main = compute_main_size(&items, &init_lines);
        for &(s, e) in &init_lines {
            resolve_flexible(&mut items[s..e], init_main, main_gap);
        }
        lay_items(ctx, &mut items);
        let mut init_cross: Vec<f32> = init_lines
            .iter()
            .map(|&(s, e)| measure_line_cross(&items[s..e], axes).cross)
            .collect();
        if !wrap && !init_cross.is_empty() {
            init_cross[0] = match cross_definite {
                Some(v) => v,
                None => clamp(init_cross[0], min_h, max_h),
            };
        } else if wrap && bs.align_content == AlignContent::Stretch && !init_cross.is_empty() {
            let total = init_cross.iter().sum::<f32>() + cross_gap * init_cross.len().saturating_sub(1) as f32;
            let cs = cross_definite.unwrap_or_else(|| clamp(total, min_h, max_h));
            let free = cs - total;
            if free > 0.0 {
                let add = free / init_cross.len() as f32;
                for c in &mut init_cross {
                    *c += add;
                }
            }
        }
        for (&(s, e), &lc) in init_lines.iter().zip(&init_cross) {
            for it in &mut items[s..e] {
                if it.b.style.inherited.visibility == Visibility::Collapse {
                    it.collapsed_strut = Some(lc);
                    it.frag = None;
                }
            }
        }
        if inner.abs.is_empty() && items.iter().all(|it| it.collapsed_strut.is_some()) {
            let max_strut = items.iter().filter_map(|it| it.collapsed_strut).fold(0.0f32, f32::max);
            let cross_size = cross_definite.unwrap_or_else(|| clamp(max_strut, min_h, max_h));
            inner.height = if main_x { cross_size } else { main_definite.unwrap_or_else(|| clamp(0.0, min_h, max_h)) };
            return inner;
        }
    }
    let lines = collect_lines(&items);
    let main_size = compute_main_size(&items, &lines);
    for &(s, e) in &lines {
        resolve_flexible(&mut items[s..e], main_size, main_gap);
    }
    lay_items(ctx, &mut items);

    // The cross size of each line, plus first/last baseline metrics per line.
    let mut line_cross: Vec<f32> = Vec::with_capacity(lines.len());
    let mut metrics = Vec::with_capacity(lines.len());
    for &(s, e) in &lines {
        let line = measure_line_cross(&items[s..e], axes);
        line_cross.push(line.cross);
        metrics.push(line);
    }
    let natural_cross_total = line_cross.iter().sum::<f32>() + cross_gap * lines.len().saturating_sub(1) as f32;
    let natural_main_extent = lines
        .iter()
        .map(|&(s, e)| {
            let active = items[s..e].iter().filter(|it| it.collapsed_strut.is_none()).count();
            items[s..e].iter().map(|it| it.outer_main(it.target)).sum::<f32>()
                + main_gap * active.saturating_sub(1) as f32
        })
        .fold(0.0, f32::max);
    if !wrap && !lines.is_empty() {
        line_cross[0] = match cross_definite {
            Some(v) => v,
            None => clamp(line_cross[0], min_h, max_h),
        };
    }
    let cross_total = line_cross.iter().sum::<f32>() + cross_gap * lines.len().saturating_sub(1) as f32;
    let cross_size = match cross_definite {
        Some(v) => v,
        None => clamp(cross_total, min_h, max_h),
    };

    let rev = axes.reverse;
    let wrap_rev = axes.wrap_reverse;
    let main_flip = axes.main_flip();
    let cross_flip = axes.cross_flip();

    // align-content: place the lines on the cross axis.
    let mut line_pos: Vec<f32> = Vec::with_capacity(lines.len());
    {
        let free = cross_size - cross_total;
        let ac = if wrap {
            flex_align_content_dist(bs, wrap_rev)
        } else {
            FlexDist {
                start: true, end: false, center: false, between: false, around: false,
                stretch: false, safe: false, safe_start_at_end: wrap_rev,
            }
        };
        if ac.stretch && free > 0.0 && !lines.is_empty() {
            let add = free / lines.len() as f32;
            for c in line_cross.iter_mut() {
                *c += add;
            }
        }
        let (first, between) = distribute_flex(if ac.stretch { free.min(0.0) } else { free }, lines.len(), ac);
        let mut y = first as f64;
        for (li, &c) in line_cross.iter().enumerate() {
            let pos = if ac.between && free > 0.0 && lines.len() > 1 && li + 1 == lines.len() {
                cross_size - c
            } else {
                y as f32
            };
            line_pos.push(pos);
            y += c as f64 + cross_gap as f64 + between as f64;
        }
    }

    let jc_dist = flex_justify_dist(bs, axes);
    for (li, &(s, e)) in lines.iter().enumerate() {
        // Stretch the items that did not know their cross size yet.
        if main_x {
            for it in items[s..e].iter_mut() {
                if !it.stretches {
                    continue;
                }
                let want = stretched_cross(it, line_cross[li]);
                let Some(f) = &mut it.frag else {
                    continue;
                };
                let size_diff = (want - f.size.height).abs() > EPS;
                if !size_diff && (f.definite_height || !height_sensitive(it.b)) {
                    continue;
                }
                if height_sensitive(it.b) {
                    let c = Constraint {
                        cb_width: content_w,
                        cb_height: definite_h,
                        width: WidthMode::Forced(it.target + it.pb_main),
                        forced_height: Some(want),
                        independent: true,
                    };
                    it.frag = Some(layout_item(ctx, it, c, false));
                } else {
                    f.size.height = want;
                    f.definite_height = true;
                    if it.b.style.box_style.is_scroll_container() {
                        f.first_baseline = f.first_baseline.map(|v| v.clamp(0.0, want));
                        f.last_baseline = f.last_baseline.map(|v| v.clamp(0.0, want));
                    }
                }
            }
        } else if wrap {
            for it in items[s..e].iter_mut() {
                if it.collapsed_strut.is_some() {
                    continue;
                }
                if !it.stretches {
                    // CSSWG #11784: in a multi-line column container, shrink-to-fit items
                    // re-fit into the final flex line cross size while keeping main size.
                    if it.b.style.box_style.width.is_auto() && line_cross[li] > content_w + EPS {
                        let c = Constraint {
                            cb_width: line_cross[li],
                            cb_height: main_definite,
                            width: WidthMode::FitContent,
                            forced_height: Some(it.target + it.pb_main),
                            independent: true,
                        };
                        it.frag = Some(layout_item(ctx, it, c, false));
                    }
                    continue;
                }
                let want = stretched_cross(it, line_cross[li]);
                if it.frag.as_ref().is_some_and(|f| (want - f.size.width).abs() > EPS) {
                    let item_definite = main_definite.is_some() || it.definite_basis;
                    let c = Constraint {
                        cb_width: content_w,
                        cb_height: main_definite,
                        width: WidthMode::Forced(want),
                        forced_height: item_definite.then_some(it.target + it.pb_main),
                        independent: true,
                    };
                    let intrinsic = !item_definite && !it.b.style.box_style.flex_basis.is_auto();
                    let mut f = layout_item(ctx, it, c, intrinsic);
                    if !item_definite {
                        f.size.height = it.target + it.pb_main;
                    }
                    it.frag = Some(f);
                }
            }
        }

        // Main axis: auto margins take the free space, else justify-content.
        let line = &mut items[s..e];
        let count = line.iter().filter(|it| it.collapsed_strut.is_none()).count();
        let used: f32 =
            line.iter().map(|it| it.outer_main(it.target)).sum::<f32>() + main_gap * count.saturating_sub(1) as f32;
        let free = main_size - used;
        let autos = line.iter().filter(|it| it.collapsed_strut.is_none()).map(|it| it.auto_margins(main_x)).filter(|a| a[0]).count()
            + line.iter().filter(|it| it.collapsed_strut.is_none()).map(|it| it.auto_margins(main_x)).filter(|a| a[1]).count();
        let per_auto = if autos > 0 && free > 0.0 { free as f64 / autos as f64 } else { 0.0 };
        let (first, between) = if autos > 0 { (0.0, 0.0) } else { distribute_flex(free, count, jc_dist) };
        let between_f64 = if autos == 0 && jc_dist.between && free > 0.0 && count > 1 {
            free as f64 / (count - 1) as f64
        } else {
            between as f64
        };
        let last_active = line.iter().rposition(|it| it.collapsed_strut.is_none());
        let mut pen = first as f64;
        for (idx, it) in line.iter_mut().enumerate() {
            if it.collapsed_strut.is_some() {
                continue;
            }
            // Positions are mirrored at the end, so a flipped axis swaps
            // each item's start and end margins here.
            let mut auto = it.auto_margins(main_x);
            let (mut m_start, mut m_end) =
                if main_x { (it.e.margin.left, it.e.margin.right) } else { (it.e.margin.top, it.e.margin.bottom) };
            let (mut c_start, mut c_end) =
                if main_x { (it.e.margin.top, it.e.margin.bottom) } else { (it.e.margin.left, it.e.margin.right) };
            if main_flip {
                auto.swap(0, 1);
                std::mem::swap(&mut m_start, &mut m_end);
            }
            if cross_flip {
                auto.swap(2, 3);
                std::mem::swap(&mut c_start, &mut c_end);
            }
            let m_start_f = m_start as f64 + if auto[0] { per_auto } else { 0.0 };
            let m_end_f = m_end as f64 + if auto[1] { per_auto } else { 0.0 };
            let snap_end = last_active == Some(idx)
                && free > 0.0
                && ((autos == 0 && jc_dist.between && count > 1) || (autos > 0 && !auto[1]));
            let main_pos = if snap_end {
                main_size - (it.target + it.pb_main + m_end)
            } else {
                (pen + m_start_f) as f32
            };
            it.main_pos = main_pos;
            pen += m_start_f + it.target as f64 + it.pb_main as f64 + m_end_f + main_gap as f64 + between_f64;

            // Cross axis: auto margins, else align-self (first & last baseline on main_x & column).
            let size = it.cross_size(main_x);
            let room = line_cross[li] - size - c_start - c_end;
            if !auto[2] && !auto[3] && matches!(it.self_align.kw, SelfKw::FirstBaseline | SelfKw::LastBaseline) {
                let f = it.frag.as_ref().expect("active flex item has been laid out");
                let (baseline, high) = item_cross_baseline(f, Some(it.b), it.vertical, axes, it.self_align.kw == SelfKw::FirstBaseline);
                let from_low = if high { line_cross[li] - metrics[li].high_descent } else { metrics[li].low_ascent } - baseline;
                it.cross_pos = line_pos[li] + if cross_flip { line_cross[li] - from_low - size } else { from_low };
            } else {
                let offset = if auto[2] || auto[3] {
                    match (auto[2], auto[3]) {
                        (true, true) => room.max(0.0) / 2.0,
                        (true, false) => room.max(0.0),
                        _ => 0.0,
                    }
                } else {
                    flex_item_cross_offset(it.self_align, room, axes, it.b.style.inherited.writing_space())
                };
                it.cross_pos = line_pos[li] + c_start + offset;
            }
        }
    }

    // Reversed/RTL axes mirror the positions, then everything becomes x and y.
    let mut baseline_meta: Vec<Option<(bool, f32, f32)>> = Vec::with_capacity(items.len());
    for it in items {
        let Some(mut f) = it.frag else {
            baseline_meta.push(None);
            continue;
        };
        let (main_len, cross_len) = if main_x { (f.size.width, f.size.height) } else { (f.size.height, f.size.width) };
        let main = if main_flip { main_size - it.main_pos - main_len } else { it.main_pos };
        let cross = if cross_flip { cross_size - it.cross_pos - cross_len } else { it.cross_pos };
        f.pos = axes.point(main, cross);
        let is_bl = main_x
            && matches!(it.self_align.kw, SelfKw::FirstBaseline | SelfKw::LastBaseline)
            && !it.e.auto[0]
            && !it.e.auto[2];
        baseline_meta.push(Some((is_bl, f.pos.y + item_baseline(&f, true), f.pos.y + item_baseline(&f, false))));
        inner.children.push(f);
    }
    if !lines.is_empty() && baseline_meta.len() == lines.last().map_or(0, |l| l.1) {
        let first_li = if cross_flip { lines.len() - 1 } else { 0 };
        let last_li = if cross_flip { 0 } else { lines.len() - 1 };
        let (fs, fe) = lines[first_li];
        let (ls, le) = lines[last_li];
        let first_bl = if rev {
            baseline_meta[fs..fe].iter().rev().flatten().find(|m| m.0).map(|m| m.1)
                .or_else(|| baseline_meta[fs..fe].iter().rev().flatten().next().map(|m| m.1))
        } else {
            baseline_meta[fs..fe].iter().flatten().find(|m| m.0).map(|m| m.1)
                .or_else(|| baseline_meta[fs..fe].iter().flatten().next().map(|m| m.1))
        };
        let last_bl = if rev {
            baseline_meta[ls..le].iter().flatten().find(|m| m.0).map(|m| m.2)
                .or_else(|| baseline_meta[ls..le].iter().flatten().next().map(|m| m.2))
        } else {
            baseline_meta[ls..le].iter().rev().flatten().find(|m| m.0).map(|m| m.2)
                .or_else(|| baseline_meta[ls..le].iter().rev().flatten().next().map(|m| m.2))
        };
        inner.first_baseline = first_bl;
        inner.last_baseline = last_bl;
    }
    inner.height = if main_x { cross_size } else { main_size };
    inner.content_min_height = if main_x { natural_cross_total } else { natural_main_extent };
    // Flexbox §4.1: static position of abspos children aligns them inside the
    // container's content box using justify-content and align-self.
    let (main_f, main_safe) = flex_abspos_main(jc_dist, axes);
    for a in &mut inner.abs {
        let (cross_f, cross_safe) = flex_abspos_cross(&a.b.style, &b.style, axes);
        let ((x, safe_x), (y, safe_y)) = if main_x {
            ((main_f, main_safe), (cross_f, cross_safe))
        } else {
            ((cross_f, cross_safe), (main_f, main_safe))
        };
        a.static_align = Some(StaticAlign {
            rect: Rect::new(0.0, 0.0, content_w, inner.height),
            x,
            y,
            align_in_cb: false,
            safe_x,
            safe_y,
        });
    }
    inner
}

/// Min-content and max-content widths of a flex container's content box.
pub(crate) fn intrinsic_flex(ctx: &mut Ctx, b: &BoxNode<'_>) -> (f32, f32) {
    if let Some(w) = crate::sizing::contained_width(b) { return (w, w); }
    if b.style.inherited.writing_mode().is_vertical() {
        let bs = &b.style.box_style;
        let pb = box_edges(&b.style, 0.0).pb_height();
        let (min, max) = min_max(&bs.min_height, &bs.max_height, None, pb, bs.box_sizing);
        let h = content_size(&bs.height, None, pb, bs.box_sizing).map(|h| clamp(h, min, max));
        crate::writing_flex_pos::intrinsic_widths(ctx, b, h)
    } else {
        crate::sizing::intrinsic_flex(ctx, b)
    }
}
