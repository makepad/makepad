//! Flexbox layout (CSS Flexible Box Layout section 9): ordering, flex base
//! sizes, line collection, resolving flexible lengths, cross sizing and
//! alignment on both axes.

use crate::bfc::{
    box_edges, clamp, content_size, height_sensitive, intrinsic_content_widths, layout_box, min_max,
    outer_intrinsic_widths, ratio_h, ratio_w, replaced_used_size, resolve_width_value, BoxEdges, Constraint, Ctx,
    Inner, WidthMode, EPS,
};
use crate::box_tree::{BoxKind, BoxNode};
use crate::paintable::{AbsPending, Frag};
use makepad_web_css::{AlignContent, AlignItems, FlexWrap, JustifyContent, LengthOrAuto};
use makepad_web_types::Point;

struct Item<'a> {
    b: &'a BoxNode<'a>,
    e: BoxEdges,
    /// Padding plus border on each axis.
    pb_main: f32,
    pb_cross: f32,
    /// Margins on each axis; auto margins count as zero.
    m_main: f32,
    m_cross: f32,
    /// Content-box flex base size and main-size limits.
    base: f32,
    min: f32,
    max: f32,
    /// The content-box main size after flexing.
    target: f32,
    frozen: bool,
    violation: f32,
    align: AlignItems,
    stretches: bool,
    /// A column item's width.
    width_mode: WidthMode,
    frag: Option<Frag<'a>>,
    /// Border-box positions along each axis, before any reversal.
    main_pos: f32,
    cross_pos: f32,
}

impl<'a> Item<'a> {
    fn hypothetical(&self) -> f32 {
        clamp(self.base, self.min, self.max)
    }

    fn outer_main(&self, content: f32) -> f32 {
        content + self.pb_main + self.m_main
    }

    /// Auto margins at the main start, main end, cross start and cross end.
    fn auto_margins(&self, row: bool) -> [bool; 4] {
        let a = self.e.auto;
        if row {
            [a[3], a[1], a[0], a[2]]
        } else {
            [a[0], a[2], a[3], a[1]]
        }
    }

    fn cross_size(&self, row: bool) -> f32 {
        self.frag.as_ref().map_or(0.0, |f| if row { f.size.height } else { f.size.width })
    }
}

/// The border-box height of `child` laid out with the given width and an
/// automatic height. Cached for one set of constraints.
fn measure_height(ctx: &mut Ctx, child: &BoxNode<'_>, mode: WidthMode, cb_w: f32, cb_h: Option<f32>, intrinsic: bool) -> f32 {
    let key = [
        match mode {
            WidthMode::Forced(w) => w,
            WidthMode::FitContent => -1.0,
            WidthMode::Stretch => -2.0,
        },
        cb_w,
        cb_h.unwrap_or(-1.0),
    ];
    if let Some((k, h)) = child.measured.get() {
        if k == key {
            return h;
        }
    }
    let c = Constraint { cb_width: cb_w, cb_height: cb_h, width: mode, forced_height: None, independent: true };
    let h = if intrinsic {
        crate::bfc::measure_intrinsic_height(ctx, child, &c)
    } else {
        layout_box(ctx, child, &c).size.height
    };
    child.measured.set(Some((key, h)));
    h
}

fn make_item<'a>(
    ctx: &mut Ctx,
    child: &'a BoxNode<'a>,
    row: bool,
    align_items: AlignItems,
    content_w: f32,
    definite_h: Option<f32>,
    wrap: bool,
) -> Item<'a> {
    let cs = &child.style.box_style;
    let e = box_edges(&child.style, content_w);
    let (pb_main, pb_cross) = if row { (e.pb_width(), e.pb_height()) } else { (e.pb_height(), e.pb_width()) };
    let (m_main, m_cross) =
        if row { (e.margin.horizontal(), e.margin.vertical()) } else { (e.margin.vertical(), e.margin.horizontal()) };
    let (size, min_prop, max_prop) = if row {
        (&cs.width, &cs.min_width, &cs.max_width)
    } else {
        (&cs.height, &cs.min_height, &cs.max_height)
    };
    let main_base = if row { Some(content_w) } else { definite_h };
    let replaced = matches!(child.kind, BoxKind::Replaced(_));
    let align = cs.align_self.resolve(align_items);

    let (cross, min_cross, max_cross, cross_base) = if row {
        (&cs.height, &cs.min_height, &cs.max_height, definite_h)
    } else {
        (&cs.width, &cs.min_width, &cs.max_width, Some(content_w))
    };
    // Block-axis sizing keywords act as auto during stretch.
    let stretches = matches!(align, AlignItems::Normal | AlignItems::Stretch) && if row {
        !matches!(cross, LengthOrAuto::Length(_)) && !e.auto[0] && !e.auto[2]
    } else {
        cross.is_auto() && !e.auto[1] && !e.auto[3]
    };
    // A single definite line supplies a stretched content size before flexing (§9.8).
    let stretch_cross = cross_base.filter(|_| !wrap && stretches)
        .map(|line| (line - m_cross - pb_cross).max(0.0));
    let clamp_cross = |v| {
        let (lo, hi) = min_max(min_cross, max_cross, cross_base, pb_cross, cs.box_sizing);
        clamp(v, lo, hi)
    };
    let width_mode = match stretch_cross {
        Some(w) if !row => WidthMode::Forced(clamp_cross(w) + pb_cross),
        _ => WidthMode::FitContent,
    };

    // A main-size value in the content box; on a row the intrinsic keywords
    // resolve against the content, on a column they act as `auto`.
    let avail = (content_w - m_main - pb_main).max(0.0);
    let main_value = |ctx: &mut Ctx, v: &LengthOrAuto| {
        if row {
            let mut intrinsic = || intrinsic_content_widths(ctx, child);
            resolve_width_value(v, main_base, avail, pb_main, cs.box_sizing, &mut intrinsic)
        } else {
            content_size(v, main_base, pb_main, cs.box_sizing)
        }
    };
    // `flex-basis: content` (and `auto` over an auto size) takes the content size.
    let basis = if cs.flex_basis.is_auto() { size } else { &cs.flex_basis };
    let specified = if replaced && cs.flex_basis.is_auto() { None } else { main_value(ctx, basis) };
    // A ratio turns a definite cross size into the main size (CSS Sizing 4 §5.1).
    let cross_value = content_size(cross, cross_base, pb_cross, cs.box_sizing);
    let definite_cross = cross_value.or(stretch_cross);
    let natural = match &child.kind {
        BoxKind::Replaced(r) if definite_cross.is_some() && min_prop.is_auto() && !cs.is_scroll_container() => {
            Some(crate::bfc::natural_size(ctx, child, r))
        }
        _ => None,
    };
    let natural_ratio = match &child.kind {
        BoxKind::Replaced(r) => natural.and_then(|s| crate::bfc::natural_ratio(r, s)),
        _ => None,
    };
    let from_ratio = cs.aspect_ratio.effective(natural_ratio).zip(definite_cross).map(|(ratio, cross)| {
        let cross = clamp_cross(cross);
        let ratio_box = if cs.aspect_ratio.auto && natural_ratio.is_some() {
            makepad_web_css::BoxSizing::ContentBox
        } else { cs.box_sizing };
        if row { ratio_w(cross, ratio, pb_main, pb_cross, ratio_box) }
        else { ratio_h(cross, ratio, pb_cross, pb_main, ratio_box) }
    });
    // The main size the content asks for, in the content box.
    let content_main = |ctx: &mut Ctx| {
        if replaced {
            let s = replaced_used_size(ctx, child, Some(content_w), definite_h);
            if row {
                s.width
            } else {
                s.height
            }
        } else if row {
            intrinsic_content_widths(ctx, child).1
        } else {
            (measure_height(ctx, child, width_mode, content_w, definite_h, from_ratio.is_some()) - pb_main).max(0.0)
        }
    };
    // A replaced box transfers its own `width` or `height` through the ratio when
    // it sizes itself; only a stretched cross size is transferred here.
    let base = match specified.or(from_ratio.filter(|_| !replaced || cross_value.is_none())) {
        Some(v) => v,
        None => content_main(ctx),
    };
    let mut min = main_value(ctx, min_prop).unwrap_or(0.0);
    let max = main_value(ctx, max_prop).unwrap_or(f32::INFINITY);
    // Only a scroll container loses the automatic minimum; `clip` keeps it.
    if min_prop.is_auto() && !cs.is_scroll_container() {
        let content_min = if let (Some(s), Some(_)) = (natural, from_ratio) {
            if row { s.width } else { s.height }
        } else if replaced || !row {
            content_main(ctx)
        } else {
            // A definite block size gives a ratio box its min-content inline size.
            from_ratio.unwrap_or_else(|| intrinsic_content_widths(ctx, child).0)
        };
        min = content_min.min(main_value(ctx, size).unwrap_or(f32::INFINITY))
            .min(from_ratio.unwrap_or(f32::INFINITY)).min(max);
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
        target: 0.0,
        frozen: false,
        violation: 0.0,
        align,
        stretches,
        width_mode,
        frag: None,
        main_pos: 0.0,
        cross_pos: 0.0,
    }
}

/// Resolves the flexible lengths of one line (section 9.7).
fn resolve_flexible(items: &mut [Item], main_size: f32, gap: f32) {
    let gaps = gap * items.len().saturating_sub(1) as f32;
    let hypothetical: f32 = items.iter().map(|it| it.outer_main(it.hypothetical())).sum::<f32>() + gaps;
    let grow = hypothetical < main_size;
    let factor = |it: &Item| {
        let bs = &it.b.style.box_style;
        if grow {
            bs.flex_grow
        } else {
            bs.flex_shrink
        }
    };
    for it in items.iter_mut() {
        let h = it.hypothetical();
        it.frozen = factor(it) == 0.0 || (grow && it.base > h) || (!grow && it.base < h);
        it.target = h;
    }
    let free = |items: &[Item]| {
        main_size
            - gaps
            - items.iter().map(|it| it.outer_main(if it.frozen { it.target } else { it.base })).sum::<f32>()
    };
    let initial_free = free(items);
    while items.iter().any(|it| !it.frozen) {
        let mut remaining = free(items);
        let factors: f32 = items.iter().filter(|it| !it.frozen).map(factor).sum();
        if factors < 1.0 {
            let scaled = initial_free * factors;
            if scaled.abs() < remaining.abs() {
                remaining = scaled;
            }
        }
        let scaled_shrink: f32 =
            items.iter().filter(|it| !it.frozen).map(|it| it.b.style.box_style.flex_shrink * it.base).sum();
        let mut total = 0.0;
        for it in items.iter_mut().filter(|it| !it.frozen) {
            let bs = &it.b.style.box_style;
            let mut size = it.base;
            if grow {
                if remaining > 0.0 && factors > 0.0 {
                    size += remaining * bs.flex_grow / factors;
                }
            } else if remaining < 0.0 && scaled_shrink > 0.0 {
                size += remaining * (bs.flex_shrink * it.base) / scaled_shrink;
            }
            let clamped = clamp(size, it.min, it.max).max(0.0);
            it.violation = clamped - size;
            it.target = clamped;
            total += it.violation;
        }
        let mut progressed = false;
        for it in items.iter_mut().filter(|it| !it.frozen) {
            it.frozen = total.abs() < 1e-3 || (total > 0.0 && it.violation > 0.0) || (total < 0.0 && it.violation < 0.0);
            progressed |= it.frozen;
        }
        if !progressed {
            // Sizes that are not numbers freeze nothing: keep what there is.
            break;
        }
    }
}

/// The offset of the first item and the space between two items for a
/// distribution of `free` space over `count` items.
fn distribute(free: f32, count: usize, start: bool, end: bool, center: bool, between: bool, around: bool) -> (f32, f32) {
    let n = count as f32;
    // `space-around` and `space-evenly` center what overflows.
    let center = center || (free < 0.0 && !start && !end && !between);
    if end {
        (free, 0.0)
    } else if center {
        (free / 2.0, 0.0)
    } else if free <= 0.0 || start || count == 0 {
        (0.0, 0.0)
    } else if between {
        if count > 1 {
            (0.0, free / (n - 1.0))
        } else {
            (0.0, 0.0)
        }
    } else if around {
        (free / n / 2.0, free / n)
    } else {
        // space-evenly
        (free / (n + 1.0), free / (n + 1.0))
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
    let row = bs.flex_direction.is_row();
    let wrap = bs.flex_wrap != FlexWrap::NoWrap;
    let column_gap = bs.column_gap.resolve(content_w).max(0.0);
    let row_gap = bs.row_gap.resolve(definite_h.unwrap_or(0.0)).max(0.0);
    let (main_gap, cross_gap) = if row { (column_gap, row_gap) } else { (row_gap, column_gap) };

    let mut inner = Inner::empty();
    inner.collapse_through = false;
    let mut order: Vec<&'a BoxNode<'a>> = Vec::new();
    for child in &b.children {
        if child.is_out_of_flow() {
            inner.abs.push(AbsPending { b: child, static_pos: Point::ZERO, stacking_parent_order: None });
        } else {
            order.push(child);
        }
    }
    order.sort_by_key(|c| c.style.box_style.order);
    let mut items: Vec<Item<'a>> = order
        .into_iter()
        .map(|child| make_item(ctx, child, row, bs.align_items, content_w, definite_h, wrap))
        .collect();

    // Collect the items into lines; a column wraps at its definite height
    // or else at a finite `max-height`.
    let main_definite = if row { Some(content_w) } else { definite_h };
    let wrap_limit = main_definite.or(Some(max_h).filter(|v| v.is_finite()));
    let mut lines: Vec<(usize, usize)> = Vec::new();
    match wrap_limit {
        Some(limit) if wrap => {
            let (mut start, mut used) = (0, 0.0);
            for (i, it) in items.iter().enumerate() {
                let w = it.outer_main(it.hypothetical());
                let gap = if i > start { main_gap } else { 0.0 };
                if i > start && used + gap + w > limit + EPS {
                    lines.push((start, i));
                    (start, used) = (i, w);
                } else {
                    used += gap + w;
                }
            }
            lines.push((start, items.len()));
        }
        _ => lines.push((0, items.len())),
    }

    // The main size, and each item's share of it.
    let main_size = match main_definite {
        Some(v) => v,
        None => {
            let natural = lines
                .iter()
                .map(|&(s, e)| {
                    items[s..e].iter().map(|it| it.outer_main(it.hypothetical())).sum::<f32>()
                        + main_gap * (e - s).saturating_sub(1) as f32
                })
                .fold(0.0, f32::max);
            clamp(natural, min_h, max_h)
        }
    };
    for &(s, e) in &lines {
        resolve_flexible(&mut items[s..e], main_size, main_gap);
    }

    // Lay each item out at its main size to find its cross size.
    let cross_definite = if row { definite_h } else { Some(content_w) };
    let single_definite = if wrap { None } else { cross_definite };
    let stretched_cross = |it: &Item, line_cross: f32| {
        let cs = &it.b.style.box_style;
        let (lo, hi) = if row {
            min_max(&cs.min_height, &cs.max_height, definite_h, it.pb_cross, cs.box_sizing)
        } else {
            min_max(&cs.min_width, &cs.max_width, Some(content_w), it.pb_cross, cs.box_sizing)
        };
        clamp(line_cross - it.m_cross - it.pb_cross, lo, hi).max(0.0) + it.pb_cross
    };
    for it in items.iter_mut() {
        let c = if row {
            let known = single_definite.filter(|_| it.stretches);
            Constraint {
                cb_width: content_w,
                cb_height: definite_h,
                width: WidthMode::Forced(it.target + it.pb_main),
                forced_height: known.map(|cross| stretched_cross(it, cross)),
                independent: true,
            }
        } else {
            Constraint {
                cb_width: content_w,
                cb_height: main_definite,
                width: it.width_mode,
                forced_height: Some(it.target + it.pb_main),
                independent: true,
            }
        };
        it.frag = Some(layout_box(ctx, it.b, &c));
    }

    // The cross size of each line.
    let mut line_cross: Vec<f32> = Vec::with_capacity(lines.len());
    // The largest distance from a baseline-aligned item's cross start to
    // its baseline, per line.
    let mut line_baseline: Vec<f32> = Vec::with_capacity(lines.len());
    for &(s, e) in &lines {
        let (mut cross, mut above, mut below) = (0.0f32, 0.0f32, 0.0f32);
        for it in &items[s..e] {
            let outer = it.cross_size(row) + it.m_cross;
            cross = cross.max(outer);
            if row && it.align == AlignItems::Baseline {
                if let Some(f) = &it.frag {
                    let asc = it.e.margin.top + f.first_baseline.unwrap_or(f.size.height);
                    above = above.max(asc);
                    below = below.max(outer - asc);
                }
            }
        }
        line_cross.push(cross.max(above + below));
        line_baseline.push(above);
    }
    if !wrap {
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

    // align-content: place the lines on the cross axis.
    let mut line_pos: Vec<f32> = Vec::with_capacity(lines.len());
    {
        let free = cross_size - cross_total;
        let ac = if wrap { bs.align_content } else { AlignContent::FlexStart };
        if ac == AlignContent::Stretch && free > 0.0 {
            let add = free / lines.len() as f32;
            for c in line_cross.iter_mut() {
                *c += add;
            }
        }
        let (first, between) = distribute(
            if ac == AlignContent::Stretch { 0.0 } else { free },
            lines.len(),
            matches!(ac, AlignContent::FlexStart | AlignContent::Stretch),
            ac == AlignContent::FlexEnd,
            ac == AlignContent::Center,
            ac == AlignContent::SpaceBetween,
            ac == AlignContent::SpaceAround,
        );
        let mut y = first;
        for c in &line_cross {
            line_pos.push(y);
            y += c + cross_gap + between;
        }
    }

    let main_reverse = bs.flex_direction.is_reverse();
    let cross_reverse = bs.flex_wrap == FlexWrap::WrapReverse;
    for (li, &(s, e)) in lines.iter().enumerate() {
        // Stretch the items that did not know their cross size yet.
        if row {
            for it in items[s..e].iter_mut() {
                if !it.stretches {
                    continue;
                }
                let want = stretched_cross(it, line_cross[li]);
                let Some(f) = &mut it.frag else {
                    continue;
                };
                if (want - f.size.height).abs() <= EPS {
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
                    it.frag = Some(layout_box(ctx, it.b, &c));
                } else {
                    f.size.height = want;
                }
            }
        } else if wrap {
            for it in items[s..e].iter_mut() {
                if !it.stretches {
                    continue;
                }
                let want = stretched_cross(it, line_cross[li]);
                if it.frag.as_ref().is_some_and(|f| (want - f.size.width).abs() > EPS) {
                    let c = Constraint {
                        cb_width: content_w,
                        cb_height: main_definite,
                        width: WidthMode::Forced(want),
                        forced_height: Some(it.target + it.pb_main),
                        independent: true,
                    };
                    it.frag = Some(layout_box(ctx, it.b, &c));
                }
            }
        }

        // Main axis: auto margins take the free space, else justify-content.
        let line = &mut items[s..e];
        let count = line.len();
        let used: f32 =
            line.iter().map(|it| it.outer_main(it.target)).sum::<f32>() + main_gap * count.saturating_sub(1) as f32;
        let free = main_size - used;
        let autos = line.iter().map(|it| it.auto_margins(row)).filter(|a| a[0]).count()
            + line.iter().map(|it| it.auto_margins(row)).filter(|a| a[1]).count();
        let per_auto = if autos > 0 && free > 0.0 { free / autos as f32 } else { 0.0 };
        let jc = bs.justify_content;
        let (first, between) = if autos > 0 {
            (0.0, 0.0)
        } else {
            distribute(
                free,
                count,
                jc == JustifyContent::FlexStart,
                jc == JustifyContent::FlexEnd,
                jc == JustifyContent::Center,
                jc == JustifyContent::SpaceBetween,
                jc == JustifyContent::SpaceAround,
            )
        };
        let mut pen = first;
        for it in line.iter_mut() {
            // Positions are mirrored at the end, so a reversed axis swaps
            // each item's start and end margins here.
            let mut auto = it.auto_margins(row);
            let (mut m_start, mut m_end) =
                if row { (it.e.margin.left, it.e.margin.right) } else { (it.e.margin.top, it.e.margin.bottom) };
            let (mut c_start, mut c_end) =
                if row { (it.e.margin.top, it.e.margin.bottom) } else { (it.e.margin.left, it.e.margin.right) };
            if main_reverse {
                auto.swap(0, 1);
                std::mem::swap(&mut m_start, &mut m_end);
            }
            if cross_reverse {
                auto.swap(2, 3);
                std::mem::swap(&mut c_start, &mut c_end);
            }
            let m_start = m_start + if auto[0] { per_auto } else { 0.0 };
            let m_end = m_end + if auto[1] { per_auto } else { 0.0 };
            it.main_pos = pen + m_start;
            pen = it.main_pos + it.target + it.pb_main + m_end + main_gap + between;

            // Cross axis: auto margins, else align-self.
            let size = it.cross_size(row);
            let room = line_cross[li] - size - c_start - c_end;
            let offset = if auto[2] || auto[3] {
                match (auto[2], auto[3]) {
                    (true, true) => room.max(0.0) / 2.0,
                    (true, false) => room.max(0.0),
                    _ => 0.0,
                }
            } else {
                match it.align {
                    AlignItems::FlexEnd => room,
                    AlignItems::Center => room / 2.0,
                    AlignItems::Baseline if row => {
                        let asc = it.frag.as_ref().map_or(0.0, |f| f.first_baseline.unwrap_or(f.size.height));
                        line_baseline[li] - c_start - asc
                    }
                    _ => 0.0,
                }
            };
            it.cross_pos = line_pos[li] + c_start + offset;
        }
    }

    // Reversed axes mirror the positions, then everything becomes x and y.
    for (index, it) in items.into_iter().enumerate() {
        let Some(mut f) = it.frag else {
            continue;
        };
        let (main_len, cross_len) = if row { (f.size.width, f.size.height) } else { (f.size.height, f.size.width) };
        let main = if main_reverse { main_size - it.main_pos - main_len } else { it.main_pos };
        let cross = if cross_reverse { cross_size - it.cross_pos - cross_len } else { it.cross_pos };
        f.pos = if row { Point::new(main, cross) } else { Point::new(cross, main) };
        if index == 0 {
            // The container's baseline is its first item's.
            let baseline = f.first_baseline.map(|v| v + f.pos.y);
            inner.first_baseline = baseline;
            inner.last_baseline = baseline;
        }
        inner.children.push(f);
    }
    inner.height = if row { cross_size } else { main_size };
    inner
}

/// Min-content and max-content widths of a flex container's content box.
pub(crate) fn intrinsic_flex(ctx: &mut Ctx, b: &BoxNode<'_>) -> (f32, f32) {
    let bs = &b.style.box_style;
    let row = bs.flex_direction.is_row();
    let wrap = bs.flex_wrap != FlexWrap::NoWrap;
    let gap = bs.column_gap.resolve(0.0).max(0.0);
    let (mut min, mut max) = (0.0f32, 0.0f32);
    let mut count = 0usize;
    for child in b.children.iter().filter(|c| !c.is_out_of_flow()) {
        let (mut lo, mut hi) = outer_intrinsic_widths(ctx, child);
        let cs = &child.style.box_style;
        let e = box_edges(&child.style, 0.0);
        let basis = content_size(&cs.flex_basis, None, e.pb_width(), cs.box_sizing);
        if let (true, Some(basis)) = (row, basis) {
            // A definite flex base size caps what an item that cannot grow
            // contributes, and floors one that cannot shrink (section 9.9.1).
            let (min_w, max_w) = min_max(&cs.min_width, &cs.max_width, None, e.pb_width(), cs.box_sizing);
            let fb = clamp(basis, min_w, max_w) + e.pb_width() + e.margin.horizontal();
            if cs.flex_grow == 0.0 {
                hi = hi.min(fb);
            }
            if cs.flex_shrink == 0.0 {
                lo = lo.max(fb);
            }
            hi = hi.max(lo);
        }
        count += 1;
        if row {
            max += hi;
            min = if wrap { min.max(lo) } else { min + lo };
        } else {
            min = min.max(lo);
            max = max.max(hi);
        }
    }
    if row {
        let gaps = gap * count.saturating_sub(1) as f32;
        max += gaps;
        if !wrap {
            min += gaps;
        }
    }
    (min, max)
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
    use makepad_web_css::{AspectRatio, ComputedStyle, Display, FlexDirection};
    use makepad_web_types::{FixedTextMeasurer, Size};
    use super::LengthOrAuto;

    #[test]
    fn row_ratio_minimum_and_basis_use_the_definite_height() {
        let px = LengthOrAuto::px;
        let layout = |width, height, item: &ComputedStyle| {
            let mut parent = ComputedStyle::default();
            parent.box_style.display = Display::Flex;
            parent.box_style.width = px(width);
            parent.box_style.height = height;
            let item = LayoutInputNode::element(1, "div", item.clone(), vec![]);
            let root = LayoutInputNode::element(0, "div", parent, vec![item]);
            let tree = compute_layout(&root, Size::new(300., 100.), &mut FixedTextMeasurer);
            tree.border_box(LayoutNodeId(1)).unwrap()
        };
        let mut item = ComputedStyle::default();
        item.box_style.display = Display::Block;
        item.box_style.aspect_ratio = AspectRatio { auto: false, ratio: Some((2., 1.)) };
        item.box_style.height = px(50.);
        assert_eq!(layout(60., LengthOrAuto::Auto, &item).width, 100., "ratio supplies the automatic minimum");
        item.box_style.min_width = px(0.);
        assert_eq!(layout(60., LengthOrAuto::Auto, &item).width, 60., "explicit minimum allows shrinkage");

        item.box_style.height = LengthOrAuto::Auto;
        item.box_style.aspect_ratio.ratio = Some((1., 1.));
        let r = layout(300., px(80.), &item);
        assert_eq!((r.width, r.height), (80., 80.), "stretched height supplies the flex basis");
        item.box_style.margin.top = LengthOrAuto::Auto;
        assert_eq!(layout(300., px(80.), &item).width, 0., "an auto cross margin disables stretch");
    }

    #[test]
    fn ratio_minimum_is_capped_by_content_in_either_main_axis() {
        let px = LengthOrAuto::px;
        for replaced in [false, true] {
            let mut s = ComputedStyle::default();
            s.box_style.display = Display::Block;
            s.box_style.height = px(24.);
            let content = LayoutInputNode::element(2, "div", s.clone(), vec![]);
            s.box_style.aspect_ratio = AspectRatio { auto: true, ratio: Some((2., 1.)) };
            s.box_style.width = if replaced { LengthOrAuto::Auto } else { px(100.) };
            s.box_style.height = if replaced { px(80.) } else { LengthOrAuto::Auto };
            let mut item = LayoutInputNode::element(1, "div", s, vec![content]);
            if replaced {
                if let LayoutInputNode::Element { intrinsic_size, .. } = &mut item {
                    *intrinsic_size = Some(Size::new(30., 20.));
                }
            }
            let mut parent = ComputedStyle::default();
            let bs = &mut parent.box_style;
            bs.display = Display::Flex;
            bs.flex_direction = if replaced { FlexDirection::Row } else { FlexDirection::Column };
            bs.width = px(10.);
            bs.height = px(10.);
            let root = LayoutInputNode::element(0, "div", parent, vec![item]);
            let tree = compute_layout(&root, Size::new(200., 100.), &mut FixedTextMeasurer);
            let r = tree.border_box(LayoutNodeId(1)).unwrap();
            if replaced { assert_eq!(r.width, 30., "natural width caps the transfer") }
            else { assert_eq!(r.height, 24., "intrinsic content height caps the transfer") }
        }
    }
}
