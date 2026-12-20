#![forbid(unsafe_code)]
//! Grid baseline groups use physical alignment edges, including when first
//! and last baselines in opposite writing modes share a track.
use super::Grid;
use crate::grid_size::{Maximum, Minimum};
use crate::align_util::{ContentKw, SelfKw};
use crate::paintable::{Frag, FragItem};
use crate::writing_flex_pos::FlexAxes;
use makepad_web_css::Direction;
use crate::writing_flex_pos::{item_cross_baseline, VerticalItem};
use std::ops::Range;

/// `Some(last)` for an item whose `align-content` shares a baseline (CSS Align
/// 3 §9.3). It joins the self-alignment groups along its own block axis; a
/// self-aligned baseline on that axis takes precedence.
pub(crate) fn content_mode(
    node: &crate::box_tree::BoxNode<'_>, container: &makepad_web_css::BoxStyle, grid_vertical: bool,
) -> Option<bool> {
    let s = &node.style.box_style;
    let last = match crate::align_util::align_content(s).kw {
        ContentKw::FirstBaseline => false,
        ContentKw::LastBaseline => true,
        _ => return None,
    };
    let own = if is_vertical(node) == grid_vertical {
        crate::align_util::resolve_align_self(s, container)
    } else {
        crate::align_util::resolve_justify_self(s, container)
    };
    let shares = !matches!(own.kw, SelfKw::FirstBaseline | SelfKw::LastBaseline)
        && !matches!(node.kind, crate::box_tree::BoxKind::Replaced(_))
        && !crate::grid_subgrid::is_subgrid(node)
        && super::lanes::axis(container).is_none();
    shares.then_some(last)
}

/// The item's block axis is physical x.
pub(crate) fn is_vertical(node: &crate::box_tree::BoxNode<'_>) -> bool {
    node.style.inherited.writing_space().inline_is_y()
}

/// The column baseline an item of a horizontal grid shares: from `justify-self`,
/// or from the `align-content` of an orthogonal item.
pub(crate) fn inline_mode(it: &crate::grid_place::Item<'_>) -> Option<bool> {
    it.inline_baseline.or_else(|| it.content_baseline.filter(|_| is_vertical(it.node)))
}

/// Adds a content-baseline shim as padding on the left/top (`high`: right/bottom)
/// side. A box whose size follows its content (`grow`) gets larger; in a box of a
/// fixed size the contents move away from that side.
pub(crate) fn pad(f: &mut Frag<'_>, shim: f32, x: bool, high: bool, grow: bool) {
    let side = match (x, high) {
        (true, false) => &mut f.padding.left,
        (true, true) => &mut f.padding.right,
        (false, false) => &mut f.padding.top,
        (false, true) => &mut f.padding.bottom,
    };
    *side += shim;
    if grow {
        if x { f.size.width += shim; } else { f.size.height += shim; }
    }
    let by = if !high { shim } else if grow { 0.0 } else { -shim };
    if by == 0.0 {
        return;
    }
    let (dx, dy) = if x { (by, 0.0) } else { (0.0, by) };
    let moved = |r: &mut makepad_web_types::Rect| { r.x += dx; r.y += dy; };
    for child in &mut f.children {
        child.pos.x += dx;
        child.pos.y += dy;
    }
    for a in &mut f.abs {
        a.static_pos.x += dx;
        a.static_pos.y += dy;
        if let Some(sa) = &mut a.static_align { moved(&mut sa.rect); }
    }
    for line in &mut f.lines {
        moved(&mut line.rect);
        line.baseline += dy;
        for item in &mut line.items {
            match item {
                FragItem::Text(t) => moved(&mut t.rect),
                FragItem::InlineBox { rect, .. } => moved(rect),
                FragItem::Atomic { .. } => {}
            }
        }
    }
    if let Some(m) = &mut f.marker { moved(&mut m.rect); }
    if let Some((_, r)) = &mut f.marker_image { moved(r); }
    if let Some(set) = &mut f.vertical_baselines {
        (set.first, set.last) = (set.first + dx, set.last + dx);
    }
    f.first_baseline = f.first_baseline.map(|v| v + dy);
    f.last_baseline = f.last_baseline.map(|v| v + dy);
}

/// Ignore auto margins and cyclic percentage sizes when collecting and
/// applying a baseline in an intrinsically sized track.
pub(crate) fn participates(
    it: &crate::grid_place::Item<'_>, tracks: &[crate::grid_size::Track],
    edges: &crate::sizing::BoxEdges, physical_x: bool,
) -> bool {
    let bs = &it.node.style.box_style;
    let (a, b, sizes) = if physical_x {
        (3, 1, [&bs.width, &bs.limits.min_width, &bs.limits.max_width])
    } else {
        (0, 2, [&bs.height, &bs.limits.min_height, &bs.limits.max_height])
    };
    !edges.auto[a] && !edges.auto[b] && (!sizes.iter().any(|s| s.has_percent())
        || tracks.iter().all(|t| t.min == Minimum::Fixed && t.max == Maximum::Fixed))
}

/// The row baseline in horizontal line layout. An orthogonal item synthesizes
/// this baseline at its border-box under edge. Scrollable overflow clips it.
pub(crate) fn row_baseline(f: &Frag<'_>, last: bool) -> f32 {
    if f.style.inherited.writing_space().inline_is_y() {
        return f.size.height;
    }
    let baseline = if last { f.last_baseline } else { f.first_baseline }.unwrap_or(f.size.height);
    if f.style.box_style.is_scroll_container() { baseline.clamp(0.0, f.size.height) } else { baseline }
}

/// An edge-aligned atomic box can enlarge a vertical line beyond its font strut.
fn atomic_strut_offset(ctx: &mut crate::bfc::Ctx, f: &Frag<'_>, last: bool) -> f32 {
    use makepad_web_css::{PropId, VerticalAlign, WritingMode};
    if matches!(f.style.inherited.writing_mode(), WritingMode::SidewaysRl | WritingMode::SidewaysLr)
        || f.style.inherited.ext.as_ref().and_then(|e| e.extra(PropId::TextOrientation)) == Some("sideways") { return 0.0; }
    let Some(line) = (if last { f.lines.last() } else { f.lines.first() }) else { return 0.0; };
    let mut edge = None;
    let mut thickness = 0.0f32;
    for item in &line.items {
        let crate::paintable::FragItem::Atomic { child } = item else { return 0.0; };
        let f = &f.children[*child];
        let align = f.style.box_style.misc.vertical_align;
        if !matches!(align, VerticalAlign::Top | VerticalAlign::Bottom) || edge.is_some_and(|e| e != align) { return 0.0; }
        edge = Some(align);
        thickness = thickness.max(f.size.width + f.margin.horizontal());
    }
    let Some(edge) = edge else { return 0.0; };
    let font = crate::inline_segs::font_info(ctx, &f.style);
    let offset = (thickness - font.above - font.below).max(0.0) * 0.5;
    if edge == VerticalAlign::Top { offset } else { -offset }
}

/// Logical alignment edge and distance from that margin edge, for a column
/// baseline in a horizontal grid. Orthogonal items supply a natural baseline.
pub(crate) fn inline_metric(
    ctx: &mut crate::bfc::Ctx, g: &Grid<'_>, it: &crate::grid_place::Item<'_>, span: &Range<usize>,
    e: &crate::sizing::BoxEdges, width: f32, frag: Option<&Frag<'_>>, measured: Option<VerticalItem>,
) -> Option<(usize, bool, f32)> {
    let last = inline_mode(it)?;
    if crate::grid_subgrid::template(it.node, 0).is_some() || !participates(it, &g.tracks[0][span.clone()], e, true) {
        return None;
    }
    let ws = it.node.style.inherited.writing_space();
    let (right, baseline) = if ws.inline_is_y() {
        let f = frag?;
        let measured = measured.or_else(|| {
            let h = (f.size.height - f.border.vertical() - f.padding.vertical()).max(0.0);
            let stretch = f.definite_height.then_some(h);
            VerticalItem::measure(ctx, it.node, e, stretch, stretch.unwrap_or(f32::INFINITY), stretch)
        });
        let axes = FlexAxes { ws, main_x: false, reverse: false, wrap_reverse: false };
        let (pos, high) = item_cross_baseline(f, Some(it.node), measured, axes, !last);
        // With no baseline to export, synthesize at the horizontal grid's line-under edge.
        let pos = if f.lines.is_empty() && f.children.is_empty() {
            if ws.mode == makepad_web_css::WritingMode::SidewaysLr { width } else { 0.0 }
        } else { pos + atomic_strut_offset(ctx, f, last) };
        (high, pos)
    } else {
        (g.rtl ^ last, if ws.dir == Direction::Rtl { width } else { 0.0 })
    };
    let end = g.rtl ^ right;
    let metric = if right { e.margin.right + width - baseline } else { e.margin.left + baseline };
    Some((if end { span.end - 1 } else { span.start }, end, metric))
}
