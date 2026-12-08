//! Axis projection for flex and positioned layout. Fragments and constraints
//! use physical coordinates; flex distribution runs from main/cross start.

use crate::bfc::{clamp, content_size, layout_box, layout_box_intrinsic_height, min_max, BoxEdges, Constraint, Ctx, WidthMode};
use crate::box_tree::{BoxKind, BoxNode, InlineItem};
use crate::floats::FloatContext;
use crate::paintable::Frag;
use makepad_web_css::{ComputedStyle, Direction, FlexWrap, LengthOrAuto, PropId, WritingMode, WritingSpace};
use makepad_web_types::Point;

/// The writing space block and inline flow layout used for this box. The
/// BFC and IFC build horizontal lines only, so their fragments keep the
/// horizontal-tb axes with the box's direction whatever its writing mode;
/// flex, grid and positioned layout follow the full writing space.
pub(crate) fn line_flow(style: &makepad_web_css::InheritedStyle) -> WritingSpace {
    WritingSpace::new(WritingMode::HorizontalTb, style.direction)
}

/// Whether flow starts at the larger physical coordinate on this axis.
pub(crate) fn start_at_max(ws: WritingSpace, x: bool) -> bool {
    if x == ws.inline_is_y() {
        ws.mode.is_block_rtl()
    } else {
        ws.mode.is_inline_reversed(ws.dir)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FlexAxes {
    pub ws: WritingSpace,
    pub main_x: bool,
    pub reverse: bool,
    pub wrap_reverse: bool,
}

impl FlexAxes {
    pub fn new(style: &ComputedStyle) -> Self {
        let ws = style.inherited.writing_space();
        let bs = &style.box_style;
        Self {
            ws,
            main_x: bs.flex_direction.is_row() ^ ws.inline_is_y(),
            reverse: bs.flex_direction.is_reverse(),
            wrap_reverse: bs.flex_wrap == FlexWrap::WrapReverse,
        }
    }

    pub fn main_flip(self) -> bool {
        self.reverse ^ start_at_max(self.ws, self.main_x)
    }

    pub fn cross_flip(self) -> bool {
        self.wrap_reverse ^ start_at_max(self.ws, !self.main_x)
    }

    pub fn point(self, main: f32, cross: f32) -> Point {
        if self.main_x { Point::new(main, cross) } else { Point::new(cross, main) }
    }
}

/// Physical side selected by 'left' on a justification axis. On the inline
/// axis it is line-left even when that axis is vertical (CSS Align §4.1).
pub(crate) fn left_at_max(ws: WritingSpace, x: bool) -> bool {
    !x && ws.inline_is_y() && ws.mode.is_inline_reversed(Direction::Ltr)
}

/// The IFC measures line advances along its inline axis and line thicknesses
/// along its block axis. In a vertical flex item these are heights and widths,
/// respectively. Keep the line metrics at the measured inline size so an item
/// that flexes to a different height can wrap again before cross sizing.
#[derive(Clone, Copy)]
pub(crate) struct VerticalItem {
    pub min_inline: f32,
    pub max_inline: f32,
    inline: f32,
    pub block: f32,
    block_override: Option<f32>,
    first_baseline: Option<f32>,
    last_baseline: Option<f32>,
}

/// Position of a vertical line's alignment baseline measured from block-start.
fn line_baseline(line: &crate::paintable::FragLine, style: &ComputedStyle) -> f32 {
    let ws = style.inherited.writing_space();
    if matches!(ws.mode, WritingMode::SidewaysRl | WritingMode::SidewaysLr)
        || style.inherited.ext.as_ref().and_then(|e| e.extra(PropId::TextOrientation)) == Some("sideways") {
        if ws.mode == WritingMode::VerticalLr {
            // The alphabetic line-under edge is physically left in vertical-lr.
            line.rect.y + line.rect.bottom() - line.baseline
        } else {
            line.baseline
        }
    } else {
        line.rect.y + line.rect.height * 0.5
    }
}

/// Give the line breaker a logical view of definite atomic margin boxes.
/// Its line advance is the physical height and its thickness is the width.
/// Percentage sizes that need an indefinite base remain with the shared IFC.
fn inline_measurement_box<'a>(b: &BoxNode<'a>, inline: Option<f32>) -> Option<BoxNode<'a>> {
    let mut view = BoxNode::new(BoxKind::Block, b.style.clone(), b.id, b.order, false);
    view.inline_content = true;
    view.first_formatted_line = b.first_formatted_line;
    view.inline.reserve(b.inline.len());
    let ws = b.style.inherited.writing_space();
    for item in &b.inline {
        let piece = match item {
            InlineItem::Atomic(child) => {
                let cs = &child.style.box_style;
                let e = crate::bfc::box_edges(&child.style, inline.unwrap_or(0.0));
                let definite = |size, min, max, base, pb| {
                    let v = content_size(size, base, pb, cs.box_sizing)?;
                    let (lo, hi) = min_max(min, max, base, pb, cs.box_sizing);
                    Some(clamp(v, lo, hi) + pb)
                };
                let w = definite(&cs.width, &cs.min_width, &cs.max_width, None, e.pb_width())?;
                let h = definite(&cs.height, &cs.min_height, &cs.max_height, inline, e.pb_height())?;
                let mut style = child.style.anonymous_block();
                let p = &mut style.box_style;
                p.width = LengthOrAuto::px(h);
                p.height = LengthOrAuto::px(w);
                p.vertical_align = cs.vertical_align;
                let m = e.margin;
                let physical = [m.top, m.right, m.bottom, m.left];
                let [bs, ie, be, is] = ws.logical_to_physical_edges().map(|side| LengthOrAuto::px(physical[side]));
                (p.margin.top, p.margin.bottom) = (bs, be);
                (p.margin.left, p.margin.right) = if ws.dir == Direction::Ltr { (is, ie) } else { (ie, is) };
                InlineItem::Atomic(BoxNode::new(BoxKind::Block, style.into(), child.id, child.order, true))
            }
            InlineItem::Text { text, style, node, decoration } => InlineItem::Text {
                text, style: style.clone(), node: *node, decoration: *decoration,
            },
            InlineItem::Open { style, node, order } => InlineItem::Open { style: style.clone(), node: *node, order: *order },
            InlineItem::Close => InlineItem::Close,
            InlineItem::Break(clear) => InlineItem::Break(*clear),
            InlineItem::OutOfFlow(_) => continue,
            InlineItem::Float(_) => return None,
        };
        view.inline.push(piece);
    }
    Some(view)
}

impl VerticalItem {
    pub fn measure(ctx: &mut Ctx, b: &BoxNode<'_>, e: &BoxEdges, cb_h: Option<f32>, available_h: f32, stretch: Option<f32>) -> Option<Self> {
        if !b.inline_content || !matches!(b.kind, BoxKind::Block) || !b.style.inherited.writing_mode().is_vertical()
            || b.style.box_style.is_query_container()
            || b.inline.iter().any(|i| matches!(i, InlineItem::Float(_)))
        {
            return None;
        }
        let bs = &b.style.box_style;
        let pb = e.pb_height();
        let definite = content_size(&bs.height, cb_h, pb, bs.box_sizing).or(stretch);
        let projected = if b.inline.iter().any(|i| matches!(i, InlineItem::Atomic(_))) {
            Some(inline_measurement_box(b, definite)?)
        } else { None };
        let source = projected.as_ref().unwrap_or(b);
        let contained = crate::sizing::contained_size_with_ratio(b, [None, cb_h], [e.pb_width(), pb], false);
        let (min_inline, max_inline) = contained[1].map_or_else(
            || crate::inline_segs::intrinsic_inline(ctx, source), |h| (h, h));
        let available = (available_h - e.margin.vertical() - pb).max(0.0);
        let value = |prop: &LengthOrAuto| {
            if matches!(prop, LengthOrAuto::Stretch(None)) {
                return crate::sizing_l4::block_margins(b, &e.margin).stretch(prop, cb_h, pb);
            }
            crate::sizing::resolve_width_value(prop, cb_h, available, pb,
                e.margin.vertical(), bs.box_sizing, &mut || (min_inline, max_inline))
        };
        let inline = value(&bs.height).or(stretch).unwrap_or_else(|| max_inline.min(available.max(min_inline)));
        let (min, max) = (value(&bs.min_height).unwrap_or(0.0), value(&bs.max_height).unwrap_or(f32::INFINITY));
        let mut item = Self { min_inline, max_inline, inline: -1.0, block: 0.0, block_override: contained[0], first_baseline: None, last_baseline: None };
        item.reflow(ctx, source, clamp(inline, min, max));
        Some(item)
    }

    /// The used inline size (physical height) the lines were broken at.
    pub fn inline(&self) -> f32 {
        self.inline
    }

    fn reflow(&mut self, ctx: &mut Ctx, b: &BoxNode<'_>, inline: f32) {
        if self.inline == inline { return; }
        let lines = crate::ifc::layout_inline(ctx, b, inline, None, &mut FloatContext::default(), Point::ZERO);
        let baseline = |line: &crate::paintable::FragLine| line_baseline(line, &b.style);
        self.inline = inline;
        self.block = self.block_override.unwrap_or(lines.height);
        self.first_baseline = lines.lines.first().map(baseline);
        self.last_baseline = lines.lines.last().map(baseline);
    }
}

pub(crate) fn layout_item<'a>(
    ctx: &mut Ctx, it: &mut crate::flex_align::FlexItem<'a>, mut c: Constraint, intrinsic_height: bool,
) -> Frag<'a> {
    if let Some(v) = &mut it.vertical {
        let bs = &it.b.style.box_style;
        let pb_h = it.e.pb_height();
        if let Some(h) = c.forced_height {
            let inline = (h - pb_h).max(0.0);
            if inline != v.inline {
                let projected = it.b.inline.iter().any(|i| matches!(i, InlineItem::Atomic(_)))
                    .then(|| inline_measurement_box(it.b, Some(inline))).flatten();
                v.reflow(ctx, projected.as_ref().unwrap_or(it.b), inline);
            }
        } else if bs.height.is_auto() && bs.aspect_ratio.effective(None).is_none() {
            c.forced_height = Some(v.inline + pb_h);
        }
        if matches!(c.width, WidthMode::FitContent) && bs.width.is_auto() && bs.aspect_ratio.effective(None).is_none() {
            let pb_w = it.e.pb_width();
            let (min, max) = min_max(&bs.min_width, &bs.max_width, Some(c.cb_width), pb_w, bs.box_sizing);
            c.width = WidthMode::Forced(clamp(v.block, min, max) + pb_w);
        }
    }
    if let (WidthMode::FitContent, Some(h)) = (c.width, c.forced_height) {
        let bs = &it.b.style.box_style;
        if matches!(it.b.kind, BoxKind::Flex) && it.b.style.inherited.writing_mode().is_vertical()
            && bs.width.is_auto() && bs.aspect_ratio.effective(None).is_none() {
            let pb = it.e.pb_width();
            let (lo, hi) = intrinsic_widths(ctx, it.b, Some((h - it.e.pb_height()).max(0.0)));
            let available = c.cb_width - it.e.margin.horizontal() - pb;
            let (min, max) = min_max(&bs.min_width, &bs.max_width, Some(c.cb_width), pb, bs.box_sizing);
            c.width = WidthMode::Forced(clamp(hi.min(available.max(lo)), min, max) + pb);
        }
    }
    if intrinsic_height { layout_box_intrinsic_height(ctx, it.b, &c) } else { layout_box(ctx, it.b, &c) }
}

/// Intrinsic physical width of a vertical flex container. CSS Flexbox
/// §9.9.1.2 sums contributions on the main axis; §9.9.2 takes the largest
/// cross contribution per row, adding the widths of wrapped rows.
pub(crate) fn intrinsic_widths(ctx: &mut Ctx, b: &BoxNode<'_>, height: Option<f32>) -> (f32, f32) {
    let bs = &b.style.box_style;
    let main_x = !bs.flex_direction.is_row();
    let wrap = bs.flex_wrap != FlexWrap::NoWrap;
    let width_gap = bs.row_gap.resolve(0.0).max(0.0);
    let inline_gap = bs.column_gap.resolve(height.unwrap_or(0.0)).max(0.0);
    let mut children: Vec<_> = b.children.iter().filter(|c| {
        !c.is_out_of_flow() && c.style.inherited.visibility != makepad_web_css::Visibility::Collapse
    }).collect();
    if wrap && !main_x { children.sort_by_key(|c| c.style.box_style.order); }
    let (mut low, mut high, mut line_low, mut line_high) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    let mut used = 0.0;
    for (index, c) in children.into_iter().enumerate() {
        let cs = &c.style.box_style;
        let e = crate::bfc::box_edges(&c.style, 0.0);
        let pb = e.pb_width();
        let outer = pb + e.margin.horizontal();
        let vertical = VerticalItem::measure(ctx, c, &e, height, height.unwrap_or(ctx.viewport.height), None);
        let (mut lo, mut hi) = if let Some(v) = vertical {
            let resolve = |prop| crate::sizing::resolve_width_value(prop, None, f32::INFINITY, pb,
                e.margin.horizontal(), cs.box_sizing, &mut || (v.block, v.block));
            let (min, max) = (resolve(&cs.min_width).unwrap_or(0.0), resolve(&cs.max_width).unwrap_or(f32::INFINITY));
            let width = clamp(resolve(&cs.width).unwrap_or(v.block), min, max) + outer;
            (width, width)
        } else {
            crate::sizing::outer_intrinsic_widths_with_height(ctx, c, height, None)
        };
        if main_x {
            let basis = if cs.flex_basis.is_auto() { &cs.width } else { &cs.flex_basis };
            if let Some(base) = content_size(basis, None, pb, cs.box_sizing) {
                let (min, max) = min_max(&cs.min_width, &cs.max_width, None, pb, cs.box_sizing);
                let base = clamp(base, min, max) + outer;
                if cs.flex_grow == 0.0 { lo = lo.min(base); hi = hi.min(base); }
                if cs.flex_shrink == 0.0 { lo = lo.max(base); hi = hi.max(base); }
            }
            let gap = if index == 0 { 0.0 } else { width_gap };
            low = if wrap { low.max(lo) } else { low + gap + lo };
            high += gap + hi;
        } else {
            if let Some(limit) = height.filter(|_| wrap) {
                let ph = e.pb_height();
                let basis = if cs.flex_basis.is_auto() { &cs.height } else { &cs.flex_basis };
                let base = content_size(basis, height, ph, cs.box_sizing).unwrap_or_else(|| {
                    vertical.map(|v| v.max_inline).unwrap_or_else(|| {
                        let width = (hi - e.margin.horizontal()).max(0.0);
                        crate::flex::measure_height(ctx, c, WidthMode::Forced(width), width, height, false) - ph
                    })
                });
                let (min, max) = min_max(&cs.min_height, &cs.max_height, height, ph, cs.box_sizing);
                let size = clamp(base, min, max) + ph + e.margin.vertical();
                if index > 0 && used + inline_gap + size > limit + crate::bfc::EPS {
                    low += line_low + width_gap;
                    high += line_high + width_gap;
                    (line_low, line_high) = (0.0, 0.0);
                    used = size;
                } else {
                    used += size + if index == 0 { 0.0 } else { inline_gap };
                }
            }
            line_low = line_low.max(lo);
            line_high = line_high.max(hi);
        }
    }
    (low + line_low, high + line_high)
}

/// The shared intrinsic routine takes a known physical height. Route
/// vertical flex children through the same axes as their final layout.
pub(crate) fn widths_with_height(ctx: &mut Ctx, b: &BoxNode<'_>, height: f32) -> (f32, f32) {
    if matches!(b.kind, BoxKind::Flex) && b.style.inherited.writing_mode().is_vertical() {
        intrinsic_widths(ctx, b, Some(height))
    } else {
        crate::sizing::intrinsic_content_widths_with_own_h(ctx, b, height)
    }
}

/// A vertical container with no lines of its own can export a child's
/// baseline. An empty container falls back to synthesis by its parent.
fn vertical_line_baseline(
    f: &Frag<'_>, source: Option<&BoxNode<'_>>, measured: Option<VerticalItem>, first: bool,
) -> Option<f32> {
    let ws = f.style.inherited.writing_space();
    if !ws.inline_is_y() { return None; }
    let line_pos = measured.and_then(|m| if first { m.first_baseline } else { m.last_baseline })
        .or_else(|| {
            let line = if first { f.lines.first() } else { f.lines.last() }?;
            Some(line_baseline(line, &f.style) - f.border.top - f.padding.top)
        });
    let bs = &f.style.box_style;
    let clip = |x: f32| if bs.is_scroll_container() { x.clamp(0.0, f.size.width) } else { x };
    if let Some(from_start) = line_pos {
        return Some(clip(if ws.mode.is_block_rtl() {
            f.size.width - f.border.right - f.padding.right - from_start
        } else {
            f.border.left + f.padding.left + from_start
        }));
    }
    let flex = matches!(bs.display, makepad_web_css::Display::Flex | makepad_web_css::Display::InlineFlex);
    let backwards = !first ^ (flex && bs.flex_direction.is_reverse());
    let in_flow = |c: &&Frag<'_>| !c.style.is_out_of_flow() && c.style.box_style.float == makepad_web_css::Float::None;
    let mut children = f.children.iter().filter(in_flow);
    let export = |c: &Frag<'_>| vertical_line_baseline(c, None, None, first).map(|pos| c.pos.x + pos);
    let pos = if source.is_some_and(|b| matches!(b.kind, BoxKind::Fieldset)) {
        // Fieldset layout puts the anonymous content box after the legend.
        children.next_back().and_then(export)
    } else if flex && bs.flex_wrap == FlexWrap::NoWrap {
        // Export a baseline-sharing item's baseline in preference to the
        // first/last item. Column flex has no shared baseline on this axis.
        let participant = |c: &&Frag<'_>| {
            bs.flex_direction.is_row() && matches!(crate::align_util::resolve_align_self(&c.style.box_style, bs).kw,
                crate::align_util::SelfKw::FirstBaseline | crate::align_util::SelfKw::LastBaseline)
                && !c.style.box_style.margin.left.is_auto() && !c.style.box_style.margin.right.is_auto()
        };
        let child = if backwards {
            children.clone().rev().find(participant).or_else(|| children.next_back())
        } else {
            children.clone().find(participant).or_else(|| children.next())
        }?;
        export(child).or_else(|| {
            let sideways = matches!(ws.mode, WritingMode::SidewaysRl | WritingMode::SidewaysLr)
                || f.style.inherited.ext.as_ref().and_then(|e| e.extra(PropId::TextOrientation)) == Some("sideways");
            let pos = if !sideways { child.size.width * 0.5 }
                else if ws.mode == WritingMode::SidewaysLr { child.size.width } else { 0.0 };
            Some(child.pos.x + pos)
        })
    } else if backwards {
        children.rev().find_map(export)
    } else {
        children.find_map(export)
    }?;
    Some(clip(pos))
}

/// Baselines in a flex line are grouped by their *physical* fallback edge.
/// First and last baselines in opposite block flows can share a group.
pub(crate) fn cross_baseline(f: &Frag<'_>, measured: Option<VerticalItem>, axes: FlexAxes, first: bool) -> (f32, bool) {
    item_cross_baseline(f, None, measured, axes, first)
}

pub(crate) fn item_cross_baseline(
    f: &Frag<'_>, source: Option<&BoxNode<'_>>, measured: Option<VerticalItem>, axes: FlexAxes, first: bool,
) -> (f32, bool) {
    let ws = f.style.inherited.writing_space();
    let x = !axes.main_x;
    // Use an axis-compatible block direction for synthesized baselines
    // (CSS Align §9.1). On a column's inline cross axis, a vertical item
    // assumes horizontal-tb; a horizontal item uses its own direction.
    let block_rtl = if ws.inline_is_y() == x {
        ws.mode.is_block_rtl()
    } else if axes.ws.inline_is_y() == x {
        axes.ws.mode.is_block_rtl()
    } else {
        x && ws.dir == Direction::Rtl
    };
    let high_group = block_rtl ^ !first ^ axes.wrap_reverse;
    let size = if x { f.size.width } else { f.size.height };
    let vertical_context = axes.ws.inline_is_y();
    let sideways = matches!(axes.ws.mode, WritingMode::SidewaysRl | WritingMode::SidewaysLr)
        || f.style.inherited.ext.as_ref().and_then(|e| e.extra(PropId::TextOrientation)) == Some("sideways");
    let central = vertical_context && !sideways;
    let baseline = if !x && !ws.inline_is_y() {
        crate::flex_align::item_baseline(f, first)
    } else if x && ws.inline_is_y() {
        if let Some(pos) = vertical_line_baseline(f, source, measured, first) {
            pos
        } else if central {
            size * 0.5
        } else if ws.mode == WritingMode::SidewaysLr {
            size
        } else {
            0.0
        }
    } else if central {
        size * 0.5
    } else if x {
        // Assumed vertical writing mode: line-under is the left edge.
        0.0
    } else {
        size
    };
    (baseline, high_group)
}

/// Block static-position rectangles have zero block extent and span the
/// content box on the inline axis (CSS Align, static position terminology).
/// Resolve them in the static parent before they bubble to a positioned CB.
pub(crate) fn block_static_positions(parent: &Frag<'_>, pending: &mut [crate::paintable::AbsPending<'_>]) {
    if pending.is_empty() { return; }
    let ws = parent.style.inherited.writing_space();
    let x = parent.border.left + parent.padding.left;
    let y = parent.border.top + parent.padding.top;
    let w = (parent.size.width - parent.border.horizontal() - parent.padding.horizontal()).max(0.0);
    let h = (parent.size.height - parent.border.vertical() - parent.padding.vertical()).max(0.0);
    let used = line_flow(&parent.style.inherited);
    let project_blocks = ws.inline_is_y() && !used.inline_is_y() && parent.lines.is_empty();
    let mut siblings = parent.children.iter().filter(|c| {
        !c.style.is_out_of_flow() && c.style.box_style.float == makepad_web_css::Float::None
    }).peekable();
    let mut block = 0.0;
    let mut margin = crate::paintable::Collapse::default();
    for abs in pending {
        if abs.static_align.is_some() || abs.b.static_inline || abs.inline_owner.is_some() { continue; }
        let item = abs.b.style.inherited.writing_space();
        let style = &abs.b.style.box_style;
        let factor = |vertical: bool| crate::align_util::abspos_self_in_cb(style, item, ws, vertical);
        let (ax, ay) = (factor(false), factor(true));
        // A hypothetical block has zero block extent and follows its previous
        // in-flow sibling. The horizontal BFC cursor is a y coordinate, so it
        // cannot be used as an x offset. Walk the siblings once in flow order
        // using their physical widths and adjoining block-axis margins.
        let (rect, flow) = if project_blocks {
            let reversed = ws.mode.is_block_rtl();
            while let Some(c) = siblings.next_if(|c| c.order < abs.b.order) {
                // Physical BFC margins include width-equation adjustments.
                // Block-axis auto margins are zero in the hypothetical flow.
                let m = &c.style.box_style.margin;
                let (left, right) = (m.left.resolve(h).unwrap_or(0.0), m.right.resolve(h).unwrap_or(0.0));
                let (before, after) = if reversed { (right, left) } else { (left, right) };
                block += margin.join(crate::paintable::Collapse::of(before)).value() + c.size.width;
                margin = crate::paintable::Collapse::of(after);
            }
            let cursor = block + margin.value();
            let at = x + if reversed { w - cursor } else { cursor };
            (makepad_web_types::Rect::new(at, y, 0.0, h), ws)
        } else if used.inline_is_y() {
            (makepad_web_types::Rect::new(abs.static_pos.x, y, 0.0, h), ws)
        } else {
            // Inline-generated static anchors already include line breaking,
            // bidi, and inline offsets in the IFC's used physical space.
            if ax.is_none() && ay.is_none() { continue; }
            (makepad_web_types::Rect::new(x, abs.static_pos.y, w, 0.0), used)
        };
        let (fx, safe_x) = ax.unwrap_or((u8::from(start_at_max(flow, true)) as f32, None));
        let (fy, safe_y) = ay.unwrap_or((u8::from(start_at_max(flow, false)) as f32, None));
        abs.static_align = Some(crate::paintable::StaticAlign {
            rect, x: fx, y: fy, safe_x, safe_y, align_in_cb: false,
        });
    }
}
