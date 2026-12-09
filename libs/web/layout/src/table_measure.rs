#![forbid(unsafe_code)]

use super::{BoxKind, BoxNode, Ctx, EdgeSizes, LengthOrAuto, Table, TableLayout};
use crate::bfc::{box_edges, clamp, content_size, intrinsic_content_widths, outer_intrinsic_widths};
use makepad_web_css::{BoxStyle, LengthPercentage};

pub(super) fn fixed_layout(style: &BoxStyle) -> bool {
    style.table_layout == TableLayout::Fixed && matches!(style.width, LengthOrAuto::Length(_) | LengthOrAuto::Stretch(_))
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

#[derive(Clone, Copy, Default)]
pub(super) struct Column {
    pub(super) min: f32,
    pub(super) max: f32,
    pub(super) specified: bool,
}

// Increase spanned columns proportionally to their existing measures,
// sharing equally when the columns are empty.
pub(super) fn grow(values: &mut [f32], target: f32) {
    if values.is_empty() {
        return;
    }
    let sum: f32 = values.iter().sum();
    let extra = (target - sum).max(0.0);
    if extra == 0.0 {
        return;
    }
    let equal = 1.0 / values.len() as f32;
    for v in values {
        *v += extra * if sum > 0.0 { *v / sum } else { equal };
    }
}

pub(super) fn column_measures(ctx: &mut Ctx, t: &Table<'_>, width: Option<f32>, fixed: bool) -> Vec<Column> {
    let mut min = vec![0.0f32; t.ncols];
    let mut max = min.clone();
    let mut specified = vec![false; t.ncols];
    let col_base = width.map(|w| (w - t.outer_spacing()).max(0.0));
    for (i, (cw, cmin, cmax)) in t.col_widths.iter().enumerate() {
        if i >= t.ncols {
            break;
        }
        let lo = cmin.resolve_opt(col_base).map(|v| v.max(0.0));
        let hi = cmax.resolve_opt(col_base).map(|v| v.max(0.0));
        if let Some(v) = cw.resolve_opt(col_base).filter(|_| !mixed_percentage(cw)) {
            let v = clamp(v.max(0.0), lo.unwrap_or(0.0), hi.unwrap_or(f32::INFINITY));
            if fixed {
                min[i] = v;
            }
            max[i] = v;
            specified[i] = true;
        } else if let Some(lo) = lo {
            min[i] = min[i].max(lo);
            max[i] = max[i].max(lo);
        }
    }
    let mut contributions = Vec::with_capacity(t.cells.len());
    for cell in &t.cells {
        if fixed && cell.rows.start != 0 {
            continue;
        }
        if fixed && cell.cols.clone().all(|c| specified[c]) {
            continue;
        }
        let cs = &cell.node.style.box_style;
        let pb =
            box_edges(&cell.node.style, width.unwrap_or_default()).padding.horizontal() + cell.border.horizontal();
        let want = content_size(&cs.width, col_base, pb, cs.box_sizing).filter(|_| !mixed_percentage(&cs.width));
        let (lo, hi) = if fixed {
            let Some(v) = want else { continue };
            (v, v)
        } else {
            let pb_h = box_edges(&cell.node.style, width.unwrap_or_default()).padding.vertical()
                + cell.border.vertical();
            let cell_h = content_size(&cs.height, None, pb_h, cs.box_sizing);
            let (lo, hi) = if let Some(h) = cell_h {
                crate::bfc::intrinsic_content_widths_with_own_h(ctx, cell.node, h)
            } else {
                intrinsic_content_widths(ctx, cell.node)
            };
            let (min, max) = crate::bfc::min_max(&cs.min_width, &cs.max_width, width, pb, cs.box_sizing);
            (clamp(lo, min, max), clamp(want.map_or(hi, |w| w.max(lo)), min, max))
        };
        let extra = pb - (cell.cols.len() - 1) as f32 * t.hgap;
        contributions.push((cell.cols.clone(), lo + extra, hi + extra));
        if want.is_some() {
            specified[cell.cols.clone()].fill(true);
        }
    }
    distribute_spans(&mut min, &mut max, contributions);
    (0..t.ncols).map(|i| Column { min: min[i], max: max[i], specified: specified[i] }).collect()
}

/// Apply gap-adjusted cell contributions in increasing span order.
pub(super) fn distribute_spans(
    min: &mut [f32],
    max: &mut [f32],
    mut contributions: Vec<(std::ops::Range<usize>, f32, f32)>,
) {
    contributions.sort_by_key(|(span, _, _)| span.len());
    for (span, lo, hi) in contributions {
        let min_sum: f32 = min[span.clone()].iter().sum();
        let need = (lo - min_sum).max(0.0);
        if need > 0.0 {
            let slack: f32 = span.clone().map(|i| (max[i] - min[i]).max(0.0)).sum();
            if slack > 0.0 {
                let take = need.min(slack);
                for i in span.clone() {
                    min[i] += take * ((max[i] - min[i]).max(0.0) / slack);
                }
            }
            grow(&mut min[span.clone()], lo);
        }
        for i in span.clone() {
            max[i] = max[i].max(min[i]);
        }
        grow(&mut max[span], hi);
    }
}

pub(crate) fn intrinsic_table(ctx: &mut Ctx, b: &BoxNode<'_>, table: &Table<'_>) -> (f32, f32) {
    if b.style.box_style.is_query_container() { return (0., 0.) }
    if let Some(widths) = b.intrinsic.get() { return widths }
    let style = &b.style.box_style;
    let fixed = fixed_layout(style);
    let columns = column_measures(ctx, table, None, fixed);
    let gap = table.outer_spacing();
    let mut widths = (gap, gap);
    for (i, c) in columns.into_iter().enumerate() {
        if table.col_collapsed.get(i).copied().unwrap_or(false) {
            continue;
        }
        widths.0 += c.min;
        widths.1 += c.max;
    }
    // CSS Tables 3 §4.7: a fixed-layout table with a percentage width has a large
    // max-content contribution so shrink-to-fit / flex wrappers expand to fill space.
    if fixed && style.width.has_percent() && style.width.resolve_opt(None).is_none() {
        widths.1 = widths.1.max(10_000.0);
    }
    let pb_w = table.outer_border().map_or_else(
        || box_edges(&b.style, 0.0).pb_width(),
        |bdr| bdr.horizontal(),
    );
    for caption in b.children.iter().filter(|c| matches!(c.kind, BoxKind::TableCaption) && !c.is_out_of_flow()) {
        let (lo, _) = outer_intrinsic_widths(ctx, caption);
        let cap_min = (lo - pb_w).max(0.0);
        widths = (widths.0.max(cap_min), widths.1.max(cap_min));
    }
    b.intrinsic.set(Some(widths));
    widths
}

pub(super) fn column_widths(columns: &[Column], available: f32) -> Vec<f32> {
    let min: f32 = columns.iter().map(|c| c.min).sum();
    let max: f32 = columns.iter().map(|c| c.max).sum();
    if available < max {
        let factor = if max > min { ((available - min) / (max - min)).clamp(0.0, 1.0) } else { 0.0 };
        return columns.iter().map(|c| c.min + (c.max - c.min) * factor).collect();
    }
    let autos = columns.iter().filter(|c| !c.specified).count();
    let count = if autos > 0 { autos } else { columns.len() };
    let extra = (available - max) / count.max(1) as f32;
    columns.iter().map(|c| c.max + if !c.specified || autos == 0 { extra } else { 0.0 }).collect()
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
        cell.box_style.vertical_align = VerticalAlign::Middle;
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
                cell.box_style.min_height = LengthOrAuto::px(5.);
                cell.box_style.border_width = EdgeSizes::all(border);
                cell.box_style.border_style = [BorderStyle::Solid; 4];
                for side in 0..4 {
                    *cell.box_style.padding.side_mut(side) = LengthPercentage::Px(5.);
                }
                cell.box_style.vertical_align = VerticalAlign::Middle;
                LayoutInputNode::element(id + i as u32 + 1, "td", cell, vec![])
            }).collect();
            LayoutInputNode::element(id, "tr", style(Display::TableRow), cells)
        };
        let input = LayoutInputNode::element(0, "table", style(Display::Table), vec![row(1), row(4)]);
        let table = build_box_tree(&input).unwrap();
        let viewport = Size::new(200., 200.);
        let mut ctx = Ctx { measurer: &mut FixedTextMeasurer, viewport, clamp: Default::default(), fonts: Default::default() };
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
        table.box_style.table_layout = TableLayout::Fixed;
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
            table.box_style.table_layout = mode;
            let mut cell = table.anonymous_block();
            cell.box_style.display = Display::TableCell;
            cell.box_style.width = LengthOrAuto::Length(LengthPercentage::Calc(Arc::new(
                CalcNode::Value { px: 7., percent: 5. },
            )));
            cell.box_style.background_color = Color::rgb(128, 0, 0);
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
            assert_eq!(empty.style.box_style.background_color, Color::TRANSPARENT);
            assert_eq!(other.border_box.width, 100.);
            assert_eq!(other.style.box_style.background_color, Color::rgb(128, 0, 0));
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
