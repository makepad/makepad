#![forbid(unsafe_code)]

//! Table formatting in three passes. Assign cells to slots within each row
//! group, size the shared columns, then distribute heights and align contents.

use crate::bfc::{
    clamp, height_sensitive, layout_box_with_pass,
    Constraint, Ctx, Inner, Pass, WidthMode, EPS,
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

pub(crate) struct Cell<'a> {
    pub(crate) node: &'a BoxNode<'a>,
    pub(crate) cols: Range<usize>,
    pub(crate) rows: Range<usize>,
    /// Authored across columns, even where track merging left it one.
    spanned: bool,
    border: EdgeSizes,
}

pub(crate) struct Row<'a> {
    pub(crate) node: &'a BoxNode<'a>,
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
    pub(crate) flow: vertical::Flow,
    hgap: f32,
    vgap: f32,
}

// The first available contiguous run. Each entry is the exclusive end row
// of the last cell in that column. No rows-by-columns matrix is allocated.
fn next_slot(ends: &[usize], row: usize, mut col: usize, span: usize) -> Range<usize> {
    loop {
        let end = col + span;
        let occupied = (col..end.min(ends.len())).find(|&c| ends[c] > row);
        match occupied {
            Some(c) => col = c + 1,
            None => return col..end,
        }
    }
}

impl<'a> Table<'a> {
    pub(crate) fn new(b: &'a BoxNode<'a>) -> Self {
        let inherited = &b.style.inherited;
        let collapse = inherited.border_collapse == BorderCollapse::Collapse;
        let flow = vertical::Flow::of(&b.style);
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
            flow,
            // `border-spacing`'s two values run along and across the rows in every writing mode.
            hgap: if collapse { 0.0 } else { inherited.border_spacing_h.max(0.0) },
            vgap: if collapse { 0.0 } else { inherited.border_spacing_v.max(0.0) },
        };
        for child in b.children.iter().filter(|c| !c.is_out_of_flow()) {
            match child.kind {
                BoxKind::TableColumn { span } => {
                    let start = table.col_widths.len();
                    let count = usize::from(span);
                    let col_coll = child.style.inherited.visibility == Visibility::Collapse;
                    for _ in 0..count {
                        let (w, min, max) = flow.inline_size(&child.style.box_style);
                        table.col_widths.push((w.clone(), min.clone(), max.clone()));
                        table.col_collapsed.push(col_coll);
                    }
                    table.cols.push(ColBox { node: child, cols: start..start + count, collapsed: col_coll });
                }
                BoxKind::TableColumnGroup { span } => {
                    let cg_start = table.col_widths.len();
                    let cg_coll = child.style.inherited.visibility == Visibility::Collapse;
                    if child.children.is_empty() {
                        let count = usize::from(span);
                        for _ in 0..count {
                            let (w, min, max) = flow.inline_size(&child.style.box_style);
                            table.col_widths.push((w.clone(), min.clone(), max.clone()));
                            table.col_collapsed.push(cg_coll);
                        }
                    } else {
                        for col in &child.children {
                            if let BoxKind::TableColumn { span: cspan } = col.kind {
                                let gs = flow.inline_size(&child.style.box_style);
                                let cs = flow.inline_size(&col.style.box_style);
                                let pick = |a: &LengthOrAuto, b: &LengthOrAuto| {
                                    if a.is_auto() { b.clone() } else { a.clone() }
                                };
                                let dims = (
                                    pick(cs.0, gs.0),
                                    pick(cs.1, gs.1),
                                    pick(cs.2, gs.2),
                                );
                                let cstart = table.col_widths.len();
                                let count = usize::from(cspan);
                                let col_coll = cg_coll || col.style.inherited.visibility == Visibility::Collapse;
                                for _ in 0..count {
                                    table.col_widths.push(dims.clone());
                                    table.col_collapsed.push(col_coll);
                                }
                                table.cols.push(ColBox { node: col, cols: cstart..cstart + count, collapsed: col_coll });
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
        // CSS Tables 3 §2: only the first header group and the first footer group move;
        // later ones stay where they are, as body groups do.
        for (display, to_end) in [(Display::TableHeaderGroup, false), (Display::TableFooterGroup, true)] {
            let Some(at) = groups.iter().position(|g| g.style.box_style.display == display) else { continue };
            let group = groups.remove(at);
            groups.insert(if to_end { groups.len() } else { 0 }, group);
        }
        for group in groups {
            let start = table.rows.len();
            let group_coll = group.style.inherited.visibility == Visibility::Collapse;
            let rows: Vec<_> =
                group.children.iter().filter(|c| matches!(c.kind, BoxKind::TableRow) && !c.is_out_of_flow()).collect();
            let mut ends = Vec::new();
            for (i, &source) in rows.iter().enumerate() {
                let row_coll = group_coll || source.style.inherited.visibility == Visibility::Collapse;
                let first = table.cells.len();
                let mut col = 0;
                for child in &source.children {
                    let BoxKind::TableCell { colspan, rowspan } = child.kind else { continue };
                    if child.is_out_of_flow() {
                        continue;
                    }
                    let cols = usize::from(colspan);
                    let left = rows.len() - i;
                    let height = if rowspan == 0 { left } else { usize::from(rowspan).min(left) };
                    let slots = next_slot(&ends, table.rows.len(), col, cols);
                    let y = table.rows.len();
                    col = slots.end;
                    ends.resize(ends.len().max(col), 0);
                    ends[slots.clone()].fill(y + height);
                    table.ncols = table.ncols.max(col);
                    table.cells.push(Cell { node: child, cols: slots, rows: y..y + height, spanned: cols > 1,
                        border: flow.logical_edges(child.style.box_style.border_width) });
                }
                table.rows.push(Row { node: source, cells: first..table.cells.len(), collapsed: row_coll });
            }
            table.groups.push(Group { node: group, rows: start..table.rows.len(), collapsed: group_coll });
        }
        table.col_collapsed.resize(table.ncols, false);
        table.merge_tracks(measure::fixed_layout(&b.style.box_style, flow));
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

impl Table<'_> {
    /// CSS Tables 3 §3.3: in auto layout, an empty track needs a sizing
    /// constraint to survive merging. Fixed layout keeps the entire grid.
    fn merge_tracks(&mut self, fixed: bool) {
        if self.rows.is_empty() {
            self.ncols = 0;
            self.col_widths.clear();
            self.col_collapsed.clear();
            self.cols.clear();
            self.col_groups.clear();
            return;
        }
        if fixed { return; }
        let sized = |v: &LengthOrAuto| !v.is_auto() && *v != LengthOrAuto::px(0.0);
        let mut keep = vec![false; self.ncols];
        for (slot, (width, min, max)) in keep.iter_mut().zip(&self.col_widths) {
            *slot = sized(width) || sized(min) || !max.is_auto();
        }
        for cell in &self.cells {
            keep[cell.cols.start] = true;
        }
        if keep.iter().all(|&k| k) {
            return;
        }
        let mut kept = 0;
        let mut index: Vec<usize> = keep.iter().map(|&k| { let at = kept; kept += usize::from(k); at }).collect();
        index.push(kept);
        for cell in &mut self.cells {
            cell.cols = index[cell.cols.start]..index[cell.cols.end];
        }
        for col in self.cols.iter_mut().chain(&mut self.col_groups) {
            col.cols = index[col.cols.start]..index[col.cols.end];
        }
        let mut widths = keep.iter();
        self.col_widths.retain(|_| *widths.next().unwrap());
        let mut keep_it = keep.iter();
        self.col_collapsed.retain(|_| *keep_it.next().unwrap());
        self.ncols = kept;
    }
}

#[path = "table_vertical.rs"]
pub(crate) mod vertical;

#[path = "table_rows.rs"]
mod rows;
use rows::{distribute_rows, distribute_table, RowSize};

#[path = "table_measure.rs"]
mod measure;
pub(crate) use measure::{bounded_content_width, inside_cell, intrinsic_table};
use measure::{column_measures, column_widths, offsets_with_collapsed};

/// CSS 2.1 §17.5.3: a cell aligns on the row's baseline unless it asks for an edge or the middle.
fn baseline_aligned(cell: &BoxNode<'_>) -> bool {
    !matches!(cell.style.box_style.misc.vertical_align, VerticalAlign::Top | VerticalAlign::Middle | VerticalAlign::Bottom)
}

/// Where a cell's `vertical-align` or `align-content` puts its contents, across the rows.
fn align_offset(cell: &BoxNode<'_>, room: f32) -> f32 {
    let bs = &cell.style.box_style;
    if crate::align_util::has_block_align_content(bs) {
        return crate::align_util::block_align_content_offset(bs, room, 0.0);
    }
    match bs.misc.vertical_align {
        VerticalAlign::Middle => room / 2.0,
        VerticalAlign::Bottom => room,
        _ => 0.0,
    }
}

fn shift_contents(f: &mut Frag<'_>, dx: f32, dy: f32) {
    if let Some(set) = &mut f.vertical_baselines {
        (set.first, set.last) = (set.first + dx, set.last + dx);
    }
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

/// Aligns a vertical cell of a horizontal table along its own block axis, which is horizontal.
fn align_orthogonal_cell(f: &mut Frag<'_>, cell: &BoxNode<'_>) {
    let rl = cell.style.inherited.writing_mode().is_block_rtl();
    let (left, right) = (f.border.left + f.padding.left, f.size.width - f.border.right - f.padding.right);
    let spans = f.lines.iter().map(|l| (l.rect.x, l.rect.right()))
        .chain(f.children.iter().filter(|c| !c.style.is_out_of_flow())
            .map(|c| (c.pos.x - c.margin.left, c.pos.x + c.size.width + c.margin.right)));
    let Some((start, end)) = spans.reduce(|a, b| (a.0.min(b.0), a.1.max(b.1))) else { return };
    let room = if rl { start - left } else { right - end }.max(0.0);
    let offset = align_offset(cell, room);
    let dx = if rl { -offset } else { offset };
    if dx.abs() > 0.0 {
        shift_contents(f, dx, 0.0);
    }
}

fn suppress_part_border(frag: &mut Frag<'_>) {
    if frag.style.box_style.paint.border_style != [BorderStyle::None; 4]
        || frag.style.box_style.border_width != frag.border {
        let bs = &mut Arc::make_mut(&mut frag.style).box_style;
        bs.paint_mut().border_style = [BorderStyle::None; 4];
        bs.border_width = frag.border;
    }
}

fn layout_cell<'a>(ctx: &mut Ctx, cell: &Cell<'a>, flow: vertical::Flow, width: f32, height: Option<f32>,
    collapse: bool, fixed: bool, percent_base: f32) -> Frag<'a> {
    if flow.vertical() {
        return vertical::layout_cell(ctx, cell.node, flow, width, height, cell.border, collapse);
    }
    let c = Constraint {
        cb_width: width, cb_height: height, width: WidthMode::Forced(width),
        forced_height: height, independent: true,
    };
    // A vertical cell in a horizontal table is an orthogonal flow: its column gives its
    // width, and its lines run down the height it asks for until the row imposes one.
    // Percentage padding resolves against the grid between its outer spacings.
    let mut e = crate::bfc::box_edges(&cell.node.style, percent_base);
    e.border = cell.border;
    let orthogonal = cell.node.style.inherited.writing_mode().is_vertical().then(|| {
        crate::bfc_wm::layout_cell(ctx, cell.node, height, Some(width), e)
    }).flatten();
    let mut f = orthogonal.unwrap_or_else(|| layout_box_with_pass(ctx, cell.node, &c, e, Pass::default()));
    f.margin = EdgeSizes::ZERO;
    if collapse { suppress_part_border(&mut f) }
    // Percentage padding, unknown when the columns were sized, may exceed the column.
    if !fixed && f.size.width > width + EPS { f.size.width = width.max(0.0) }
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

/// Static positions between rows or sections follow their preceding
/// in-flow sibling. The sections may have moved into header/footer order.
fn collect_abs<'a>(children: &'a [BoxNode<'a>], parts: &[Frag<'_>]) -> Vec<AbsPending<'a>> {
    if !children.iter().any(|c| c.is_out_of_flow()) { return Vec::new() }
    let ends: std::collections::HashMap<_, _> = parts.iter()
        .filter(|f| matches!(f.style.box_style.display, Display::TableRow | Display::TableRowGroup
            | Display::TableHeaderGroup | Display::TableFooterGroup))
        .map(|f| (f.order, f.pos.y + f.size.height)).collect();
    let mut at = Point::ZERO;
    let mut abs = Vec::new();
    for child in children {
        if child.is_out_of_flow() {
            abs.push(AbsPending::new(child, at));
        } else if let Some(&end) = ends.get(&child.order) {
            at.y = end;
        }
    }
    abs
}

pub(crate) fn layout_table<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    mut table: Table<'a>,
    width: f32,
    wrapper_w: f32,
    height: Option<f32>,
    min_h: f32,
    max_h: f32,
    height_is_wrapper: bool,
) -> Inner<'a> {
    let mut inner = Inner::empty();
    inner.collapse_through = false;
    let flow = table.flow;
    let cap_h = caption::layout_captions(ctx, b, &mut inner, flow, wrapper_w);
    let (cap_count, top_h) = inner.table_caps;
    let grid_height = height.map(|h| if height_is_wrapper { (h - cap_h).max(0.0) } else { h });
    if table.rows.is_empty() && table.groups.is_empty() {
        inner.abs = collect_abs(&b.children, &[]);
        for group in b.children.iter().filter(|c| matches!(c.kind, BoxKind::TableRowGroup) && !c.is_out_of_flow()) {
            inner.abs.extend(collect_abs(&group.children, &[]));
            for row in group.children.iter().filter(|c| matches!(c.kind, BoxKind::TableRow) && !c.is_out_of_flow()) {
                inner.abs.extend(collect_abs(&row.children, &[]));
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
    // Without columns, rows span the table and only a specified height spaces them.
    let no_columns = table.ncols == 0;
    if no_columns && grid_height.is_none() {
        table.vgap = 0.0;
    }
    let fixed = measure::fixed_layout(&b.style.box_style, flow);
    let cols = column_measures(ctx, &table, Some(width), fixed);
    let any_col_collapsed = table.col_collapsed.iter().any(|&c| c);
    let full_col_w = if any_col_collapsed {
        let full_gap = if table.ncols == 0 { 0.0 } else { table.hgap * (table.ncols + 1) as f32 };
        let full_w = width + cols.iter().enumerate().filter(|(i, _)| table.col_collapsed[*i]).map(|(_, c)| c.max).sum::<f32>()
            + (full_gap - table.outer_spacing()).max(0.0);
        column_widths(&cols, (full_w - full_gap).max(0.0), fixed)
    } else {
        column_widths(&cols, (width - table.outer_spacing()).max(0.0), fixed)
    };
    let mut col_w = full_col_w.clone();
    for (i, w) in col_w.iter_mut().enumerate() {
        if table.col_collapsed[i] {
            *w = 0.0;
        }
    }
    let x = offsets_with_collapsed(&col_w, &table.col_collapsed, table.hgap);
    let x_full = offsets_with_collapsed(&full_col_w, &vec![false; table.ncols], table.hgap);
    let grid_w = if no_columns { width } else {
        (x[table.ncols] - if table.visible_cols() > 0 { 2.0 * table.hgap } else { 0.0 }).max(0.0)
    };
    // `text-orientation: upright` makes the used direction `ltr` (CSS Writing Modes 4 §5.1).
    let upright = flow.vertical() && b.style.inherited.ext.as_ref()
        .and_then(|e| e.extra(makepad_web_css::PropId::TextOrientation)) == Some("upright");
    let table_rtl = b.style.inherited.direction == Direction::Rtl && !upright;
    let total_x = x[table.ncols];
    let row_collapsed: Vec<bool> = table.rows.iter().map(|r| r.collapsed).collect();
    let mut sizes: Vec<RowSize> = table.rows.iter().map(|r| {
        let mut size = RowSize::default();
        if !no_columns {
            size.specify(flow.block_size(&r.node.style.box_style));
        }
        size
    }).collect();
    let mut heights: Vec<f32> = sizes.iter().map(|r| r.height).collect();
    let mut baselines = vec![0.0f32; heights.len()];
    let mut has_text_baseline = vec![false; heights.len()];
    // A line inside a short block can put its baseline below the cell.
    // Keep the signed descent when sizing the hypothetical row line box.
    let mut descents = vec![f32::NEG_INFINITY; heights.len()];
    let mut empty_cells_only = true;
    let mut fragments = Vec::with_capacity(table.cells.len());
    for cell in &table.cells {
        let cols_collapsed = cell.cols.clone().all(|c| table.col_collapsed[c]);
        let w = if any_col_collapsed && cell.cols.clone().any(|c| table.col_collapsed[c]) {
            (x_full[cell.cols.end] - x_full[cell.cols.start] - table.hgap).max(0.0)
        } else {
            (x[cell.cols.end] - x[cell.cols.start] - table.hgap).max(0.0)
        };
        let f = layout_cell(ctx, cell, flow, w, None, table.edges.is_some(), fixed, grid_w);
        empty_cells_only &= f.lines.is_empty() && f.children.is_empty() && f.abs.is_empty();
        let r = cell.rows.start;
        if cell.rows.len() == 1 {
            heights[r] = heights[r].max(f.size.height);
            let specified = flow.block_size(&cell.node.style.box_style);
            if specified.has_percent() {
                sizes[r].specify(specified);
            } else if specified.resolve_opt(None).is_some() {
                sizes[r].fixed = true;
            }
        } else {
            sizes[r].starts_span = true;
        }
        // An orthogonal cell's lines run across the row: it has no baseline to align there.
        let orthogonal = cell.node.style.inherited.writing_mode().is_vertical();
        if !flow.vertical() && !orthogonal && baseline_aligned(cell.node) && !row_collapsed[r] {
            let flow_bottom = cell_flow_bottom(&f);
            let bottom_edges = f.padding.bottom + f.border.bottom;
            has_text_baseline[r] |= f.first_baseline.is_some();
            let baseline = f.first_baseline.unwrap_or(flow_bottom);
            baselines[r] = baselines[r].max(baseline);
            let descent = if cell.rows.len() == 1 { flow_bottom + bottom_edges - baseline } else { 0.0 };
            descents[r] = descents[r].max(descent);
        }
        fragments.push(Some((f, cols_collapsed)));
    }
    for (i, h) in heights.iter_mut().enumerate() {
        if !row_collapsed[i] {
            *h = h.max(baselines[i] + descents[i]);
        }
        sizes[i].height = *h;
    }
    // Spanning cells, nested before enclosing and otherwise in row order.
    let mut spans: Vec<usize> = (0..table.cells.len()).filter(|&i| table.cells[i].rows.len() > 1).collect();
    spans.sort_by_key(|&i| (table.cells[i].rows.end, std::cmp::Reverse(table.cells[i].rows.start)));
    for i in spans {
        let cell = &table.cells[i];
        let Some((f, _)) = &fragments[i] else { continue };
        let dy = if baseline_aligned(cell.node) {
            (baselines[cell.rows.start] - f.first_baseline.unwrap_or_else(|| cell_flow_bottom(f))).max(0.0)
        } else {
            0.0
        };
        let span = &mut sizes[cell.rows.clone()];
        let used = span.iter().map(|r| r.height).sum::<f32>() + (span.len() - 1) as f32 * table.vgap;
        distribute_rows(span, f.size.height + dy - used, None, true);
    }
    // CSS 2.1 §17.4: `height`/`min-height`/`max-height` on the table sizes the table grid
    // box, excluding table captions; `height_is_wrapper` (`forced_height`) targets wrapper height.
    let grid_natural = sizes.iter().map(|r| r.height).sum::<f32>() + (sizes.len() + 1) as f32 * table.vgap;
    let grid_target = grid_height.unwrap_or_else(|| clamp(grid_natural, min_h, max_h));
    let target = (grid_height.is_some() || grid_target > grid_natural).then_some(grid_target);
    let group_heights = distribute_table(&table, &mut sizes, target);
    for (h, size) in heights.iter_mut().zip(&sizes) {
        *h = size.height;
    }
    // Collapsed rows were sized like any other; removing them now shrinks the grid
    // without moving the space they would have taken to the rows that remain.
    for (h, collapsed) in heights.iter_mut().zip(&row_collapsed) {
        if *collapsed { *h = 0.0 }
    }
    let vis_rows = row_collapsed.iter().filter(|&&c| !c).count();
    // CSS 2.1 §17.5.3: if a row has no baseline-aligned cell with in-flow line boxes
    // and no pre-stretch cell height, its baseline is the bottom content edge of its stretched cells.
    for r in 0..heights.len() {
        if !has_text_baseline[r] && baselines[r] <= EPS && !row_collapsed[r] {
            let mut b = 0.0f32;
            for i in table.rows[r].cells.clone() {
                let cell = &table.cells[i];
                if cell.rows.len() == 1 {
                    if let Some((f, _)) = &fragments[i] {
                        b = b.max((heights[r] - f.border.bottom - f.padding.bottom).max(0.0));
                    }
                }
            }
            if b > 0.0 {
                baselines[r] = baselines[r].max(b);
            }
        }
    }
    // Row offsets, leaving room for groups that have height but no rows.
    let mut y = vec![0.0f32; heights.len() + 1];
    let mut group_y = Vec::with_capacity(table.groups.len());
    let mut cursor = if vis_rows > 0 || group_heights.iter().any(|&h| h > 0.0) { table.vgap } else { 0.0 };
    for (group, &group_height) in table.groups.iter().zip(&group_heights) {
        group_y.push(cursor);
        if group.rows.is_empty() {
            if group_height > 0.0 && !group.collapsed { cursor += group_height + table.vgap }
            continue;
        }
        for r in group.rows.clone() {
            y[r] = cursor;
            if !row_collapsed[r] { cursor += heights[r] + table.vgap }
        }
    }
    y[heights.len()] = cursor;
    if let Some(grid) = &table.edges {
        inner.collapsed_edges = grid.runs(&x, &y, 0.0);
    }
    // CSS 2.1 §17.5.1 painting order: column groups, then columns, before row groups/rows/cells.
    if vis_rows > 0 {
        let grid_y0 = y[0];
        let grid_h = (y[heights.len()] - grid_y0 - table.vgap).max(0.0);
        for col_box in table.col_groups.iter().chain(table.cols.iter()) {
            if col_box.collapsed || table.ncols == 0 {
                continue;
            }
            let c1 = col_box.cols.end.min(table.ncols);
            // A merged column still has a CSSOM box at the preceding
            // track's end. It takes neither content width nor spacing.
            let end = x[c1] - table.hgap;
            let start = if col_box.cols.is_empty() { end } else { x[col_box.cols.start] };
            let cw = (end - start).max(0.0);
            let mut cf = Frag::new(col_box.node);
            suppress_part_border(&mut cf);
            // CSS 2.1 §17.3: outline does not apply to table-column / table-column-group.
            {
                let bs = &mut Arc::make_mut(&mut cf.style).box_style;
                bs.paint_mut().outline_style = BorderStyle::None;
                bs.paint_mut().outline_width = 0.0;
            }
            let col_x = if table_rtl { total_x - end } else { start };
            cf.pos = Point::new(col_x, grid_y0);
            cf.size = Size::new(cw, grid_h);
            inner.children.push(cf);
        }
    }
    for (group_index, group) in table.groups.iter().enumerate() {
        if group.collapsed {
            continue;
        }
        let mut g = Frag::new(group.node);
        if table.edges.is_some() { suppress_part_border(&mut g) }
        let gy = group_y[group_index];
        g.pos = Point::new(if no_columns { 0.0 } else { table.hgap }, gy);
        let group_height = match group.rows.clone().rev().find(|&r| !row_collapsed[r]) {
            Some(last) => y[last] + heights[last] - gy,
            None if group.rows.is_empty() => group_heights[group_index],
            None => 0.0,
        };
        let group_width = if group.rows.is_empty() && group_height <= 0.0 { 0.0 } else { grid_w.max(0.0) };
        g.size = Size::new(group_width, group_height.max(0.0));
        for r in group.rows.clone() {
            let row = &table.rows[r];
            if row.collapsed {
                continue;
            }
            let mut rf = Frag::new(row.node);
            if table.edges.is_some() { suppress_part_border(&mut rf) }
            rf.abs = collect_abs(&row.node.children, &[]);
            rf.pos.y = y[r] - gy;
            rf.size = Size::new(g.size.width, heights[r]);
            for i in row.cells.clone() {
                let Some((mut f, cols_collapsed)) = fragments[i].take() else { continue };
                if cols_collapsed { continue }
                let cell = &table.cells[i];
                let last = cell.rows.clone().rev().find(|&r| !row_collapsed[r]).unwrap_or(r);
                let h = (y[last] + heights[last] - y[r]).max(0.0);
                let free = (h - f.size.height).max(0.0);
                // An orthogonal cell's lines run along the row's size, so they break and
                // align again once the row has it.
                let orthogonal = flow.vertical() != cell.node.style.inherited.writing_mode().is_vertical();
                if free > EPS && (orthogonal || height_sensitive(cell.node)) {
                    f = layout_cell(ctx, cell, flow, f.size.width, Some(h), table.edges.is_some(), fixed, grid_w);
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
                if flow.vertical() && !cell.node.style.inherited.writing_mode().is_vertical() {
                    // A horizontal cell aligns along its own block axis, down the column: the
                    // frame's width is its physical height and its contents are physical.
                    let end = f.lines.iter().map(|l| l.rect.bottom())
                        .chain(f.children.iter().filter(|c| !c.style.is_out_of_flow()).map(|c| c.pos.y + c.size.height + c.margin.bottom))
                        .reduce(f32::max);
                    // Physical edges: the frame holds them turned.
                    let edges = flow.physical_edges(f.padding);
                    let border = flow.physical_edges(f.border);
                    if let Some(end) = end {
                        let dy = align_offset(cell.node, (f.size.width - end - edges.bottom - border.bottom).max(0.0));
                        if dy > 0.0 {
                            shift_contents(&mut f, 0.0, dy);
                        }
                    }
                } else if flow.vertical() {
                    // The contents are physical: blocks progress along x.
                    let room = (h - f.size.height).max(0.0);
                    let dy = align_offset(cell.node, room);
                    let rtl_blocks = cell.node.style.inherited.writing_mode().is_block_rtl();
                    shift_contents(&mut f, if rtl_blocks { room - dy } else { dy }, 0.0);
                } else if orthogonal && !flow.vertical() {
                    align_orthogonal_cell(&mut f, cell.node);
                } else if crate::align_util::has_block_align_content(cell_bs) {
                    // CSS Align 3 §5.2: a cell's non-`normal` `align-content` replaces `vertical-align`.
                    let pb_v = f.padding.vertical() + f.border.vertical();
                    let cell_content_h = (h - pb_v).max(0.0);
                    let subject_h = (content_extent - pb_v).max(0.0);
                    let dy = crate::align_util::block_align_content_offset(cell_bs, cell_content_h, subject_h);
                    if dy.abs() > 0.0 {
                        shift_contents(&mut f, 0.0, dy);
                    }
                } else {
                    let room = (h - content_extent).max(0.0);
                    let dy = match cell_bs.misc.vertical_align {
                        VerticalAlign::Middle => room / 2.0,
                        VerticalAlign::Bottom => room,
                        VerticalAlign::Top => 0.0,
                        _ if !cell.node.style.inherited.writing_mode().is_vertical() => (baselines[r]
                            - f.first_baseline.unwrap_or_else(|| cell_flow_bottom(&f)))
                        .max(0.0),
                        _ => 0.0,
                    };
                    if dy > 0.0 {
                        // Baseline alignment moves no static position in a cell without content.
                        let empty = f.lines.is_empty() && f.children.is_empty();
                        if empty && baseline_aligned(cell.node) {
                            for a in &mut f.abs {
                                a.static_pos.y -= dy;
                            }
                        }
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
                        let (dx, dy) = if flow.vertical() { (0.0, -lead) } else { (-lead, 0.0) };
                        shift_contents(&mut f, dx, dy);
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
        g.abs = collect_abs(&group.node.children, &g.children);
        inner.children.push(g);
    }
    inner.abs = collect_abs(&b.children, &inner.children);
    let first_vis = row_collapsed.iter().position(|&c| !c);
    let last_text = (0..heights.len()).rev().find(|&r| !row_collapsed[r] && has_text_baseline[r]);
    let last_baseline_row = last_text.or_else(|| {
        if empty_cells_only { row_collapsed.iter().rposition(|&c| !c) } else { None }
    });
    // A vertical table's baselines run across a horizontal context's axis.
    if !flow.vertical() {
        inner.first_baseline = first_vis.map(|r| top_h + y[r] + baselines[r]);
        inner.last_baseline = last_baseline_row.map(|r| top_h + y[r] + baselines[r]);
    }
    inner.height += y[heights.len()];
    inner
}

#[cfg(test)]
mod tests {
    use super::measure::Column;
    use super::*;

    #[test]
    fn wide_row_and_maximum_rowspan_do_not_wrap_or_release_slots_early() {
        use crate::{box_tree::build_box_tree, LayoutInputNode};
        use makepad_web_css::ComputedStyle;
        let make = |id, display, children| {
            let mut style = ComputedStyle::default();
            style.box_style.display = display;
            LayoutInputNode::element(id, "div", style, children)
        };
        let mut cells: Vec<_> = (0..1205).map(|i| make(i, Display::TableCell, Vec::new())).collect();
        if let LayoutInputNode::Element { table_span, .. } = &mut cells[0] { table_span.rows = 65_534; }
        let mut rows = vec![make(2000, Display::TableRow, cells)];
        rows.extend((1..1002).map(|i| make(2000+i, Display::TableRow, Vec::new())));
        rows.push(make(4000, Display::TableRow, vec![make(4001, Display::TableCell, Vec::new())]));
        let group = make(5000, Display::TableRowGroup, rows);
        let input = make(6000, Display::Table, vec![group]);
        let tree = build_box_tree(&input).unwrap();
        let table = Table::new(&tree);
        assert_eq!((table.ncols, table.rows.len()), (1205, 1003));
        assert!(matches!(table.cells[0].node.kind, BoxKind::TableCell { rowspan: 65_534, .. }));
        assert_eq!(table.cells[0].rows, 0..1003);
        assert_eq!(table.cells[1204].cols, 1204..1205);
        assert_eq!(table.cells[1205].cols, 1..2);
    }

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
            let mut cx = Ctx { measurer: &mut FixedTextMeasurer, viewport: Size::new(500.,500.), clamp: Default::default(), orthogonal_limit: None, frame: None, counter: Default::default(), fonts: Default::default(), named_scopes: Default::default() };
            let cols = column_measures(&mut cx,&table,Some(200.),false);
            match cols[0].percent {
                Some(p) => assert!((p - 0.6).abs() < 0.01, "percentage {p}"),
                None => assert!((cols[0].max - 120.).abs() < 0.01, "wrapped preferred width {}", cols[0].max),
            }
            // Percentages past 100% in column order are dropped, so the second column gets 40%.
            let expected = if matches!(width, LengthOrAuto::Length(LengthPercentage::Percent(_))) { [120.,80.] } else { [100.,100.] };
            for (width, expected) in column_widths(&cols,200.,false).into_iter().zip(expected) {
                assert!((width - expected).abs() < 0.01, "column width {width}, expected {expected}");
            }
        }
    }

    #[test]
    fn rowspans_reserve_contiguous_slots_until_their_end_row() {
        let ends = [0, 2, 1, 0];
        assert_eq!(next_slot(&ends, 0, 0, 2), 3..5);
        assert_eq!(next_slot(&ends, 1, 0, 2), 2..4);
        assert_eq!(next_slot(&ends, 2, 0, 2), 0..2);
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
                    s.box_style.pos_mut().inset.top = LengthOrAuto::px(0.);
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
    fn only_the_first_header_and_footer_groups_move() {
        use crate::{box_tree::build_box_tree, LayoutInputNode};
        use makepad_web_css::ComputedStyle;
        let node = |id, display, children| {
            let mut s = ComputedStyle::default();
            s.box_style.display = display;
            LayoutInputNode::element(id, "div", s, children)
        };
        use Display::{TableFooterGroup as Foot, TableHeaderGroup as Head, TableRowGroup as Body};
        let groups = [Foot, Body, Head, Head, Foot].into_iter().zip(1..)
            .map(|(display, id)| node(id, display, vec![node(id + 10, Display::TableRow, vec![])])).collect();
        let input = node(0, Display::Table, groups);
        let tree = build_box_tree(&input).unwrap();
        let order: Vec<_> = Table::new(&tree).groups.iter().map(|g| g.node.style.box_style.display).collect();
        assert_eq!(order, [Head, Body, Head, Foot, Foot]);
    }

    #[test]
    fn specified_columns_fill_before_auto_columns_take_the_rest() {
        let cols = [Column { min: 20.0, max: 40.0, constrained: true, ..Column::default() },
            Column { min: 10.0, max: 30.0, ..Column::default() }];
        assert_eq!(column_widths(&cols, 50.0, false), [40.0, 10.0]);
        assert_eq!(column_widths(&cols, 100.0, false), [40.0, 60.0]);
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
            s.box_style.misc_mut().table_layout = TableLayout::Fixed;
            s.box_style.misc_mut().vertical_align = VerticalAlign::Bottom;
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
