//! CSS 2.1 §17.6.2.1 border conflicts, resolved on individual table grid slots.

use crate::box_tree::BoxNode;
use crate::paintable::CollapsedSeg;
use crate::table::vertical::Flow;
use crate::table::Table;
use makepad_web_types::{BorderStyle, Color, EdgeSizes, Rect};
use std::ops::Range;

/// In the separated model empty cells retain their slots, padding and border widths.
pub(crate) fn suppress_empty_cell_decoration(cell: &mut crate::paintable::Frag<'_>) {
    if cell.style.inherited.ext.as_ref().and_then(|e| e.extra(makepad_web_css::PropId::EmptyCells)) != Some("hide")
        || !cell.lines.is_empty() || !cell.children.is_empty() {
        return;
    }
    let style = &mut std::sync::Arc::make_mut(&mut cell.style).box_style;
    style.paint_mut().background_color = Color::TRANSPARENT;
    style.paint_mut().background_images.clear();
    style.paint_mut().border_style = [BorderStyle::None; 4];
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Slot {
    width: f32,
    style: BorderStyle,
    color: Color,
    rank: u8,
}

impl Slot {
    fn rank(style: BorderStyle, relief: Option<&str>) -> u8 {
        match style {
            BorderStyle::Double => 8,
            BorderStyle::Solid => match relief {
                Some("ridge") => 4,
                Some("outset") => 3,
                Some("groove") => 2,
                Some("inset") => 1,
                _ => 7,
            },
            BorderStyle::Dashed => 6,
            BorderStyle::Dotted => 5,
            BorderStyle::None | BorderStyle::Hidden => 0,
        }
    }

    fn offer(&mut self, other: Self) {
        if self.style == BorderStyle::Hidden || other.style == BorderStyle::None { return }
        if other.style == BorderStyle::Hidden {
            *self = Self { width: 0.0, ..other };
        } else if self.style == BorderStyle::None || other.width > self.width
            || (other.width == self.width && other.rank > self.rank) {
            *self = other;
        }
    }
}

/// Each horizontal line stores its slots from left to right; each vertical
/// line stores its slots from top to bottom. This also gives paint its runs.
pub(crate) struct EdgeGrid {
    horizontal: Vec<Vec<Slot>>,
    vertical: Vec<Vec<Slot>>,
}

impl EdgeGrid {
    pub(crate) fn new(table: &Table<'_>, node: &BoxNode<'_>) -> Self {
        let (rows, cols) = (table.rows.len(), table.ncols);
        let mut grid = Self {
            horizontal: vec![vec![Slot::default(); cols]; rows + 1],
            vertical: vec![vec![Slot::default(); rows]; cols + 1],
        };
        // Exact ties retain the first offer: cell > row > row-group > column > column-group > table,
        // with earlier cells or rows first within each origin (CSS 2.1 §17.6.2.1).
        for cell in &table.cells {
            if cell.rows.clone().all(|r| table.rows[r].collapsed)
                || cell.cols.clone().all(|c| table.col_collapsed[c])
            {
                continue;
            }
            grid.offer_box(cell.node, table.flow, cell.rows.clone(), cell.cols.clone());
            // A row boundary underneath a rowspan isn't an edge of the grid,
            // nor is a column boundary underneath a colspan.
            let inside = Slot { style: BorderStyle::Hidden, ..Slot::default() };
            for line in &mut grid.horizontal[cell.rows.start + 1..cell.rows.end] {
                line[cell.cols.clone()].fill(inside);
            }
            for line in &mut grid.vertical[cell.cols.start + 1..cell.cols.end] {
                line[cell.rows.clone()].fill(inside);
            }
        }
        for (r, row) in table.rows.iter().enumerate() {
            if !row.collapsed {
                grid.offer_box(row.node, table.flow, r..r + 1, 0..cols);
            }
        }
        for group in &table.groups {
            if !group.collapsed {
                grid.offer_box(group.node, table.flow, group.rows.clone(), 0..cols);
            }
        }
        for col in &table.cols {
            if !col.collapsed {
                let c1 = col.cols.end.min(cols);
                if col.cols.start < c1 {
                    grid.offer_box(col.node, table.flow, 0..rows, col.cols.start..c1);
                }
            }
        }
        for cg in &table.col_groups {
            if !cg.collapsed {
                let c1 = cg.cols.end.min(cols);
                if cg.cols.start < c1 {
                    grid.offer_box(cg.node, table.flow, 0..rows, cg.cols.start..c1);
                }
            }
        }
        grid.offer_box(node, table.flow, 0..rows, 0..cols);
        grid
    }

    fn offer_box(&mut self, node: &BoxNode<'_>, flow: Flow, rows: Range<usize>, cols: Range<usize>) {
        if rows.is_empty() || cols.is_empty() { return }
        let bs = &node.style.box_style;
        let w = bs.border_width;
        let widths = [w.top, w.right, w.bottom, w.left];
        // Slots are in the table's frame: its top, right, bottom and left.
        for (side, physical) in flow.sides().into_iter().enumerate() {
            let style = bs.paint.border_style[physical];
            if style == BorderStyle::None { continue }
            let candidate = Slot { width: widths[physical], style, color: bs.paint.border_color[physical],
                rank: Slot::rank(style, bs.border_relief(physical)) };
            let slots = match side {
                0 => &mut self.horizontal[rows.start][cols.clone()],
                1 => &mut self.vertical[cols.end][rows.clone()],
                2 => &mut self.horizontal[rows.end][cols.clone()],
                _ => &mut self.vertical[cols.start][rows.clone()],
            };
            for slot in slots { slot.offer(candidate) }
        }
    }

    pub(crate) fn halves(&self, rows: Range<usize>, cols: Range<usize>) -> EdgeSizes {
        let half = |slots: &[Slot]| slots.iter().map(|s| s.width).fold(0., f32::max) * 0.5;
        EdgeSizes {
            top: half(&self.horizontal[rows.start][cols.clone()]),
            right: half(&self.vertical[cols.end][rows.clone()]),
            bottom: half(&self.horizontal[rows.end][cols.clone()]),
            left: half(&self.vertical[cols.start][rows]),
        }
    }

    /// The line coordinates refer to the table's content box. Captions
    /// above the grid displace every horizontal and vertical run equally.
    pub(crate) fn runs(&self, x: &[f32], y: &[f32], caption_height: f32) -> Vec<CollapsedSeg> {
        let mut runs = Vec::new();
        for (horizontal, lines, along, across) in [
            (true, &self.horizontal, x, y), (false, &self.vertical, y, x),
        ] {
            for (line, &at) in lines.iter().zip(across) {
                let mut start = 0;
                while start < line.len() {
                    let slot = line[start];
                    let mut end = start + 1;
                    while end < line.len() && line[end] == slot { end += 1 }
                    if slot.width > 0. && along[end] > along[start] {
                        let cross = at - slot.width * 0.5;
                        let length = along[end] - along[start];
                        let rect = if horizontal {
                            Rect::new(along[start], caption_height + cross, length, slot.width)
                        } else {
                            Rect::new(cross, caption_height + along[start], slot.width, length)
                        };
                        runs.push(CollapsedSeg { rect, horizontal, style: slot.style, color: slot.color });
                    }
                    start = end;
                }
            }
        }
        // Fill collapsed-border corner intersections where horizontal and vertical
        // edges meet so outer corners and 4-way vertices have no notch or bleed.
        let nrows = self.horizontal.len().saturating_sub(1);
        let ncols = self.vertical.len().saturating_sub(1);
        for r in 0..=nrows {
            for c in 0..=ncols {
                let h_l = (c > 0 && x[c] > x[c - 1]).then(|| self.horizontal[r][c - 1]);
                let h_r = (c < ncols && x[c + 1] > x[c]).then(|| self.horizontal[r][c]);
                let v_u = (r > 0 && y[r] > y[r - 1]).then(|| self.vertical[c][r - 1]);
                let v_d = (r < nrows && y[r + 1] > y[r]).then(|| self.vertical[c][r]);
                let hw = h_l.map_or(0.0, |s| s.width).max(h_r.map_or(0.0, |s| s.width));
                let vw = v_u.map_or(0.0, |s| s.width).max(v_d.map_or(0.0, |s| s.width));
                if hw <= 0.0 || vw <= 0.0 {
                    continue;
                }
                let mut win = Slot::default();
                for cand in [h_l, v_u, h_r, v_d].into_iter().flatten() {
                    if cand.width > 0.0 {
                        win.offer(cand);
                    }
                }
                if win.width > 0.0 && win.style == BorderStyle::Solid {
                    let rect = Rect::new(x[c] - vw * 0.5, caption_height + y[r] - hw * 0.5, vw, hw);
                    runs.push(CollapsedSeg { rect, horizontal: false, style: win.style, color: win.color });
                }
            }
        }
        runs
    }
}

pub(crate) use crate::table::caption::finalize_table_frag;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
    use makepad_web_css::{BorderCollapse, ComputedStyle, Display, LengthOrAuto};
    use makepad_web_types::{FixedTextMeasurer, Size};
    use std::sync::Arc;

    #[test]
    fn relief_borders_compete_by_computed_style_before_origin() {
        let border = |relief, width| Slot { width, style: BorderStyle::Solid,
            rank: Slot::rank(BorderStyle::Solid, relief), ..Slot::default() };
        let mut winner = Slot::default();
        for relief in [Some("inset"), Some("groove"), Some("outset"), Some("ridge"), None] {
            let next = border(relief, 5.);
            winner.offer(next);
            assert_eq!(winner.rank, next.rank);
        }
        winner.offer(border(Some("inset"), 6.));
        assert_eq!(winner.width, 6.);
    }

    #[test]
    fn collapsed_slots_resolve_spans_origins_hidden_and_style_before_merging() {
        use BorderStyle::{Dashed, Dotted, Double, Hidden, Solid};
        let node = |id, display, sides: &[(usize, f32, BorderStyle)], children| {
            let mut s = ComputedStyle::default();
            let bs = &mut s.box_style;
            bs.display = display;
            if display == Display::Table {
                Arc::make_mut(&mut s.inherited).border_collapse = BorderCollapse::Collapse;
                bs.margin.left = LengthOrAuto::px(17.);
                bs.width = LengthOrAuto::px(100.);
            } else if display == Display::TableCell {
                bs.height = LengthOrAuto::px(12.);
            }
            for &(side, width, style) in sides {
                let w = &mut bs.border_width;
                *match side { 0 => &mut w.top, 1 => &mut w.right, 2 => &mut w.bottom, _ => &mut w.left } = width;
                bs.paint_mut().border_style[side] = style;
                bs.paint_mut().border_color[side] = Color::rgb(id as u8, 0, 0);
            }
            LayoutInputNode::element(id, "div", s, children)
        };
        let mut a = node(4, Display::TableCell, &[(1, 4., Dotted)], vec![]);
        if let LayoutInputNode::Element { table_span, .. } = &mut a { table_span.rows = 2 }
        let b = node(5, Display::TableCell, &[(3, 4., Dashed), (1, 4., Double)], vec![]);
        let c = node(7, Display::TableCell, &[(3, 10., Double), (0, 14., Solid)], vec![]);
        let r = node(3, Display::TableRow, &[(0, 8., Dashed), (1, 4., Solid), (2, 0., Hidden)], vec![a,b]);
        let s = node(6, Display::TableRow, &[(1, 4., Solid)], vec![c]);
        let g = node(2, Display::TableRowGroup, &[(0, 8., Solid), (1, 4., Solid)], vec![r,s]);
        let t = node(1, Display::Table, &[(0, 8., Solid), (2, 6., Solid)], vec![g]);
        let tree = compute_layout(&t, Size::new(200., 100.), &mut FixedTextMeasurer);
        let part = |id| tree.find(LayoutNodeId(id)).unwrap();
        let table = part(1);
        let grid = table.content_box;
        assert_eq!(grid.y - table.border_box.y, 4., "outer top uses half the winning group border");
        assert_eq!(table.border_box.bottom() - grid.bottom(), 3., "outer bottom uses half the table border");
        assert_eq!(part(4).border_box.right() - part(4).padding_box.right(), 5., "span uses the larger half");
        for id in 1..=7 {
            assert_eq!(part(id).style.box_style.paint.border_style, [BorderStyle::None; 4]);
        }
        let edges = table.collapsed_edges();
        let edge = |source| edges.iter().find(|e| e.color.r == source).unwrap();
        assert_eq!(edge(2).rect, Rect::new(grid.x, grid.y - 4., grid.width, 8.), "two identical top slots merge");
        assert_eq!(edge(1).rect.y, grid.bottom() - 3.);
        assert_eq!(edges.iter().filter(|e| e.horizontal).count(), 2, "hidden row edge survives all later offers");
        let beside = part(4).border_box.right();
        let winner = |x, y| edges.iter().find(|e| !e.horizontal && e.rect.x == x && e.rect.y == y).unwrap();
        let first = winner(beside - 2., grid.y);
        assert_eq!((first.style, first.color.r, first.rect.height), (Dashed, 5, part(3).border_box.height));
        let second = winner(beside - 5., part(6).border_box.y);
        assert_eq!((second.style, second.color.r, second.rect.width), (Double, 7, 10.));
        assert_eq!(winner(grid.right() - 2., grid.y).style, Double, "double beats solid at equal width");
        assert_eq!(winner(grid.right() - 2., part(6).border_box.y).color.r, 6, "row wins an exact group tie");
    }

    #[test]
    fn a_colspan_cell_has_no_column_edge_inside() {
        let styled = |display, border: f32| {
            let mut s = ComputedStyle::default();
            s.box_style.display = display;
            Arc::make_mut(&mut s.inherited).border_collapse = BorderCollapse::Collapse;
            if border > 0. {
                s.box_style.border_width = EdgeSizes { top: border, right: border, bottom: border, left: border };
                s.box_style.paint_mut().border_style = [BorderStyle::Solid; 4];
            }
            s
        };
        let mut sized = styled(Display::TableCell, 0.);
        sized.box_style.height = LengthOrAuto::px(12.);
        sized.box_style.width = LengthOrAuto::px(40.);
        let mut cell = LayoutInputNode::element(4, "div", sized, vec![]);
        if let LayoutInputNode::Element { table_span, .. } = &mut cell { table_span.cols = 2 }
        let row = LayoutInputNode::element(3, "div", styled(Display::TableRow, 0.), vec![cell]);
        // The columns' own borders would run through the middle of the cell.
        let cols = [5, 6].map(|id| LayoutInputNode::element(id, "div", styled(Display::TableColumn, 2.), vec![]));
        let [a, b] = cols;
        let t = LayoutInputNode::element(1, "div", styled(Display::Table, 0.), vec![a, b, row]);
        let tree = compute_layout(&t, Size::new(200., 100.), &mut FixedTextMeasurer);
        let edges = tree.find(LayoutNodeId(1)).unwrap().collapsed_edges();
        let mut columns: Vec<f32> = edges.iter().filter(|e| !e.horizontal).map(|e| e.rect.x).collect();
        columns.sort_by(f32::total_cmp);
        columns.dedup();
        assert_eq!(columns.len(), 2, "only the two outer column edges remain: {columns:?}");
    }
}
