#![forbid(unsafe_code)]

//! Table formatting in three passes. Assign cells to slots within each row
//! group, size the shared columns, then distribute heights and align contents.

use crate::bfc::{
    clamp, height_sensitive, layout_box_with_border,
    Constraint, Ctx, Inner, WidthMode, EPS,
};
use crate::box_tree::{BoxKind, BoxNode};
use crate::table_borders::EdgeGrid;
use crate::paintable::{AbsPending, Frag, FragItem};
use makepad_web_css::{BorderCollapse, Direction, Display, LengthOrAuto, Overflow, TableLayout, VerticalAlign, Visibility};
use makepad_web_types::{BorderStyle, EdgeSizes, Point, Size};
use std::ops::Range;
use std::sync::Arc;

#[path = "table_caption.rs"]
pub(crate) mod caption;
pub(crate) use caption::captions_height;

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
    pub(crate) collapsed: bool,
}
pub(crate) struct Group<'a> {
    pub(crate) node: &'a BoxNode<'a>,
    pub(crate) rows: Range<usize>,
    pub(crate) collapsed: bool,
}
pub(crate) struct ColBox<'a> {
    pub(crate) node: &'a BoxNode<'a>,
    pub(crate) cols: Range<usize>,
    pub(crate) collapsed: bool,
}
pub(crate) struct Table<'a> {
    pub(crate) col_groups: Vec<ColBox<'a>>,
    pub(crate) cols: Vec<ColBox<'a>>,
    pub(crate) col_collapsed: Vec<bool>,
    pub(crate) groups: Vec<Group<'a>>,
    pub(crate) rows: Vec<Row<'a>>,
    pub(crate) cells: Vec<Cell<'a>>,
    pub(crate) col_widths: Vec<(LengthOrAuto, LengthOrAuto, LengthOrAuto)>,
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
            col_groups: Vec::new(),
            cols: Vec::new(),
            col_collapsed: Vec::new(),
            groups: Vec::new(),
            rows: Vec::new(),
            cells: Vec::new(),
            col_widths: Vec::new(),
            ncols: 0,
            edges: None,
            hgap: if collapse { 0.0 } else { inherited.border_spacing_h.max(0.0) },
            vgap: if collapse { 0.0 } else { inherited.border_spacing_v.max(0.0) },
        };
        for child in b.children.iter().filter(|c| !c.is_out_of_flow()) {
            match child.kind {
                BoxKind::TableColumn { span } => {
                    let start = table.col_widths.len();
                    let count = usize::from(span).clamp(1, MAX_TABLE_COLS.saturating_sub(start));
                    let col_coll = child.style.inherited.visibility == Visibility::Collapse;
                    for _ in 0..count {
                        let cs = &child.style.box_style;
                        table.col_widths.push((cs.width.clone(), cs.min_width.clone(), cs.max_width.clone()));
                        table.col_collapsed.push(col_coll);
                    }
                    if count > 0 {
                        table.cols.push(ColBox { node: child, cols: start..start + count, collapsed: col_coll });
                    }
                }
                BoxKind::TableColumnGroup { span } => {
                    let cg_start = table.col_widths.len();
                    let cg_coll = child.style.inherited.visibility == Visibility::Collapse;
                    if child.children.is_empty() {
                        let count = usize::from(span).clamp(1, MAX_TABLE_COLS.saturating_sub(cg_start));
                        for _ in 0..count {
                            let gs = &child.style.box_style;
                            table.col_widths.push((gs.width.clone(), gs.min_width.clone(), gs.max_width.clone()));
                            table.col_collapsed.push(cg_coll);
                        }
                    } else {
                        for col in &child.children {
                            if let BoxKind::TableColumn { span: cspan } = col.kind {
                                let gs = &child.style.box_style;
                                let cs = &col.style.box_style;
                                let pick = |a: &LengthOrAuto, b: &LengthOrAuto| {
                                    if a.is_auto() { b.clone() } else { a.clone() }
                                };
                                let dims = (
                                    pick(&cs.width, &gs.width),
                                    pick(&cs.min_width, &gs.min_width),
                                    pick(&cs.max_width, &gs.max_width),
                                );
                                let cstart = table.col_widths.len();
                                let count = usize::from(cspan).clamp(1, MAX_TABLE_COLS.saturating_sub(cstart));
                                let col_coll = cg_coll || col.style.inherited.visibility == Visibility::Collapse;
                                for _ in 0..count {
                                    table.col_widths.push(dims.clone());
                                    table.col_collapsed.push(col_coll);
                                }
                                if count > 0 {
                                    table.cols.push(ColBox { node: col, cols: cstart..cstart + count, collapsed: col_coll });
                                }
                            }
                        }
                    }
                    let cg_end = table.col_widths.len();
                    if cg_end > cg_start {
                        table.col_groups.push(ColBox { node: child, cols: cg_start..cg_end, collapsed: cg_coll });
                    }
                }
                _ => {}
            }
        }
        table.ncols = table.col_widths.len();
        let mut groups: Vec<_> =
            b.children.iter().filter(|c| matches!(c.kind, BoxKind::TableRowGroup) && !c.is_out_of_flow()).collect();
        groups.sort_by_key(|g| match g.style.box_style.display {
            Display::TableHeaderGroup => 0,
            Display::TableFooterGroup => 2,
            _ => 1,
        });
        for group in groups {
            let start = table.rows.len();
            let group_coll = group.style.inherited.visibility == Visibility::Collapse;
            let rows: Vec<_> =
                group.children.iter().filter(|c| matches!(c.kind, BoxKind::TableRow) && !c.is_out_of_flow()).collect();
            let mut ends = Vec::new();
            for (i, &source) in rows.iter().enumerate() {
                let row_coll = group_coll || source.style.inherited.visibility == Visibility::Collapse;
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
                        table.rows.push(Row { node: row_node.take(), cells: first..table.cells.len(), collapsed: row_coll });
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
                table.rows.push(Row { node: row_node, cells: first..table.cells.len(), collapsed: row_coll });
            }
            table.groups.push(Group { node: group, rows: start..table.rows.len(), collapsed: group_coll });
        }
        table.col_collapsed.resize(table.ncols, false);
        if collapse {
            let edges = EdgeGrid::new(&table, b);
            for cell in &mut table.cells {
                cell.border = edges.halves(cell.rows.clone(), cell.cols.clone());
            }
            table.edges = Some(edges);
        }
        table
    }
}

#[path = "table_measure.rs"]
mod measure;
pub(crate) use measure::intrinsic_table;
use measure::{column_measures, column_widths, grow, offsets_with_collapsed};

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
    if let Some((_, rect)) = &mut f.marker_image {
        rect.x += dx;
        rect.y += dy;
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

fn layout_cell<'a>(ctx: &mut Ctx, cell: &Cell<'a>, width: f32, height: Option<f32>, collapse: bool, fixed: bool) -> Frag<'a> {
    let c = Constraint {
        cb_width: width, cb_height: height, width: WidthMode::Forced(width),
        forced_height: height, independent: true,
    };
    let mut f = layout_box_with_border(ctx, cell.node, &c, cell.border);
    f.margin = EdgeSizes::ZERO;
    if collapse { suppress_part_border(&mut f) }
    if fixed && f.size.width > width + EPS {
        let w = width.max(0.0);
        f.size.width = w;
        if w <= EPS {
            f.padding.left = 0.0;
            f.padding.right = 0.0;
            f.border.left = 0.0;
            f.border.right = 0.0;
        } else {
            let pb = f.border.horizontal() + f.padding.horizontal();
            if pb > w {
                let scale = w / pb;
                f.border.left *= scale;
                f.border.right *= scale;
                f.padding.left *= scale;
                f.padding.right *= scale;
            }
        }
    }
    f
}

// Bottom of the in-flow content before the row distributes any height slack.
fn cell_flow_bottom(f: &Frag<'_>) -> f32 {
    f.border.top + f.padding.top + f.flow_height
}

fn collect_abs<'a>(children: &'a [BoxNode<'a>]) -> Vec<AbsPending<'a>> {
    children.iter().filter(|c| c.is_out_of_flow()).map(|b| AbsPending::new(b, Point::ZERO)).collect()
}

pub(crate) fn layout_table<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    table: Table<'a>,
    width: f32,
    wrapper_w: f32,
    height: Option<f32>,
    min_h: f32,
    max_h: f32,
    height_is_wrapper: bool,
) -> Inner<'a> {
    let mut inner = Inner::empty();
    inner.collapse_through = false;
    inner.abs = collect_abs(&b.children);
    let cap_h = caption::layout_captions(ctx, b, &mut inner, wrapper_w, height);
    let (cap_count, top_h) = inner.table_caps;
    let grid_height = height.map(|h| if height_is_wrapper { (h - cap_h).max(0.0) } else { h });
    if table.rows.is_empty() {
        for group in b.children.iter().filter(|c| matches!(c.kind, BoxKind::TableRowGroup) && !c.is_out_of_flow()) {
            inner.abs.extend(collect_abs(&group.children));
            for row in group.children.iter().filter(|c| matches!(c.kind, BoxKind::TableRow) && !c.is_out_of_flow()) {
                inner.abs.extend(collect_abs(&row.children));
            }
        }
        // CSS 2.1 §17.4: table `height`/`min-height` sizes the table grid box outside captions;
        // flex/grid `forced_height` (`height_is_wrapper`) sizes the table wrapper box including captions.
        if cap_h > 0.0 || height_is_wrapper {
            let grid_h = grid_height.unwrap_or_else(|| clamp(0.0, min_h, max_h));
            inner.height = cap_h + grid_h;
        }
        if cap_count > 0 {
            inner.first_baseline = inner.children[..cap_count]
                .iter()
                .find_map(|c| c.first_baseline.map(|bl| c.pos.y + bl));
            inner.last_baseline = inner.children[..cap_count]
                .iter()
                .rev()
                .find_map(|c| c.last_baseline.map(|bl| c.pos.y + bl));
        }
        return inner;
    }
    let fixed = measure::fixed_layout(&b.style.box_style);
    let cols = column_measures(ctx, &table, Some(width), fixed);
    let any_col_collapsed = table.col_collapsed.iter().any(|&c| c);
    let full_col_w = if any_col_collapsed {
        let full_gap = if table.ncols == 0 { 0.0 } else { table.hgap * (table.ncols + 1) as f32 };
        let full_w = width + cols.iter().enumerate().filter(|(i, _)| table.col_collapsed[*i]).map(|(_, c)| c.max).sum::<f32>()
            + (full_gap - table.outer_spacing()).max(0.0);
        column_widths(&cols, (full_w - full_gap).max(0.0))
    } else {
        column_widths(&cols, (width - table.outer_spacing()).max(0.0))
    };
    let mut col_w = full_col_w.clone();
    for (i, w) in col_w.iter_mut().enumerate() {
        if table.col_collapsed[i] {
            *w = 0.0;
        }
    }
    let x = offsets_with_collapsed(&col_w, &table.col_collapsed, table.hgap);
    let x_full = offsets_with_collapsed(&full_col_w, &vec![false; table.ncols], table.hgap);
    let grid_w = (x[table.ncols] - if table.visible_cols() > 0 { 2.0 * table.hgap } else { 0.0 }).max(0.0);
    let table_rtl = b.style.inherited.direction == Direction::Rtl;
    let total_x = x[table.ncols];
    let row_collapsed: Vec<bool> = table.rows.iter().map(|r| r.collapsed).collect();
    let mut heights: Vec<_> = table
        .rows
        .iter()
        .map(|r| {
            if r.collapsed {
                0.0
            } else {
                r.node.and_then(|n| n.style.box_style.height.resolve_opt(grid_height)).unwrap_or(0.0).max(0.0)
            }
        })
        .collect();
    let mut row_specified: Vec<bool> = table
        .rows
        .iter()
        .map(|r| !r.collapsed && r.node.is_some_and(|n| n.style.box_style.height.resolve_opt(grid_height).is_some()))
        .collect();
    let mut baselines = vec![0.0f32; heights.len()];
    let mut has_text_baseline = vec![false; heights.len()];
    let mut descents = baselines.clone();
    let mut empty_cells_only = true;
    let mut fragments = Vec::with_capacity(table.cells.len());
    for cell in &table.cells {
        let cell_all_cols_collapsed = cell.cols.clone().all(|c| table.col_collapsed[c]);
        let cell_all_rows_collapsed = cell.rows.clone().all(|r| row_collapsed[r]);
        let w = if any_col_collapsed && !cell_all_cols_collapsed && cell.cols.clone().any(|c| table.col_collapsed[c]) {
            (x_full[cell.cols.end] - x_full[cell.cols.start] - table.hgap).max(0.0)
        } else {
            (x[cell.cols.end] - x[cell.cols.start] - table.hgap).max(0.0)
        };
        if cell_all_cols_collapsed || cell_all_rows_collapsed {
            fragments.push(None);
            continue;
        }
        let f = layout_cell(ctx, cell, w, None, table.edges.is_some(), fixed);
        empty_cells_only &= f.lines.is_empty() && f.children.is_empty() && f.abs.is_empty();
        let r = cell.rows.start;
        if cell.rows.len() == 1 && !row_collapsed[r] {
            heights[r] = heights[r].max(f.size.height);
            if cell.node.style.box_style.height.resolve_opt(height).is_some() {
                row_specified[r] = true;
            }
        }
        if cell.node.style.box_style.vertical_align == VerticalAlign::Baseline && !row_collapsed[r] {
            let flow_bottom = cell_flow_bottom(&f);
            let bottom_edges = f.padding.bottom + f.border.bottom;
            if let Some(fb) = f.first_baseline {
                has_text_baseline[r] = true;
                baselines[r] = baselines[r].max(fb);
                if cell.rows.len() == 1 {
                    descents[r] = descents[r].max((flow_bottom + bottom_edges - fb).max(0.0));
                }
            } else {
                baselines[r] = baselines[r].max(flow_bottom);
                if cell.rows.len() == 1 {
                    descents[r] = descents[r].max(bottom_edges);
                }
            }
        }
        fragments.push(Some(f));
    }
    for (i, h) in heights.iter_mut().enumerate() {
        if !row_collapsed[i] {
            *h = h.max(baselines[i] + descents[i]);
        }
    }
    for (cell, f) in table.cells.iter().zip(&fragments).filter(|(cell, f)| cell.rows.len() > 1 && f.is_some()) {
        let f = f.as_ref().unwrap();
        let dy = if cell.node.style.box_style.vertical_align == VerticalAlign::Baseline {
            (baselines[cell.rows.start]
                - f.first_baseline.unwrap_or_else(|| cell_flow_bottom(f)))
            .max(0.0)
        } else {
            0.0
        };
        let vis_span: Vec<usize> = cell.rows.clone().filter(|&r| !row_collapsed[r]).collect();
        if !vis_span.is_empty() {
            let mut vals: Vec<f32> = vis_span.iter().map(|&r| heights[r]).collect();
            grow(&mut vals, f.size.height + dy - (vis_span.len() - 1) as f32 * table.vgap);
            for (r, v) in vis_span.into_iter().zip(vals) {
                heights[r] = v;
            }
        }
    }
    let vis_rows = row_collapsed.iter().filter(|&&c| !c).count();
    let vertical_gaps = if vis_rows > 0 { (vis_rows + 1) as f32 * table.vgap } else { 0.0 };
    // CSS 2.1 §17.4: `height`/`min-height`/`max-height` on the table sizes the table grid
    // box, excluding table captions; `height_is_wrapper` (`forced_height`) targets wrapper height.
    let grid_natural = heights.iter().sum::<f32>() + vertical_gaps;
    let grid_target = grid_height.unwrap_or_else(|| clamp(grid_natural, min_h, max_h));
    let extra = (grid_target - grid_natural).max(0.0);
    if extra > 0.0 && vis_rows > 0 {
        let auto_count = row_specified.iter().enumerate().filter(|&(r, &s)| !s && !row_collapsed[r]).count();
        if auto_count > 0 {
            let auto_sum: f32 = heights
                .iter()
                .enumerate()
                .filter(|&(r, _)| !row_specified[r] && !row_collapsed[r])
                .map(|(_, h)| *h)
                .sum();
            let equal = 1.0 / auto_count as f32;
            for (r, h) in heights.iter_mut().enumerate() {
                if !row_specified[r] && !row_collapsed[r] {
                    *h += extra * if auto_sum > 0.0 { *h / auto_sum } else { equal };
                }
            }
        } else {
            let vis_idx: Vec<usize> = (0..heights.len()).filter(|&r| !row_collapsed[r]).collect();
            let mut vals: Vec<f32> = vis_idx.iter().map(|&r| heights[r]).collect();
            grow(&mut vals, grid_target - vertical_gaps);
            for (r, v) in vis_idx.into_iter().zip(vals) {
                heights[r] = v;
            }
        }
    }
    // CSS 2.1 §17.5.3: if a row has no baseline-aligned cell with in-flow line boxes
    // and no pre-stretch cell height, its baseline is the bottom content edge of its stretched cells.
    for r in 0..heights.len() {
        if !has_text_baseline[r] && baselines[r] <= EPS && !row_collapsed[r] {
            let mut b = 0.0f32;
            for i in table.rows[r].cells.clone() {
                let cell = &table.cells[i];
                if cell.rows.len() == 1 {
                    if let Some(f) = &fragments[i] {
                        b = b.max((heights[r] - f.border.bottom - f.padding.bottom).max(0.0));
                    }
                }
            }
            if b > 0.0 {
                baselines[r] = baselines[r].max(b);
            }
        }
    }
    let y = offsets_with_collapsed(&heights, &row_collapsed, table.vgap);
    if let Some(grid) = &table.edges {
        inner.collapsed_edges = grid.runs(&x, &y, 0.0);
    }
    // CSS 2.1 §17.5.1 painting order: column groups, then columns, before row groups/rows/cells.
    if vis_rows > 0 {
        let grid_y0 = y[0];
        let grid_h = (y[heights.len()] - grid_y0 - table.vgap).max(0.0);
        for col_box in table.col_groups.iter().chain(table.cols.iter()) {
            if col_box.collapsed || col_box.cols.start >= table.ncols {
                continue;
            }
            let c1 = col_box.cols.end.min(table.ncols);
            let cw = (x[c1] - x[col_box.cols.start] - table.hgap).max(0.0);
            if cw <= 0.0 {
                continue;
            }
            let mut cf = Frag::new(col_box.node);
            suppress_part_border(&mut cf);
            // CSS 2.1 §17.3: outline does not apply to table-column / table-column-group.
            {
                let bs = &mut Arc::make_mut(&mut cf.style).box_style;
                bs.outline_style = BorderStyle::None;
                bs.outline_width = 0.0;
            }
            let col_x = if table_rtl { total_x - x[c1] + table.hgap } else { x[col_box.cols.start] };
            cf.pos = Point::new(col_x, grid_y0);
            cf.size = Size::new(cw, grid_h);
            inner.children.push(cf);
        }
    }
    for group in &table.groups {
        if group.collapsed {
            continue;
        }
        let mut g = Frag::new(group.node);
        if table.edges.is_some() { suppress_part_border(&mut g) }
        g.abs = collect_abs(&group.node.children);
        let gy = y[group.rows.start];
        g.pos = Point::new(table.hgap, gy);
        let group_vis = group.rows.clone().any(|r| !row_collapsed[r]);
        g.size = Size::new(grid_w.max(0.0), if group_vis { (y[group.rows.end] - gy - table.vgap).max(0.0) } else { 0.0 });
        for r in group.rows.clone() {
            let row = &table.rows[r];
            if row.collapsed {
                continue;
            }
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
                let Some(mut f) = fragments[i].take() else { continue };
                let cell = &table.cells[i];
                let h = (y[cell.rows.end] - y[r] - table.vgap).max(0.0);
                let free = (h - f.size.height).max(0.0);
                if free > EPS && height_sensitive(cell.node) {
                    f = layout_cell(ctx, cell, f.size.width, Some(h), table.edges.is_some(), fixed);
                }
                let content_extent = if f.lines.is_empty() && f.children.is_empty() {
                    0.0
                } else {
                    f.lines
                        .iter()
                        .map(|l| l.rect.bottom())
                        .chain(f.children.iter().map(|c| c.pos.y + c.size.height + c.margin.bottom))
                        .fold(cell_flow_bottom(&f), f32::max)
                        + f.padding.bottom
                        + f.border.bottom
                };
                let cell_bs = &cell.node.style.box_style;
                if crate::align_util::has_block_align_content(cell_bs) {
                    // CSS Align 3 §5.2: a cell's non-`normal` `align-content` replaces `vertical-align`.
                    let pb_v = f.padding.vertical() + f.border.vertical();
                    let cell_content_h = (h - pb_v).max(0.0);
                    let subject_h = (content_extent - pb_v).max(0.0);
                    let dy = crate::align_util::block_align_content_offset(cell_bs, cell_content_h, subject_h, false);
                    if dy.abs() > 0.0 {
                        shift_contents(&mut f, 0.0, dy);
                    }
                } else {
                    let room = (h - content_extent).max(0.0);
                    let dy = match cell_bs.vertical_align {
                        VerticalAlign::Middle => room / 2.0,
                        VerticalAlign::Bottom => room,
                        VerticalAlign::Baseline => (baselines[r]
                            - f.first_baseline.unwrap_or_else(|| cell_flow_bottom(&f)))
                        .max(0.0),
                        _ => 0.0,
                    };
                    if dy > 0.0 {
                        shift_contents(&mut f, 0.0, dy);
                    }
                }
                f.size.height = h;
                if any_col_collapsed && cell.cols.clone().any(|c| table.col_collapsed[c]) {
                    let vis_w = (x[cell.cols.end] - x[cell.cols.start] - table.hgap).max(0.0);
                    let lead: f32 = cell
                        .cols
                        .clone()
                        .take_while(|&c| table.col_collapsed[c])
                        .map(|c| full_col_w[c])
                        .sum();
                    if lead > 0.0 {
                        shift_contents(&mut f, -lead, 0.0);
                    }
                    f.size.width = vis_w;
                    let bs = &mut Arc::make_mut(&mut f.style).box_style;
                    bs.overflow_x = Overflow::Hidden;
                }
                f.pos.x = if table_rtl {
                    total_x - x[cell.cols.end]
                } else {
                    x[cell.cols.start] - table.hgap
                };
                if table.edges.is_none() { crate::table_borders::suppress_empty_cell_decoration(&mut f); }
                rf.children.push(f);
            }
            g.children.push(rf);
        }
        inner.children.push(g);
    }
    let first_vis = row_collapsed.iter().position(|&c| !c);
    let last_text = (0..heights.len()).rev().find(|&r| !row_collapsed[r] && has_text_baseline[r]);
    let last_baseline_row = last_text.or_else(|| {
        if empty_cells_only { row_collapsed.iter().rposition(|&c| !c) } else { None }
    });
    inner.first_baseline = first_vis.map(|r| top_h + y[r] + baselines[r]);
    inner.last_baseline = last_baseline_row.map(|r| top_h + y[r] + baselines[r]);
    inner.height += y[heights.len()];
    inner
}

#[cfg(test)]
mod tests {
    use super::measure::Column;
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
            let mut cx = Ctx { measurer: &mut FixedTextMeasurer, viewport: Size::new(500.,500.), clamp: Default::default(), fonts: Default::default() };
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
