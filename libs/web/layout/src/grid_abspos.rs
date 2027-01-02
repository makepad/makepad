#![forbid(unsafe_code)]
//! Static positions and containing blocks for out-of-flow grid children.

use makepad_compact_str::CompactStr;
use crate::bfc::Inner;
use crate::box_tree::BoxNode;
use crate::grid_place::GridAbsInfo;
use crate::grid_size::Positions;
use crate::grid_subgrid as subgrid;
use crate::paintable::{AbsPending, StaticAlign};
use makepad_web_css::Direction;
use makepad_web_types::{EdgeSizes, Point, Rect};
use std::ops::Range;

pub(crate) fn grid_abspos<'a>(
    inner: &mut Inner<'a>, b: &'a BoxNode<'a>, x: &Positions, y: &Positions,
    used: crate::grid::UsedGridTracks, explicit: [Range<usize>; 2], names: [Vec<(CompactStr, usize)>; 2], padding: EdgeSizes,
    inline: subgrid::InlineGroups,
) {
    let bs = &b.style.box_style;
    let rtl = b.style.inherited.direction == Direction::Rtl;
    let width = x.extent;
    let content_rect = Rect::new(0.0, 0.0, width, y.extent);
    let grid_is_cb = bs.positioned_containing_block() || bs.establishes_abs_cb();
    for child in b.children.iter().filter(|c| c.is_out_of_flow()) {
        let item_ws = child.style.inherited.writing_space();
        let cb_ws = b.style.inherited.writing_space();
        let factor = |vertical| {
            crate::align_util::abspos_self_in_cb(&child.style.box_style, item_ws, cb_ws, vertical)
                .unwrap_or_else(|| crate::align_util::grid_abspos_factor(&child.style, &b.style, rtl, !vertical, true))
        };
        let (ax, safe_x) = factor(false);
        let (ay, safe_y) = factor(true);
        inner.abs.push(AbsPending {
            b: child,
            stacking_parent_order: None,
            static_pos: Point::ZERO,
            static_align: Some(StaticAlign {
                rect: content_rect,
                x: ax,
                y: ay,
                align_in_cb: grid_is_cb,
                safe_x,
                safe_y,
            }),
            rtl_static: rtl,
            flex_order: 0,
            inline_owner: None,
            inherited_opacity: 1.0,
        });
    }
    inner.grid_abspos = Some(Box::new(GridAbsInfo {
        block_baselines: [None; 2],
        used_all_tracks: used.0,
        used_explicit_range: used.1,
        inline,
        x_start: x.start.clone(),
        x_end: x.end.clone(),
        y_start: y.start.clone(),
        y_end: y.end.clone(),
        explicit,
        names,
        padding,
        width,
        height: y.extent,
        rtl,
        vertical: None,
    }));
}
