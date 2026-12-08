#![forbid(unsafe_code)]

//! Block layout in vertical writing modes (CSS Writing Modes 4 §3, §7).
//!
//! A block container whose writing mode is `vertical-rl`, `vertical-lr`,
//! `sideways-rl` or `sideways-lr` stacks its block-level children along the
//! physical x axis: from the right edge in `*-rl`, from the left in `*-lr`.
//! Its inline size is its physical height and its block size its width.
//! Margins collapse along x (CSS 2.1 §8.3.1 in the block axis), percentages
//! of margins and padding resolve against the containing block's inline size,
//! and `auto` inline sizes fill the containing block's inline size.
//!
//! A vertical box in a horizontal parent, or a horizontal box in a vertical
//! one, is an orthogonal flow root (§7.3): its block size comes from its
//! content and its inline size is the fit-content size in the available
//! inline space, which falls back to the initial containing block's size
//! when the containing block's size on that axis is indefinite.
//!
//! The inline formatting context still builds horizontal lines, so a
//! vertical block of inline content is sized from its lines measured along y
//! ([`VerticalItem`]) and then laid out in that box by the shared path.

use crate::bfc::{box_edges, clamp, content_size, independent_box, layout_box_in_bfc, min_max, BoxEdges, Constraint, Ctx, WidthMode};
use crate::box_tree::{BoxKind, BoxNode, InlineItem};
use crate::floats::FloatContext;
use crate::paintable::{AbsPending, Collapse, Frag};
use crate::sizing::resolve_width_value;
use crate::sizing_l4::stretch_axis;
use crate::writing_flex_pos::{start_at_max, VerticalItem};
use makepad_web_css::{Float, LengthOrAuto};
use makepad_web_types::{Point, Size};

/// A block container this module lays out: its own writing mode is vertical.
pub(crate) fn handles(b: &BoxNode<'_>) -> bool {
    matches!(b.kind, BoxKind::Block)
        && b.style.inherited.writing_mode().is_vertical()
        && !b.style.box_style.is_query_container()
        && b.style.box_style.aspect_ratio.effective(None).is_none()
        && crate::bfc::effective_clamp(&b.style.box_style).is_none()
        && !(b.inline_content && b.inline.iter().any(|i| matches!(i, InlineItem::Float(_))))
}

fn vertical(b: &BoxNode<'_>) -> bool {
    b.style.inherited.writing_mode().is_vertical()
}

/// How the inline size (physical height) of a box with `height: auto` is chosen.
#[derive(Clone, Copy, Debug)]
enum Fill {
    /// The parent imposes a border-box height.
    Forced(f32),
    /// Fill the available margin-box height (a block in a parallel flow).
    Stretch(f32),
    /// Shrink to fit the available margin-box height (an orthogonal flow
    /// root, a float, an atomic inline or an absolutely positioned box).
    Fit(f32),
    /// The max-content height, ignoring `height`, `min-height` and
    /// `max-height` (a flex item's content size).
    Content,
}

/// The containing block a vertical box is laid out in: physical width and
/// height when definite, and whether it is itself in a vertical flow (the
/// box's block margins may then collapse with its parent's).
#[derive(Clone, Copy)]
struct Cb {
    w: Option<f32>,
    h: Option<f32>,
    parallel: bool,
}

/// Entry from [`layout_box_in_bfc`]: lays out a vertical block container
/// placed by a horizontal parent (or by flex, grid or positioned layout).
/// `None` when the shared path should lay the box out: it is not vertical,
/// or it is a block of lines whose two sizes the parent already fixed.
pub(crate) fn layout_root<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint, e: &BoxEdges, intrinsic_h: bool) -> Option<Frag<'a>> {
    if !handles(b) || (b.inline_content && matches!(c.width, WidthMode::Forced(_)) && c.forced_height.is_some()) {
        return None;
    }
    let avail = if intrinsic_h { f32::INFINITY } else { c.cb_height.unwrap_or(ctx.viewport.height) };
    // The root is the only block a horizontal flow stretches as an
    // independent box: the initial containing block takes its writing mode.
    let fill = match (c.forced_height, c.width) {
        _ if intrinsic_h => Fill::Content,
        (Some(h), _) => Fill::Forced(h),
        (None, WidthMode::Stretch) if c.independent => Fill::Stretch(avail),
        _ => Fill::Fit(avail),
    };
    let width = match c.width { WidthMode::Forced(w) => Some(w), _ => None };
    let cb = Cb { w: Some(c.cb_width), h: if intrinsic_h { None } else { c.cb_height }, parallel: false };
    let mut f = layout_vertical(ctx, b, cb, width, fill, *e)?;
    if matches!(c.width, WidthMode::Stretch) {
        let mut placed = *e;
        crate::bfc::center_with_auto_margins(&mut placed, c.cb_width, f.size.width);
        f.margin = placed.margin;
    }
    // Its baselines run along x, orthogonal to a horizontal alignment
    // context: the parent synthesizes one from the box (CSS Align 3 §9.1).
    (f.first_baseline, f.last_baseline) = (None, None);
    Some(f)
}

/// Min-content and max-content widths of a vertical box's content box: both
/// are its block size once laid out (CSS Sizing 3 §5.1, Writing Modes 4
/// §7.3), at `own_h` or else the fit-content height in the viewport.
pub(crate) fn intrinsic_widths(ctx: &mut Ctx, b: &BoxNode<'_>, own_h: Option<f32>) -> (f32, f32) {
    let e = box_edges(&b.style, 0.0);
    let w = if b.inline_content {
        VerticalItem::measure(ctx, b, &e, own_h, ctx.viewport.height, own_h).map_or(0.0, |v| v.block)
    } else {
        let fill = own_h.map_or(Fill::Fit(ctx.viewport.height), |h| Fill::Forced(h + e.pb_height()));
        let h = inline_size(ctx, b, Cb { w: None, h: own_h, parallel: false }, fill, &e);
        stack(ctx, b, h, None, (false, false)).extent
    };
    (w, w)
}

/// The content-box inline size (physical height) of a vertical box.
fn inline_size(ctx: &mut Ctx, b: &BoxNode<'_>, cb: Cb, fill: Fill, e: &BoxEdges) -> f32 {
    let bs = &b.style.box_style;
    let pb = e.pb_height();
    let m = e.margin.vertical();
    let avail = match fill {
        Fill::Forced(h) => return (h - pb).max(0.0),
        Fill::Content => return inline_intrinsic(ctx, b, None).1,
        Fill::Stretch(avail) | Fill::Fit(avail) => avail,
    };
    let avail = (avail - m - pb).max(0.0);
    let mut intrinsic = None;
    let mut intr = |ctx: &mut Ctx| *intrinsic.get_or_insert_with(|| {
        let block = content_size(&bs.width, cb.w, e.pb_width(), bs.box_sizing);
        inline_intrinsic(ctx, b, block)
    });
    let mut value = |ctx: &mut Ctx, v: &LengthOrAuto| {
        let mut f = || intr(ctx);
        resolve_width_value(v, cb.h, avail, pb, m, bs.box_sizing, &mut f)
    };
    let sizes = (value(ctx, &bs.height), value(ctx, &bs.min_height).unwrap_or(0.0), value(ctx, &bs.max_height).unwrap_or(f32::INFINITY));
    // In a horizontal parent the vertical margins are block margins: one that
    // adjoins the parent's edge collapses through it for `stretch` (CSSWG
    // #11044); a `stretch()` argument sizes the whole margin box.
    let keyword = matches!(bs.height, LengthOrAuto::Stretch(None));
    let m_stretch: crate::sizing_l4::AxisMetrics =
        if cb.parallel || !keyword { m.into() } else { crate::sizing_l4::block_margins(b, &e.margin) };
    let (spec, lo, hi) = stretch_axis([&bs.height, &bs.min_height, &bs.max_height], cb.h, m_stretch, pb, sizes);
    let h = spec.unwrap_or_else(|| match fill {
        Fill::Stretch(_) => avail,
        _ => {
            let (min_c, max_c) = intr(ctx);
            max_c.min(avail.max(min_c))
        }
    });
    clamp(h, lo, hi)
}

/// Min-content and max-content inline sizes (heights) of a vertical box's
/// content: the largest of its children's inline-axis contributions.
pub(super) fn inline_intrinsic(ctx: &mut Ctx, b: &BoxNode<'_>, block: Option<f32>) -> (f32, f32) {
    if b.inline_content {
        let e = box_edges(&b.style, 0.0);
        return match VerticalItem::measure(ctx, b, &e, None, f32::INFINITY, None) {
            Some(v) => (v.min_inline, v.max_inline),
            None => crate::inline_segs::intrinsic_inline(ctx, b),
        };
    }
    let (mut lo, mut hi) = (0.0f32, 0.0f32);
    for child in b.children.iter().filter(|c| !c.is_out_of_flow()) {
        let cs = &child.style.box_style;
        let e = box_edges(&child.style, 0.0);
        let (pb, m) = (e.pb_height(), e.margin.vertical());
        let (a, z) = if let Some(h) = content_size(&cs.height, None, pb, cs.box_sizing) {
            let (mn, mx) = min_max(&cs.min_height, &cs.max_height, None, pb, cs.box_sizing);
            let h = clamp(h, mn, mx) + pb + m;
            (h, h)
        } else if matches!(child.kind, BoxKind::Replaced(_)) {
            let h = crate::bfc::replaced_used_size(ctx, child, block, None).height + pb + m;
            (h, h)
        } else if handles(child) {
            let (mn, mx) = min_max(&cs.min_height, &cs.max_height, None, pb, cs.box_sizing);
            let child_block = if matches!(b.kind, BoxKind::Fieldset) && !child.is_rendered_legend {
                block // The anonymous content box takes the fieldset's content-box width.
            } else {
                content_size(&cs.width, block, e.pb_width(), cs.box_sizing)
            };
            let (a, z) = inline_intrinsic(ctx, child, child_block);
            (clamp(a, mn, mx) + pb + m, clamp(z, mn, mx) + pb + m)
        } else {
            // An orthogonal child contributes its block size; other boxes
            // their height at their shrink-to-fit width.
            let c = Constraint { cb_width: ctx.viewport.width, cb_height: None, width: WidthMode::FitContent, forced_height: None, independent: true };
            let h = crate::bfc::layout_box(ctx, child, &c).size.height + m;
            (h, h)
        };
        lo = lo.max(a);
        hi = hi.max(z);
    }
    (lo, hi)
}

/// Lays out a vertical box: `width` is a border-box block size the parent
/// imposes.
fn layout_vertical<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, cb: Cb, width: Option<f32>, fill: Fill, e: BoxEdges) -> Option<Frag<'a>> {
    let bs = &b.style.box_style;
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());
    let h = inline_size(ctx, b, cb, fill, &e);
    let m_h = e.margin.horizontal();
    let (lo, hi) = min_max(&bs.min_width, &bs.max_width, cb.w, pb_w, bs.box_sizing);
    let spec = width.map(|w| (w - pb_w).max(0.0)).or_else(|| {
        let s = content_size(&bs.width, cb.w, pb_w, bs.box_sizing).filter(|_| matches!(bs.width, LengthOrAuto::Length(_)));
        let (s, lo, hi) = stretch_axis([&bs.width, &bs.min_width, &bs.max_width], cb.w, m_h, pb_w, (s, lo, hi));
        s.map(|s| clamp(s, lo, hi))
    });
    let ws = b.style.inherited.writing_space();
    let rl = ws.mode.is_block_rtl();
    if b.inline_content {
        let v = VerticalItem::measure(ctx, b, &e, cb.h, f32::INFINITY, Some(h))?;
        let w = spec.unwrap_or_else(|| clamp(v.block, lo, hi));
        let c = Constraint {
            cb_width: cb.w.unwrap_or(ctx.viewport.width), cb_height: cb.h, width: WidthMode::Forced(w + pb_w),
            forced_height: Some(v.inline() + pb_h), independent: true,
        };
        let mut f = layout_box_in_bfc(ctx, b, &c, &mut FloatContext::default(), Point::ZERO, e, false, false, (0.0, Collapse::default(), 0));
        if cb.parallel {
            let (start, end) = block_margins(&e, rl);
            f.mt = Collapse::of(start);
            f.mb = Collapse::of(end);
            f.collapse_through = w + pb_w == 0.0 && b.inline.is_empty();
        }
        return Some(f);
    }
    // Margins of children adjoin this box's block-start and -end edges when
    // nothing separates them (CSS 2.1 §8.3.1, along the block axis).
    let independent = !cb.parallel || independent_box(b);
    let (pb_start, pb_end) = if rl {
        (e.border.right + e.padding.right, e.border.left + e.padding.left)
    } else {
        (e.border.left + e.padding.left, e.border.right + e.padding.right)
    };
    let collapse = (!independent && pb_start == 0.0, !independent && pb_end == 0.0 && spec.is_none());
    let mut flow = stack(ctx, b, h, spec, collapse);
    let content_w = spec.unwrap_or_else(|| clamp(flow.extent, lo, hi));
    let origin = Point::new(e.border.left + e.padding.left, e.border.top + e.padding.top);
    for (f, off) in flow.children.iter_mut().zip(&flow.offsets) {
        let x = if rl { content_w - off - f.size.width } else { *off };
        f.pos = Point::new(origin.x + x, origin.y + f.pos.y);
    }
    for (a, off) in flow.abs.iter_mut().zip(&flow.abs_offsets) {
        let x = if rl { content_w - off } else { *off };
        a.static_pos = Point::new(origin.x + x, origin.y + a.static_pos.y);
    }
    let mut f = Frag::new(b);
    f.size = Size::new(content_w + pb_w, h + pb_h);
    f.definite_height = true;
    f.children = flow.children;
    f.abs = flow.abs;
    let (start, end) = block_margins(&e, rl);
    if cb.parallel {
        f.mt = Collapse::of(start).join(flow.start);
        f.mb = Collapse::of(end).join(flow.end);
        f.collapse_through = !independent && pb_w == 0.0 && content_w == 0.0 && flow.through;
    } else {
        f.mt = Collapse::of(e.margin.top);
        f.mb = Collapse::of(e.margin.bottom);
    }
    f.margin = e.margin;
    f.padding = e.padding;
    f.border = e.border;
    Some(f)
}

/// Block-start and block-end margins of a box in a vertical flow.
fn block_margins(e: &BoxEdges, rl: bool) -> (f32, f32) {
    if rl { (e.margin.right, e.margin.left) } else { (e.margin.left, e.margin.right) }
}

/// The children of a vertical block container, in flow order, with their
/// block-start offsets from the content box's block-start edge.
struct Flow<'a> {
    children: Vec<Frag<'a>>,
    offsets: Vec<f32>,
    abs: Vec<AbsPending<'a>>,
    abs_offsets: Vec<f32>,
    /// Content block size, with the trailing margin unless it collapses out.
    extent: f32,
    /// Margins that collapse through the block-start and block-end edges.
    start: Collapse,
    end: Collapse,
    /// Nothing inside separates the box's block-start and -end margins.
    through: bool,
}

/// Lays out the children of a vertical block container whose content box is
/// `h` tall and, when definite, `w` wide. `collapse` says whether child
/// margins adjoin the block-start and block-end edges.
fn stack<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, h: f32, w: Option<f32>, collapse: (bool, bool)) -> Flow<'a> {
    let ws = b.style.inherited.writing_space();
    let rl = ws.mode.is_block_rtl();
    let inline_rev = start_at_max(ws, false);
    let mut flow = Flow {
        children: Vec::new(), offsets: Vec::new(), abs: Vec::new(), abs_offsets: Vec::new(),
        extent: 0.0, start: Collapse::default(), end: Collapse::default(), through: true,
    };
    let mut off = 0.0f32;
    let mut pending = Collapse::default();
    let mut at_start = true;
    // `margin-trim` (CSS Box 4 §3) drops the margins adjoining the block
    // edges; trailing self-collapsing children then sit at the end edge.
    let trim = crate::margin_trim::block_trim(b);
    let mut trailing = 0;
    for child in &b.children {
        if child.is_out_of_flow() {
            let mut p = AbsPending::new(child, Point::new(0.0, if inline_rev { h } else { 0.0 }));
            p.rtl_static = inline_rev;
            flow.abs.push(p);
            flow.abs_offsets.push(off + pending.value());
            continue;
        }
        let e = box_edges(&child.style, h);
        let (bstart, bend) = block_margins(&e, rl);
        let (mut f, parallel) = layout_child(ctx, child, h, w, e);
        // Inline-axis position: auto margins share the free space, else the
        // box sits at the inline-start edge (CSS 2.1 §10.3.3 along y).
        let free = h - f.size.height - e.margin.vertical();
        let y = if free > 0.0 && (e.auto[0] || e.auto[2]) {
            match (e.auto[0], e.auto[2]) {
                (true, true) => free / 2.0,
                (true, false) => free + e.margin.top,
                _ => e.margin.top,
            }
        } else if inline_rev || child.is_float() && child.style.box_style.float == Float::Right {
            h - f.size.height - e.margin.bottom
        } else {
            e.margin.top
        };
        f.pos = Point::new(0.0, y);
        if child.is_float() {
            // Floats leave the flow; they sit at the current block offset.
            flow.offsets.push(off + pending.value() + bstart);
            flow.children.push(f);
            continue;
        }
        let (mut ms, mut me) = if parallel { (f.mt, f.mb) } else { (Collapse::of(bstart), Collapse::of(bend)) };
        let through = parallel && f.collapse_through;
        if trim.start && at_start {
            ms = Collapse::default();
            if through { me = ms }
        }
        if through {
            trailing += 1;
            let both = ms.join(me);
            let at = if at_start && collapse.0 {
                flow.start = flow.start.join(both);
                0.0
            } else {
                let at = off + pending.join(ms).value();
                pending = pending.join(both);
                at
            };
            flow.offsets.push(at);
            flow.children.push(f);
            continue;
        }
        if at_start && collapse.0 {
            flow.start = flow.start.join(ms);
        } else {
            off += pending.join(ms).value();
        }
        at_start = false;
        trailing = 0;
        flow.offsets.push(off);
        off += f.size.width;
        pending = me;
        flow.children.push(f);
    }
    if trim.end {
        pending = Collapse::default();
        if at_start { flow.start = pending }
        for (i, f) in flow.children.iter().enumerate().rev() {
            if trailing == 0 { break }
            if f.style.box_style.float == Float::None {
                flow.offsets[i] = off;
                trailing -= 1;
            }
        }
    }
    if !(at_start && collapse.0) {
        if collapse.1 { flow.end = pending } else { off += pending.value() }
    }
    flow.extent = off.max(0.0);
    flow.through = at_start;
    flow
}

/// Lays out one in-flow child of a vertical block container whose content
/// box is `h` tall and, when definite, `w` wide. True when this module laid
/// it out in the same flow: its `mt`/`mb` are then block-start and -end.
fn layout_child<'a>(ctx: &mut Ctx, child: &'a BoxNode<'a>, h: f32, w: Option<f32>, e: BoxEdges) -> (Frag<'a>, bool) {
    let cs = &child.style.box_style;
    let cb = Cb { w, h: Some(h), parallel: true };
    let float = child.is_float();
    if handles(child) {
        let fill = if float { Fill::Fit(h) } else { Fill::Stretch(h) };
        if let Some(f) = layout_vertical(ctx, child, cb, None, fill, e) {
            return (f, true);
        }
    }
    // A vertical box of another kind fills the inline size like a block; an
    // orthogonal (horizontal) box shrinks to fit the space the initial
    // containing block gives when this box's width is indefinite (§7.3).
    let stretch = vertical(child) && !float && cs.height.is_auto()
        && !matches!(child.kind, BoxKind::Replaced(_) | BoxKind::Table)
        && !e.auto[0] && !e.auto[2];
    let forced_height = stretch.then(|| {
        let pb = e.pb_height();
        let (lo, hi) = min_max(&cs.min_height, &cs.max_height, Some(h), pb, cs.box_sizing);
        clamp(h - e.margin.vertical() - pb, lo, hi) + pb
    });
    // A percentage block size in an indefinite parallel flow resolves as auto.
    // The orthogonal viewport fallback below is not its percentage basis.
    let width = if w.is_none() && vertical(child) && cs.width.has_percent() {
        match child.kind {
            BoxKind::Replaced(_) => WidthMode::Forced(crate::bfc::replaced_used_size(ctx, child, None, Some(h)).width + e.pb_width()),
            BoxKind::Fieldset => WidthMode::Forced(crate::fieldset::intrinsic_fieldset_with_height(ctx, child, forced_height.map(|v| v - e.pb_height())).1 + e.pb_width()),
            _ => WidthMode::FitContent,
        }
    } else { WidthMode::FitContent };
    let c = Constraint {
        cb_width: w.unwrap_or(ctx.viewport.width), cb_height: Some(h), width,
        forced_height, independent: true,
    };
    (layout_box_in_bfc(ctx, child, &c, &mut FloatContext::default(), Point::ZERO, e, false, false, (0.0, Collapse::default(), 0)), false)
}
