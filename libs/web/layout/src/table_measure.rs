#![forbid(unsafe_code)]

use super::{BoxKind, BoxNode, Ctx, EdgeSizes, LengthOrAuto, Table, TableLayout};
use crate::bfc::{box_edges, clamp, content_size, intrinsic_content_widths, outer_intrinsic_widths};
use makepad_web_css::{BoxSizing, BoxStyle, LengthPercentage, PropId};

thread_local! {
    static IN_CELL: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

pub(crate) fn inside_cell() -> bool { IN_CELL.get() > 0 }

/// Measure a cell's content. A table inside it does not widen itself for its
/// percentage columns, so they cannot inflate the columns around it.
fn in_cell<R>(measure: impl FnOnce() -> R) -> R {
    IN_CELL.with(|depth| depth.set(depth.get() + 1));
    let out = measure();
    IN_CELL.with(|depth| depth.set(depth.get() - 1));
    out
}

/// A max-content contribution wider than any containing block: shrink-to-fit
/// clamps it to the available width.
const HUGE_TABLE: f32 = 1_000_000.0;

/// Added to a max-content width that no table width satisfies (percentage columns
/// totalling 100% beside others); larger, so it can be told apart and taken off again.
const UNBOUNDED_PERCENT: f32 = 4.0 * HUGE_TABLE;

/// A flex or grid item's content size leaves out the unbounded part a percentage column
/// (its own, or a table's inside it) adds to max-content, which only block layout can clamp.
pub(crate) fn bounded_content_width(max_content: f32) -> f32 {
    if max_content >= UNBOUNDED_PERCENT { max_content - UNBOUNDED_PERCENT } else { max_content }
}

/// CSS Tables 3 §3.6: fixed layout applies unless the inline size is `auto` or
/// `max-content`; any `calc-size()` counts as a specified size.
pub(super) fn fixed_layout(style: &BoxStyle, flow: super::vertical::Flow) -> bool {
    let id = if flow.vertical() { PropId::Height } else { PropId::Width };
    style.misc.table_layout == TableLayout::Fixed
        && (!matches!(flow.inline_size(style).0, LengthOrAuto::Auto | LengthOrAuto::MaxContent)
            || style.calc_size_expression(id).is_some())
}

// CSS Values 3 §8.1.3 permits treating mixed length/percentage calculations
// on internal table boxes as auto. Pure lengths or percentages still take
// part in column measurement at their respective percentage bases.
fn mixed_percentage(value: &LengthOrAuto) -> bool {
    matches!(value, LengthOrAuto::Length(LengthPercentage::Calc(calc)) if calc.has_percent())
}

impl Table<'_> {
    pub(super) fn visible_cols(&self) -> usize {
        self.col_collapsed.iter().filter(|&&c| !c).count()
    }

    pub(super) fn outer_spacing(&self) -> f32 {
        let vis = self.visible_cols();
        if vis == 0 {
            0.0
        } else {
            self.hgap * (vis + 1) as f32
        }
    }

    pub(crate) fn outer_border(&self) -> Option<EdgeSizes> {
        let grid = self.edges.as_ref()?;
        let r0 = self.rows.iter().position(|r| !r.collapsed).unwrap_or(0);
        let r1 = self.rows.iter().rposition(|r| !r.collapsed).map_or(r0, |i| i + 1);
        let c0 = self.col_collapsed.iter().position(|&c| !c).unwrap_or(0);
        let c1 = self.col_collapsed.iter().rposition(|&c| !c).map_or(c0, |i| i + 1);
        if r0 >= r1 || c0 >= c1 {
            return Some(EdgeSizes::ZERO);
        }
        Some(grid.halves(r0..r1, c0..c1))
    }
}

/// One column's sizing inputs (CSS Tables 3 §3.9): content measures in px, a
/// percentage as a fraction, and whether a length width was specified.
#[derive(Clone, Copy, Default)]
pub(super) struct Column {
    pub(super) min: f32,
    pub(super) max: f32,
    pub(super) percent: Option<f32>,
    pub(super) constrained: bool,
    /// Padding and border a fixed-layout percentage adds to a `content-box` cell.
    pub(super) percent_pad: f32,
}

impl Column {
    /// Merge another contribution to the same column (§3.9.3). A specified
    /// width overrides content preferences but never another box's minimum.
    fn encompass(&mut self, other: Column) {
        self.max = match (self.constrained, other.constrained) {
            (true, false) => self.max.max(other.min),
            (false, true) => other.max.max(self.min),
            _ => self.max.max(other.max),
        };
        self.min = self.min.max(other.min);
        self.max = self.max.max(self.min);
        self.constrained |= other.constrained;
        self.percent_pad = self.percent_pad.max(other.percent_pad);
        self.percent = match (self.percent, other.percent) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
    }
}

fn percentage(value: &LengthOrAuto) -> Option<f32> {
    match value {
        LengthOrAuto::Length(LengthPercentage::Percent(p)) if *p > 0.0 => Some(p / 100.0),
        _ => None,
    }
}

fn column_box(cw: &LengthOrAuto, cmin: &LengthOrAuto, cmax: &LengthOrAuto) -> Column {
    let lo = cmin.resolve_opt(None).unwrap_or(0.0).max(0.0);
    let hi = cmax.resolve_opt(None).map(|v| v.max(0.0));
    let width = cw.resolve_opt(None).filter(|_| !mixed_percentage(cw)).map(|v| v.max(0.0));
    let width = width.map(|v| v.min(hi.unwrap_or(f32::INFINITY)).max(lo));
    Column { min: lo, max: width.unwrap_or(lo).max(lo), percent: percentage(cw), constrained: width.is_some(), ..Column::default() }
}

pub(super) fn column_measures(ctx: &mut Ctx, t: &Table<'_>, width: Option<f32>, fixed: bool) -> Vec<Column> {
    let mut columns = vec![Column::default(); t.ncols];
    for (column, (cw, cmin, cmax)) in columns.iter_mut().zip(&t.col_widths) {
        *column = column_box(cw, cmin, cmax);
        if fixed && column.constrained {
            column.min = column.max;
        }
    }
    // A column element's width wins over the first row's cells in fixed layout.
    let from_col: Vec<bool> = columns.iter().map(|c| c.constrained || c.percent.is_some()).collect();
    let mut spans = Vec::new();
    for cell in &t.cells {
        if fixed && (cell.rows.start != 0 || cell.cols.clone().all(|c| from_col[c])) {
            continue;
        }
        let cs = &cell.node.style.box_style;
        // Percentage padding depends on the table's width: it takes no part in sizing columns.
        let edges = box_edges(&cell.node.style, 0.0);
        let padding = t.flow.logical_edges(edges.padding);
        let pb = padding.horizontal() + cell.border.horizontal();
        let (size, min_size, max_size) = t.flow.inline_size(cs);
        let want = content_size(size, None, pb, cs.limits.box_sizing).filter(|_| !mixed_percentage(size));
        let percent = percentage(size);
        let measure = if fixed {
            let spacing = (cell.cols.len() - 1) as f32 * t.hgap;
            let outer = want.map(|w| (w + pb - spacing).max(0.0));
            let content = if outer.is_none() && percent.is_none() && t.flow.vertical() {
                (in_cell(|| super::vertical::cell_inline_sizes(ctx, cell.node, pb)).1 - spacing).max(0.0)
            } else if outer.is_none() && percent.is_none() {
                (cell_content_widths(ctx, cell.node, cell.border, None).1 + pb - spacing).max(0.0)
            } else {
                0.0
            };
            Column {
                min: outer.unwrap_or(0.0),
                max: outer.unwrap_or(content),
                percent,
                constrained: outer.is_some(),
                percent_pad: if percent.is_some() && cs.limits.box_sizing == BoxSizing::ContentBox { pb } else { 0.0 },
            }
        } else if t.flow.vertical() {
            let (lo, hi) = in_cell(|| super::vertical::cell_inline_sizes(ctx, cell.node, pb));
            let (min, max) = crate::bfc::min_max(min_size, max_size, None, pb, cs.limits.box_sizing);
            let lo = clamp(lo - pb, min, max);
            let hi = want.map_or_else(|| clamp(hi - pb, min, max), |w| clamp(w, min, max));
            Column { min: lo + pb, max: hi.max(lo) + pb, percent, constrained: want.is_some(), ..Column::default() }
        } else {
            let pb_h = edges.padding.vertical() + cell.border.vertical();
            let cell_h = content_size(&cs.height, None, pb_h, cs.limits.box_sizing);
            let (lo, hi) = in_cell(|| cell_content_widths(ctx, cell.node, cell.border, cell_h));
            let (min, max) = crate::bfc::min_max(&cs.limits.min_width, &cs.limits.max_width, width, pb, cs.limits.box_sizing);
            let lo = clamp(lo, min, max);
            let hi = want.map_or_else(|| clamp(hi, min, max), |w| clamp(w, min, max));
            Column { min: lo + pb, max: hi.max(lo) + pb, percent, constrained: want.is_some(), ..Column::default() }
        };
        if cell.cols.len() == 1 && (fixed || !cell.spanned) {
            let column = &mut columns[cell.cols.start];
            if fixed {
                *column = measure;
            } else {
                column.encompass(measure);
            }
        } else {
            spans.push((cell.cols.clone(), measure));
        }
    }
    distribute_spans(&mut columns, spans, t.hgap, fixed);
    if !fixed {
        // Percentages beyond 100% in column order are dropped.
        let mut left = 1.0f32;
        for column in &mut columns {
            if let Some(p) = &mut column.percent {
                *p = p.min(left);
                left -= *p;
            }
        }
    }
    columns
}

/// Fold spanning cells into their columns, narrowest spans first.
fn distribute_spans(columns: &mut [Column], mut spans: Vec<(std::ops::Range<usize>, Column)>, gap: f32, fixed: bool) {
    spans.sort_by_key(|(span, _)| span.len());
    for (span, cell) in spans {
        let n = span.len();
        let part = &mut columns[span];
        if fixed {
            // The first row's spanning cell divides its width evenly.
            for column in part {
                if !column.constrained && column.percent.is_none() {
                    *column = Column {
                        min: cell.min / n as f32,
                        max: cell.max / n as f32,
                        percent: cell.percent.map(|p| p / n as f32),
                        constrained: cell.constrained,
                        // A spanning cell's percentage is of the columns alone.
                        percent_pad: 0.0,
                    };
                }
            }
            continue;
        }
        if let Some(percent) = cell.percent {
            let extra = percent - part.iter().filter_map(|c| c.percent).sum::<f32>();
            let free: f32 = part.iter().filter(|c| c.percent.is_none()).map(|c| c.max).sum();
            let count = part.iter().filter(|c| c.percent.is_none()).count();
            if extra > 0.0 && count > 0 {
                for column in part.iter_mut().filter(|c| c.percent.is_none()) {
                    column.percent = Some(extra * if free > 0.0 { column.max / free } else { 1.0 / count as f32 });
                }
            }
        }
        let spacing = (n - 1) as f32 * gap;
        if cell.min - spacing > part.iter().map(|c| c.min).sum::<f32>() {
            let widths = column_widths(part, cell.min - spacing, false);
            for (column, width) in part.iter_mut().zip(widths) {
                column.min = column.min.max(width);
                column.max = column.max.max(column.min);
            }
        }
        // The max-content excess goes to automatic columns, then specified
        // ones; an automatic cell leaves a span of specified columns alone.
        let extra = cell.max - spacing - part.iter().map(|c| c.max).sum::<f32>();
        if extra > 0.0 && cell.percent.is_none() && part.iter().any(|c| c.percent.is_some())
            && part.iter().any(|c| c.percent.is_none()) {
            // Percentage columns take their share of the spanning width; what is left goes
            // to automatic columns, else to the percentages, before specified widths.
            let total = cell.max - spacing;
            let mut widths: Vec<f32> = part.iter().map(|c| c.percent.map_or(c.max, |p| (p * total).max(c.min))).collect();
            let over = total - widths.iter().sum::<f32>();
            if over > 0.0 && !share(&mut widths, part, over, |c| c.percent.is_none() && !c.constrained, |c, _| c.max) {
                share(&mut widths, part, over, |c| c.percent.is_some(), |c, _| c.percent.unwrap_or(0.0));
            }
            for (column, width) in part.iter_mut().zip(widths) {
                column.max = column.max.max(width);
            }
        } else if extra > 0.0 && (cell.constrained || part.iter().any(|c| !c.constrained)) {
            let mut widths: Vec<f32> = part.iter().map(|c| c.max).collect();
            let done = share(&mut widths, part, extra, |c| c.percent.is_none() && !c.constrained, |c, _| c.max)
                || share(&mut widths, part, extra, |c| c.percent.is_none(), |c, _| c.max);
            if !done {
                share(&mut widths, part, extra, |_| true, |c, _| c.max);
            }
            for (column, width) in part.iter_mut().zip(widths) {
                column.max = width;
            }
        }
    }
}

/// Add `extra` to the chosen columns in proportion to `weight`, or equally
/// when every weight is zero. Returns whether any column was chosen.
fn share(widths: &mut [f32], columns: &[Column], extra: f32, choose: impl Fn(&Column) -> bool,
    weight: impl Fn(&Column, f32) -> f32) -> bool {
    let (mut count, mut total) = (0usize, 0.0f32);
    for (c, w) in columns.iter().zip(widths.iter()).filter(|(c, _)| choose(c)) {
        count += 1;
        total += weight(c, *w);
    }
    if count == 0 {
        return false;
    }
    for (c, w) in columns.iter().zip(widths).filter(|(c, _)| choose(c)) {
        let part = if total > 0.0 { weight(c, *w) / total } else { 1.0 / count as f32 };
        *w += extra * part;
    }
    true
}

/// Used column widths for `available` px (excluding spacing).
pub(super) fn column_widths(columns: &[Column], available: f32, fixed: bool) -> Vec<f32> {
    if fixed {
        return fixed_widths(columns, available);
    }
    // Four increasingly generous guesses: every column at its minimum, then
    // percentages honoured, then specified widths, then max-content.
    let guess = |step: usize| -> Vec<f32> {
        columns.iter().map(|c| match c.percent {
            Some(p) if step > 0 => (p * available).max(c.min),
            Some(_) => c.min,
            None if step == 3 || step == 2 && c.constrained => c.max,
            None => c.min,
        }).collect()
    };
    let mut below = guess(0);
    let mut below_sum: f32 = below.iter().sum();
    if available <= below_sum {
        return below;
    }
    for step in 1..4 {
        let above = guess(step);
        let above_sum: f32 = above.iter().sum();
        if available <= above_sum {
            let f = if above_sum > below_sum { (available - below_sum) / (above_sum - below_sum) } else { 1.0 };
            return below.iter().zip(&above).map(|(a, b)| a + (b - a) * f).collect();
        }
        (below, below_sum) = (above, above_sum);
    }
    let extra = available - below_sum;
    let mut widths = below;
    let auto = |c: &Column| c.percent.is_none() && !c.constrained;
    let done = share(&mut widths, columns, extra, |c| auto(c) && c.max > 0.0, |c, _| c.max)
        || share(&mut widths, columns, extra, auto, |_, _| 0.0)
        || share(&mut widths, columns, extra, |c| c.percent.is_none() && c.max > 0.0, |c, _| c.max)
        || share(&mut widths, columns, extra, |c| c.percent.is_some_and(|p| p > 0.0), |c, _| c.percent.unwrap_or(0.0));
    if !done {
        share(&mut widths, columns, extra, |_| true, |_, _| 0.0);
    }
    widths
}

/// CSS Tables 3 §3.9.2: specified widths are kept, percentages take what is
/// left, and automatic columns share the remainder equally.
fn fixed_widths(columns: &[Column], available: f32) -> Vec<f32> {
    let fixed = |c: &Column| c.percent.is_none() && c.constrained;
    let auto = |c: &Column| c.percent.is_none() && !c.constrained;
    let fixed_sum: f32 = columns.iter().filter(|c| fixed(c)).map(|c| c.max).sum();
    let percent_width = |c: &Column, p: f32| p * available + c.percent_pad;
    let percent_sum: f32 = columns.iter().filter_map(|c| c.percent.map(|p| percent_width(c, p))).sum();
    let has_auto = columns.iter().any(auto);
    let room = (available - fixed_sum).max(0.0);
    // Without automatic or non-empty specified columns, percentages fill the table.
    let target = if !has_auto && fixed_sum <= 0.0 { room } else { percent_sum.min(room) };
    let scale = if percent_sum > 0.0 { target / percent_sum } else { 0.0 };
    let mut widths: Vec<f32> = columns.iter().map(|c| match c.percent {
        Some(p) => percent_width(c, p) * scale,
        None if c.constrained => c.max,
        None => 0.0,
    }).collect();
    let extra = available - widths.iter().sum::<f32>();
    if extra > 0.0 {
        let done = share(&mut widths, columns, extra, auto, |_, _| 0.0)
            || share(&mut widths, columns, extra, |c| fixed(c) && c.max > 0.0, |c, _| c.max)
            || share(&mut widths, columns, extra, |c| c.percent.is_some_and(|p| p > 0.0), |c, _| c.percent.unwrap_or(0.0));
        if !done {
            share(&mut widths, columns, extra, |_| true, |_, _| 0.0);
        }
    }
    widths
}

/// Min-content and max-content widths of a horizontal table's cell at its own content
/// height `own_h`. A vertical cell's widths are its block size, which takes laying it out.
fn cell_content_widths<'a>(ctx: &mut Ctx, cell: &'a BoxNode<'a>, border: EdgeSizes, own_h: Option<f32>) -> (f32, f32) {
    use crate::measure_cache::{intrinsic_cached, IntrinsicKind};
    let args = [own_h, Some(border.top), Some(border.right), Some(border.bottom), Some(border.left)];
    intrinsic_cached(ctx, cell, IntrinsicKind::Cell, args, |ctx| cell_widths(ctx, cell, border, own_h))
}

fn cell_widths<'a>(ctx: &mut Ctx, cell: &'a BoxNode<'a>, border: EdgeSizes, own_h: Option<f32>) -> (f32, f32) {
    if cell.style.inherited.writing_mode().is_vertical() {
        let mut e = box_edges(&cell.style, 0.0);
        e.border = border;
        let pb = e.pb_width();
        let height = own_h.map(|h| h + e.pb_height());
        if let Some(f) = crate::bfc_wm::layout_cell(ctx, cell, height, None, e) {
            let w = (f.size.width - pb).max(0.0);
            return (w, w);
        }
    }
    match own_h {
        Some(h) => crate::bfc::intrinsic_content_widths_with_own_h(ctx, cell, h),
        None => intrinsic_content_widths(ctx, cell),
    }
}

pub(crate) fn intrinsic_table(ctx: &mut Ctx, b: &BoxNode<'_>, table: &Table<'_>) -> (f32, f32) {
    use crate::measure_cache::{intrinsic_cached, IntrinsicKind};
    // A vertical table's measurements run along its rows. Keep this key
    // separate from the query for physical content widths.
    intrinsic_cached(ctx, b, IntrinsicKind::Table, [None; 5], |ctx| table_widths(ctx, b, table))
}

fn table_widths(ctx: &mut Ctx, b: &BoxNode<'_>, table: &Table<'_>) -> (f32, f32) {
    let style = &b.style.box_style;
    let fixed = fixed_layout(style, table.flow);
    let (size, _, _) = table.flow.inline_size(style);
    let columns = column_measures(ctx, table, None, fixed);
    let gap = table.outer_spacing();
    let mut widths = (gap, gap);
    // §3.9.1: a percentage column's content asks for a table wide enough
    // that the percentage holds it, and the rest must fit what is left over.
    let (mut percent, mut rest, mut implied) = (0.0f32, 0.0f32, 0.0f32);
    let mut max_sum = 0.0;
    let mut unbounded = false;
    for (i, c) in columns.into_iter().enumerate() {
        if table.col_collapsed.get(i).copied().unwrap_or(false) {
            continue;
        }
        widths.0 += c.min;
        max_sum += c.max;
        match c.percent {
            Some(p) if p > 0.0 => {
                percent += p;
                implied = implied.max(c.max / p);
            }
            _ => rest += c.max,
        }
    }
    let nested = inside_cell();
    // A `max-content` table is its columns' preferred widths: percentages do not widen it.
    if nested || *size == LengthOrAuto::MaxContent {
        implied = 0.0;
    } else if !fixed && rest > 0.0 && percent > 0.0 {
        if percent < 1.0 {
            implied = implied.max(rest / (1.0 - percent));
        } else {
            unbounded = true;
        }
    }
    widths.1 += max_sum.max(implied);
    if unbounded && *size != LengthOrAuto::MaxContent {
        widths.1 += UNBOUNDED_PERCENT;
    }
    // CSS Tables 3 §4.7: a fixed-layout table with a percentage width has a large
    // max-content contribution so shrink-to-fit / flex wrappers expand to fill space.
    if fixed && size.has_percent() && size.resolve_opt(None).is_none() {
        widths.1 = widths.1.max(HUGE_TABLE);
    }
    let pb_w = table.outer_border().map_or_else(
        || box_edges(&b.style, 0.0).pb_width(),
        |bdr| bdr.horizontal(),
    );
    let captions = b.children.iter().filter(|c| matches!(c.kind, BoxKind::TableCaption) && !c.is_out_of_flow());
    for caption in captions.filter(|_| !table.flow.vertical()) {
        let lo = if caption.style.inherited.writing_mode().is_vertical() {
            let f = super::caption::layout_caption(ctx, caption, ctx.viewport.width);
            f.size.width + f.margin.horizontal()
        } else {
            outer_intrinsic_widths(ctx, caption).0
        };
        let cap_min = (lo - pb_w).max(0.0);
        widths = (widths.0.max(cap_min), widths.1.max(cap_min));
    }
    widths
}

pub(super) fn offsets_with_collapsed(widths: &[f32], collapsed: &[bool], gap: f32) -> Vec<f32> {
    let has_visible = collapsed.iter().any(|&c| !c);
    let mut at = Vec::with_capacity(widths.len() + 1);
    let mut cursor = if has_visible { gap } else { 0.0 };
    at.push(cursor);
    for (i, w) in widths.iter().enumerate() {
        if !collapsed.get(i).copied().unwrap_or(false) {
            cursor += *w + gap;
        }
        at.push(cursor);
    }
    at
}

#[cfg(test)]
mod tests {
    use crate::bfc::{layout_box, Constraint, Ctx, WidthMode};
    use crate::box_tree::build_box_tree;
    use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
    use makepad_web_css::{CalcNode, ComputedStyle, Display, LengthOrAuto, LengthPercentage, PropId, TableLayout, VerticalAlign};
    use makepad_web_types::{BorderStyle, Color, EdgeSizes, FixedTextMeasurer, Size};
    use std::sync::Arc;

    fn style(display: Display) -> ComputedStyle {
        let mut style = ComputedStyle::default();
        style.box_style.display = display;
        style
    }

    #[test]
    fn middle_cell_includes_collapsed_descendant_margin_in_flow_extent() {
        let mut leaf = style(Display::Block);
        leaf.box_style.height = LengthOrAuto::px(20.);
        leaf.box_style.margin.bottom = LengthOrAuto::px(50.);
        let child = LayoutInputNode::element(3, "div", leaf, vec![]);
        let wrapper = LayoutInputNode::element(2, "div", style(Display::Block), vec![child]);
        let mut cell = style(Display::TableCell);
        cell.box_style.misc_mut().vertical_align = VerticalAlign::Middle;
        let cell = LayoutInputNode::element(1, "td", cell, vec![wrapper]);
        let table = LayoutInputNode::element(0, "table", style(Display::Table), vec![cell]);
        let tree = compute_layout(&table, Size::new(200., 100.), &mut FixedTextMeasurer);
        let rect = |id| tree.border_box(LayoutNodeId(id)).unwrap();
        assert_eq!(rect(1).height, 70., "the collapsed margin contributes to row height");
        assert_eq!(rect(2).y, 0., "the collapsed margin is occupied space for middle alignment");
    }

    #[test]
    fn empty_table_rows_supply_first_and_last_baselines() {
        let row = |id| {
            let cells = [5., 20.].into_iter().enumerate().map(|(i, border)| {
                let mut cell = style(Display::TableCell);
                cell.box_style.limits_mut().min_height = LengthOrAuto::px(5.);
                cell.box_style.border_width = EdgeSizes::all(border);
                cell.box_style.paint_mut().border_style = [BorderStyle::Solid; 4];
                for side in 0..4 {
                    *cell.box_style.padding.side_mut(side) = LengthPercentage::Px(5.);
                }
                cell.box_style.misc_mut().vertical_align = VerticalAlign::Middle;
                LayoutInputNode::element(id + i as u32 + 1, "td", cell, vec![])
            }).collect();
            LayoutInputNode::element(id, "tr", style(Display::TableRow), cells)
        };
        let input = LayoutInputNode::element(0, "table", style(Display::Table), vec![row(1), row(4)]);
        let table = build_box_tree(&input).unwrap();
        let viewport = Size::new(200., 200.);
        let mut ctx = Ctx { measurer: &mut FixedTextMeasurer, viewport, clamp: Default::default(), orthogonal_limit: None, frame: None, counter: Default::default(), fonts: Default::default(), named_scopes: Default::default() };
        let constraint = Constraint { cb_width: viewport.width, cb_height: Some(viewport.height),
            width: WidthMode::Stretch, forced_height: None, independent: true };
        let frag = layout_box(&mut ctx, &table, &constraint);
        assert_eq!(frag.size.height, 100., "cell min-height adds no space to the two 50px rows");
        assert_eq!(frag.first_baseline, Some(40.));
        assert_eq!(frag.last_baseline, Some(90.));
    }

    #[test]
    fn specified_cell_height_slack_does_not_inflate_baseline_aligned_rows() {
        let row = |id| {
            let cells = ["a", "b", ""].into_iter().enumerate().map(|(i, text)| {
                let cell_id = id + i as u32 + 1;
                let mut cell = style(Display::TableCell);
                cell.box_style.height = LengthOrAuto::px(48.);
                let children = if text.is_empty() { vec![] } else { vec![LayoutInputNode::text(cell_id + 10, text)] };
                LayoutInputNode::element(cell_id, "td", cell, children)
            }).collect();
            LayoutInputNode::element(id, "tr", style(Display::TableRow), cells)
        };
        let mut table = style(Display::Table);
        table.box_style.misc_mut().table_layout = TableLayout::Fixed;
        table.box_style.width = LengthOrAuto::px(150.);
        let table = LayoutInputNode::element(0, "table", table, vec![row(1), row(5)]);
        let tree = compute_layout(&table, Size::new(200., 200.), &mut FixedTextMeasurer);
        let rect = |id| tree.border_box(LayoutNodeId(id)).unwrap();
        assert_eq!(rect(5).y, 48.);
        assert_eq!(rect(0).height, 96.);
    }

    #[test]
    fn table_fixed_and_auto_calc_widths_and_empty_cells_hide() {
        for mode in [TableLayout::Fixed, TableLayout::Auto] {
            let mut table = ComputedStyle::default();
            table.box_style.display = Display::Table;
            table.box_style.width = LengthOrAuto::px(300.);
            table.box_style.misc_mut().table_layout = mode;
            let mut cell = table.anonymous_block();
            cell.box_style.display = Display::TableCell;
            cell.box_style.width = LengthOrAuto::Length(LengthPercentage::Calc(Arc::new(
                CalcNode::Value { px: 7., percent: 5. },
            )));
            cell.box_style.paint_mut().background_color = Color::rgb(128, 0, 0);
            let ext = Arc::make_mut(&mut cell.inherited).ext.get_or_insert_with(Default::default);
            Arc::make_mut(ext).set_extra(PropId::EmptyCells, Some("hide".into()));
            let empty = LayoutInputNode::element(1, "td", cell.clone(), vec![]);
            cell.box_style.width = LengthOrAuto::px(100.);
            let other = LayoutInputNode::element(2, "td", cell, vec![LayoutInputNode::text(3, "x")]);
            let input = LayoutInputNode::element(0, "table", table, vec![empty, other]);
            let tree = compute_layout(&input, Size::new(500., 200.), &mut FixedTextMeasurer);
            let empty = tree.find(LayoutNodeId(1)).unwrap();
            let other = tree.find(LayoutNodeId(2)).unwrap();
            assert_eq!(empty.border_box.width, 200., "{mode:?} mixed calc takes the automatic column share");
            assert_eq!(empty.style.box_style.paint.background_color, Color::TRANSPARENT);
            assert_eq!(other.border_box.width, 100.);
            assert_eq!(other.style.box_style.paint.background_color, Color::rgb(128, 0, 0));
        }
    }

    #[test]
    fn table_row_keeps_empty_inline_boxes_and_skips_anonymous_whitespace() {
        let mut table = ComputedStyle::default();
        table.box_style.display = Display::Table;
        let mut row = table.anonymous_block();
        row.box_style.display = Display::TableRow;
        let mut cell = row.clone();
        cell.box_style.display = Display::TableCell;
        cell.box_style.width = LengthOrAuto::px(30.);
        let labeled = |id| LayoutInputNode::element(id, "td", cell.clone(), vec![LayoutInputNode::text(id + 10, "x")]);
        let pseudo = LayoutInputNode::element(6, "::before", ComputedStyle::default(), vec![LayoutInputNode::text(7, " ")]);
        let top = LayoutInputNode::element(1, "tr", row.clone(), vec![LayoutInputNode::text(8, " "), pseudo, labeled(2)]);
        let bottom = LayoutInputNode::element(3, "tr", row, vec![labeled(4), LayoutInputNode::text(9, " "), labeled(5)]);
        let input = LayoutInputNode::element(0, "table", table, vec![top, bottom]);
        let tree = compute_layout(&input, Size::new(200., 100.), &mut FixedTextMeasurer);
        let x = |id| tree.border_box(LayoutNodeId(id)).unwrap().x;
        assert!(x(2) > x(4), "the authored inline box generates an anonymous first cell");
        assert_eq!(x(2), x(5), "the text nodes between cells do not generate columns");
    }
}
