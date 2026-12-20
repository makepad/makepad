#![forbid(unsafe_code)]
//! Axis projection for flex and positioned layout. Fragments and constraints
//! use physical coordinates; flex distribution runs from main/cross start.

use crate::bfc::{clamp, content_size, layout_box, min_max, BoxEdges, Constraint, Ctx, WidthMode};
use crate::box_tree::{BoxKind, BoxNode, InlineItem};
use crate::floats::FloatContext;
use crate::paintable::{Frag, FragLine};
use makepad_web_css::{ComputedStyle, Direction, FlexWrap, LengthOrAuto, PropId, WritingMode, WritingSpace};
use makepad_web_types::{Point, Size};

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

pub(crate) fn alphabetic_baseline(style: &ComputedStyle) -> bool {
    matches!(style.inherited.writing_mode(), WritingMode::SidewaysRl | WritingMode::SidewaysLr)
        || style.inherited.ext.as_ref().and_then(|e| e.extra(PropId::TextOrientation)) == Some("sideways")
}

/// Position of a vertical line's alignment baseline measured from block-start.
fn line_baseline(line: &crate::paintable::FragLine, style: &ComputedStyle) -> f32 {
    let ws = style.inherited.writing_space();
    if alphabetic_baseline(style) {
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
/// With `keep_out_of_flow`, each out-of-flow box leaves an empty placeholder of the
/// same order, so the view also reports where its static anchor falls.
pub(crate) fn inline_measurement_box<'a>(ctx: &mut Ctx, b: &BoxNode<'a>, inline: Option<f32>, block: Option<f32>,
    keep_out_of_flow: bool, sized: &[LaidOutAtom]) -> Option<BoxNode<'a>> {
    // A row with orthogonal atoms still aligns within its ruby column.
    let kind = match &b.kind {
        BoxKind::RubyLevel(side, tabs) => BoxKind::RubyLevel(*side, tabs.clone()),
        _ => BoxKind::Block,
    };
    let mut view = BoxNode::new(kind, b.style.clone(), b.id, b.order, false);
    view.inline_content = true;
    view.first_formatted_line = b.first_formatted_line;
    view.anon_ellipsize = b.anon_ellipsize;
    view.inline.reserve(b.inline.len());
    let ws = b.style.inherited.writing_space();
    let mut owners = Vec::new();
    // `sized` lists the atomic inlines in source order, so one cursor pairs them in a single pass.
    let mut next_sized = sized.iter().peekable();
    for item in &b.inline {
        let piece = match item {
            InlineItem::Atomic(child) | InlineItem::Float(child) => {
                let cs = &child.style.box_style;
                let e = crate::bfc::box_edges(&child.style, inline.unwrap_or(0.0));
                let empty = matches!(child.kind, BoxKind::Block) && child.inline.is_empty()
                    && child.children.is_empty() && cs.limits.aspect_ratio.effective(None).is_none();
                let definite = |size, min, max, base, pb| {
                    let v = content_size(size, base, pb, cs.limits.box_sizing)
                        .or_else(|| (empty && matches!(size, LengthOrAuto::Auto)).then_some(0.0))?;
                    let (lo, hi) = min_max(min, max, base, pb, cs.limits.box_sizing);
                    Some(clamp(v, lo, hi) + pb)
                };
                let laid_out = matches!(item, InlineItem::Atomic(_))
                    .then(|| next_sized.next_if(|a| a.order == child.order)).flatten();
                let (w, h) = if let Some(a) = laid_out {
                    (a.size.width, a.size.height)
                } else if matches!(child.kind, BoxKind::Replaced(_)) {
                    let size = crate::sizing::replaced_used_size(ctx, child, block, inline);
                    (size.width + e.pb_width(), size.height + e.pb_height())
                } else {
                    (definite(&cs.width, &cs.limits.min_width, &cs.limits.max_width, block, e.pb_width())?,
                     definite(&cs.height, &cs.limits.min_height, &cs.limits.max_height, inline, e.pb_height())?)
                };
                let mut style = child.style.anonymous_block();
                let p = &mut style.box_style;
                p.width = LengthOrAuto::px(h);
                p.height = LengthOrAuto::px(w);
                let owner: &ComputedStyle = owners.last().copied().unwrap_or(&b.style);
                // An orthogonal atom has no baseline on this axis (CSS Align 3 §9.1).
                let orthogonal = !child.style.inherited.writing_mode().is_vertical();
                let no_baseline = empty || orthogonal;
                let over_left = ws.mode == WritingMode::SidewaysLr;
                let mut lm = line_margins(ws, e.margin);
                // Floats are projected outside any line. Their top edge is block-start,
                // which is line-under in vertical-lr.
                if matches!(item, InlineItem::Float(_)) && ws.mode == WritingMode::VerticalLr {
                    std::mem::swap(&mut lm.top, &mut lm.bottom);
                }
                let under = lm.bottom;
                let exported = laid_out.and_then(|a| a.baseline).filter(|_| !no_baseline)
                    .map(|x| if over_left { w - x } else { x });
                // Keep the requested baseline and shift for the line breaker. Synthesize
                // a central baseline only for an unresolved default alignment.
                if let Some(ext) = &cs.ext {
                    for id in [PropId::AlignmentBaseline, PropId::BaselineShift] {
                        if let Some(value) = ext.extra(id) {
                            p.ext.get_or_insert_with(Default::default).set_extra(id, Some(value.to_owned()));
                        }
                    }
                }
                let central = !alphabetic_baseline(owner);
                let explicit = crate::ifc::inline_align::alignment(&child.style, owner);
                p.misc_mut().vertical_align = match (cs.misc.vertical_align, exported) {
                    (makepad_web_css::VerticalAlign::Baseline, _) if explicit.is_some() && explicit != Some("alphabetic") => {
                        makepad_web_css::VerticalAlign::Baseline
                    }
                    (makepad_web_css::VerticalAlign::Baseline, Some(x)) => {
                        // Raise the margin box's line-under edge so the exported baseline sits on
                        // the line's central or alphabetic baseline.
                        let metrics = crate::inline_segs::font_info(ctx, owner);
                        let target = if central && explicit.is_none() { (metrics.above - metrics.below) * 0.5 } else { 0.0 };
                        makepad_web_css::VerticalAlign::Length(target - under - x)
                    }
                    (makepad_web_css::VerticalAlign::Baseline, None) if central && explicit.is_none()
                        && (no_baseline || laid_out.is_some() || matches!(child.kind, BoxKind::Replaced(_))) => {
                        // Project a synthesized central baseline onto the line breaker's
                        // alphabetic baseline. Both the line strut and the atomic margin
                        // box then extend half their block size on either side of center.
                        let metrics = crate::inline_segs::font_info(ctx, owner);
                        makepad_web_css::VerticalAlign::Length((metrics.above - metrics.below - w - e.margin.horizontal()) * 0.5)
                    }
                    (align, _) => align,
                };
                [p.margin.top, p.margin.right, p.margin.bottom, p.margin.left] =
                    [lm.top, lm.right, lm.bottom, lm.left].map(LengthOrAuto::px);
                p.float = cs.float;
                p.clear = cs.clear;
                // The line breaker also needs the raise above the first line, independent
                // of the size and margins of the projected float.
                if let Some(value) = cs.ext.as_ref().and_then(|e| e.extra(PropId::InitialLetter)) {
                    p.ext.get_or_insert_with(Default::default).set_extra(PropId::InitialLetter, Some(value.to_owned()));
                }
                let projected = BoxNode::new(BoxKind::Block, style.into(), child.id, child.order, true);
                if matches!(item, InlineItem::Float(_)) { InlineItem::Float(projected) } else { InlineItem::Atomic(projected) }
            }
            InlineItem::Text { text, style, node, decoration } => InlineItem::Text {
                text, style: style.clone(), node: *node, decoration: *decoration,
            },
            InlineItem::Open { style, node, order } => {
                owners.push(style.as_ref());
                InlineItem::Open { style: style.clone(), node: *node, order: *order }
            }
            InlineItem::Close => {
                owners.pop();
                InlineItem::Close
            }
            InlineItem::Break(clear) => InlineItem::Break(*clear),
            InlineItem::OutOfFlow(child) if keep_out_of_flow => {
                let mut placeholder = BoxNode::new(BoxKind::Block, child.style.clone(), child.id, child.order, false);
                placeholder.static_inline = child.static_inline;
                placeholder.inline_cb = child.inline_cb;
                InlineItem::OutOfFlow(placeholder)
            }
            InlineItem::OutOfFlow(_) => continue,
        };
        view.inline.push(piece);
    }
    Some(view)
}

/// An atom's physical margins `m` as the vertical line breaker of a box in `ws` sees them. Its
/// top is the line-over side: physically right, except in sideways-lr (Writing Modes 3 §6.4); in
/// vertical-lr that is the block-end side, not block-start. Its left and right are the inline
/// start and end sides in the line's direction.
pub(crate) fn line_margins(ws: WritingSpace, m: makepad_web_types::EdgeSizes) -> makepad_web_types::EdgeSizes {
    let physical = [m.top, m.right, m.bottom, m.left];
    let [_, ie, _, is] = ws.logical_to_physical_edges().map(|side| physical[side]);
    let (top, bottom) = if ws.mode == WritingMode::SidewaysLr { (m.left, m.right) } else { (m.right, m.left) };
    let (left, right) = if ws.dir == Direction::Ltr { (is, ie) } else { (ie, is) };
    makepad_web_types::EdgeSizes { top, right, bottom, left }
}

/// The text runs of a vertical box's lines whose last character is a tab stop, by line and item
/// index: their node, width (as bits) and text. An aligned block ellipsis shifts runs but keeps these.
pub(crate) type TabRuns = std::collections::HashMap<(usize, usize), (crate::LayoutNodeId, u32, String)>;

/// The runs of `lines`, broken from `view` (the box `b`, or its measurement view over `sized`), that
/// end in a tab stop. A tab is a single space in the line buffer, so each text node's runs count
/// through its whitespace in segment order, which text transforms keep. An ellipsis trims runs
/// before they get here, so the count then runs over the same content broken without it, and the
/// trimmed run and the ellipsis match no entry. Only lines in source order can use these marks.
pub(crate) fn tab_runs(ctx: &mut Ctx, b: &BoxNode<'_>, view: &BoxNode<'_>, lines: &[FragLine], inline: f32,
    block: Option<f32>, sized: &[LaidOutAtom]) -> Option<TabRuns> {
    if !view.inline.iter().any(|i| matches!(i, InlineItem::Text { text, .. } if text.contains('\t'))) { return None; }
    let segs = crate::inline_segs::segments(ctx, view);
    if view.style.inherited.direction != Direction::Ltr
        || crate::bidi::unicode_bidi(&view.style) != "normal" { return None; }
    let mut marks: std::collections::HashMap<crate::LayoutNodeId, Vec<bool>> = Default::default();
    for s in &segs.segs {
        let InlineItem::Text { node: Some(node), .. } = view.inline[s.item] else { continue };
        let tab = s.split == crate::inline_segs::SPLIT_TAB;
        let text = segs.buf.get(s.start..s.end).unwrap_or("");
        marks.entry(node).or_default().extend(text.chars().filter(|c| c.is_whitespace()).map(|_| tab));
    }
    let full = if view.anon_ellipsize || crate::line_ellipsis::clips_inline_axis(&view.style) {
        let mut full = inline_measurement_box(ctx, b, Some(inline), block, true, sized)?;
        let mut style = (*full.style).clone();
        style.box_style.misc_mut().text_overflow = makepad_web_css::TextOverflow::Clip;
        (full.style, full.anon_ellipsize) = (std::sync::Arc::new(style), false);
        Some(crate::ifc::layout_inline(ctx, &full, inline, None, &mut FloatContext::default(), Point::ZERO).lines)
    } else {
        None
    };
    let (mut seen, mut runs) = (std::collections::HashMap::<_, usize>::new(), TabRuns::new());
    for (l, line) in full.as_deref().unwrap_or(lines).iter().enumerate() {
        // A later bidi paragraph cannot reorder this line. Count whitespace
        // even on reordered lines so the next line starts at the right mark.
        let source_order = !segs.has_bidi || line.items.iter().filter_map(|item| match item {
            crate::paintable::FragItem::Text(t) => Some(t), _ => None,
        }).try_fold(0, |prev, t| {
            (!t.rtl_visual && prev <= t.logical_idx && t.logical_idx < crate::bidi_line::PARA_RTL_BIT)
                .then_some(t.logical_idx)
        }).is_some();
        for (i, item) in line.items.iter().enumerate() {
            let crate::paintable::FragItem::Text(t) = item else { continue };
            let Some((node, marks)) = t.node.and_then(|n| Some((n, marks.get(&n)?))) else { continue };
            let count = seen.entry(node).or_default();
            *count += t.text.chars().filter(|c| c.is_whitespace()).count();
            if source_order && t.text.ends_with(char::is_whitespace) && marks.get(*count - 1) == Some(&true) {
                runs.insert((l, i), (node, t.rect.width.to_bits(), t.text.clone()));
            }
        }
    }
    Some(runs)
}

/// A real atomic inline laid out before its vertical line is broken: its physical border-box
/// size and the physical x of its exported alignment baseline, from its border-box left.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LaidOutAtom {
    pub order: u32,
    pub size: Size,
    pub baseline: Option<f32>,
}

impl LaidOutAtom {
    pub(crate) fn of(f: &Frag<'_>, b: &BoxNode<'_>) -> Self {
        let baseline = crate::ifc::inline_align::baseline_source(b)
            .and_then(|first| vertical_line_baseline(f, Some(b), None, first));
        Self { order: b.order, size: f.size, baseline }
    }
}

/// Lays out each atomic inline of the vertical box `b` as its real box, in source order. `inline`
/// is the box's inline size (its height) when definite: the atom's containing-block height and, as
/// in the measurement view, the percentage basis of its margins and padding. `block` is its width
/// when definite, the basis of the atoms' percentage widths. The intrinsic and final line passes
/// both size atoms here, so they agree on every advance. With `inline_only`, for intrinsic inline
/// sizes alone, an atom that allows it is only sized on the inline axis
/// ([`crate::bfc_wm::inline_only_atom`]) and gives no fragment: measuring a box lays out none of
/// its atoms' subtrees, so each box of a nested chain is laid out once, by its line pass.
pub(crate) fn lay_out_atoms<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, inline: Option<f32>, block: Option<f32>,
    inline_only: bool) -> (Vec<LaidOutAtom>, Vec<Frag<'a>>) {
    let (mut sized, mut frags) = (Vec::new(), Vec::new());
    for item in &b.inline {
        let InlineItem::Atomic(child) = item else { continue };
        let e = crate::bfc::box_edges(&child.style, inline.unwrap_or(0.0));
        // A percentage width against an indefinite block size behaves as auto (CSS Sizing 3 §5.2.1);
        // the atom is sized with the edges it is laid out with.
        let width = match &child.kind {
            BoxKind::Replaced(r) if block.is_none() && child.style.box_style.width.has_percent() => WidthMode::Forced(
                crate::sizing::replaced_size_with_edges(ctx, child, r, [None, inline], [None, inline], e, [None; 2], false)
                    .width + e.pb_width()),
            _ => WidthMode::FitContent,
        };
        let c = Constraint { cb_width: block.unwrap_or(ctx.viewport.width), cb_height: inline, width,
            forced_height: None, independent: true };
        if let Some(a) = inline_only.then(|| crate::bfc_wm::inline_only_atom(ctx, child, &c, &e, block.is_some())).flatten() {
            sized.push(a);
            continue;
        }
        let f = crate::bfc::layout_atom_box(ctx, child, &c, e, block.is_some());
        sized.push(LaidOutAtom::of(&f, child));
        frags.push(f);
    }
    (sized, frags)
}

/// The line breaker's view of the vertical box `b` (`None` without atoms: `b` itself is the view),
/// `b`'s contained sizes, and its min-content and max-content inline sizes, at the inline size
/// `definite` when known and the width `block`; `inline_only` sizes the atoms for those sizes alone.
/// `None` when `b` is not a vertical block of lines, or an atom has no definite size.
#[allow(clippy::type_complexity)]
fn lines_view<'a>(ctx: &mut Ctx, b: &BoxNode<'a>, e: &BoxEdges, cb_h: Option<f32>, definite: Option<f32>,
    block: Option<f32>, inline_only: bool) -> Option<(Option<BoxNode<'a>>, [Option<f32>; 2], (f32, f32))> {
    // A multicol's block size comes from balancing its columns. Reflowing
    // its text over the entire inline size would replace that measurement.
    if !b.inline_content || !matches!(b.kind, BoxKind::Block) || !b.style.inherited.writing_mode().is_vertical()
        || b.style.box_style.is_size_container() || (!inline_only && crate::multicol::is_multicol(b))
    {
        return None;
    }
    let projected = if b.inline.iter().any(|i| matches!(i, InlineItem::Atomic(_) | InlineItem::Float(_))) {
        let (sized, _) = lay_out_atoms(ctx, b, definite, block, inline_only);
        Some(inline_measurement_box(ctx, b, definite, block, false, &sized)?)
    } else { None };
    let contained = crate::sizing::contained_size_with_ratio(b, [None, cb_h], [e.pb_width(), e.pb_height()], false);
    let sizes = contained[1].map_or_else(|| crate::inline_segs::intrinsic_inline(ctx, projected.as_ref().unwrap_or(b)), |h| (h, h));
    Some((projected, contained, sizes))
}

/// The min-content and max-content inline sizes (heights) of the vertical box of lines `b` with no
/// containing-block height, at its width `block` when definite, as [`VerticalItem::measure_in_width`]
/// gives them, but over atoms sized on the inline axis alone ([`lay_out_atoms`]).
pub(crate) fn intrinsic_lines(ctx: &mut Ctx, b: &BoxNode<'_>, block: Option<f32>) -> (f32, f32) {
    let (bs, e) = (&b.style.box_style, crate::bfc::box_edges(&b.style, 0.0));
    let definite = content_size(&bs.height, None, e.pb_height(), bs.limits.box_sizing);
    lines_view(ctx, b, &e, None, definite, block, true).map_or_else(|| crate::inline_segs::intrinsic_inline(ctx, b), |v| v.2)
}

impl VerticalItem {
    pub fn measure(ctx: &mut Ctx, b: &BoxNode<'_>, e: &BoxEdges, cb_h: Option<f32>, available_h: f32, stretch: Option<f32>) -> Option<Self> {
        Self::measure_in_width(ctx, b, e, cb_h, available_h, stretch, None)
    }

    pub(crate) fn measure_in_width(ctx: &mut Ctx, b: &BoxNode<'_>, e: &BoxEdges, cb_h: Option<f32>,
        available_h: f32, stretch: Option<f32>, block: Option<f32>) -> Option<Self> {
        let bs = &b.style.box_style;
        let pb = e.pb_height();
        let definite = content_size(&bs.height, cb_h, pb, bs.limits.box_sizing).or(stretch);
        let (projected, contained, (min_inline, max_inline)) = lines_view(ctx, b, e, cb_h, definite, block, false)?;
        let source = projected.as_ref().unwrap_or(b);
        let available = (available_h - e.margin.vertical() - pb).max(0.0);
        let value = |prop: &LengthOrAuto| {
            if matches!(prop, LengthOrAuto::Stretch(None)) {
                return crate::sizing_l4::block_margins(b, &e.margin).stretch(prop, cb_h, pb);
            }
            crate::sizing::resolve_width_value(prop, cb_h, available, pb,
                e.margin.vertical(), bs.limits.box_sizing, &mut || (min_inline, max_inline))
        };
        let inline = value(&bs.height).or(stretch).unwrap_or_else(|| max_inline.min(available.max(min_inline)));
        let (min, max) = (value(&bs.limits.min_height).unwrap_or(0.0), value(&bs.limits.max_height).unwrap_or(f32::INFINITY));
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
        let mut floats = FloatContext::default();
        let mut lines = crate::ifc::layout_inline(ctx, b, inline, None, &mut floats, Point::ZERO);
        lines.height = lines.height.max(floats.clear_y(makepad_web_css::Clear::Both));
        if let Some(clamp) = crate::bfc::effective_clamp(&b.style.box_style) {
            if let Some(h) = crate::line_clamp::apply_line_clamp(ctx, &mut lines, &b.style, inline, &clamp, f32::INFINITY) {
                lines.height = h;
            }
        }
        let baseline = |line: &crate::paintable::FragLine| line_baseline(line, &b.style);
        self.inline = inline;
        self.block = self.block_override.unwrap_or(lines.height);
        self.first_baseline = lines.lines.first().map(baseline);
        self.last_baseline = lines.lines.last().map(baseline);
    }
}

/// Lays out a flex item, whose edges resolve on `cb_inline`. With `measure_only` the caller reads
/// only the item's size, margins and (for a baseline-aligned item) baselines.
pub(crate) fn layout_item<'a>(
    ctx: &mut Ctx, it: &mut crate::flex_align::FlexItem<'a>, mut c: Constraint, cb_inline: f32, intrinsic_height: bool,
    mut width_definite: bool, measure_only: bool,
) -> Frag<'a> {
    if let Some(v) = &mut it.vertical {
        let bs = &it.b.style.box_style;
        let pb_h = it.e.pb_height();
        if let Some(h) = c.forced_height {
            let inline = (h - pb_h).max(0.0);
            if inline != v.inline {
                let projected = it.b.inline.iter().any(|i| matches!(i, InlineItem::Atomic(_) | InlineItem::Float(_)))
                    .then(|| {
                        let block = match c.width { WidthMode::Forced(w) => Some((w - it.e.pb_width()).max(0.0)), _ => None };
                        let (sized, _) = lay_out_atoms(ctx, it.b, Some(inline), block, false);
                        inline_measurement_box(ctx, it.b, Some(inline), block, false, &sized)
                    }).flatten();
                v.reflow(ctx, projected.as_ref().unwrap_or(it.b), inline);
            }
        } else if bs.height.is_auto() && bs.limits.aspect_ratio.effective(None).is_none() {
            c.forced_height = Some(v.inline + pb_h);
        }
        if matches!(c.width, WidthMode::FitContent) && bs.width.is_auto() && bs.limits.aspect_ratio.effective(None).is_none() {
            let pb_w = it.e.pb_width();
            let (min, max) = min_max(&bs.limits.min_width, &bs.limits.max_width, Some(c.cb_width), pb_w, bs.limits.box_sizing);
            c.width = WidthMode::Forced(clamp(v.block, min, max) + pb_w);
            width_definite = false;
        }
    }
    if let (WidthMode::FitContent, Some(h)) = (c.width, c.forced_height) {
        let bs = &it.b.style.box_style;
        if matches!(it.b.kind, BoxKind::Flex) && it.b.style.inherited.writing_mode().is_vertical()
            && bs.width.is_auto() && bs.limits.aspect_ratio.effective(None).is_none() {
            let pb = it.e.pb_width();
            let (lo, hi) = intrinsic_widths(ctx, it.b, Some((h - it.e.pb_height()).max(0.0)));
            let available = c.cb_width - it.e.margin.horizontal() - pb;
            let (min, max) = min_max(&bs.limits.min_width, &bs.limits.max_width, Some(c.cb_width), pb, bs.limits.box_sizing);
            c.width = WidthMode::Forced(clamp(hi.min(available.max(lo)), min, max) + pb);
            width_definite = false;
        }
    }
    if let BoxKind::Replaced(r) = &it.b.kind {
        if c.cb_width != cb_inline && it.e != crate::bfc::box_edges(&it.b.style, c.cb_width) {
            c = crate::sizing::replaced_flex_constraint(ctx, it.b, r, c, it.e, cb_inline);
        }
    }
    use crate::align_util::SelfKw;
    let pass = crate::bfc::Pass { intrinsic_height, ignore_ratio: intrinsic_height, forced_width_definite: width_definite,
        measure_only, needs_baselines: matches!(it.self_align.kw, SelfKw::FirstBaseline | SelfKw::LastBaseline),
        ..Default::default() };
    crate::bfc::layout_flex_item_box(ctx, it.b, &c, it.e, cb_inline, pass)
}

/// Intrinsic physical width of a vertical flex container. CSS Flexbox
/// §9.9.1.2 sums contributions on the main axis; §9.9.2 takes the largest
/// cross contribution per row, adding the widths of wrapped rows.
pub(crate) fn intrinsic_widths(ctx: &mut Ctx, b: &BoxNode<'_>, height: Option<f32>) -> (f32, f32) {
    let bs = &b.style.box_style;
    let main_x = !bs.flex_direction.is_row();
    let wrap = bs.flex_wrap != FlexWrap::NoWrap;
    let width_gap = bs.limits.row_gap.resolve(0.0).max(0.0);
    let inline_gap = bs.limits.column_gap.resolve(height.unwrap_or(0.0)).max(0.0);
    let mut children: Vec<_> = b.children.iter().filter(|c| {
        !c.is_out_of_flow() && c.style.inherited.visibility != makepad_web_css::Visibility::Collapse
    }).collect();
    if wrap && !main_x { children.sort_by_key(|c| c.style.box_style.pos.order); }
    let axes = FlexAxes::new(&b.style);
    let baseline_preference = |cs: &makepad_web_css::BoxStyle| {
        use crate::align_util::SelfKw;
        if cs.margin.left.is_auto() || cs.margin.right.is_auto() { return None; }
        match crate::align_util::resolve_align_self(cs, bs).kw {
            SelfKw::FirstBaseline => Some(true),
            SelfKw::LastBaseline => Some(false),
            _ => None,
        }
    };
    let shares_baselines = !main_x && children.iter()
        .filter(|c| baseline_preference(&c.style.box_style).is_some()).nth(1).is_some();
    // Each intrinsic width has two groups aligned to opposite fallback edges.
    // A group contributes the largest ascent plus the largest descent on its line.
    let empty_groups = [[(f32::NEG_INFINITY, f32::NEG_INFINITY); 2]; 2];
    let mut groups = empty_groups;
    let (mut low, mut high, mut line_low, mut line_high) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    let mut used = 0.0;
    for (index, c) in children.into_iter().enumerate() {
        let cs = &c.style.box_style;
        let e = crate::bfc::box_edges(&c.style, height.unwrap_or(0.0));
        let pb = e.pb_width();
        let outer = pb + e.margin.horizontal();
        let vertical = VerticalItem::measure(ctx, c, &e, height, height.unwrap_or(ctx.viewport.height), None);
        let (mut lo, mut hi) = if let Some(v) = vertical {
            let resolve = |prop| crate::sizing::resolve_width_value(prop, None, f32::INFINITY, pb,
                e.margin.horizontal(), cs.limits.box_sizing, &mut || (v.block, v.block));
            let (min, max) = (resolve(&cs.limits.min_width).unwrap_or(0.0), resolve(&cs.limits.max_width).unwrap_or(f32::INFINITY));
            let width = clamp(resolve(&cs.width).unwrap_or(v.block), min, max) + outer;
            (width, width)
        } else {
            crate::sizing::outer_intrinsic_widths_in(ctx, c, height, None, height.unwrap_or(0.0))
        };
        if main_x {
            let basis = if cs.limits.flex_basis.is_auto() { &cs.width } else { &cs.limits.flex_basis };
            if let Some(base) = content_size(basis, None, pb, cs.limits.box_sizing) {
                let (min, max) = min_max(&cs.limits.min_width, &cs.limits.max_width, None, pb, cs.limits.box_sizing);
                let base = clamp(base, min, max) + outer;
                if cs.limits.flex_grow == 0.0 { lo = lo.min(base); hi = hi.min(base); }
                if cs.limits.flex_shrink == 0.0 { lo = lo.max(base); hi = hi.max(base); }
            }
            let gap = if index == 0 { 0.0 } else { width_gap };
            low = if wrap { low.max(lo) } else { low + gap + lo };
            high += gap + hi;
        } else {
            if let Some(limit) = height.filter(|_| wrap) {
                let ph = e.pb_height();
                let basis = if cs.limits.flex_basis.is_auto() { &cs.height } else { &cs.limits.flex_basis };
                let base = content_size(basis, height, ph, cs.limits.box_sizing).unwrap_or_else(|| {
                    vertical.map(|v| v.max_inline).unwrap_or_else(|| {
                        let width = (hi - e.margin.horizontal()).max(0.0);
                        crate::flex::measure_height(ctx, c, WidthMode::Forced(width), width, height, false) - ph
                    })
                });
                let (min, max) = min_max(&cs.limits.min_height, &cs.limits.max_height, height, ph, cs.limits.box_sizing);
                let size = clamp(base, min, max) + ph + e.margin.vertical();
                if index > 0 && used + inline_gap + size > limit + crate::bfc::EPS {
                    low += line_low + width_gap;
                    high += line_high + width_gap;
                    (line_low, line_high) = (0.0, 0.0);
                    groups = empty_groups;
                    used = size;
                } else {
                    used += size + if index == 0 { 0.0 } else { inline_gap };
                }
            }
            line_low = line_low.max(lo);
            line_high = line_high.max(hi);
            if let Some(first) = baseline_preference(cs).filter(|_| shares_baselines) {
                let mut measure = |outer: f32| {
                    let width = (outer - e.margin.horizontal()).max(pb);
                    let known = vertical.and_then(|v| if first { v.first_baseline } else { v.last_baseline });
                    let frag = if known.is_some() {
                        let mut frag = Frag::new(c);
                        frag.size.width = width;
                        frag.border = e.border;
                        frag.padding = e.padding;
                        frag
                    } else {
                        let constraint = Constraint { cb_width: width, cb_height: height, width: WidthMode::Forced(width),
                            forced_height: vertical.map(|v| v.inline() + e.pb_height()), independent: true };
                        layout_box(ctx, c, &constraint)
                    };
                    let (x, group) = item_cross_baseline(&frag, Some(c), vertical, axes, first);
                    (x + e.margin.left, usize::from(group))
                };
                let min = measure(lo);
                let max = if lo == hi { min } else { measure(hi) };
                let include = |group: &mut (f32, f32), above, below| {
                    group.0 = group.0.max(above);
                    group.1 = group.1.max(below);
                    group.0 + group.1
                };
                line_low = line_low.max(include(&mut groups[0][min.1], min.0, lo - min.0));
                line_high = line_high.max(include(&mut groups[1][max.1], max.0, hi - max.0));
            }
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

/// Select the outer flex line in logical order. Along a line the margin-boxes
/// advance on the main axis. The first item after a break starts a new run.
fn baseline_flex_line<'a, 'b>(f: &'a Frag<'b>, first: bool) -> &'a [Frag<'b>] {
    let children = &f.children;
    let axes = FlexAxes::new(&f.style);
    if f.style.box_style.flex_wrap == FlexWrap::NoWrap { return children; }
    let edges = |c: &Frag<'_>| {
        let (lo, hi) = if axes.main_x {
            (c.pos.x - c.margin.left, c.pos.x + c.size.width + c.margin.right)
        } else {
            (c.pos.y - c.margin.top, c.pos.y + c.size.height + c.margin.bottom)
        };
        if axes.main_flip() { (-hi, -lo) } else { (lo, hi) }
    };
    let mut breaks = children.windows(2).enumerate()
        .filter(|(_, pair)| edges(&pair[1]).0 + crate::bfc::EPS < edges(&pair[0]).1)
        .map(|(i, _)| i + 1);
    if first != axes.wrap_reverse { &children[..breaks.next().unwrap_or(children.len())] }
    else { &children[breaks.next_back().unwrap_or(0)..] }
}

/// A vertical container with no lines of its own can export a child's
/// baseline. An empty container falls back to synthesis by its parent.
pub(crate) fn vertical_line_baseline(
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
    if let Some(pos) = f.grid_abspos.as_ref().and_then(|grid| grid.block_baselines[usize::from(!first)]) {
        return Some(clip(f.border.left + f.padding.left + pos));
    }
    if let Some(set) = f.vertical_baselines {
        return Some(clip(if first { set.first } else { set.last }));
    }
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
    let pos = if f.is_fieldset || source.is_some_and(|b| matches!(b.kind, BoxKind::Fieldset)) {
        // Fieldset layout puts the anonymous content box after the legend.
        children.next_back().and_then(export)
    } else if flex {
        let mut children = baseline_flex_line(f, first).iter().filter(in_flow);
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
        if abs.static_align.is_some() || abs.inline_owner.is_some() { continue; }
        if abs.b.static_inline {
            // A vertical BFC already recorded the physical cursor for an
            // out-of-flow inline between block siblings.
            if project_blocks && !parent.children.is_empty() {
                abs.static_align = Some(crate::paintable::StaticAlign {
                    rect: makepad_web_types::Rect::new(abs.static_pos.x, abs.static_pos.y, 0.0, 0.0),
                    x: u8::from(start_at_max(ws, true)) as f32,
                    y: u8::from(start_at_max(ws, false)) as f32,
                    safe_x: None, safe_y: None, align_in_cb: false,
                });
            }
            continue;
        }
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
            if ax.is_none() && ay.is_none()
                && (ws.inline_is_y() || !parent.lines.is_empty() || abs.b.inline_cb.is_some()) { continue; }
            (makepad_web_types::Rect::new(x, abs.static_pos.y, w, 0.0), used)
        };
        let (fx, safe_x) = ax.unwrap_or((u8::from(start_at_max(flow, true)) as f32, None));
        let (fy, safe_y) = ay.unwrap_or((u8::from(start_at_max(flow, false)) as f32, None));
        abs.static_align = Some(crate::paintable::StaticAlign {
            rect, x: fx, y: fy, safe_x, safe_y, align_in_cb: false,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::{Display, FlexDirection};
    use makepad_web_types::Size;
    use std::sync::Arc;

    #[test]
    fn vertical_container_resolves_item_width_and_padding_on_distinct_axes() {
        use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
        use makepad_web_css::{AlignItems, LengthPercentage, Position};
        use makepad_web_types::FixedTextMeasurer;

        let mut root = ComputedStyle::default();
        Arc::make_mut(Arc::make_mut(&mut root.inherited).ext.get_or_insert_with(Default::default))
            .set_extra(PropId::WritingMode, Some("vertical-rl".into()));
        root.box_style.display = Display::Flex;
        root.box_style.position = Position::Relative;
        root.box_style.align_items = AlignItems::FlexStart;
        root.box_style.width = LengthOrAuto::px(160.0);
        root.box_style.height = LengthOrAuto::px(90.0);
        let mut style = ComputedStyle::default();
        style.box_style.width = LengthOrAuto::Length(LengthPercentage::Percent(50.0));
        style.box_style.padding.left = LengthPercentage::Percent(10.0);
        let mut image = LayoutInputNode::element(2, "img", style.clone(), vec![]);
        if let LayoutInputNode::Element { replaced, .. } = &mut image {
            replaced.intrinsic_size = Some(Size::new(40.0, 20.0));
        }
        style.box_style.position = Position::Absolute;
        style.box_style.height = LengthOrAuto::px(40.0);
        let positioned = LayoutInputNode::element(3, "div", style.clone(), vec![]);
        let mut positioned_image = LayoutInputNode::element(4, "img", style, vec![]);
        if let LayoutInputNode::Element { replaced, .. } = &mut positioned_image {
            replaced.intrinsic_size = Some(Size::new(40.0, 20.0));
        }
        let tree = compute_layout(&LayoutInputNode::element(1, "div", root, vec![image, positioned, positioned_image]),
            Size::new(300.0, 200.0), &mut FixedTextMeasurer);
        for id in 2..=4 {
            let node = &tree.nodes[tree.index_of(LayoutNodeId(id)).unwrap()];
            assert_eq!((node.content_box.width, node.content_box.height), (80.0, 40.0));
            assert_eq!(node.border_box.width, 89.0);
        }
    }

    #[test]
    fn flex_vertical_writing_mode_baselines_and_scrollbar_deduction() {
        use crate::{compute_layout, LayoutInputNode as Node, LayoutNodeId};
        use makepad_web_css::{AlignItems, LengthPercentage, Overflow};
        use makepad_web_types::FixedTextMeasurer;
        for mode in ["vertical-lr", "vertical-rl"] {
            for overflow in [Overflow::Visible, Overflow::Auto, Overflow::Scroll] {
                let mut root = ComputedStyle::default();
                Arc::make_mut(Arc::make_mut(&mut root.inherited).ext.get_or_insert_with(Default::default))
                    .set_extra(PropId::WritingMode, Some(mode.into()));
                let bs = &mut root.box_style;
                bs.display = Display::Flex;
                bs.width = LengthOrAuto::px(100.0);
                bs.height = LengthOrAuto::px(80.0);
                bs.align_items = AlignItems::Baseline;
                bs.overflow_x = overflow;
                bs.overflow_y = overflow;
                let children = [(1, 25.0), (2, 45.0)].map(|(id, width)| {
                    let mut style = ComputedStyle::default();
                    style.inherited = root.inherited.clone();
                    style.box_style.width = LengthOrAuto::px(width);
                    style.box_style.height = LengthOrAuto::Length(LengthPercentage::Percent(50.0));
                    Node::element(id, "div", style, vec![])
                });
                let tree = compute_layout(&Node::element(0, "div", root, children.into()),
                    Size::new(300.0, 200.0), &mut FixedTextMeasurer);
                let a = tree.border_box(LayoutNodeId(1)).unwrap();
                let b = tree.border_box(LayoutNodeId(2)).unwrap();
                assert_eq!(a.x + a.width / 2.0, b.x + b.width / 2.0, "central baseline in {mode}");
                // Makepad paints overlay scrollbars. Their layout-space deduction is zero.
                assert_eq!((a.height, b.height, b.y - a.y), (40.0, 40.0, 40.0), "{mode} {overflow:?}");
            }
        }
    }

    #[test]
    fn vertical_atomic_baseline_respects_explicit_source_even_when_scrolling() {
        use makepad_web_css::Overflow;
        for (source, expected) in [(None, None), (Some("first"), Some(45.)), (Some("last"), Some(15.))] {
            let mut style = ComputedStyle::default();
            Arc::make_mut(Arc::make_mut(&mut style.inherited).ext.get_or_insert_with(Default::default))
                .set_extra(PropId::WritingMode, Some("vertical-rl".into()));
            style.box_style.display = Display::InlineBlock;
            style.box_style.overflow_x = Overflow::Hidden;
            style.box_style.overflow_y = Overflow::Hidden;
            style.box_style.ext.get_or_insert_with(Default::default)
                .set_extra(PropId::BaselineSource, source.map(str::to_owned));
            let mut child = BoxNode::new(BoxKind::Block, style.into(), None, 0, true);
            let mut f = Frag::new(&child);
            f.size = Size::new(60., 80.);
            f.vertical_baselines = Some(crate::paintable::VerticalBaselines { first: 45., last: 15. });
            assert_eq!(LaidOutAtom::of(&f, &child).baseline, expected);
            child.is_textarea = true;
            assert_eq!(LaidOutAtom::of(&f, &child).baseline, expected.filter(|_| source == Some("first")));
        }
    }

    #[test]
    fn flex_vertical_baseline_alignment_exports_nested_containers() {
        let mut style = ComputedStyle::default();
        let inherited = Arc::make_mut(&mut style.inherited);
        Arc::make_mut(inherited.ext.get_or_insert_with(Default::default))
            .set_extra(PropId::WritingMode, Some("vertical-rl".into()));
        let mut nested = Frag::bare(None, 0, Arc::new(style.clone()));
        let bs = &mut style.box_style;
        bs.display = Display::Flex;
        bs.flex_direction = FlexDirection::RowReverse;
        bs.flex_wrap = FlexWrap::Wrap;
        let mut flex = Frag::bare(None, 1, Arc::new(style));
        flex.size = Size::new(80., 40.);
        for (x, y, w) in [(50., 20., 30.), (50., 0., 20.), (0., 20., 40.), (0., 0., 10.)] {
            let mut item = Frag::bare(None, 2, nested.style.clone());
            item.pos = Point::new(x, y);
            item.size = Size::new(w, 20.);
            flex.children.push(item);
        }
        flex.pos.x = 5.;
        nested.children.push(flex);
        assert_eq!(vertical_line_baseline(&nested, None, None, true), Some(65.));
        assert_eq!(vertical_line_baseline(&nested, None, None, false), Some(25.));
    }

    #[test]
    fn vertical_baseline_skips_a_child_hidden_whole() {
        let mut style = ComputedStyle::default();
        let inherited = Arc::make_mut(&mut style.inherited);
        Arc::make_mut(inherited.ext.get_or_insert_with(Default::default))
            .set_extra(PropId::WritingMode, Some("vertical-rl".into()));
        let mut parent = Frag::bare(None, 0, Arc::new(style));
        parent.size = Size::new(80., 40.);
        for x in [40., 0.] {
            let mut child = Frag::bare(None, 1, parent.style.clone());
            (child.pos.x, child.size) = (x, Size::new(40., 40.));
            child.vertical_baselines = Some(crate::paintable::VerticalBaselines { first: 30., last: 10. });
            parent.children.push(child);
        }
        // A clamp hides the second (left) column's box whole; its cached set goes with it.
        crate::line_clamp_prune::hide_child_into(&mut parent.children[1], &mut Vec::new());
        assert_eq!(parent.children[1].vertical_baselines, None, "the hidden box keeps no column baselines");
        assert_eq!(vertical_line_baseline(&parent, None, None, true), Some(70.), "first: the surviving child");
        assert_eq!(vertical_line_baseline(&parent, None, None, false), Some(50.), "last: the surviving child, not the hidden one");
        // A hidden grid exports nothing either: its cached grid baseline pair is read first.
        let grid = crate::grid_place::GridAbsInfo {
            block_baselines: [Some(5.), Some(25.)], used_all_tracks: (Vec::new(), Vec::new()),
            used_explicit_range: (0..0, 0..0), inline: Default::default(), x_start: Vec::new(), x_end: Vec::new(),
            y_start: Vec::new(), y_end: Vec::new(), explicit: [0..0, 0..0], names: [Vec::new(), Vec::new()],
            padding: Default::default(), width: 40., height: 40., vertical: Some(true), rtl: false,
        };
        parent.children[1] = Frag::bare(None, 1, parent.style.clone());
        (parent.children[1].size, parent.children[1].grid_abspos) = (Size::new(40., 40.), Some(Box::new(grid)));
        assert_eq!(vertical_line_baseline(&parent, None, None, false), Some(25.), "a live grid exports its own last baseline");
        crate::line_clamp_prune::hide_child_into(&mut parent.children[1], &mut Vec::new());
        assert_eq!(parent.children[1].grid_abspos.as_ref().map(|g| g.block_baselines), Some([None, None]),
            "the hidden grid keeps no baseline pair");
        assert_eq!(vertical_line_baseline(&parent, None, None, false), Some(50.), "last: not the hidden grid's baseline");
    }
}
