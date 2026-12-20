#![forbid(unsafe_code)]

//! Tables in vertical writing modes (CSS Writing Modes 4 §7, CSS Tables 3).
//!
//! The table algorithm runs in the table's own logical frame: `x` along the
//! rows (its inline axis) and `y` across them (its block axis). Cells are laid
//! out physically and handed to it with their sizes and edges turned into that
//! frame; when the grid is done, the boxes of its structure are turned back.
//! What is inside a cell or a caption is already physical and stays as it is.

use super::{caption, intrinsic_table, layout_table, Table};
use crate::bfc::{clamp, content_size, layout_box, layout_box_with_border, min_max, BoxEdges, Constraint, Ctx, WidthMode};
use crate::box_tree::BoxNode;
use crate::paintable::{Collapse, Frag, VerticalBaselines};
use makepad_web_css::{BoxStyle, ComputedStyle, Direction, Display, LengthOrAuto, VerticalAlign, WritingMode, WritingSpace};
use makepad_web_types::{EdgeSizes, Point, Rect, Size};

/// The vertical writing mode a table lays its grid out in, if any.
#[derive(Clone, Copy)]
pub(crate) struct Flow(Option<WritingMode>);

impl Flow {
    pub(crate) fn of(style: &ComputedStyle) -> Self {
        let mode = style.inherited.writing_mode();
        Flow(mode.is_vertical().then_some(mode))
    }

    pub(crate) fn vertical(self) -> bool {
        self.0.is_some()
    }

    /// The property sizing a box along the rows, with its limits.
    pub(crate) fn inline_size(self, bs: &BoxStyle) -> (&LengthOrAuto, &LengthOrAuto, &LengthOrAuto) {
        match self.0 {
            Some(_) => (&bs.height, &bs.limits.min_height, &bs.limits.max_height),
            None => (&bs.width, &bs.limits.min_width, &bs.limits.max_width),
        }
    }

    /// The property sizing a box across the rows.
    pub(crate) fn block_size(self, bs: &BoxStyle) -> &LengthOrAuto {
        match self.0 {
            Some(_) => &bs.width,
            None => &bs.height,
        }
    }

    /// Physical edge indices of the frame's top, right, bottom and left.
    pub(crate) fn sides(self) -> [usize; 4] {
        match self.0 {
            Some(mode) => WritingSpace::new(mode, Direction::Ltr).logical_to_physical_edges().map(usize::from),
            None => [0, 1, 2, 3],
        }
    }

    pub(crate) fn logical_edges(self, e: EdgeSizes) -> EdgeSizes {
        let p = [e.top, e.right, e.bottom, e.left];
        let [top, right, bottom, left] = self.sides().map(|side| p[side]);
        EdgeSizes { top, right, bottom, left }
    }

    pub(crate) fn physical_edges(self, e: EdgeSizes) -> EdgeSizes {
        let mut p = [0.0; 4];
        for (value, side) in [e.top, e.right, e.bottom, e.left].into_iter().zip(self.sides()) {
            p[side] = value;
        }
        EdgeSizes { top: p[0], right: p[1], bottom: p[2], left: p[3] }
    }

    /// `rect` of the frame, inside a box of logical size `of`, physically.
    pub(crate) fn physical(self, rect: Rect, of: Size) -> Rect {
        let Some(mode) = self.0 else { return rect };
        let x = if mode.is_block_rtl() { of.height - rect.y - rect.height } else { rect.y };
        // `sideways-lr` lines run from the bottom up.
        let y = if mode == WritingMode::SidewaysLr { of.width - rect.x - rect.width } else { rect.x };
        Rect::new(x, y, rect.height, rect.width)
    }

    /// Turns a physically laid out box into the frame: its size and edges.
    pub(crate) fn into_frame(self, f: &mut Frag<'_>) {
        f.size = Size::new(f.size.height, f.size.width);
        f.border = self.logical_edges(f.border);
        f.padding = self.logical_edges(f.padding);
        f.margin = self.logical_edges(f.margin);
        f.flow_height = (f.size.height - f.border.vertical() - f.padding.vertical()).max(0.0);
        (f.first_baseline, f.last_baseline) = (None, None);
    }
}

/// A cell of a vertical table: `inline` is its border-box height and `block`
/// its border-box width when the grid imposes one. `border` is in the frame.
pub(super) fn layout_cell<'a>(ctx: &mut Ctx, node: &'a BoxNode<'a>, flow: Flow, inline: f32,
    block: Option<f32>, border: EdgeSizes, collapse: bool) -> Frag<'a> {
    let border = flow.physical_edges(border);
    let mut e = crate::bfc::box_edges(&node.style, inline);
    e.border = border;
    e.margin = EdgeSizes::ZERO;
    let vertical = node.style.inherited.writing_mode().is_vertical();
    // A cell's own width is the least its block size can be: its content may need more.
    let block = block.or_else(|| {
        if !vertical || node.style.box_style.width.is_auto() { return None }
        let content = crate::bfc_wm::intrinsic_widths(ctx, node, Some((inline - e.pb_height()).max(0.0))).0;
        let bs = &node.style.box_style;
        let specified = content_size(&bs.width, None, e.pb_width(), bs.limits.box_sizing)?;
        Some(content.max(specified) + e.pb_width())
    });
    let mut f = vertical
        .then(|| crate::bfc_wm::layout_cell(ctx, node, Some(inline), block, e))
        .flatten()
        .unwrap_or_else(|| {
            let c = Constraint {
                cb_width: ctx.viewport.width, cb_height: Some(inline),
                width: block.map_or(WidthMode::FitContent, WidthMode::Forced),
                forced_height: Some(inline), independent: true,
            };
            layout_box_with_border(ctx, node, &c, border)
        });
    f.margin = EdgeSizes::ZERO;
    if collapse { super::suppress_part_border(&mut f) }
    flow.into_frame(&mut f);
    f
}

/// Min-content and max-content border-box sizes of a cell along the rows.
pub(super) fn cell_inline_sizes(ctx: &mut Ctx, node: &BoxNode<'_>, pb: f32) -> (f32, f32) {
    let bs = &node.style.box_style;
    let block = content_size(&bs.width, None, 0.0, bs.limits.box_sizing);
    if node.style.inherited.writing_mode().is_vertical() {
        let (lo, hi) = crate::bfc_wm::inline_intrinsic(ctx, node, block);
        return (lo + pb, hi + pb);
    }
    let c = Constraint { cb_width: ctx.viewport.width, cb_height: None, width: WidthMode::FitContent,
        forced_height: None, independent: true };
    let h = layout_box(ctx, node, &c).size.height;
    (h, h)
}

/// A caption beside a vertical grid of inline size `inline`, in the frame.
pub(super) fn layout_caption<'a>(ctx: &mut Ctx, cap: &'a BoxNode<'a>, flow: Flow, inline: f32) -> Frag<'a> {
    let e = crate::bfc::box_edges(&cap.style, inline);
    let vertical = cap.style.inherited.writing_mode().is_vertical();
    let mut f = vertical
        .then(|| crate::bfc_wm::layout_cell(ctx, cap, Some((inline - e.margin.vertical()).max(0.0)), None, e))
        .flatten()
        .unwrap_or_else(|| {
            let c = Constraint { cb_width: ctx.viewport.width, cb_height: Some(inline), width: WidthMode::FitContent,
                forced_height: Some(inline), independent: true };
            layout_box(ctx, cap, &c)
        });
    flow.into_frame(&mut f);
    f
}

/// Turns the frame's boxes under and including `f` back. `of` is the logical
/// size of its parent; `leaves` are the boxes whose contents are physical.
fn turn(f: &mut Frag<'_>, flow: Flow, of: Size, leaves: &[u32]) {
    let size = f.size;
    let rect = flow.physical(Rect::new(f.pos.x, f.pos.y, size.width, size.height), of);
    f.pos = Point::new(rect.x, rect.y);
    f.size = Size::new(rect.width, rect.height);
    let content = Size::new(
        (size.width - f.border.horizontal() - f.padding.horizontal()).max(0.0),
        (size.height - f.border.vertical() - f.padding.vertical()).max(0.0),
    );
    f.border = flow.physical_edges(f.border);
    f.padding = flow.physical_edges(f.padding);
    f.margin = flow.physical_edges(f.margin);
    for seg in &mut f.collapsed_edges {
        seg.rect = flow.physical(seg.rect, content);
        seg.horizontal = !seg.horizontal;
    }
    if leaves.binary_search(&f.order).is_err() {
        for abs in &mut f.abs {
            let p = flow.physical(Rect::new(abs.static_pos.x, abs.static_pos.y, 0., 0.), size);
            abs.static_pos = Point::new(p.x, p.y);
        }
        for child in &mut f.children {
            turn(child, flow, size, leaves);
        }
    }
}

/// The baselines a turned table `f` exports to a vertical context (CSS 2.1 §17.5.3): those
/// its first and last rows align their cells on, as physical offsets from its left edge.
fn row_baselines(f: &Frag<'_>, rtl: bool) -> Option<VerticalBaselines> {
    fn rows<'f, 'a>(f: &'f Frag<'a>, x: f32, out: &mut Vec<(f32, &'f Frag<'a>)>) {
        for c in &f.children {
            match c.style.box_style.display {
                Display::TableRow => out.push((x + c.pos.x, c)),
                // The wrapper holds the grid box beside its captions.
                Display::Table | Display::InlineTable | Display::TableRowGroup | Display::TableHeaderGroup
                | Display::TableFooterGroup => rows(c, x + c.pos.x, out),
                _ => {}
            }
        }
    }
    let mut all = Vec::new();
    rows(f, 0.0, &mut all);
    let baseline = |&(x, row): &(f32, &Frag<'_>)| {
        // The furthest of the cells' baselines from the row's block start.
        let depth = row.children.iter()
            .filter(|c| c.style.box_style.vertical_align() == VerticalAlign::Baseline)
            .filter_map(|c| {
                let at = crate::writing_flex_pos::vertical_line_baseline(c, None, None, true)?;
                Some(if rtl { row.size.width - c.pos.x - at } else { c.pos.x + at })
            })
            .reduce(f32::max)?;
        Some(if rtl { x + row.size.width - depth } else { x + depth })
    };
    Some(VerticalBaselines { first: baseline(all.first()?)?, last: baseline(all.last()?)? })
}

/// Lays out a table whose writing mode is vertical.
pub(crate) fn layout_vertical_table<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint, e: &BoxEdges,
    cb_width_definite: bool) -> Frag<'a> {
    layout_sized(ctx, b, c, e, cb_width_definite, false)
}

/// The width of a vertical table's content box as its contents make it, its own `width` aside.
pub(crate) fn content_width<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>) -> f32 {
    let c = Constraint { cb_width: ctx.viewport.width, cb_height: None, width: WidthMode::FitContent,
        forced_height: None, independent: true };
    let e = crate::bfc::box_edges(&b.style, ctx.viewport.width);
    let f = layout_sized(ctx, b, &c, &e, false, true);
    (f.size.width - f.border.horizontal() - f.padding.horizontal()).max(0.0)
}

fn layout_sized<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, c: &Constraint, e: &BoxEdges,
    cb_width_definite: bool, intrinsic: bool) -> Frag<'a> {
    let table = Table::new(b);
    let flow = table.flow;
    let mut e = *e;
    if let Some(border) = table.outer_border() {
        e.border = flow.physical_edges(border);
    }
    let bs = &b.style.box_style;
    let (pb_inline, pb_block) = (e.pb_height(), e.pb_width());
    let (min_content, max_content) = intrinsic_table(ctx, b, &table);
    let available = (c.cb_height.unwrap_or(ctx.viewport.height) - e.margin.vertical() - pb_inline).max(0.0);
    let (lo, hi) = min_max(&bs.limits.min_height, &bs.limits.max_height, c.cb_height, pb_inline, bs.limits.box_sizing);
    let inline = c.forced_height.map(|h| (h - pb_inline).max(0.0)).unwrap_or_else(|| {
        let preferred = content_size(&bs.height, c.cb_height, pb_inline, bs.limits.box_sizing)
            .unwrap_or_else(|| max_content.min(available.max(min_content)));
        clamp(preferred, lo, hi)
    }).max(min_content);
    let cb_w = cb_width_definite.then_some(c.cb_width);
    let ratio = bs.limits.aspect_ratio.effective(None);
    let definite_inline = c.forced_height.is_some() || content_size(&bs.height, c.cb_height, pb_inline, bs.limits.box_sizing).is_some();
    let block = match c.width {
        WidthMode::Forced(w) => Some((w - pb_block).max(0.0)),
        _ => content_size(&bs.width, cb_w, pb_block, bs.limits.box_sizing).filter(|_| !intrinsic).or_else(|| {
            let (ratio, _) = ratio.zip(definite_inline.then_some(()))?;
            Some(crate::bfc::ratio_w(inline, ratio, pb_block, pb_inline, crate::bfc::ratio_box(bs)))
        }),
    };
    let (min_block, max_block) = min_max(&bs.limits.min_width, &bs.limits.max_width, cb_w, pb_block, bs.limits.box_sizing);
    let mut leaves: Vec<u32> = table.cells.iter().map(|cell| cell.node.order)
        .chain(caption::captions(b).map(|cap| cap.order))
        .collect();
    leaves.sort_unstable();
    let inner = layout_table(ctx, b, table, inline, inline + pb_inline, block, min_block, max_block, false);
    let captions: f32 = inner.children[..inner.table_caps.0].iter()
        .map(|cap| cap.size.height + cap.margin.vertical()).sum();
    let extent = match block {
        Some(block) => inner.height.max(block + captions),
        None => clamp(inner.height, min_block, max_block),
    };

    // The wrapper in the frame, then turned as a whole.
    let mut f = Frag::new(b);
    f.margin = flow.logical_edges(e.margin);
    f.border = flow.logical_edges(e.border);
    f.padding = flow.logical_edges(e.padding);
    f.size = Size::new(inline + pb_inline, extent + pb_block);
    f.definite_height = true;
    f.mt = Collapse::of(e.margin.top);
    f.mb = Collapse::of(e.margin.bottom);
    let origin = Point::new(f.border.left + f.padding.left, f.border.top + f.padding.top);
    let collapsed = !inner.collapsed_edges.is_empty();
    let captioned = inner.table_caps.0 > 0;
    f.children = inner.children;
    f.abs = inner.abs;
    caption::finalize_table_frag(b, &mut f, inner.table_caps, inner.collapsed_edges, origin, collapsed);
    if !captioned {
        for child in &mut f.children {
            child.pos = Point::new(child.pos.x + origin.x, child.pos.y + origin.y);
        }
    }
    let size = f.size;
    turn(&mut f, flow, size, &leaves);
    f.pos = Point::ZERO;
    f.vertical_baselines = row_baselines(&f, b.style.inherited.writing_mode().is_block_rtl());
    if matches!(c.width, WidthMode::Stretch) {
        let mut placed = e;
        crate::bfc::center_with_auto_margins(&mut placed, c.cb_width, f.size.width);
        f.margin = placed.margin;
    }
    f
}
