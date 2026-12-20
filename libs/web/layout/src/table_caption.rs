#![forbid(unsafe_code)]

//! CSS 2.1 §17.4 table wrapper geometry. Captions share the wrapper's width
//! and are stacked in source order on each side of the grid.

use crate::bfc::{layout_box, Constraint, Ctx, Inner, WidthMode};
use crate::box_tree::{BoxKind, BoxNode};
use crate::paintable::{CollapsedSeg, Frag};
use makepad_web_types::{BorderStyle, Color, EdgeSizes};

pub(super) fn captions<'a>(b: &'a BoxNode<'a>) -> impl Iterator<Item = &'a BoxNode<'a>> {
    b.children.iter().filter(|c| matches!(c.kind, BoxKind::TableCaption) && !c.is_out_of_flow())
}

/// A caption's percentage height behaves as `auto`, whatever the table's height.
pub(super) fn layout_caption<'a>(ctx: &mut Ctx, cap: &'a BoxNode<'a>, width: f32) -> Frag<'a> {
    // A vertical caption is an orthogonal flow: its width is its block size.
    if cap.style.inherited.writing_mode().is_vertical() {
        let e = crate::bfc::box_edges(&cap.style, width);
        if let Some(f) = crate::bfc_wm::layout_cell(ctx, cap, None, None, e) { return f }
    }
    layout_box(ctx, cap, &Constraint { cb_width: width, cb_height: None, width: WidthMode::Stretch,
        forced_height: None, independent: true })
}

pub(crate) fn captions_height(ctx: &mut Ctx, b: &BoxNode<'_>, width: f32) -> f32 {
    captions(b).map(|cap| {
        let c = layout_caption(ctx, cap, width);
        c.size.height + c.margin.vertical()
    }).sum()
}

pub(super) fn layout_captions<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, inner: &mut Inner<'a>,
    flow: super::vertical::Flow, width: f32) -> f32 {
    let (mut top, mut bottom) = (0.0, 0.0);
    for cap in captions(b) {
        let mut c = if flow.vertical() {
            super::vertical::layout_caption(ctx, cap, flow, width)
        } else {
            layout_caption(ctx, cap, width)
        };
        let offset = if c.style.inherited.caption_side_bottom() { &mut bottom } else { &mut top };
        c.pos = makepad_web_types::Point::new(c.margin.left, *offset + c.margin.top);
        *offset += c.size.height + c.margin.vertical();
        inner.children.push(c);
    }
    inner.table_caps = (inner.children.len(), top);
    inner.height = top + bottom;
    inner.height
}

/// CSS 2.1 §17.4 & Errata s.11.1.1b: `overflow: scroll/auto` on a table acts as `visible`;
/// when captions are present, background/border/padding/overflow apply to the inner table
/// grid box rather than the table wrapper box.
pub(crate) fn finalize_table_frag<'a>(
    b: &'a BoxNode<'a>,
    frag: &mut crate::paintable::Frag<'a>,
    table_caps: (usize, f32),
    collapsed_edges: Vec<CollapsedSeg>,
    origin: makepad_web_types::Point,
    collapsed: bool,
) {
    use makepad_web_css::Overflow;
    use makepad_web_types::{Point, Size};
    use std::sync::Arc;
    let norm_ov = |o: Overflow| if matches!(o, Overflow::Scroll | Overflow::Auto) { Overflow::Visible } else { o };
    let (cap_count, top_h) = table_caps;
    if cap_count == 0 {
        let bs = &mut Arc::make_mut(&mut frag.style).box_style;
        bs.overflow_x = norm_ov(bs.overflow_x);
        bs.overflow_y = norm_ov(bs.overflow_y);
        if collapsed {
            bs.paint_mut().border_style = [BorderStyle::None; 4];
            bs.border_width = frag.border;
            frag.collapsed_edges = collapsed_edges;
        }
        return;
    }
    let mut grid = crate::paintable::Frag::bare(None, b.order, frag.style.clone());
    let captions = &frag.children[..cap_count];
    let cap_h: f32 = captions.iter().map(|c| c.size.height + c.margin.vertical()).sum();
    grid.pos = Point::new(0.0, top_h);
    grid.size = Size::new(frag.size.width, (frag.size.height - cap_h).max(0.0));
    grid.border = frag.border;
    grid.padding = frag.padding;
    {
        let gbs = &mut Arc::make_mut(&mut grid.style).box_style;
        gbs.margin = Default::default();
        gbs.position = makepad_web_css::Position::Static;
        gbs.pos_mut().z_index = None;
        gbs.fx_mut().opacity = 1.0;
        gbs.fx_mut().transform.clear();
        gbs.overflow_x = norm_ov(gbs.overflow_x);
        gbs.overflow_y = norm_ov(gbs.overflow_y);
        if collapsed {
            gbs.paint_mut().border_style = [BorderStyle::None; 4];
            gbs.border_width = grid.border;
            grid.collapsed_edges = collapsed_edges;
        }
    }
    let mut caps = std::mem::take(&mut frag.children);
    let mut grid_kids = caps.split_off(cap_count);
    for c in &mut grid_kids {
        c.pos = Point::new(c.pos.x + origin.x, c.pos.y + origin.y);
    }
    grid.children = grid_kids;
    let grid_bottom = grid.pos.y + grid.size.height;
    let (caps, mut bottom): (Vec<_>, Vec<_>) =
        caps.into_iter().partition(|c| !c.style.inherited.caption_side_bottom());
    for c in &mut bottom {
        c.pos.y += grid_bottom;
    }
    frag.children.reserve(caps.len() + bottom.len() + 1);
    frag.children.push(grid);
    frag.children.extend(caps);
    frag.children.extend(bottom);
    frag.border = EdgeSizes::ZERO;
    frag.padding = EdgeSizes::ZERO;
    let wbs = &mut Arc::make_mut(&mut frag.style).box_style;
    wbs.paint_mut().background_color = Color::TRANSPARENT;
    wbs.paint_mut().background_images.clear();
    wbs.paint_mut().border_style = [BorderStyle::None; 4];
    wbs.border_width = EdgeSizes::ZERO;
    wbs.paint_mut().box_shadow.clear();
    wbs.overflow_x = Overflow::Visible;
    wbs.overflow_y = Overflow::Visible;
}
