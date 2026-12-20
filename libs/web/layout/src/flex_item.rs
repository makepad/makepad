#![forbid(unsafe_code)]
//! Intrinsic measurement and flex item construction.

use crate::align_util::resolve_align_self;
use crate::bfc::{
    box_edges, clamp, content_size, intrinsic_content_widths, natural_ratio, natural_size,
    ratio_h, ratio_w, resolve_width_value, Constraint, Ctx, WidthMode,
};
use crate::box_tree::{BoxKind, BoxNode};
use crate::sizing::replaced_flex_main;
use makepad_web_css::PropId as P;
use crate::flex_align::FlexItem as Item;
use crate::sizing_l4::{stretch_min_max, stretch_size};
use crate::writing_flex_pos::{widths_with_height, VerticalItem};
use makepad_web_css::{AlignItems, BoxStyle, ContainerType, LengthOrAuto, Overflow, TableLayout};

/// The item's min-content and max-content widths, at a definite cross size when it has one.
fn content_widths(ctx: &mut Ctx, child: &BoxNode<'_>, cross: Option<f32>) -> (f32, f32) {
    let (min, max) = match cross {
        Some(cross) => widths_with_height(ctx, child, cross),
        None => intrinsic_content_widths(ctx, child),
    };
    (min, crate::table::bounded_content_width(max))
}

/// The border-box intrinsic height of `child` laid out with the given width
/// and main size treated as `auto`. Cached per set of constraints on the child
/// (see [`crate::measure_cache`]); the container skips placing its own items.
pub(crate) fn measure_height(
    ctx: &mut Ctx,
    child: &BoxNode<'_>,
    mode: WidthMode,
    cb_w: f32,
    cb_h: Option<f32>,
    ignore_ratio: bool,
) -> f32 {
    let c = Constraint { cb_width: cb_w, cb_height: cb_h, width: mode, forced_height: None, independent: true };
    crate::bfc::measure_intrinsic_height(ctx, child, &c, ignore_ratio)
}

pub(super) fn make_item<'a>(
    ctx: &mut Ctx,
    child: &'a BoxNode<'a>,
    axes: crate::writing_flex_pos::FlexAxes,
    container_bs: &BoxStyle,
    space: crate::flex::FlexSpace,
    wrap: bool,
    measure_cross: Option<f32>,
) -> Item<'a> {
    let (content_w, definite_h) = (space.used_width, space.percent_height);
    let cs = &child.style.box_style;
    let main_x = axes.main_x;
    let inline_basis = if axes.ws.inline_is_y() { definite_h.unwrap_or(0.0) } else { content_w };
    let e = box_edges(&child.style, inline_basis);
    let (pb_main, pb_cross) = if main_x { (e.pb_width(), e.pb_height()) } else { (e.pb_height(), e.pb_width()) };
    let (m_main, m_cross) =
        if main_x { (e.margin.horizontal(), e.margin.vertical()) } else { (e.margin.vertical(), e.margin.horizontal()) };
    let (size, min_prop, max_prop) = if main_x {
        (&cs.width, &cs.limits.min_width, &cs.limits.max_width)
    } else {
        (&cs.height, &cs.limits.min_height, &cs.limits.max_height)
    };
    // Percentages on the main axis resolve against the container's definite main size only
    // (Flexbox §9.2 step 3); an unresolved percentage basis falls back to content.
    let main_base = space.percent_bases(main_x).0;
    // Legacy `-webkit-box` ignores CSS Align `align-self` and overflow keywords (safe/unsafe).
    let (align, self_align) = if container_bs.misc.legacy_box {
        let mut a = crate::align_util::align_items(container_bs);
        a.safe = false;
        (container_bs.align_items, a)
    } else {
        (cs.align_self.resolve(container_bs.align_items), resolve_align_self(cs, container_bs))
    };

    // A cross percentage resolves only against a definite cross size (Flexbox §9.8).
    let cross_base = space.percent_bases(main_x).1;
    let (cross, min_cross, max_cross) = if main_x {
        (&cs.height, &cs.limits.min_height, &cs.limits.max_height)
    } else {
        (&cs.width, &cs.limits.min_width, &cs.limits.max_width)
    };
    let natural = match &child.kind {
        BoxKind::Replaced(r) => Some(natural_size(ctx, child, r)),
        _ => None,
    };
    let natural_ratio = match &child.kind {
        BoxKind::Replaced(r) => natural.and_then(|s| natural_ratio(r, s)),
        _ => None,
    };
    let ratio = crate::sizing::effective_ratio(&cs.limits.aspect_ratio, natural_ratio);
    let calculated = crate::sizing_l4::definite_calc_sizes(cs, [space.percent_width, definite_h],
        [e.pb_width(), e.pb_height()], [None; 2], ratio);
    let cross_stretch = calculated[usize::from(main_x)].or_else(|| stretch_size(cross, cross_base, m_cross, pb_cross));
    let stretches = cross_stretch.is_none() && matches!(align, AlignItems::Normal | AlignItems::Stretch) && if main_x {
        cross.is_auto() && !e.auto[0] && !e.auto[2]
    } else {
        cross.is_auto() && !e.auto[1] && !e.auto[3]
    };
    // A single definite line supplies a stretched content size before flexing (§9.8).
    let stretch_cross = cross_base.filter(|_| !wrap && stretches)
        .map(|line| (line - m_cross - pb_cross).max(0.0));
    let vertical = VerticalItem::measure(ctx, child, &e, definite_h, measure_cross.filter(|_| main_x).or(definite_h).unwrap_or(ctx.viewport.height), stretch_cross.filter(|_| main_x));
    let clamp_cross = |ctx: &mut Ctx, v: f32| {
        let (lo, hi) = if main_x {
            stretch_min_max(min_cross, max_cross, cross_base, m_cross, pb_cross, cs.limits.box_sizing)
        } else {
            let mut intr = || intrinsic_content_widths(ctx, child);
            let avail_c = (content_w - m_cross - pb_cross).max(0.0);
            (
                resolve_width_value(min_cross, cross_base, avail_c, pb_cross, m_cross, cs.limits.box_sizing, &mut intr).unwrap_or(0.0),
                resolve_width_value(max_cross, cross_base, avail_c, pb_cross, m_cross, cs.limits.box_sizing, &mut intr).unwrap_or(f32::INFINITY),
            )
        };
        clamp(v, lo, hi)
    };
    let width_mode = match cross_stretch.or(stretch_cross) {
        Some(w) if !main_x => WidthMode::Forced(clamp_cross(ctx, w) + pb_cross),
        _ if !main_x && cross.is_auto() && measure_cross.is_some() => {
            let (lo, hi) = intrinsic_content_widths(ctx, child);
            let available = (measure_cross.unwrap() - m_cross - pb_cross).max(0.0);
            WidthMode::Forced(clamp_cross(ctx, hi.min(available.max(lo))) + pb_cross)
        }
        _ => WidthMode::FitContent,
    };

    // A ratio turns a definite cross size into the main size (CSS Sizing 4 §5.1).
    let cross_value = cross_stretch.or_else(|| content_size(cross, cross_base, pb_cross, cs.limits.box_sizing));
    let definite_cross = cross_value.or(stretch_cross);
    let clamped_definite_cross = definite_cross.map(|c| clamp_cross(ctx, c));
    // Intrinsic keywords resolve along the item's inline axis. Vertical text
    // also supplies the physical width of its laid-out lines on the block axis.
    let avail_base = if main_x { content_w } else { main_base.unwrap_or(ctx.viewport.height) };
    let avail = (avail_base - m_main - pb_main).max(0.0);
    let main_value = |ctx: &mut Ctx, prop: &LengthOrAuto| {
        if let Some(v) = stretch_size(prop, main_base, m_main, pb_main) { return Some(v); }
        if let Some(v) = vertical {
            let metrics = if main_x { (v.block, v.block) } else { (v.min_inline, v.max_inline) };
            resolve_width_value(prop, main_base, avail, pb_main, m_main, cs.limits.box_sizing, &mut || metrics)
        } else if main_x {
            let mut intrinsic = || content_widths(ctx, child, clamped_definite_cross);
            resolve_width_value(prop, main_base, avail, pb_main, m_main, cs.limits.box_sizing, &mut intrinsic)
        } else {
            content_size(prop, main_base, pb_main, cs.limits.box_sizing)
        }
    };
    // `flex-basis: content` (and `auto` over an auto size) takes the content size.
    let basis = if matches!(cs.limits.flex_basis, LengthOrAuto::Auto) { size } else { &cs.limits.flex_basis };
    // CSS Tables 3 §3.1: for a column-axis table flex item, `height`/`flex-basis`
    // sizes the table grid box, so the flex item (wrapper box) adds captions.
    let table_cap_h = if !main_x && matches!(child.kind, BoxKind::Table) {
        let cap_w = match width_mode {
            WidthMode::Forced(w) => (w - pb_cross).max(0.0),
            _ => clamped_definite_cross.unwrap_or(content_w),
        };
        crate::table::captions_height(ctx, child, cap_w)
    } else {
        0.0
    };
    let specified = main_value(ctx, basis).map(|v| v + table_cap_h);
    let from_ratio = ratio.zip(clamped_definite_cross).map(|(ratio, cross)| {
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
            replaced_flex_main(ctx, child, r, main_x, pb_main, pb_cross, m_cross, cross_base, definite_cross, content_w)
        } else if let Some(v) = vertical {
            if main_x { v.block } else { v.max_inline }
        } else if main_x {
            content_widths(ctx, child, clamped_definite_cross).1
        } else {
            (measure_height(ctx, child, width_mode, content_w, definite_h, ignore_ratio) - pb_main).max(0.0)
        }
    };
    let mut base = match specified.or(from_ratio) {
        Some(v) => v,
        // A content flex basis is measured under the container's intrinsic
        // main-size constraint (Flexbox §9.2, step 3C).
        None if main_x && matches!(container_bs.width, LengthOrAuto::MinContent)
            && !matches!(child.kind, BoxKind::Replaced(_)) => {
            if let Some(v) = vertical { v.block }
            else if let Some(h) = clamped_definite_cross { widths_with_height(ctx, child, h).0 }
            else { intrinsic_content_widths(ctx, child).0 }
        }
        None => content_main(ctx, false),
    };
    let (main_id, min_id, max_id) = if main_x { (P::Width, P::MinWidth, P::MaxWidth) }
        else { (P::Height, P::MinHeight, P::MaxHeight) };
    let calc = |ctx: &mut Ctx, id, auto| crate::sizing_l4::calc_with_intrinsics(
        cs, id, main_base, pb_main, avail, auto, || {
            if let Some(v) = vertical {
                if main_x { (v.block, v.block) } else { (v.min_inline, v.max_inline) }
            } else if main_x {
                match clamped_definite_cross {
                    Some(h) => widths_with_height(ctx, child, h),
                    None => intrinsic_content_widths(ctx, child),
                }
            } else {
                let h = content_main(ctx, false);
                (h, h)
            }
        });
    let main_calc = calculated[usize::from(!main_x)].or_else(|| {
        cs.ext.as_ref()?.extra(main_id)?;
        let own_basis = main_value(ctx, size).or(from_ratio).unwrap_or_else(|| content_main(ctx, false));
        calc(ctx, main_id, own_basis)
    });
    if matches!(cs.limits.flex_basis, LengthOrAuto::Auto) {
        base = main_calc.unwrap_or(base);
    }
    base = calc(ctx, P::FlexBasis, base).unwrap_or(base);
    let mut transferred_min = 0.0f32;
    let mut transferred_max = f32::INFINITY;
    if let Some(r) = ratio {
        let (min_c, max_c) = if main_x {
            stretch_min_max(min_cross, max_cross, cross_base, m_cross, pb_cross, cs.limits.box_sizing)
        } else {
            let mut intr = || intrinsic_content_widths(ctx, child);
            let avail_c = (content_w - m_cross - pb_cross).max(0.0);
            (
                resolve_width_value(min_cross, cross_base, avail_c, pb_cross, m_cross, cs.limits.box_sizing, &mut intr).unwrap_or(0.0),
                resolve_width_value(max_cross, cross_base, avail_c, pb_cross, m_cross, cs.limits.box_sizing, &mut intr).unwrap_or(f32::INFINITY),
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
    let max = calc(ctx, max_id, max).unwrap_or(max);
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
            let compressible_pct = (main_x != child.style.inherited.writing_mode().is_vertical())
                && size.has_percent()
                && crate::sizing::compressible_control(r);
            if compressible_pct {
                let zero_pct = content_size(size, Some(0.0), pb_main, cs.limits.box_sizing).unwrap_or(0.0);
                min = zero_pct.min(max).min(transferred_max);
            } else {
                let content_min = replaced_flex_main(ctx, child, r, main_x, pb_main, pb_cross, m_cross, cross_base, definite_cross, content_w);
                min = content_min
                    .min(main_calc.or_else(|| main_value(ctx, size)).map(|v| v + table_cap_h).unwrap_or(f32::INFINITY))
                    .min(from_ratio.unwrap_or(f32::INFINITY))
                    .min(max)
                    .min(transferred_max);
            }
        } else {
            // CSSWG #6794: for a non-replaced flex item with a preferred aspect-ratio and
            // definite cross size, the content size suggestion is max(transferred, intrinsic).
            let contained = crate::sizing::contained_size_with_ratio(child, [Some(content_w), definite_h], [e.pb_width(), e.pb_height()], false);
            let intr_min = if let Some(size) = contained[usize::from(!main_x)] {
                size
            } else if let Some(v) = vertical {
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
                .min(main_calc.or_else(|| main_value(ctx, size)).map(|v| v + table_cap_h).unwrap_or(f32::INFINITY))
                .min(max)
                .min(transferred_max);
        }
    }
    if matches!(child.kind, BoxKind::Table) && cs.fx.container_type == ContainerType::Normal {
        if main_x {
            if !(cs.misc.table_layout == TableLayout::Fixed && main_value(ctx, size).is_some()) {
                min = min.max(intrinsic_content_widths(ctx, child).0);
            }
        } else {
            min = min.max((measure_height(ctx, child, width_mode, content_w, definite_h, true) - pb_main).max(0.0));
        }
    }
    let min = calc(ctx, min_id, min).unwrap_or(min);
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
        definite_basis: specified.is_some() || main_calc.is_some() && matches!(cs.limits.flex_basis, LengthOrAuto::Auto),
        target: 0.0,
        growing_line: false,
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
