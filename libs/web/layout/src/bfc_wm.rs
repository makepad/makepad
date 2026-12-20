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
//! The inline formatting context breaks lines along a horizontal line-breaker
//! axis. A vertical block of inline content breaks them at its physical height
//! and [`VerticalLineMap`] places each line as a physical column; atomic inlines
//! keep their own physical size and writing mode.

use crate::align_util::BlockJustify;
use crate::bfc::{box_edges, clamp, content_size, independent_box, layout_box_in_bfc, min_max, BoxEdges, Constraint, Ctx, WidthMode};
use crate::box_tree::{BoxKind, BoxNode, InlineItem};
use crate::floats::FloatContext;
use crate::paintable::{AbsPending, Collapse, Frag, FragItem, FragLine, PaintContent, StaticAlign};
use crate::sizing::resolve_width_value;
use crate::sizing_l4::stretch_axis;
use crate::writing_flex_pos::{intrinsic_lines, start_at_max, VerticalItem};
use makepad_web_css::{Float, LengthOrAuto, WritingMode};
use makepad_web_types::{Point, Rect, Size};

#[path = "bfc_wm_clamp.rs"]
mod flow_clamp;
use flow_clamp::{clamp_flow, clamped_lines, LeafCut};
#[path = "bfc_wm_text.rs"]
mod text;
pub(crate) use text::{project_lines, VerticalLineMap};

/// A block container this module lays out: its own writing mode is vertical.
pub(crate) fn handles(b: &BoxNode<'_>) -> bool {
    matches!(b.kind, BoxKind::Block)
        && b.style.inherited.writing_mode().is_vertical()
        && !b.style.box_style.is_size_container()
        && b.style.box_style.limits.aspect_ratio.effective(None).is_none()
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
/// Called for boxes selected by [`handles`]. Returns `None` for fallback to the shared path.
pub(crate) fn layout_root<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint, e: &BoxEdges, pass: crate::bfc::Pass) -> Option<Frag<'a>> {
    let (cb, fill) = root_sizing(ctx, b, c, pass);
    // A forced width is the used size; only a definite one is the contents' percentage basis.
    let width = match c.width { WidthMode::Forced(w) => Some((w, pass.forced_width_definite)), _ => None };
    let enclosing_clamp = ctx.clamp;
    if c.independent || independent_box(b) {
        ctx.clamp = Default::default();
    }
    let frag = layout_vertical(ctx, b, cb, width, fill, *e, true, None, None);
    ctx.clamp = enclosing_clamp;
    let mut f = frag?;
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

/// The containing block [`layout_root`] lays a box out in and the rule for its inline size.
fn root_sizing(ctx: &Ctx, b: &BoxNode<'_>, c: &Constraint, pass: crate::bfc::Pass) -> (Cb, Fill) {
    let intrinsic_h = pass.intrinsic_height;
    let avail = if intrinsic_h {
        f32::INFINITY
    } else {
        c.cb_height.unwrap_or_else(|| ctx.orthogonal_limit.map_or(ctx.viewport.height, |(max, _)| max.min(ctx.viewport.height)))
    };
    // The root is the only block a horizontal flow stretches as an
    // independent box: the initial containing block takes its writing mode.
    let fill = match (c.forced_height, c.width) {
        _ if intrinsic_h => Fill::Content,
        (Some(h), _) => Fill::Forced(h),
        (None, WidthMode::Stretch) if c.independent => Fill::Stretch(avail),
        _ => Fill::Fit(avail),
    };
    // A percentage inline size of an orthogonal flow in an indefinite block container
    // resolves against the same fallback (Writing Modes 3 §7.3). A flex or grid item's
    // stays cyclic.
    let bs = &b.style.box_style;
    let percent = !c.independent
        && (bs.height.has_percent() || bs.limits.min_height.has_percent() || bs.limits.max_height.has_percent());
    let h = if intrinsic_h { None } else { c.cb_height.or(percent.then_some(avail)) };
    (Cb { w: pass.cb_width_definite.then_some(c.cb_width), h, parallel: false }, fill)
}

/// An atom [`layout_root`] lays out, sized on the inline axis alone: the border-box height its
/// fragment would take under `c` and `e`, from intrinsic sizes, laying out none of its content.
/// Its width and baseline stay unset; `None` for an atom that needs its real layout.
pub(crate) fn inline_only_atom(ctx: &mut Ctx, b: &BoxNode<'_>, c: &Constraint, e: &BoxEdges,
    cb_width_definite: bool) -> Option<crate::writing_flex_pos::LaidOutAtom> {
    // A multicol box too: `layout_vertical` gives its columns this same inline size.
    if !handles(b) { return None; }
    let pass = crate::bfc::Pass { cb_width_definite, keep_edges: true, ..Default::default() };
    let (cb, fill) = root_sizing(ctx, b, c, pass);
    let width = match c.width { WidthMode::Forced(w) => Some((w, pass.forced_width_definite)), _ => None };
    let height = inline_size(ctx, b, cb, fill, e, content_width(b, cb, width, e).1) + e.pb_height();
    Some(crate::writing_flex_pos::LaidOutAtom { order: b.order, size: Size::new(0.0, height), baseline: None })
}

/// Min-content and max-content widths of a vertical box's content box: both
/// are its block size once laid out (CSS Sizing 3 §5.1, Writing Modes 4
/// §7.3), at `own_h` or else the fit-content height in the viewport.
pub(crate) fn intrinsic_widths(ctx: &mut Ctx, b: &BoxNode<'_>, own_h: Option<f32>) -> (f32, f32) {
    if crate::multicol::is_multicol(b) {
        return crate::multicol::intrinsic_vertical_widths(ctx, b, own_h);
    }
    if let Some(w) = crate::sizing::contained_width(b) { return (w, w); }
    let e = box_edges(&b.style, 0.0);
    let bs = &b.style.box_style;
    let line_clamp = crate::bfc::effective_clamp(bs);
    let lines = b.inline_content && !only_floats(b);
    let w = if lines && line_clamp.is_none() {
        VerticalItem::measure(ctx, b, &e, own_h, ctx.viewport.height, own_h).map_or(0.0, |v| v.block)
    } else {
        let fill = own_h.map_or(Fill::Fit(ctx.viewport.height), |h| Fill::Forced(h + e.pb_height()));
        let cb = Cb { w: None, h: own_h, parallel: false };
        let h = inline_size(ctx, b, cb, fill, &e, content_width(b, cb, None, &e).1);
        // A clamp measures what layout keeps, through the same clamp and with the same limit.
        let (lo, hi) = min_max(&bs.limits.min_width, &bs.limits.max_width, None, e.pb_width(), bs.limits.box_sizing);
        if let Some((inner, _)) = b.worklet.and_then(|_| crate::custom_layout::layout(ctx, b, e, h, None, (lo, hi))) {
            inner.height
        } else if lines {
            clamped_lines(ctx, b, h, None, hi.max(lo), None, None).map_or(0.0, |l| l.extent)
        } else {
            let mut flow = stack(ctx, b, h, None, (false, false));
            if let Some(line_clamp) = line_clamp { clamp_flow(ctx, b, &mut flow, &line_clamp, hi.max(lo), h, None); }
            flow.extent.max(flow.float_end)
        }
    };
    (w, w)
}

/// The content-box inline size (physical height) of a vertical box whose width, when definite, is
/// `basis`: a box of lines measures its content with its atoms sized on the inline axis alone.
fn inline_size(ctx: &mut Ctx, b: &BoxNode<'_>, cb: Cb, fill: Fill, e: &BoxEdges, basis: Option<f32>) -> f32 {
    let bs = &b.style.box_style;
    let pb = e.pb_height();
    let m = e.margin.vertical();
    let avail = match fill {
        Fill::Forced(h) => return (h - pb).max(0.0),
        Fill::Content => return inline_intrinsic(ctx, b, basis).1,
        Fill::Stretch(avail) | Fill::Fit(avail) => avail,
    };
    let avail = (avail - m - pb).max(0.0);
    let mut intrinsic = None;
    let mut intr = |ctx: &mut Ctx| *intrinsic.get_or_insert_with(|| inline_intrinsic(ctx, b, basis));
    let mut value = |ctx: &mut Ctx, v: &LengthOrAuto| {
        let mut f = || intr(ctx);
        resolve_width_value(v, cb.h, avail, pb, m, bs.limits.box_sizing, &mut f)
    };
    let sizes = (value(ctx, &bs.height), value(ctx, &bs.limits.min_height).unwrap_or(0.0), value(ctx, &bs.limits.max_height).unwrap_or(f32::INFINITY));
    // In a horizontal parent the vertical margins are block margins: one that
    // adjoins the parent's edge collapses through it for `stretch` (CSSWG
    // #11044); a `stretch()` argument sizes the whole margin box.
    let keyword = matches!(bs.height, LengthOrAuto::Stretch(None));
    let m_stretch: crate::sizing_l4::AxisMetrics =
        if cb.parallel || !keyword { m.into() } else { crate::sizing_l4::block_margins(b, &e.margin) };
    let (spec, lo, hi) = stretch_axis([&bs.height, &bs.limits.min_height, &bs.limits.max_height], cb.h, m_stretch, pb, sizes);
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
    if let Some(h) = crate::sizing::contained_size_with_ratio(b, [None; 2], [0.0; 2], false)[1] {
        return (h, h);
    }
    if crate::multicol::is_multicol(b) {
        return crate::multicol::intrinsic_vertical_inline(ctx, b, block);
    }
    if b.worklet.is_some() {
        if let Some(v) = crate::custom_layout::intrinsic(ctx, b, block) { return v; }
    }
    inline_contributions(ctx, b, block)
}

/// Whether the lines of `b` hold floats and nothing else but collapsible space, which makes
/// it a stack of floats (CSS 2.1 §9.2.1.1).
fn only_floats(b: &BoxNode<'_>) -> bool {
    b.inline_content && b.inline.iter().any(|i| matches!(i, InlineItem::Float(_)))
        && b.inline.iter().all(|i| matches!(i, InlineItem::Float(_))
            || matches!(i, InlineItem::Text { text, .. } if text.chars().all(|c| c.is_ascii_whitespace())))
}

/// The boxes `b` stacks: its block children, or the floats of [`only_floats`].
fn stacked<'a>(b: &'a BoxNode<'a>) -> impl Iterator<Item = &'a BoxNode<'a>> + Clone {
    let floats = only_floats(b);
    b.inline.iter().filter_map(move |i| match i {
        InlineItem::Float(child) if floats => Some(child),
        _ => None,
    }).chain(b.children.iter().filter(move |_| !floats))
}

pub(super) fn inline_contributions<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, block: Option<f32>) -> (f32, f32) {
    if b.inline_content && !only_floats(b) {
        return intrinsic_lines(ctx, b, block);
    }
    // Floats sit beside each other along the inline axis, so a run of them adds up
    // (CSS Sizing 3 §5.1).
    let (mut lo, mut hi, mut run) = (0.0f32, 0.0f32, 0.0f32);
    for child in stacked(b).filter(|c| !c.is_out_of_flow()) {
        let (a, z) = inline_contribution(ctx, b, child, block);
        run = if child.is_float() { run + z } else { 0.0 };
        lo = lo.max(a);
        hi = hi.max(z).max(run);
    }
    (lo, hi)
}

/// One child's min-content and max-content contribution to the height of the vertical box `b`.
pub(crate) fn inline_contribution(ctx: &mut Ctx, b: &BoxNode<'_>, child: &BoxNode<'_>, block: Option<f32>) -> (f32, f32) {
    let cs = &child.style.box_style;
    let e = box_edges(&child.style, 0.0);
    let (pb, m) = (e.pb_height(), e.margin.vertical());
    if let Some(h) = content_size(&cs.height, None, pb, cs.limits.box_sizing) {
        let (mn, mx) = min_max(&cs.limits.min_height, &cs.limits.max_height, None, pb, cs.limits.box_sizing);
        let h = clamp(h, mn, mx) + pb + m;
        (h, h)
    } else if matches!(child.kind, BoxKind::Replaced(_)) {
        let h = crate::bfc::replaced_used_size(ctx, child, block, None).height + pb + m;
        (h, h)
    } else if handles(child) || vertical(child) && matches!(child.kind, BoxKind::Block) && cs.limits.aspect_ratio.effective(None).is_some() {
        let (mn, mx) = min_max(&cs.limits.min_height, &cs.limits.max_height, None, pb, cs.limits.box_sizing);
        let child_block = if matches!(b.kind, BoxKind::Fieldset) && !child.is_rendered_legend {
            block // The anonymous content box takes the fieldset's content-box width.
        } else {
            content_size(&cs.width, block, e.pb_width(), cs.limits.box_sizing)
        };
        // The orthogonal viewport fallback is not a basis for a parallel
        // child's percentage block size. Transfer only definite constraints.
        let (mut a, mut z) = inline_intrinsic(ctx, child, child_block);
        if let Some(r) = cs.limits.aspect_ratio.effective(None) {
            let (low, high) = min_max(&cs.limits.min_width, &cs.limits.max_width, block, e.pb_width(), cs.limits.box_sizing);
            let transfer = |w| crate::bfc::ratio_h(w, r, e.pb_width(), pb, crate::bfc::ratio_box(cs));
            if let Some(w) = child_block {
                a = transfer(clamp(w, low, high));
                z = a;
            } else {
                a = clamp(a, transfer(low), transfer(high));
                z = clamp(z, transfer(low), transfer(high));
            }
        }
        let gutter = child.gutters.edges(&child.style).vertical();
        (clamp(a + gutter, mn, mx) + pb + m, clamp(z + gutter, mn, mx) + pb + m)
    } else {
        // An orthogonal child contributes its block size; other boxes
        // their height at their shrink-to-fit width.
        let c = Constraint { cb_width: block.unwrap_or(ctx.viewport.width), cb_height: None, width: WidthMode::FitContent, forced_height: None, independent: true };
        let h = crate::bfc::layout_box(ctx, child, &c).size.height + m;
        (h, h)
    }
}

/// The content width (block size) of the vertical box `b` that its parent imposes (`width`, a
/// border-box width and whether it is definite) or its own `width` gives, when either does, the
/// part of that which is definite (the percentage basis of its contents), and its min and max.
fn content_width(b: &BoxNode<'_>, cb: Cb, width: Option<(f32, bool)>, e: &BoxEdges) -> (Option<f32>, Option<f32>, f32, f32) {
    let (bs, pb_w) = (&b.style.box_style, e.pb_width());
    let (lo, hi) = min_max(&bs.limits.min_width, &bs.limits.max_width, cb.w, pb_w, bs.limits.box_sizing);
    let spec = width.map(|(w, _)| (w - pb_w).max(0.0)).or_else(|| {
        let s = content_size(&bs.width, cb.w, pb_w, bs.limits.box_sizing).filter(|_| matches!(bs.width, LengthOrAuto::Length(_)));
        let (s, lo, hi) = stretch_axis([&bs.width, &bs.limits.min_width, &bs.limits.max_width], cb.w, crate::sizing_l4::width_margins(b, &e.margin), pb_w, (s, lo, hi));
        s.map(|s| clamp(s, lo, hi))
    });
    (spec, spec.filter(|_| width.is_none_or(|(_, definite)| definite)), lo, hi)
}

/// Lays out a vertical box: `width` is a border-box block size the parent
/// imposes; `cut` is where its container's line clamp cuts its lines.
/// `width` is an imposed border-box width and whether it is definite (Flexbox §9.8): an
/// indefinite one sizes the box but gives its contents no percentage basis.
fn layout_vertical<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, cb: Cb, width: Option<(f32, bool)>, fill: Fill,
    e: BoxEdges, force_bfc: bool, cut: Option<&LeafCut>, shared: Option<(&mut FloatContext, Point)>) -> Option<Frag<'a>> {
    let bs = &b.style.box_style;
    let (spec, basis, lo, hi) = content_width(b, cb, width, &e);
    let h = inline_size(ctx, b, cb, fill, &e, basis);
    let mut e = e;
    let g = b.gutters.inset(&b.style, &mut e.border);
    let inset = |w: f32| (w - g.horizontal()).max(0.);
    let (spec, basis) = (spec.map(inset), basis.map(inset));
    let (lo, hi) = (inset(lo), inset(hi));
    let h = (h - g.vertical()).max(0.);
    let (pb_w, pb_h) = (e.pb_width(), e.pb_height());
    let ws = b.style.inherited.writing_space();
    let rl = ws.mode.is_block_rtl();
    if b.worklet.is_some() {
        if let Some(f) = crate::custom_layout::vertical(ctx, b, e, h, spec, (lo, hi), cb.parallel) { return Some(f); }
    }
    if crate::multicol::is_multicol(b) {
        return Some(crate::multicol::layout_vertical_multicol(ctx, b, h, spec, lo, hi, e));
    }
    // Containment substitutes the block size of both lines and stacked children.
    let contained = crate::sizing::contained_width(b);
    // CSS Align 3 §5.2: `align-content` shifts the contents as one subject along the block
    // axis (x), and child margins stay inside it rather than collapse through (CSSWG #9951).
    let block_align_active = matches!(b.kind, BoxKind::Block | BoxKind::TableCaption)
        && crate::align_util::has_block_align_content(bs);
    if b.inline_content && !only_floats(b) {
        // The lines are clamped before they become columns (CSS Overflow 4 §5): the inline extent
        // is the line width, and an `auto` clamp fills the box's block size.
        let lines = clamped_lines(ctx, b, h, basis, spec.unwrap_or(hi.max(lo)), cut, shared)?;
        let independent = force_bfc || independent_box(b);
        let full = if independent { lines.extent.max(lines.float_end) } else { lines.extent };
        let (trim_start, trim_end) = crate::text_box_trim::vertical(ctx, b, &lines.lines);
        let extent = full - trim_start - trim_end;
        let w = spec.unwrap_or_else(|| clamp(contained.unwrap_or(extent), lo, hi));
        let mut f = Frag::new(b);
        f.size = Size::new(w + pb_w, h + pb_h);
        f.definite_height = true;
        f.margin = e.margin;
        f.padding = e.padding;
        f.border = e.border;
        // The map already uses the trimmed width. Move the first line toward
        // block-start, physically right in *-rl and left in *-lr.
        let dx = if rl { trim_start } else { -trim_start };
        let origin = Point::new(e.border.left + e.padding.left + dx, e.border.top + e.padding.top);
        place_lines(ctx, &mut f, lines, VerticalLineMap { ws, origin, inline: h, block: w });
        crate::bfc::make_marker_or_image(ctx, b, &mut f, 0.0);
        let block_shift = if block_align_active {
            crate::align_util::block_align_content_offset(bs, w, extent)
        } else {
            0.0
        };
        if block_shift.abs() > 0.0 {
            shift_x(&mut f, if rl { -block_shift } else { block_shift });
        }
        if cb.parallel {
            let (start, end) = block_margins(&e, rl);
            f.mt = Collapse::of(start);
            f.mb = Collapse::of(end);
            f.collapse_through = !force_bfc && !block_align_active && w + pb_w == 0.0 && b.inline.is_empty();
        } else {
            f.mt = Collapse::of(e.margin.top);
            f.mb = Collapse::of(e.margin.bottom);
        }
        return Some(f);
    }
    // Margins of children adjoin this box's block-start and -end edges when
    // nothing separates them (CSS 2.1 §8.3.1, along the block axis).
    let independent = force_bfc || independent_box(b);
    let (pb_start, pb_end) = if rl {
        (e.border.right + e.padding.right, e.border.left + e.padding.left)
    } else {
        (e.border.left + e.padding.left, e.border.right + e.padding.right)
    };
    let collapse = (
        !independent && !block_align_active && pb_start == 0.0,
        !independent && !block_align_active && pb_end == 0.0 && spec.is_none(),
    );
    // Unlike the margins themselves, a `stretch` child's block margins adjoin
    // the end edge of a box of definite width too (CSSWG issue 11044).
    let adjoins_end = !independent && !block_align_active && pb_end == 0.0;
    let (left, right) = if rl { (adjoins_end, collapse.0) } else { (collapse.0, adjoins_end) };
    let bits = (if left { crate::sizing_l4::ADJOIN_LEFT } else { 0 })
        | (if right { crate::sizing_l4::ADJOIN_RIGHT } else { 0 });
    for child in b.children.iter().filter(|c| !c.is_out_of_flow() && !c.is_float()) {
        child.stretch_adjoin.set(bits);
    }
    let mut flow = stack(ctx, b, h, basis, collapse);
    if independent { flow.extent = flow.extent.max(flow.float_end) }
    if collapse.1 && (flow.extent < lo - crate::bfc::EPS || flow.extent > hi + crate::bfc::EPS) {
        flow.extent += flow.end.value();
        flow.end = Collapse::default();
    }
    if let Some(line_clamp) = crate::bfc::effective_clamp(bs) {
        clamp_flow(ctx, b, &mut flow, &line_clamp, spec.unwrap_or(hi.max(lo)), h, basis);
    }
    let content_w = spec.unwrap_or_else(|| clamp(contained.unwrap_or(flow.extent), lo, hi));
    let block_shift = if block_align_active {
        crate::align_util::block_align_content_offset(bs, content_w, flow.extent)
    } else {
        0.0
    };
    let origin = Point::new(e.border.left + e.padding.left, e.border.top + e.padding.top);
    for (f, off) in flow.children.iter_mut().zip(&flow.offsets) {
        let x = if rl { content_w - (off + block_shift) - f.size.width } else { off + block_shift };
        f.pos = Point::new(origin.x + x, origin.y + f.pos.y);
    }
    for (a, off) in flow.abs.iter_mut().zip(&flow.abs_offsets) {
        let x = if rl { content_w - (off + block_shift) } else { off + block_shift };
        let to = Point::new(origin.x + x, origin.y + a.static_pos.y);
        // A box hoisted out of a hidden child already has its static-position rectangle in that
        // child's coordinates: the rectangle moves with its point, once.
        if let Some(sa) = &mut a.static_align {
            (sa.rect.x, sa.rect.y) = (sa.rect.x + to.x - a.static_pos.x, sa.rect.y + to.y - a.static_pos.y);
        }
        a.static_pos = to;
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
        f.collapse_through = !independent && !block_align_active && pb_w == 0.0 && content_w == 0.0 && flow.through;
    } else {
        f.mt = Collapse::of(e.margin.top);
        f.mb = Collapse::of(e.margin.bottom);
    }
    f.margin = e.margin;
    f.padding = e.padding;
    f.border = e.border;
    Some(f)
}

/// A vertical table cell or caption with the edges `e`: of border-box height `inline` when
/// its container imposes one (else its own or its fit-content height), and width `block`.
pub(crate) fn layout_cell<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, inline: Option<f32>, block: Option<f32>,
    e: BoxEdges) -> Option<Frag<'a>> {
    let cb = Cb { w: None, h: inline.map(|h| (h - e.pb_height()).max(0.0)), parallel: false };
    let fill = inline.map_or(Fill::Fit(ctx.viewport.height), Fill::Forced);
    let enclosing_clamp = ctx.clamp;
    ctx.clamp = Default::default();
    let frag = layout_vertical(ctx, b, cb, block.map(|w| (w, true)), fill, e, true, None, None);
    ctx.clamp = enclosing_clamp;
    frag
}

/// A vertical box's lines in line-breaker coordinates, before they become columns.
struct VerticalLines<'a> {
    lines: Vec<FragLine>,
    children: Vec<Frag<'a>>,
    /// The line-breaker border box of each atomic child, which keeps its physical size.
    atoms: Vec<Option<Rect>>,
    abs: Vec<AbsPending<'a>>,
    /// Out-of-flow boxes a clamp hoisted out of atoms it hid, in the atom's own coordinates, with
    /// the logical line and rectangle the atom had: they move with its projected origin.
    escaped: Vec<(AbsPending<'a>, Rect, Rect)>,
    /// The block extent of the lines.
    extent: f32,
    /// Block end of the lowest float beside them, which a block formatting context contains.
    float_end: f32,
    /// The text runs that end in a tab stop, from [`crate::writing_flex_pos::tab_runs`].
    tabs: Option<crate::writing_flex_pos::TabRuns>,
}

/// Breaks the inline content of `b` at its physical height `inline`. Text, inline boxes
/// and out-of-flow anchors come from the real box when it has no atomic inline. Otherwise
/// the line breaker runs over the measurement view, where each atom advances by its
/// physical height; the real atoms are then laid out with their real constraints and
/// matched to the view by source order. `None` when an atom has no definite size.
fn vertical_lines<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, inline: f32, block: Option<f32>,
    shared: Option<(&mut FloatContext, Point)>) -> Option<VerticalLines<'a>> {
    use crate::box_tree::InlineItem as I;
    let mut local = FloatContext::default();
    let (placed, origin) = shared.unwrap_or((&mut local, Point::ZERO));
    if !b.inline.iter().any(|i| matches!(i, I::Atomic(_) | I::Float(_))) {
        return Some(plain_lines(ctx, b, inline, block, placed, origin));
    }
    // Each atom is laid out once as its real box, exactly as the intrinsic pass measures it; the
    // line breaker takes its size and exported baseline, and the layout is then placed as is.
    let (sized, frags) = crate::writing_flex_pos::lay_out_atoms(ctx, b, Some(inline), block, false);
    let mut laid_out: std::collections::HashMap<u32, Frag<'a>> = frags.into_iter().map(|f| (f.order, f)).collect();
    let view = match crate::writing_flex_pos::inline_measurement_box(ctx, b, Some(inline), block, true, &sized) {
        Some(view) => view,
        None => sized_float_view(ctx, b, inline, block, &sized, &mut laid_out)?,
    };
    let first = placed.shelves.len();
    placed.project_shapes(b, &view, inline);
    let measured = crate::ifc::layout_inline(ctx, &view, inline, None, placed, origin);
    let extent = measured.height;
    let float_end = (placed.clear_y_from(makepad_web_css::Clear::Both, first) - origin.y).max(0.0);
    let mut real = std::collections::HashMap::new();
    let mut floats = std::collections::HashMap::new();
    for item in &b.inline {
        match item {
            I::Atomic(child) | I::OutOfFlow(child) => { real.insert(child.order, child); }
            I::Float(child) => { floats.insert(child.order, child); }
            _ => {}
        }
    }
    let mut children = Vec::with_capacity(measured.children.len());
    let mut atoms = Vec::with_capacity(measured.children.len());
    for c in &measured.children {
        if c.content == PaintContent::Inline {
            let mut f = Frag::bare(c.id, c.order, c.style.clone());
            f.content = PaintContent::Inline;
            (f.pos, f.size, f.margin, f.border, f.padding) = (c.pos, c.size, c.margin, c.border, c.padding);
            (f.inline_parent, f.hung_inline_max_right) = (c.inline_parent, c.hung_inline_max_right);
            children.push(f);
            atoms.push(None);
            continue;
        }
        // A float stood in the view at its definite size: its real box is laid out once here, as
        // an atom is, and projection moves it by its line-breaker rectangle.
        let mut f = match laid_out.remove(&c.order) {
            Some(f) => f,
            None => {
                let child: &'a BoxNode<'a> = floats.get(&c.order)?;
                let e = box_edges(&child.style, inline);
                let cst = Constraint { cb_width: block.unwrap_or(ctx.viewport.width), cb_height: Some(inline), width: WidthMode::FitContent,
                    forced_height: None, independent: true };
                crate::bfc::layout_atom_box(ctx, child, &cst, e, block.is_some())
            }
        };
        f.inline_parent = c.inline_parent;
        atoms.push(Some(Rect::new(c.pos.x, c.pos.y, f.size.height, f.size.width)));
        children.push(f);
    }
    let mut abs = Vec::with_capacity(measured.abs.len());
    for p in &measured.abs {
        let mut q = AbsPending::new(real.get(&p.b.order)?, p.static_pos);
        (q.rtl_static, q.inline_owner, q.stacking_parent_order) = (p.rtl_static, p.inline_owner, p.stacking_parent_order);
        (q.flex_order, q.inherited_opacity, q.static_align) = (p.flex_order, p.inherited_opacity, p.static_align);
        abs.push(q);
    }
    let tabs = crate::writing_flex_pos::tab_runs(ctx, b, &view, &measured.lines, inline, block, &sized);
    Some(VerticalLines { lines: measured.lines, children, atoms, abs, escaped: Vec::new(), extent, float_end, tabs })
}

/// The measurement view of `b` when one of its floats has a content-based size, which the view
/// cannot read from styles: each float is laid out once here, exactly as the line pass would lay
/// it out, keeps that fragment in `laid_out`, and stands in the view at its used content size.
/// Every other item reaches the view as it would from `b` itself; an atom's own subtree matters
/// to the view only through `sized` and whether it is empty. `None` when the view still has an
/// atom of no definite size.
fn sized_float_view<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, inline: f32, block: Option<f32>,
    sized: &[crate::writing_flex_pos::LaidOutAtom], laid_out: &mut std::collections::HashMap<u32, Frag<'a>>) -> Option<BoxNode<'a>> {
    use InlineItem as I;
    // A shallow copy of `child` under `style`, as empty as the child itself.
    let stand_in = |child: &BoxNode<'a>, style: std::sync::Arc<makepad_web_css::ComputedStyle>| {
        let mut s = BoxNode::new(BoxKind::Block, style.clone(), child.id, child.order, child.inline_level);
        (s.static_inline, s.inline_cb) = (child.static_inline, child.inline_cb);
        if !matches!(child.kind, BoxKind::Block) || !child.inline.is_empty() || !child.children.is_empty() {
            s.children.push(BoxNode::new(BoxKind::Block, style, None, child.order, false));
        }
        s
    };
    let mut src = BoxNode::new(BoxKind::Block, b.style.clone(), b.id, b.order, b.inline_level);
    (src.inline_content, src.first_formatted_line, src.anon_ellipsize) = (true, b.first_formatted_line, b.anon_ellipsize);
    for item in &b.inline {
        src.inline.push(match item {
            I::Text { text, style, node, decoration } => I::Text { text, style: style.clone(), node: *node, decoration: *decoration },
            I::Open { style, node, order } => I::Open { style: style.clone(), node: *node, order: *order },
            I::Close => I::Close,
            I::Break(clear) => I::Break(*clear),
            I::Atomic(child) => I::Atomic(stand_in(child, child.style.clone())),
            I::OutOfFlow(child) => I::OutOfFlow(stand_in(child, child.style.clone())),
            I::Float(child) => {
                let e = box_edges(&child.style, inline);
                let cst = Constraint { cb_width: block.unwrap_or(ctx.viewport.width), cb_height: Some(inline), width: WidthMode::FitContent,
                    forced_height: None, independent: true };
                let f = crate::bfc::layout_atom_box(ctx, child, &cst, e, block.is_some());
                let mut style = (*child.style).clone();
                let p = &mut style.box_style;
                p.limits_mut().box_sizing = makepad_web_css::BoxSizing::ContentBox;
                p.width = LengthOrAuto::px((f.size.width - e.pb_width()).max(0.0));
                p.height = LengthOrAuto::px((f.size.height - e.pb_height()).max(0.0));
                (p.limits_mut().min_width, p.limits_mut().min_height, p.limits_mut().max_width, p.limits_mut().max_height) = (LengthOrAuto::Auto, LengthOrAuto::Auto, LengthOrAuto::Auto, LengthOrAuto::Auto);
                laid_out.insert(f.order, f);
                I::Float(BoxNode::new(BoxKind::Block, style.into(), child.id, child.order, child.inline_level))
            }
        });
    }
    crate::writing_flex_pos::inline_measurement_box(ctx, &src, Some(inline), block, true, sized)
}

/// The lines of `b` broken over the real box: an atom, if any, advances by its line-breaker width.
fn plain_lines<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, inline: f32, block: Option<f32>,
    floats: &mut FloatContext, origin: Point) -> VerticalLines<'a> {
    let inner = crate::ifc::layout_inline(ctx, b, inline, None, floats, origin);
    let atoms = inner.children.iter()
        .map(|c| (c.content != PaintContent::Inline).then(|| Rect::new(c.pos.x, c.pos.y, c.size.width, c.size.height))).collect();
    let tabs = crate::writing_flex_pos::tab_runs(ctx, b, b, &inner.lines, inline, block, &[]);
    VerticalLines { lines: inner.lines, children: inner.children, atoms, abs: inner.abs, escaped: Vec::new(), extent: inner.height, float_end: 0.0, tabs }
}

/// Lays `b`'s inline content out in `f` as the vertical BFC does ([`vertical_lines`], then
/// [`place_lines`]) at the content box's inline size `inline` and block size `block`, or the lines'
/// own extent when `block` is `None`, which it returns. The multicol fragmenter projects with
/// this, so an atom advances a column by its physical height in either. When an atom has no
/// definite size the lines break over the real box. Also returns the first and last lines'
/// baselines before projection.
pub(crate) fn column_lines<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, f: &mut Frag<'a>, inline: f32, block: Option<f32>)
    -> (f32, Option<f32>, Option<f32>) {
    let lines = vertical_lines(ctx, b, inline, block, None)
        .unwrap_or_else(|| plain_lines(ctx, b, inline, block, &mut FloatContext::default(), Point::ZERO));
    let (first, last) = (lines.lines.first().map(|l| l.baseline), lines.lines.last().map(|l| l.baseline));
    let block = block.unwrap_or(lines.extent);
    let origin = Point::new(f.border.left + f.padding.left, f.border.top + f.padding.top);
    place_lines(ctx, f, lines, VerticalLineMap { ws: b.style.inherited.writing_space(), origin, inline, block });
    (block, first, last)
}

/// Places `lines` as physical columns in `f`: line boxes, text runs, inline box fragments,
/// atoms and static anchors move together through one [`VerticalLineMap`].
fn place_lines<'a>(ctx: &mut Ctx, f: &mut Frag<'a>, mut lines: VerticalLines<'a>, map: VerticalLineMap) {
    let tabs = lines.tabs.take().unwrap_or_default();
    // An inline box with no piece on any line keeps an empty box at its mapped position.
    for c in lines.children.iter_mut().filter(|c| c.content == PaintContent::Inline) {
        let r = map.rect(Rect::new(c.pos.x, c.pos.y, 0.0, 0.0), Rect::new(c.pos.x, c.pos.y, 0.0, 0.0));
        (c.pos, c.size) = (Point::new(r.x, r.y), Size::ZERO);
    }
    let baselines = project_lines(ctx, &mut lines.lines, &mut lines.children, &lines.atoms, &f.style, &map, &tabs);
    for p in &mut lines.abs {
        // A static anchor sits on its line's block-start edge, at the visual pen. Its
        // static-position rectangle (CSS Position 3 §4) is resolved here, before it bubbles: an
        // inline box starts at the pen in its own inline direction; a hypothetical block starts
        // the next line and spans the content box's inline extent.
        p.static_pos = Point::new(map.block_edge(p.static_pos.y), map.pen(p.static_pos.x));
        // Explicit self-alignment applies in either rectangle; the start sides are the fallback.
        let (rect, fy) = if p.b.static_inline {
            (Rect::new(p.static_pos.x, p.static_pos.y, 0.0, 0.0), p.rtl_static != (map.ws.mode == WritingMode::SidewaysLr))
        } else {
            (Rect::new(p.static_pos.x, map.origin.y, 0.0, map.inline), start_at_max(map.ws, false))
        };
        let (style, item) = (&p.b.style.box_style, p.b.style.inherited.writing_space());
        let factor = |vertical| crate::align_util::abspos_self_in_cb(style, item, map.ws, vertical);
        let (x, safe_x) = factor(false).unwrap_or((u8::from(start_at_max(map.ws, true)) as f32, None));
        let (y, safe_y) = factor(true).unwrap_or((u8::from(fy) as f32, None));
        p.static_align = Some(StaticAlign { rect, x, y, safe_x, safe_y, align_in_cb: false });
    }
    f.lines = lines.lines;
    f.children = lines.children;
    f.abs = lines.abs;
    for (mut p, line, r) in lines.escaped {
        let placed = map.rect(line, r);
        crate::line_clamp_prune::shift_abs(&mut p, Point::new(placed.x, placed.y));
        f.abs.push(p);
    }
    f.vertical_baselines = baselines;
}

/// Moves a laid-out box's lines, children and pending abspos boxes along x.
fn shift_x(f: &mut Frag<'_>, dx: f32) {
    if let Some(set) = &mut f.vertical_baselines {
        (set.first, set.last) = (set.first + dx, set.last + dx);
    }
    for line in &mut f.lines {
        line.rect.x += dx;
        for item in &mut line.items {
            match item {
                FragItem::Text(t) => t.rect.x += dx,
                FragItem::InlineBox { rect, .. } => rect.x += dx,
                FragItem::Atomic { .. } => {}
            }
        }
    }
    for child in &mut f.children {
        child.pos.x += dx;
    }
    for a in &mut f.abs {
        a.static_pos.x += dx;
        if let Some(sa) = &mut a.static_align {
            sa.rect.x += dx;
        }
    }
    if let Some(m) = &mut f.marker {
        m.rect.x += dx;
    }
    if let Some((_, r)) = &mut f.marker_image {
        r.x += dx;
    }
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
    /// Block end of the lowest float, which a block formatting context contains.
    float_end: f32,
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
    stack_children(ctx, b, stacked(b), crate::margin_trim::block_trim(b), h, w, collapse)
}

pub(super) fn vertical_row<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, children: &'a [BoxNode<'a>],
    trim: crate::margin_trim::BlockTrim, h: f32, w: Option<f32>) -> Frag<'a> {
    let flow = stack_children(ctx, b, children.iter(), trim, h, w, (false, false));
    let mut f = Frag::bare(None, b.order, std::sync::Arc::new(b.style.anonymous_block()));
    f.size = Size::new(flow.extent, h);
    f.children = flow.children;
    f.abs = flow.abs;
    let rl = b.style.inherited.writing_mode().is_block_rtl();
    for (child, start) in f.children.iter_mut().zip(flow.offsets) {
        child.pos.x = if rl { flow.extent - start - child.size.width } else { start };
    }
    for (p, start) in f.abs.iter_mut().zip(flow.abs_offsets) {
        p.static_pos.x = if rl { flow.extent - start } else { start };
    }
    f
}

fn stack_children<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, children: impl Iterator<Item = &'a BoxNode<'a>> + Clone,
    trim: crate::margin_trim::BlockTrim, h: f32, w: Option<f32>, collapse: (bool, bool)) -> Flow<'a> {
    let ws = b.style.inherited.writing_space();
    let rl = ws.mode.is_block_rtl();
    let inline_rev = start_at_max(ws, false);
    let mut flow = Flow {
        children: Vec::new(), offsets: Vec::new(), abs: Vec::new(), abs_offsets: Vec::new(),
        extent: 0.0, float_end: 0.0, start: Collapse::default(), end: Collapse::default(), through: true,
    };
    let mut off = 0.0f32;
    let mut pending = Collapse::default();
    let mut at_start = true;
    // Floats are placed with x from line-left, which `sideways-lr` has at the bottom,
    // and y along the block axis.
    let mut floats = FloatContext::default();
    let line_left_bottom = ws.mode == WritingMode::SidewaysLr;
    // `margin-trim` (CSS Box 4 §3) drops the margins adjoining the block
    // edges; trailing self-collapsing children then sit at the end edge.
    let mut trailing = 0;
    let has_multicol = children.clone().any(crate::multicol::is_multicol);
    for child in children {
        if child.is_out_of_flow() {
            let mut p = AbsPending::new(child, Point::new(0.0, if inline_rev { h } else { 0.0 }));
            p.rtl_static = inline_rev;
            flow.abs.push(p);
            flow.abs_offsets.push(off + pending.value());
            continue;
        }
        let e = box_edges(&child.style, h);
        let (bstart, bend) = block_margins(&e, rl);
        let justify = if child.is_float() { BlockJustify::Normal } else { crate::align_util::block_justify_self(child, b) };
        // Inline-axis position: auto margins share the free space, else the
        // box sits at the inline-start edge (CSS 2.1 §10.3.3 along y).
        let place = |room: f32, size: f32| {
            let free = room - size - e.margin.vertical();
            if let BlockJustify::Align(factor, safe) = justify {
                e.margin.top + crate::align_util::block_justify_offset(free, e.auto[0], e.auto[2], factor, safe)
            } else if free > 0.0 && (e.auto[0] || e.auto[2]) {
                match (e.auto[0], e.auto[2]) {
                    (true, true) => free / 2.0,
                    (true, false) => free + e.margin.top,
                    _ => e.margin.top,
                }
            } else if inline_rev {
                room - size - e.margin.bottom
            } else {
                e.margin.top
            }
        };
        // A change of writing mode establishes a formatting context. Its external
        // margins follow the parent's block direction, even on parallel axes.
        let new_flow = child.style.inherited.writing_mode() != ws.mode;
        // Clearance only considers floats which precede the child.
        let cleared = floats.clear_y(child.style.box_style.clear);
        // A parallel block's lines share its parent's float exclusions. The
        // line breaker takes the child's content origin in logical BFC axes.
        let shared = if child.inline_content && !new_flow && handles(child) && !independent_box(child)
            && (!floats.shelves.is_empty() || child.inline.iter().any(|i| matches!(i, InlineItem::Float(_)))) {
            let cb = Cb { w, h: Some(h), parallel: true };
            let fill = if matches!(justify, BlockJustify::Align(..)) { Fill::Fit(h) } else { Fill::Stretch(h) };
            let inline = inline_size(ctx, child, cb, fill, &e, content_width(child, cb, None, &e).1);
            let height = inline + e.pb_height();
            let top = place(h, height) + e.border.top + e.padding.top;
            let x = if line_left_bottom { h - top - inline } else { top };
            let start = if trim.start && at_start { 0. } else { bstart };
            let margin = if at_start && collapse.0 { 0. } else { pending.join(Collapse::of(start)).value() };
            let edge = (off + margin).max(cleared);
            let y = edge + if rl { e.border.right + e.padding.right } else { e.border.left + e.padding.left };
            layout_vertical(ctx, child, cb, None, Fill::Forced(height), e, false, None, Some((&mut floats, Point::new(x, y))))
        } else { None };
        let (mut f, vertical_flow) = shared.map(|f| (f, true))
            .unwrap_or_else(|| layout_child(ctx, child, h, w, e, new_flow, justify));
        let parallel = vertical_flow && !new_flow;
        if has_multicol && child.id.is_none() && child.inline_content && !child.inline.iter().any(|item|
            matches!(item, crate::box_tree::InlineItem::OutOfFlow(_) | crate::box_tree::InlineItem::Atomic(_)
                | crate::box_tree::InlineItem::Float(_)))
        {
            crate::multicol_frag::vertical_inline(ctx, child, &mut f, false);
        }
        f.pos = Point::new(0.0, place(h, f.size.height));
        if child.is_float() {
            // Floats leave the flow and stack beside each other from the current block offset.
            let side = child.style.box_style.float;
            let along = (f.size.height + e.margin.vertical()).max(0.0);
            let across = (f.size.width + bstart + bend).max(0.0);
            let mut at = (off + pending.value())
                .max(floats.last_top)
                .max(cleared);
            let x = floats.place_float(side, Point::ZERO, &mut at, across, h, along, along);
            floats.add(side, Rect::new(x, at, along, across));
            f.pos.y = e.margin.top + if line_left_bottom { h - x - along } else { x };
            flow.offsets.push(at + bstart);
            flow.children.push(f);
            continue;
        }
        let (mut ms, mut me) = if parallel { (f.mt, f.mb) } else { (Collapse::of(bstart), Collapse::of(bend)) };
        if let Some((start, end)) = child.style.box_style.block_step_margins(f.size.width, bstart, bend) {
            (f.margin.left, f.margin.right) = if rl { (end, start) } else { (start, end) };
            (ms, me) = (Collapse::of(start), Collapse::of(end));
            f.collapse_through = false;
        }
        let clears = cleared > off + pending.join(ms).value();
        let through = parallel && f.collapse_through && !clears;
        if trim.start && at_start {
            ms = Collapse::default();
            trim_block_margin(&mut f, rl);
            if through {
                me = ms;
                trim_block_margin(&mut f, !rl);
            }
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
        if clears && f.collapse_through && parallel {
            // Its border edge clears the floats; its margins, still adjoining,
            // collapse with what follows from there (CSS 2.1 §9.5.2).
            at_start = false;
            trailing = 0;
            flow.offsets.push(cleared);
            off = cleared - ms.value();
            pending = ms.join(me);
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
        off = off.max(cleared);
        // A formatting context root's border box stays clear of the floats beside
        // it (CSS 2.1 §9.5): in the room they leave along the line, or past them.
        let root = !parallel || crate::bfc::independent_box(child);
        if root && !floats.shelves.is_empty() {
            // An automatic inline size fills only that room, so any room takes it.
            let auto = child.style.box_style.height.is_auto();
            let need = e.margin.vertical() + if auto { 1.0 } else { f.size.height };
            let (left, room) = floats.fit(Point::ZERO, &mut off, f.size.width, h, need);
            if room < h {
                if auto && room < f.size.height + e.margin.vertical() {
                    f = layout_child(ctx, child, room, w, e, new_flow, justify).0;
                }
                let top = if line_left_bottom { h - left - room } else { left };
                f.pos.y = top + place(room, f.size.height);
            }
        }
        flow.offsets.push(off);
        off += f.size.width;
        pending = me;
        flow.children.push(f);
    }
    if trim.end {
        pending = Collapse::default();
        if at_start { flow.start = pending }
        for (i, f) in flow.children.iter_mut().enumerate().rev() {
            if f.style.box_style.float == Float::None {
                trim_block_margin(f, !rl);
                if trailing == 0 { break }
                trim_block_margin(f, rl);
                flow.offsets[i] = off;
                trailing -= 1;
            }
        }
    }
    if !(at_start && collapse.0) {
        if collapse.1 { flow.end = pending } else { off += pending.value() }
    }
    flow.float_end = floats.clear_y(makepad_web_css::Clear::Both).max(0.0);
    flow.extent = off.max(0.0);
    flow.through = at_start;
    flow
}

fn trim_block_margin(f: &mut Frag<'_>, right: bool) {
    let (margin, trimmed) = if right {
        (&mut f.margin.right, &mut f.trimmed_margins.right)
    } else {
        (&mut f.margin.left, &mut f.trimmed_margins.left)
    };
    if *margin != 0.0 { *trimmed = std::mem::take(margin) }
}

/// Lays out one in-flow child of a vertical block container whose content
/// box is `h` tall and, when definite, `w` wide. True when this module laid
/// it out in the same flow: its `mt`/`mb` are then block-start and -end.
/// `justify` sizes an automatic inline size as fit-content when it aligns the box, and
/// stretches an orthogonal box when it is an explicit `stretch`.
pub(super) fn layout_child<'a>(ctx: &mut Ctx, child: &'a BoxNode<'a>, h: f32, w: Option<f32>,
    e: BoxEdges, force_bfc: bool, justify: BlockJustify) -> (Frag<'a>, bool) {
    let fit = matches!(justify, BlockJustify::Align(..));
    let cs = &child.style.box_style;
    let cb = Cb { w, h: Some(h), parallel: true };
    let float = child.is_float();
    if handles(child) {
        let fill = if float || fit { Fill::Fit(h) } else { Fill::Stretch(h) };
        if let Some(f) = layout_vertical(ctx, child, cb, None, fill, e, force_bfc, None, None) {
            return (f, true);
        }
    }
    // A vertical box of another kind fills the inline size like a block; an
    // orthogonal (horizontal) box shrinks to fit the space the initial
    // containing block gives when this box's width is indefinite (§7.3).
    let stretch = (vertical(child) || justify == BlockJustify::Stretch) && !float && !fit && cs.height.is_auto()
        && !matches!(child.kind, BoxKind::Replaced(_) | BoxKind::Table)
        && !e.auto[0] && !e.auto[2];
    let forced_height = stretch.then(|| {
        let pb = e.pb_height();
        let (lo, hi) = min_max(&cs.limits.min_height, &cs.limits.max_height, Some(h), pb, cs.limits.box_sizing);
        clamp(h - e.margin.vertical() - pb, lo, hi) + pb
    });
    // A percentage block size in an indefinite parallel flow resolves as auto.
    // The orthogonal viewport fallback below is not its percentage basis.
    let width = if w.is_none() && vertical(child) && cs.width.has_percent() {
        match child.kind {
            BoxKind::Replaced(_) => WidthMode::Forced(crate::bfc::replaced_used_size(ctx, child, None, Some(h)).width + e.pb_width()),
            BoxKind::Fieldset => WidthMode::Forced(crate::fieldset::intrinsic_fieldset_with_height(ctx, child, forced_height.map(|v| v - e.pb_height())).1 + e.pb_width()),
            _ => {
                let inline = content_size(&cs.height, Some(h), e.pb_height(), cs.limits.box_sizing)
                    .or_else(|| forced_height.map(|v| v - e.pb_height()));
                if let Some((r, inline)) = cs.limits.aspect_ratio.effective(None).zip(inline) {
                    let (lo, hi) = min_max(&cs.limits.min_width, &cs.limits.max_width, None, e.pb_width(), cs.limits.box_sizing);
                    let width = crate::bfc::ratio_w(inline, r, e.pb_width(), e.pb_height(), crate::bfc::ratio_box(cs));
                    WidthMode::Forced(clamp(width, lo, hi) + e.pb_width())
                } else {
                    WidthMode::FitContent
                }
            }
        }
    } else { WidthMode::FitContent };
    let c = Constraint {
        cb_width: w.unwrap_or(ctx.viewport.width), cb_height: Some(h), width,
        forced_height, independent: true,
    };
    (layout_box_in_bfc(ctx, child, &c, &mut FloatContext::default(), Point::ZERO, e, false, false, (0.0, Collapse::default(), 0)), false)
}
