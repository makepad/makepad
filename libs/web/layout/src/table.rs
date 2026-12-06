//! Table formatting in three passes. Assign cells to slots within each row
//! group, size the shared columns, then distribute heights and align contents.

use crate::bfc::{
    box_edges, clamp, content_size, height_sensitive, intrinsic_content_widths, layout_box, layout_box_with_border, outer_intrinsic_widths,
    Constraint, Ctx, Inner, WidthMode, EPS,
};
use crate::box_tree::{BoxKind, BoxNode};
use crate::table_borders::EdgeGrid;
use crate::paintable::{AbsPending, Frag, FragItem};
use makepad_web_css::{BorderCollapse, Display, LengthOrAuto, TableLayout, VerticalAlign};
use makepad_web_types::{BorderStyle, EdgeSizes, Point, Size};
use std::ops::Range;
use std::sync::Arc;

const MAX_TABLE_COLS: usize = 1_000;
const MAX_TABLE_SPAN: usize = 1_000;

pub(crate) struct Cell<'a> {
    pub(crate) node: &'a BoxNode<'a>,
    pub(crate) cols: Range<usize>,
    pub(crate) rows: Range<usize>,
    border: EdgeSizes,
}

pub(crate) struct Row<'a> {
    // When the column cap is reached, extra cells continue on another line.
    pub(crate) node: Option<&'a BoxNode<'a>>,
    cells: Range<usize>,
}
pub(crate) struct Group<'a> {
    pub(crate) node: &'a BoxNode<'a>,
    pub(crate) rows: Range<usize>,
}
pub(crate) struct Table<'a> {
    pub(crate) groups: Vec<Group<'a>>,
    pub(crate) rows: Vec<Row<'a>>,
    pub(crate) cells: Vec<Cell<'a>>,
    pub(crate) ncols: usize,
    edges: Option<EdgeGrid>,
    hgap: f32,
    vgap: f32,
}

// The first available contiguous run. Each entry is the exclusive end row
// of the last cell in that column. No rows-by-columns matrix is allocated.
fn next_slot(ends: &[usize], row: usize, mut col: usize, span: usize) -> Option<Range<usize>> {
    while col < MAX_TABLE_COLS {
        let end = (col + span).min(MAX_TABLE_COLS);
        let occupied = (col..end.min(ends.len())).find(|&c| ends[c] > row);
        match occupied {
            Some(c) => col = c + 1,
            None => return Some(col..end),
        }
    }
    None
}

impl<'a> Table<'a> {
    pub(crate) fn new(b: &'a BoxNode<'a>) -> Self {
        let inherited = &b.style.inherited;
        let collapse = inherited.border_collapse == BorderCollapse::Collapse;
        let mut table = Table {
            groups: Vec::new(),
            rows: Vec::new(),
            cells: Vec::new(),
            ncols: 0,
            edges: None,
            hgap: if collapse { 0.0 } else { inherited.border_spacing_h.max(0.0) },
            vgap: if collapse { 0.0 } else { inherited.border_spacing_v.max(0.0) },
        };
        let mut groups: Vec<_> =
            b.children.iter().filter(|c| matches!(c.kind, BoxKind::TableRowGroup) && !c.is_out_of_flow()).collect();
        groups.sort_by_key(|g| match g.style.box_style.display {
            Display::TableHeaderGroup => 0,
            Display::TableFooterGroup => 2,
            _ => 1,
        });
        for group in groups {
            let start = table.rows.len();
            let rows: Vec<_> =
                group.children.iter().filter(|c| matches!(c.kind, BoxKind::TableRow) && !c.is_out_of_flow()).collect();
            let mut ends = Vec::new();
            for (i, &source) in rows.iter().enumerate() {
                let mut row_node = Some(source);
                let mut first = table.cells.len();
                let mut col = 0;
                for child in &source.children {
                    let BoxKind::TableCell { colspan, rowspan } = child.kind else { continue };
                    if child.is_out_of_flow() {
                        continue;
                    }
                    let cols = usize::from(colspan).clamp(1, MAX_TABLE_SPAN);
                    let left = rows.len() - i;
                    let height = if rowspan == 0 { left } else { usize::from(rowspan).min(MAX_TABLE_SPAN).min(left) };
                    let slots = loop {
                        if let Some(slots) = next_slot(&ends, table.rows.len(), col, cols) {
                            break slots;
                        }
                        table.rows.push(Row { node: row_node.take(), cells: first..table.cells.len() });
                        first = table.cells.len();
                        col = 0;
                    };
                    let y = table.rows.len();
                    col = slots.end;
                    ends.resize(ends.len().max(col), 0);
                    ends[slots.clone()].fill(y + height);
                    table.ncols = table.ncols.max(col);
                    table.cells.push(Cell { node: child, cols: slots, rows: y..y + height, border: child.style.box_style.border_width });
                }
                table.rows.push(Row { node: row_node, cells: first..table.cells.len() });
            }
            table.groups.push(Group { node: group, rows: start..table.rows.len() });
        }
        if collapse {
            let edges = EdgeGrid::new(&table, b);
            for cell in &mut table.cells {
                cell.border = edges.halves(cell.rows.clone(), cell.cols.clone());
            }
            table.edges = Some(edges);
        }
        table
    }

    fn outer_spacing(&self) -> f32 {
        if self.ncols == 0 {
            0.0
        } else {
            self.hgap * (self.ncols + 1) as f32
        }
    }

    pub(crate) fn outer_border(&self) -> Option<EdgeSizes> {
        self.edges.as_ref().map(|grid| grid.halves(0..self.rows.len(), 0..self.ncols))
    }

}

#[derive(Clone, Copy, Default)]
struct Column {
    min: f32,
    max: f32,
    specified: bool,
}

// Increase spanned columns proportionally to their existing measures,
// sharing equally when the columns are empty.
fn grow(values: &mut [f32], target: f32) {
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

fn column_measures(ctx: &mut Ctx, t: &Table<'_>, width: Option<f32>, fixed: bool) -> Vec<Column> {
    let mut min = vec![0.0f32; t.ncols];
    let mut max = min.clone();
    let mut specified = vec![false; t.ncols];
    let mut contributions = Vec::with_capacity(t.cells.len());
    for cell in &t.cells {
        if fixed && cell.rows.start != 0 {
            continue;
        }
        let cs = &cell.node.style.box_style;
        let pb =
            box_edges(&cell.node.style, width.unwrap_or_default()).padding.horizontal() + cell.border.horizontal();
        let want = content_size(&cs.width, width, pb, cs.box_sizing);
        let (lo, hi) = if fixed {
            let Some(v) = want else { continue };
            (v, v)
        } else {
            let (lo, hi) = intrinsic_content_widths(ctx, cell.node);
            let (min, max) = crate::bfc::min_max(&cs.min_width, &cs.max_width, width, pb, cs.box_sizing);
            (clamp(lo, min, max), clamp(want.map_or(hi, |w| w.max(lo)), min, max))
        };
        let extra = pb - (cell.cols.len() - 1) as f32 * t.hgap;
        contributions.push((cell.cols.clone(), lo + extra, hi + extra));
        if want.is_some() {
            specified[cell.cols.clone()].fill(true);
        }
    }
    contributions.sort_by_key(|(span, _, _)| span.len());
    for (span, lo, hi) in contributions {
        grow(&mut min[span.clone()], lo);
        for i in span.clone() {
            max[i] = max[i].max(min[i]);
        }
        grow(&mut max[span], hi);
    }
    (0..t.ncols).map(|i| Column { min: min[i], max: max[i], specified: specified[i] }).collect()
}

pub(crate) fn intrinsic_table(ctx: &mut Ctx, b: &BoxNode<'_>, table: &Table<'_>) -> (f32, f32) {
    if b.style.box_style.is_query_container() { return (0., 0.) }
    if let Some(widths) = b.intrinsic.get() { return widths }
    let style = &b.style.box_style;
    let fixed = style.table_layout == TableLayout::Fixed && matches!(style.width, LengthOrAuto::Length(_));
    let columns = column_measures(ctx, table, None, fixed);
    let gap = table.outer_spacing();
    let mut widths = (gap, gap);
    for c in columns {
        widths.0 += c.min;
        widths.1 += c.max;
    }
    for caption in b.children.iter().filter(|c| matches!(c.kind, BoxKind::TableCaption) && !c.is_out_of_flow()) {
        let (lo, hi) = outer_intrinsic_widths(ctx, caption);
        widths = (widths.0.max(lo), widths.1.max(hi));
    }
    b.intrinsic.set(Some(widths));
    widths
}

fn column_widths(columns: &[Column], available: f32) -> Vec<f32> {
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

fn offsets(widths: &[f32], gap: f32) -> Vec<f32> {
    let mut at = Vec::with_capacity(widths.len() + 1);
    let mut cursor = gap;
    at.push(cursor);
    for w in widths {
        cursor += *w + gap;
        at.push(cursor);
    }
    at
}

fn shift_contents(f: &mut Frag<'_>, dx: f32, dy: f32) {
    for child in &mut f.children {
        child.pos.x += dx;
        child.pos.y += dy;
    }
    for a in &mut f.abs {
        a.static_pos.x += dx;
        a.static_pos.y += dy;
    }
    for l in &mut f.lines {
        l.rect.x += dx;
        l.rect.y += dy;
        l.baseline += dy;
        for it in &mut l.items {
            let rect = match it {
                FragItem::Text(t) => &mut t.rect,
                FragItem::InlineBox { rect, .. } => rect,
                FragItem::Atomic { .. } => continue,
            };
            rect.x += dx;
            rect.y += dy;
        }
    }
    if let Some(m) = &mut f.marker {
        m.rect.x += dx;
        m.rect.y += dy;
    }
    f.first_baseline = f.first_baseline.map(|v| v + dy);
    f.last_baseline = f.last_baseline.map(|v| v + dy);
}

fn suppress_part_border(frag: &mut Frag<'_>) {
    if frag.style.box_style.border_style != [BorderStyle::None; 4]
        || frag.style.box_style.border_width != frag.border {
        let bs = &mut Arc::make_mut(&mut frag.style).box_style;
        bs.border_style = [BorderStyle::None; 4];
        bs.border_width = frag.border;
    }
}

fn layout_cell<'a>(ctx: &mut Ctx, cell: &Cell<'a>, width: f32, height: Option<f32>, collapse: bool) -> Frag<'a> {
    let c = Constraint {
        cb_width: width, cb_height: height, width: WidthMode::Forced(width),
        forced_height: height, independent: true,
    };
    let mut f = layout_box_with_border(ctx, cell.node, &c, cell.border);
    f.margin = EdgeSizes::ZERO;
    if collapse { suppress_part_border(&mut f) }
    f
}

fn collect_abs<'a>(children: &'a [BoxNode<'a>]) -> Vec<AbsPending<'a>> {
    children.iter().filter(|c| c.is_out_of_flow()).map(|b| AbsPending { b, static_pos: Point::ZERO, stacking_parent_order: None }).collect()
}

pub(crate) fn layout_table<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    table: Table<'a>,
    width: f32,
    height: Option<f32>,
    min_h: f32,
    max_h: f32,
) -> Inner<'a> {
    let mut inner = Inner::empty();
    inner.collapse_through = false;
    inner.abs = collect_abs(&b.children);
    for cap in b.children.iter().filter(|c| matches!(c.kind, BoxKind::TableCaption) && !c.is_out_of_flow()) {
        let constraint = Constraint {
            cb_width: width,
            cb_height: height,
            width: WidthMode::Stretch,
            forced_height: None,
            independent: true,
        };
        let mut f = layout_box(ctx, cap, &constraint);
        f.pos = Point::new(f.margin.left, inner.height + f.margin.top);
        inner.height += f.size.height + f.margin.vertical();
        inner.children.push(f);
    }
    if table.rows.is_empty() {
        return inner;
    }
    let fixed = b.style.box_style.table_layout == TableLayout::Fixed && matches!(b.style.box_style.width, LengthOrAuto::Length(_));
    let cols = column_measures(ctx, &table, Some(width), fixed);
    let x = offsets(&column_widths(&cols, width - table.outer_spacing()), table.hgap);
    let grid_w = x[table.ncols] - 2.0 * table.hgap;
    let mut heights: Vec<_> = table
        .rows
        .iter()
        .map(|r| r.node.and_then(|n| n.style.box_style.height.resolve_opt(height)).unwrap_or(0.0).max(0.0))
        .collect();
    let mut baselines = vec![0.0f32; heights.len()];
    let mut descents = baselines.clone();
    let mut fragments = Vec::with_capacity(table.cells.len());
    for cell in &table.cells {
        let w = x[cell.cols.end] - x[cell.cols.start] - table.hgap;
        let f = layout_cell(ctx, cell, w, None, table.edges.is_some());
        let r = cell.rows.start;
        if cell.rows.len() == 1 {
            heights[r] = heights[r].max(f.size.height);
        }
        if cell.node.style.box_style.vertical_align == VerticalAlign::Baseline {
            let ascent = f.first_baseline.unwrap_or(f.size.height - f.border.bottom - f.padding.bottom);
            baselines[r] = baselines[r].max(ascent);
            if cell.rows.len() == 1 {
                descents[r] = descents[r].max(f.size.height - ascent);
            }
        }
        fragments.push(Some(f));
    }
    for (i, h) in heights.iter_mut().enumerate() {
        *h = h.max(baselines[i] + descents[i]);
    }
    for (cell, f) in table.cells.iter().zip(&fragments).filter(|(cell, _)| cell.rows.len() > 1) {
        let f = f.as_ref().unwrap();
        let dy = if cell.node.style.box_style.vertical_align == VerticalAlign::Baseline {
            (baselines[cell.rows.start]
                - f.first_baseline.unwrap_or(f.size.height - f.border.bottom - f.padding.bottom))
            .max(0.0)
        } else {
            0.0
        };
        grow(&mut heights[cell.rows.clone()], f.size.height + dy - (cell.rows.len() - 1) as f32 * table.vgap);
    }
    let vertical_gaps = (heights.len() + 1) as f32 * table.vgap;
    let natural = heights.iter().sum::<f32>() + inner.height + vertical_gaps;
    let target = height.unwrap_or_else(|| clamp(natural, min_h, max_h));
    grow(&mut heights, target - inner.height - vertical_gaps);
    let y = offsets(&heights, table.vgap);
    if let Some(grid) = &table.edges {
        inner.collapsed_edges = grid.runs(&x, &y, inner.height);
    }
    for group in &table.groups {
        let mut g = Frag::new(group.node);
        if table.edges.is_some() { suppress_part_border(&mut g) }
        g.abs = collect_abs(&group.node.children);
        let gy = y[group.rows.start];
        g.pos = Point::new(table.hgap, inner.height + gy);
        g.size = Size::new(grid_w.max(0.0), (y[group.rows.end] - gy - table.vgap).max(0.0));
        for r in group.rows.clone() {
            let row = &table.rows[r];
            let mut rf = match row.node {
                Some(node) => Frag::new(node),
                None => Frag::bare(None, group.node.order, Arc::new(group.node.style.anonymous_block())),
            };
            if table.edges.is_some() { suppress_part_border(&mut rf) }
            if let Some(n) = row.node {
                rf.abs = collect_abs(&n.children);
            }
            rf.pos.y = y[r] - gy;
            rf.size = Size::new(g.size.width, heights[r]);
            for i in row.cells.clone() {
                let cell = &table.cells[i];
                let mut f = fragments[i].take().unwrap();
                let h = y[cell.rows.end] - y[r] - table.vgap;
                let free = (h - f.size.height).max(0.0);
                if free > EPS && height_sensitive(cell.node) {
                    f = layout_cell(ctx, cell, f.size.width, Some(h), table.edges.is_some());
                }
                let content_extent = if f.lines.is_empty() && f.children.is_empty() {
                    0.0
                } else {
                    f.lines
                        .iter()
                        .map(|l| l.rect.bottom())
                        .chain(f.children.iter().map(|c| c.pos.y + c.size.height + c.margin.bottom))
                        .fold(0.0, f32::max)
                        + f.padding.bottom
                        + f.border.bottom
                };
                let room = (h - content_extent).max(0.0);
                let dy = match cell.node.style.box_style.vertical_align {
                    VerticalAlign::Middle => room / 2.0,
                    VerticalAlign::Bottom => room,
                    VerticalAlign::Baseline => (baselines[r]
                        - f.first_baseline.unwrap_or(f.size.height - f.border.bottom - f.padding.bottom))
                    .max(0.0),
                    _ => 0.0,
                };
                if dy > 0.0 {
                    shift_contents(&mut f, 0.0, dy);
                }
                f.size.height = h;
                f.pos.x = x[cell.cols.start] - table.hgap;
                rf.children.push(f);
            }
            g.children.push(rf);
        }
        inner.children.push(g);
    }
    inner.first_baseline = baselines.first().map(|v| inner.height + y[0] + v);
    inner.last_baseline = baselines.last().map(|v| inner.height + y[heights.len() - 1] + v);
    inner.height += y[heights.len()];
    inner
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specified_cell_width_constrains_wrapping_and_allows_narrow_shrink() {
        use crate::{box_tree::build_box_tree, LayoutInputNode};
        use makepad_web_css::{ComputedStyle, LengthOrAuto, LengthPercentage};
        use makepad_web_types::FixedTextMeasurer;
        let make = |id, display, width, children| {
            let mut s = ComputedStyle::default();
            s.box_style.display = display;
            s.box_style.width = width;
            LayoutInputNode::element(id, "div", s, children)
        };
        for width in [LengthOrAuto::px(120.), LengthOrAuto::Length(LengthPercentage::Percent(60.))] {
            let cells = [1,2].map(|id| make(id,Display::TableCell,width.clone(),
                vec![LayoutInputNode::text(id+3, "one two three four five six seven eight nine")]));
            let row = make(7,Display::TableRow,LengthOrAuto::Auto,Vec::from(cells));
            let input = make(8,Display::Table,LengthOrAuto::px(200.),vec![row]);
            let tree = build_box_tree(&input).unwrap();
            let table = Table::new(&tree);
            let mut cx = Ctx { measurer: &mut FixedTextMeasurer, viewport: Size::new(500.,500.) };
            let cols = column_measures(&mut cx,&table,Some(200.),false);
            assert!((cols[0].max - 120.).abs() < 0.01, "wrapped preferred width {}", cols[0].max);
            assert_eq!(column_widths(&cols,200.), [100.,100.], "two preferred widths shrink to fit");
        }
    }

    #[test]
    fn rowspans_reserve_contiguous_slots_until_their_end_row() {
        let ends = [0, 2, 1, 0];
        assert_eq!(next_slot(&ends, 0, 0, 2), Some(3..5));
        assert_eq!(next_slot(&ends, 1, 0, 2), Some(2..4));
        assert_eq!(next_slot(&ends, 2, 0, 2), Some(0..2));
    }

    #[test]
    fn sticky_table_parts_stop_at_the_table_bottom() {
        use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
        use makepad_web_css::{ComputedStyle, Overflow, Position};
        use makepad_web_types::FixedTextMeasurer;
        for sticky in [Display::TableCell, Display::TableRow, Display::TableHeaderGroup] {
            let node = |id, display, height, kids| {
                let mut s = ComputedStyle::default();
                s.box_style.display = display;
                s.box_style.height = height;
                if id == 1 { s.box_style.overflow_y = Overflow::Auto }
                if (display == sticky || sticky == Display::TableHeaderGroup && display == Display::TableCell) && id < 6 {
                    s.box_style.position = Position::Sticky;
                    s.box_style.inset.top = LengthOrAuto::px(0.);
                }
                LayoutInputNode::element(id, "div", s, kids)
            };
            let auto = LengthOrAuto::Auto;
            let px = LengthOrAuto::px;
            let header = node(5, Display::TableCell, px(10.), vec![]);
            let row = node(4, Display::TableRow, auto.clone(), vec![header]);
            let group = node(3, Display::TableHeaderGroup, auto.clone(), vec![row]);
            let body = node(6, Display::TableCell, px(90.), vec![]);
            let table = node(2, Display::Table, auto.clone(), vec![group, body]);
            let after = node(7, Display::Block, px(80.), vec![]);
            let scroller = node(1, Display::Block, px(30.), vec![table, after]);
            let root = node(0, Display::Block, auto, vec![scroller]);
            let mut tree = compute_layout(&root, Size::new(200., 200.), &mut FixedTextMeasurer);
            for scroll in [25., 115.] {
                tree.set_scroll_offset(LayoutNodeId(1), Point::new(0., scroll));
                let bounds = |id| tree.bounding_client_rect(LayoutNodeId(id)).unwrap();
                assert_eq!(bounds(5).y, 0f32.min(bounds(2).bottom() - bounds(5).height), "{sticky:?} at {scroll}");
            }
        }
    }

    #[test]
    fn auto_columns_share_extra_width_after_fixed_columns() {
        let cols =
            [Column { min: 20.0, max: 40.0, specified: true }, Column { min: 10.0, max: 30.0, specified: false }];
        assert_eq!(column_widths(&cols, 50.0), [30.0, 20.0]);
        assert_eq!(column_widths(&cols, 100.0), [40.0, 60.0]);
    }
    #[test]
    fn explicit_cell_height_aligns_contents_and_fixed_columns_ignore_later_wide_cells() {
        use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
        use makepad_web_css::{ComputedStyle, LengthOrAuto};
        use makepad_web_types::FixedTextMeasurer;

        let node = |id, display, width, height, children| {
            let mut s = ComputedStyle::default();
            s.box_style.display = display;
            s.box_style.width = width;
            s.box_style.height = height;
            s.box_style.table_layout = TableLayout::Fixed;
            s.box_style.vertical_align = VerticalAlign::Bottom;
            LayoutInputNode::element(id, "div", s, children)
        };
        use LengthOrAuto::Auto;
        let px = LengthOrAuto::px;
        let child = node(4, Display::Block, px(10.), px(10.), vec![]);
        let cell = node(3, Display::TableCell, Auto, px(40.), vec![child]);
        let first = node(2, Display::TableRow, Auto, Auto, vec![cell]);
        let wide = node(7, Display::Block, px(300.), px(10.), vec![]);
        let wide_cell = node(6, Display::TableCell, Auto, Auto, vec![wide]);
        let second = node(5, Display::TableRow, Auto, Auto, vec![wide_cell]);
        let table = node(1, Display::Table, px(100.), Auto, vec![first, second]);
        let tree = compute_layout(&table, Size::new(400., 400.), &mut FixedTextMeasurer);
        let rect = |id| tree.border_box(LayoutNodeId(id)).unwrap();
        assert_eq!(rect(1).width, 100., "content of a later row cannot widen a fixed table");
        assert_eq!(rect(3).height, 40.);
        assert_eq!(rect(4).bottom(), rect(3).bottom(), "content aligns even when the height is on the cell itself");
        assert_eq!(rect(6).width, rect(3).width);
    }
}
