#![forbid(unsafe_code)]

//! HTML5 §15.5.4 `<fieldset>` and rendered `<legend>` box construction and layout.
//!
//! A `<fieldset>` establishes an independent formatting context holding at most one
//! rendered `<legend>` (the first in-flow child `<legend>` element whose `display`
//! is neither `none` nor `contents`) plus an anonymous fieldset content box that
//! inherits flex/grid/alignment container properties without inheriting `min-height`.

use crate::bfc::{
    intrinsic_content_widths, layout_box, outer_intrinsic_widths, Constraint, Ctx, Inner, WidthMode,
};
use crate::box_tree::{BoxKind, BoxNode, Built, TreeBuilder};
use crate::sizing::{box_edges, BoxEdges};
use makepad_web_css::{BoxSizing, ComputedStyle, Direction, Display};
use makepad_web_types::Point;
use std::sync::Arc;

/// True when `display` is a table-internal display that HTML5 §15.5.4 / CSS Display 3 §2.8
/// normalizes to `block` on `<fieldset>`.
pub(crate) fn is_fieldset_table_internal(display: Display) -> bool {
    matches!(
        display,
        Display::TableRowGroup
            | Display::TableHeaderGroup
            | Display::TableFooterGroup
            | Display::TableRow
            | Display::TableColumnGroup
            | Display::TableColumn
            | Display::TableCell
            | Display::TableCaption
    )
}

/// Builds the anonymous fieldset content box style from the `<fieldset>`'s style.
/// Visual outer box properties (border, padding, background, overflow, dimensions,
/// `min-height`, `line-clamp`) remain on the `<fieldset>` box; inner container
/// layout properties (flex/grid/alignment/gaps) move onto the anonymous content box.
fn anonymous_content_style(fs: &ComputedStyle, legacy_std_clamp: bool) -> (BoxKind, Arc<ComputedStyle>) {
    let mut style = fs.anonymous_block();
    let src = &fs.box_style;
    let dst = &mut style.box_style;
    let (kind, disp) = match src.display {
        Display::Flex | Display::InlineFlex if !legacy_std_clamp => (BoxKind::Flex, Display::Flex),
        Display::Grid | Display::InlineGrid => (BoxKind::Grid, Display::Grid),
        _ => (BoxKind::Block, Display::Block),
    };
    dst.display = disp;
    dst.flex_direction = src.flex_direction;
    dst.flex_wrap = src.flex_wrap;
    dst.justify_content = src.justify_content;
    dst.align_items = src.align_items;
    dst.align_content = src.align_content;
    dst.grid_mut().justify_items = src.grid.justify_items;
    dst.limits_mut().row_gap = src.limits.row_gap.clone();
    dst.limits_mut().column_gap = src.limits.column_gap.clone();
    dst.limits_mut().column_gap_normal = src.limits.column_gap_normal;
    dst.grid_mut().grid_template_columns = src.grid.grid_template_columns.clone();
    dst.grid_mut().grid_template_rows = src.grid.grid_template_rows.clone();
    dst.grid_mut().grid_auto_columns = src.grid.grid_auto_columns.clone();
    dst.grid_mut().grid_auto_rows = src.grid.grid_auto_rows.clone();
    dst.grid_mut().grid_auto_flow = src.grid.grid_auto_flow;
    dst.grid_mut().grid_template_areas = src.grid.grid_template_areas.clone();
    dst.blockify_children = src.blockify_children;
    dst.ext = src.ext.clone();
    (kind, Arc::new(style))
}

/// Populates a `BoxKind::Fieldset` node with its optional rendered `<legend>` and
/// its anonymous fieldset content box.
pub(crate) fn assemble_fieldset<'a>(
    builder: &mut TreeBuilder,
    fs: &mut BoxNode<'a>,
    kids: Vec<Built<'a>>,
    legacy_std_clamp: bool,
) {
    let mut legend = None;
    let mut content_kids = Vec::with_capacity(kids.len());
    for item in kids {
        match item {
            Built::Box(mut leg) if leg.is_rendered_legend && legend.is_none() => {
                leg.inline_level = false;
                legend = Some(leg);
            }
            other => content_kids.push(other),
        }
    }
    if let Some(leg) = legend {
        fs.children.push(leg);
    }
    let (kind, content_style) = anonymous_content_style(&fs.style, legacy_std_clamp);
    let mut content = BoxNode::new(kind, content_style, None, builder.order(), false);
    builder.finish_children(&mut content, content_kids);
    fs.children.push(content);
}

fn split_fieldset_children<'a>(b: &'a BoxNode<'a>) -> (Option<&'a BoxNode<'a>>, Option<&'a BoxNode<'a>>) {
    let mut legend = None;
    let mut content = None;
    for child in &b.children {
        if child.is_rendered_legend && legend.is_none() {
            legend = Some(child);
        } else if content.is_none() {
            content = Some(child);
        }
    }
    (legend, content)
}

/// Intrinsic min-content and max-content widths of a `<fieldset>`'s content box,
/// optionally forwarding a definite content height `own_h` into the anonymous content box.
pub(crate) fn intrinsic_fieldset_with_height(ctx: &mut Ctx, b: &BoxNode<'_>, own_h: Option<f32>) -> (f32, f32) {
    let (legend, content) = split_fieldset_children(b);
    let (mut lo, mut hi) = content.map_or((0.0, 0.0), |c| match own_h {
        Some(h) => crate::sizing::intrinsic_content_widths_with_own_h(ctx, c, h),
        None => intrinsic_content_widths(ctx, c),
    });
    if let Some(leg) = legend {
        let (ll, lh) = outer_intrinsic_widths(ctx, leg);
        let mode = b.style.inherited.writing_mode();
        if mode.is_vertical() {
            let border = box_edges(&b.style, 0.0).border;
            let start = if mode.is_block_rtl() { border.right } else { border.left };
            let extra = (lh - start).max(0.0);
            return (lo + extra, hi + extra);
        }
        lo = lo.max(ll);
        hi = hi.max(lh);
    }
    (lo, hi)
}

/// Intrinsic min-content and max-content widths of a `<fieldset>`'s content box.
pub(crate) fn intrinsic_fieldset(ctx: &mut Ctx, b: &BoxNode<'_>) -> (f32, f32) {
    intrinsic_fieldset_with_height(ctx, b, None)
}

/// Lays out a `<fieldset>`'s rendered `<legend>` (if any) and anonymous fieldset content box.
///
/// Returned positions are in the `<fieldset>`'s normal content-box coordinate space
/// (relative to `(border.left + padding.left, border.top + padding.top)`), matching
/// the convention expected by `bfc::layout_box_in_bfc`.
pub(crate) fn layout_fieldset<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    content_w: f32,
    layout_h: Option<f32>,
    edges: &BoxEdges,
) -> Inner<'a> {
    if b.style.inherited.writing_mode().is_vertical() {
        return layout_fieldset_vertical(ctx, b, content_w, layout_h, edges);
    }
    let (border_top, padding_top) = (edges.border.top, edges.padding.top);
    let (legend, content) = split_fieldset_children(b);
    let mut inner = Inner::empty();
    let mut extra_top = 0.0f32;

    if let Some(leg) = legend {
        let lc = Constraint {
            cb_width: content_w,
            cb_height: None,
            width: WidthMode::FitContent,
            forced_height: None,
            independent: true,
        };
        let mut lf = layout_box(ctx, leg, &lc);
        let leg_outer_h = lf.size.height + lf.margin.vertical();
        extra_top = (leg_outer_h - border_top).max(0.0);

        let lbs = &leg.style.box_style;
        let auto_l = lbs.margin.left.is_auto();
        let auto_r = lbs.margin.right.is_auto();
        let rem_x = (content_w - lf.size.width - lf.margin.horizontal()).max(0.0);
        let leg_x = match (auto_l, auto_r) {
            (true, true) => lf.margin.left + rem_x * 0.5,
            (true, false) => lf.margin.left + rem_x,
            (false, true) => lf.margin.left,
            (false, false) => {
                if b.style.inherited.direction == Direction::Rtl {
                    content_w - lf.size.width - lf.margin.right
                } else {
                    lf.margin.left
                }
            }
        };
        let final_leg_y = if leg_outer_h >= border_top {
            lf.margin.top
        } else {
            (border_top - leg_outer_h) * 0.5 + lf.margin.top
        };
        lf.pos = Point::new(leg_x, final_leg_y - (border_top + padding_top));
        lf.is_legend = leg_outer_h <= border_top || (lf.lines.is_empty() && lf.children.is_empty());
        inner.children.push(lf);
    }

    if let Some(cbox) = content {
        let content_h_avail = layout_h.map(|h| {
            if b.style.box_style.limits.box_sizing == BoxSizing::BorderBox {
                (h - extra_top).max(0.0)
            } else {
                h
            }
        });
        let force_cbox_h = (matches!(cbox.kind, BoxKind::Flex | BoxKind::Grid)
            || cbox.style.inherited.writing_mode().is_vertical() || crate::multicol::is_multicol(cbox))
            .then_some(content_h_avail)
            .flatten();
        let cc = Constraint {
            cb_width: content_w,
            cb_height: content_h_avail,
            width: WidthMode::Forced(content_w),
            forced_height: force_cbox_h,
            independent: true,
        };
        let mut cf = layout_box(ctx, cbox, &cc);
        cf.pos = Point::new(0.0, extra_top);
        // CSS Align 3 / HTML5 §15.5.4: `<fieldset>` baselines come from its anonymous
        // fieldset content box, ignoring the rendered `<legend>`.
        inner.first_baseline = cf.first_baseline.map(|v| v + extra_top);
        inner.last_baseline = cf.last_baseline.map(|v| v + extra_top);
        inner.height = extra_top + cf.size.height;
        inner.content_min_height = extra_top + cf.size.height;
        inner.grid_tracks = cf.grid_tracks.take();
        inner.grid_abspos = cf.grid_abspos.take();
        inner.collapse_through = false;
        inner.children.push(cf);
    } else {
        inner.height = extra_top;
        inner.collapse_through = false;
    }

    inner
}

/// In vertical writing the legend occupies the left or right border. Any excess
/// width displaces the content box along the block axis, including its baselines.
fn layout_fieldset_vertical<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, content_w: f32,
    layout_h: Option<f32>, edges: &BoxEdges) -> Inner<'a> {
    let (legend, content) = split_fieldset_children(b);
    let mode = b.style.inherited.writing_mode();
    let rl = mode.is_block_rtl();
    let (border, padding) = if rl { (edges.border.right, edges.padding.right) }
        else { (edges.border.left, edges.padding.left) };
    let constraint = Constraint { cb_width: content_w, cb_height: layout_h,
        width: WidthMode::FitContent, forced_height: None, independent: true };
    let legend = legend.map(|leg| layout_box(ctx, leg, &constraint));
    let outer = legend.as_ref().map_or(0.0, |lf| lf.size.width + lf.margin.horizontal());
    let extra = (outer - border).max(0.0);
    let inner_w = (content_w - extra).max(0.0);
    let mut inner = Inner::empty();
    let content = content.map(|cbox| {
        let cc = Constraint { cb_width: inner_w, width: WidthMode::Forced(inner_w),
            forced_height: layout_h, ..constraint };
        let mut cf = layout_box(ctx, cbox, &cc);
        cf.pos = Point::new(if rl { 0.0 } else { extra }, 0.0);
        inner.height = cf.size.height;
        inner.content_min_height = cf.size.height;
        inner.first_baseline = cf.first_baseline;
        inner.last_baseline = cf.last_baseline;
        inner.grid_tracks = cf.grid_tracks.take();
        inner.grid_abspos = cf.grid_abspos.take();
        cf
    });
    if let Some(mut lf) = legend {
        let center = (border - outer).max(0.0) * 0.5;
        let x = if rl { content_w + padding + border - center - lf.margin.right - lf.size.width }
            else { -border - padding + center + lf.margin.left };
        let legend_height = lf.size.height + lf.margin.vertical();
        if layout_h.is_none() {
            inner.height = inner.height.max(legend_height);
            inner.content_min_height = inner.height;
        }
        let free = (layout_h.unwrap_or(inner.height) - legend_height).max(0.0);
        let margin = &lf.style.box_style.margin;
        let offset = match (margin.top.is_auto(), margin.bottom.is_auto()) {
            (true, true) => free * 0.5,
            (true, false) => free,
            (false, false) if mode.is_inline_reversed(b.style.inherited.direction) => free,
            _ => 0.0,
        };
        lf.pos = Point::new(x, lf.margin.top + offset);
        inner.children.push(lf);
    }
    inner.children.extend(content);
    inner.collapse_through = false;
    inner
}
