#![forbid(unsafe_code)]

//! Resolve containing blocks inside an unfragmented column row. Entries whose
//! containing block is outside the row retain their static anchors for the document pass.
use crate::bfc::{Ctx, content_size};
use crate::box_tree::BoxNode;
use crate::input::LayoutNodeId;
use crate::paintable::{AbsPending, Frag, FragItem, PaintContent, StaticAlign};
use crate::writing_flex_pos::{block_static_positions, start_at_max};
use crate::anchor_pos::Scope;
use crate::positioned::{anchored_last, anchors_apply, hide, note_pending, place_in, queue_positioned, PositioningContext};
use makepad_web_css::{forms_stacking_context, Display, Position, WritingSpace};
use makepad_web_types::{EdgeSizes, Point, Rect, Size};
use std::sync::Arc;

#[path = "multicol_abspos_place.rs"]
mod place;
use place::layout_abspos_with_cb;

#[derive(Default)]
pub(crate) struct InnerAbsResult<'a> {
    pub escaping: Vec<AbsPending<'a>>,
    pub inline_cb_rel_offsets: Vec<(LayoutNodeId, Point)>,
}

fn own_rel_cb(f: &Frag<'_>, root: bool, cb: (f32, Option<f32>)) -> (f32, Option<f32>) {
    if root || (f.id.is_none() && f.style.box_style.height.is_auto() && !f.definite_height && f.content == PaintContent::Box) {
        return cb;
    }
    ((f.size.width - f.border.horizontal() - f.padding.horizontal()).max(0.0), rel_cb_height(f, cb.1))
}

fn compute_rel_offsets(f: &Frag<'_>, cb: (f32, Option<f32>)) -> Vec<Point> {
    if !f.children.iter().any(|c| c.style.box_style.position == Position::Relative) { return Vec::new() }
    let ws = f.style.inherited.writing_space();
    let mut offsets = Vec::with_capacity(f.children.len());
    for c in &f.children {
        let (w,h) = c.grid_area_size.map_or(cb, |r| (r.width, Some(r.height)));
        let p = rel_offset(&c.style, w, h, ws);
        let parent: Point = c.inline_parent.and_then(|i| offsets.get(i)).copied().unwrap_or(Point::ZERO);
        offsets.push(Point::new(parent.x + p.x, parent.y + p.y));
    }
    offsets
}

fn rel_offset(style: &makepad_web_css::ComputedStyle, cb_w: f32, cb_h: Option<f32>, ws: WritingSpace) -> Point {
    let bs = &style.box_style;
    if bs.position != Position::Relative {
        return Point::ZERO;
    }
    let dx = match (bs.pos.inset.left.resolve(cb_w), bs.pos.inset.right.resolve(cb_w)) {
        (Some(l), Some(r)) => if start_at_max(ws, true) { -r } else { l },
        (Some(l), None) => l,
        (None, Some(r)) => -r,
        (None, None) => 0.0,
    };
    let dy = match (bs.pos.inset.top.resolve_opt(cb_h), bs.pos.inset.bottom.resolve_opt(cb_h)) {
        (Some(_), Some(b)) if start_at_max(ws, false) => -b,
        (Some(t), _) => t,
        (None, Some(b)) => -b,
        (None, None) => 0.0,
    };
    Point::new(dx, dy)
}

fn rel_cb_height(frag: &Frag<'_>, inherited_cb_h: Option<f32>) -> Option<f32> {
    let bs = &frag.style.box_style;
    let is_anon_block = frag.id.is_none()
        && bs.height.is_auto()
        && !frag.definite_height
        && frag.content == PaintContent::Box;
    if is_anon_block {
        return inherited_cb_h;
    }
    // CSS Position 3 §3.2 / Tables: relative `top`/`bottom` percentages inside a table,
    // row-group or row resolve against the container's specified height, not its expanded used height.
    if matches!(
        bs.display,
        Display::Table
            | Display::InlineTable
            | Display::TableRowGroup
            | Display::TableHeaderGroup
            | Display::TableFooterGroup
            | Display::TableRow
    ) {
        return content_size(
            &bs.height,
            inherited_cb_h,
            frag.border.vertical() + frag.padding.vertical(),
            bs.limits.box_sizing,
        );
    }
    frag.definite_height
        .then(|| (frag.size.height - frag.border.vertical() - frag.padding.vertical()).max(0.0))
}

fn captures_fixed(f: &Frag<'_>) -> bool {
    let bs = &f.style.box_style;
    if f.content == PaintContent::Inline { return false; }
    if bs.establishes_abs_cb() { return true; }
    let Some(ext) = bs.ext.as_deref() else { return false; };
    if f.id.is_none() || matches!(bs.display, Display::TableColumn | Display::TableColumnGroup
        | Display::TableRow | Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup)
        || ext.display_css.is_some_and(|s| s.starts_with("ruby-")) { return false; }
    bs.has_paint_containment() || ext.extra(makepad_web_css::PropId::Contain)
        .is_some_and(|value| value.split_ascii_whitespace().any(|token| matches!(token, "layout" | "content" | "strict")))
}

fn in_top_layer(b: &BoxNode<'_>) -> bool {
    b.style.box_style.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::Overlay)) == Some("auto")
}

fn collect_inline_cb<'f>(
    frag: &'f Frag<'_>,
    target: LayoutNodeId,
    at: Point, rel: Point, cb: (f32, Option<f32>), target_rel: &mut Option<Point>,
    rects: &mut Vec<(Rect, EdgeSizes, &'f makepad_web_css::InheritedStyle)>,
    fallback: &mut Vec<(Rect, EdgeSizes, &'f makepad_web_css::InheritedStyle)>,
) {
    let offsets = compute_rel_offsets(frag, cb);
    let relative = |index| { let p = offsets.get(index).copied().unwrap_or(Point::ZERO); Point::new(rel.x+p.x, rel.y+p.y) };
    for line in &frag.lines {
        let mut line_box: Option<Rect> = None;
        let mut source = None;
        for item in &line.items {
            if let FragItem::InlineBox { child, rect } = item {
                let c = &frag.children[*child];
                if c.id == Some(target) {
                    target_rel.get_or_insert(relative(*child));
                    let r = Rect::new(at.x + rect.x, at.y + rect.y, rect.width, rect.height);
                    line_box = Some(line_box.map_or(r, |old| {
                        let x = old.x.min(r.x);
                        let y = old.y.min(r.y);
                        Rect::new(x, y, old.right().max(r.right()) - x, old.bottom().max(r.bottom()) - y)
                    }));
                    source = Some((c.border, frag.style.inherited.as_ref()));
                }
            }
        }
        if let (Some(rect), Some((border, style))) = (line_box, source) {
            rects.push((rect, border, style));
        }
    }
    for (i, c) in frag.children.iter().enumerate() {
        if c.content == PaintContent::Inline {
            if c.id == Some(target) {
                target_rel.get_or_insert(relative(i));
                fallback.push((
                    Rect::new(at.x + c.pos.x, at.y + c.pos.y, c.size.width, c.size.height),
                    c.border,
                    &frag.style.inherited,
                ));
            }
            continue;
        }
        if c.style.is_out_of_flow() {
            continue;
        }
        let stops_cb = (c.style.box_style.positioned_containing_block() && !c.is_ib_rel_wrapper)
            || captures_fixed(c);
        if !stops_cb {
            collect_inline_cb(c, target, Point::new(at.x + c.pos.x, at.y + c.pos.y), relative(i), own_rel_cb(c, false, cb), target_rel, rects, fallback);
        }
    }
}

fn find_inline_cb_unshifted(frag: &Frag<'_>, target: LayoutNodeId, cb: (f32, Option<f32>)) -> Option<(Rect, WritingSpace, Point)> {
    let mut rects = Vec::new();
    let mut fallback = Vec::new();
    let mut target_rel = None;
    collect_inline_cb(frag, target, Point::ZERO, Point::ZERO, cb, &mut target_rel, &mut rects, &mut fallback);
    // Empty break continuations supply edges only when the inline is entirely empty.
    let has_extent = |(r, _, style): &(Rect, EdgeSizes, &makepad_web_css::InheritedStyle)| {
        if style.writing_space().inline_is_y() { r.height > 0.0 } else { r.width > 0.0 }
    };
    if rects.iter().any(has_extent) { rects.retain(has_extent); }
    let list = if !rects.is_empty() { &rects } else { &fallback };
    if list.is_empty() {
        return None;
    }
    let (first, _, style) = list[0];
    let (last, _, _) = *list.last()?;
    // Line items may point to paint fragments with their continuation borders
    // sliced off. The originating inline still has its computed physical borders.
    let border = fallback.first().map_or(list[0].1, |entry| entry.1);
    // Horizontal fragment edges follow the containing block's writing space.
    // The IFC emits successive lines at increasing physical y.
    let ws = style.writing_space();
    let span = |first_low: f32, first_high: f32, last_low: f32, last_high: f32, x| {
        if start_at_max(ws, x) {
            (last_low.min(first_high), (first_high - last_low).max(0.0))
        } else {
            (first_low, (last_high - first_low).max(0.0))
        }
    };
    let (x, w) = span(first.x + border.left, first.right() - border.right, last.x + border.left, last.right() - border.right, true);
    let (y, h) = span(first.y + border.top, first.bottom() - border.bottom, last.y + border.top, last.bottom() - border.bottom, false);
    Some((Rect::new(x, y, w, h), style.writing_space(), target_rel.unwrap_or(Point::ZERO)))
}

fn has_any_abs(frag: &Frag<'_>) -> bool {
    !frag.abs.is_empty() || frag.children.iter().any(has_any_abs)
}

pub(crate) fn resolve_inner_positioned<'a>(
    ctx: &mut Ctx,
    flow_frag: &mut Frag<'a>,
    row_cb: (f32, Option<f32>),
) -> InnerAbsResult<'a> {
    if !has_any_abs(flow_frag) {
        return InnerAbsResult::default();
    }
    let mut inline_cb_rel_offsets = Vec::new();
    let escaping = resolve_node(ctx, flow_frag, true, false, row_cb, &mut inline_cb_rel_offsets, &mut Vec::new());
    InnerAbsResult { escaping, inline_cb_rel_offsets }
}

fn resolve_node<'a>(
    ctx: &mut Ctx,
    frag: &mut Frag<'a>,
    is_flow_root: bool,
    in_flex_or_grid: bool,
    inherited_cb: (f32, Option<f32>),
    inline_cb_rel_offsets: &mut Vec<(LayoutNodeId, Point)>,
    scopes: &mut Vec<Scope>,
) -> Vec<AbsPending<'a>> {
    let own_cb = own_rel_cb(frag, is_flow_root, inherited_cb);
    let cum = compute_rel_offsets(frag, own_cb);
    let rel_of = |i: usize| cum.get(i).copied().unwrap_or(Point::ZERO);

    let mut pending: Vec<AbsPending<'a>> = std::mem::take(&mut frag.abs);
    if !cum.is_empty() {
        for p in &mut pending {
            if let Some(off) = p.inline_owner.and_then(|o| cum.get(o)) {
                p.static_pos.x += off.x;
                p.static_pos.y += off.y;
                if let Some(sa) = &mut p.static_align {
                    sa.rect.x += off.x;
                    sa.rect.y += off.y;
                }
            }
        }
    }
    block_static_positions(frag, &mut pending);
    note_pending(scopes, frag, &pending);
    for p in &mut pending {
        p.inline_owner = None;
    }

    let child_in_fg = matches!(
        frag.style.box_style.display,
        Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
    );
    let frag_ws = frag.style.inherited.writing_space();
    for (i, child) in frag.children.iter_mut().enumerate() {
        let rel = rel_of(i);
        let at = Point::new(child.pos.x + rel.x, child.pos.y + rel.y);
        let item_order = if child_in_fg && !child.style.is_out_of_flow() {
            Some(child.style.box_style.pos.order)
        } else {
            None
        };
        let child_ws = child.style.inherited.writing_space();
        for mut p in resolve_node(ctx, child, false, child_in_fg, own_cb, inline_cb_rel_offsets, scopes) {
            p.static_pos = Point::new(p.static_pos.x + at.x, p.static_pos.y + at.y);
            if let Some(sa) = &mut p.static_align {
                sa.rect.x += at.x;
                sa.rect.y += at.y;
                if child_ws != frag_ws {
                    if child_ws.inline_is_y() != frag_ws.inline_is_y() {
                        std::mem::swap(&mut sa.safe_x, &mut sa.safe_y);
                    }
                    sa.safe_x = sa.safe_x.map(|_| u8::from(start_at_max(frag_ws, true)) as f32);
                    sa.safe_y = sa.safe_y.map(|_| u8::from(start_at_max(frag_ws, false)) as f32);
                }
                sa.align_in_cb = false;
            }
            if let Some(o) = item_order {
                p.flex_order = o;
            }
            p.inline_owner = None;
            pending.push(p);
        }
    }
    note_pending(scopes, frag, &pending);
    if pending.is_empty() {
        return pending;
    }

    let mut added_abs = false;
    let can_resolve_inline_cb = frag.id.is_some()
        || is_flow_root
        || matches!(frag.style.box_style.display, Display::TableCell);
    if can_resolve_inline_cb && pending.iter().any(|p| p.b.inline_cb.is_some()) {
        let mut work = std::collections::VecDeque::from(pending);
        let mut rest = Vec::with_capacity(work.len());
        while let Some(p) = work.pop_front() {
            if let Some(cb_id) = p.b.inline_cb.filter(|_| !in_top_layer(p.b)) {
                if let Some((cb_rect, inline_ws, cb_rel)) = find_inline_cb_unshifted(frag, cb_id, own_cb) {
                    let origin = Point::new(cb_rect.x, cb_rect.y);
                    let shifted_origin = Point::new(origin.x + cb_rel.x, origin.y + cb_rel.y);
                    let size = Size::new(cb_rect.width, cb_rect.height);
                    let sa = p.static_align.map(|mut sa| {
                        sa.rect.x -= shifted_origin.x;
                        sa.rect.y -= shifted_origin.y;
                        sa
                    });
                    let static_pos = Point::new(p.static_pos.x - shifted_origin.x, p.static_pos.y - shifted_origin.y);
                    let (mut f, origin, hidden) = if anchors_apply(p.b, scopes) {
                        let Some((f, origin, _, hidden)) =
                            place_in(ctx, frag, scopes, &p, inline_ws, origin, size, sa, PositioningContext::Inline(cb_id)) else { continue };
                        (f, origin, hidden)
                    } else {
                        (layout_abspos_with_cb(ctx, p.b, size, inline_ws, static_pos, sa, p.rtl_static, None), origin, false)
                    };
                    if p.b.inline_content && p.b.style.inherited.writing_mode().is_vertical() && !crate::multicol::is_multicol(p.b) {
                        crate::multicol_frag::vertical_inline(ctx,p.b,&mut f,false);
                    }
                    if p.b.style.box_style.position == Position::Fixed {
                        f.non_viewport_fixed = true;
                    }
                    if p.inherited_opacity < 1.0 {
                        Arc::make_mut(&mut f.style).box_style.fx_mut().opacity *= p.inherited_opacity;
                    }
                    f.stacking_parent_order = p.stacking_parent_order;
                    f.flex_order = p.flex_order;
                    f.pos = Point::new(f.pos.x + origin.x, f.pos.y + origin.y);
                    if cb_rel.x != 0.0 || cb_rel.y != 0.0 {
                        debug_assert!(f.id.is_some());
                        if let Some(id) = f.id { inline_cb_rel_offsets.push((id, cb_rel)); }
                    }
                    let at = Point::new(f.pos.x + cb_rel.x, f.pos.y + cb_rel.y);
                    for mut q in resolve_node(ctx, &mut f, false, child_in_fg, own_cb, inline_cb_rel_offsets, scopes) {
                        q.stacking_parent_order = q.stacking_parent_order.or(p.stacking_parent_order);
                        q.static_pos = Point::new(q.static_pos.x + at.x, q.static_pos.y + at.y);
                        if let Some(sa) = &mut q.static_align {
                            sa.rect.x += at.x;
                            sa.rect.y += at.y;
                            sa.align_in_cb = false;
                        }
                        q.inline_owner = None;
                        work.push_back(q);
                    }
                    if hidden {
                        hide(&mut f);
                    }
                    frag.children.push(f);
                    added_abs = true;
                    continue;
                }
            }
            rest.push(p);
        }
        pending = rest;
    }

    if is_flow_root {
        if added_abs {
            sort_out_of_flow_children(&mut frag.children);
        }
        return pending;
    }

    let is_sc = forms_stacking_context(&frag.style, frag.content == PaintContent::Inline, in_flex_or_grid);
    let positioned = frag.style.box_style.positioned_containing_block()
        && frag.content != PaintContent::Inline
        && !frag.is_ib_rel_wrapper;
    let captures_fixed = captures_fixed(frag);
    if !positioned && !captures_fixed {
        if added_abs {
            sort_out_of_flow_children(&mut frag.children);
        }
        for p in &mut pending {
            if let Some(sa) = &mut p.static_align {
                sa.align_in_cb = false;
            }
            if is_sc {
                p.stacking_parent_order.get_or_insert(frag.order);
            }
        }
        return pending;
    }

    let padding_origin = Point::new(frag.border.left, frag.border.top);
    let padding_size = Size::new(
        (frag.size.width - frag.border.horizontal()).max(0.0),
        (frag.size.height - frag.border.vertical()).max(0.0),
    );
    let cb_ws = frag.style.inherited.writing_space();
    anchored_last(&mut pending, scopes);
    let mut out = Vec::new();
    while let Some(mut p) = pending.pop() {
        let fixed = p.b.style.box_style.position == Position::Fixed;
        let top_layer = in_top_layer(p.b);
        if top_layer {
            out.push(p);
            continue;
        }
        if fixed && !captures_fixed {
            if let Some(sa) = &mut p.static_align {
                sa.align_in_cb = false;
            }
            if is_sc {
                p.stacking_parent_order.get_or_insert(frag.order);
            }
            out.push(p);
            continue;
        }
        let (origin, size, sa) = if let Some(grid_info) = &frag.grid_abspos {
            let area = grid_info.area_for(p.b);
            let origin = Point::new(padding_origin.x + area.x, padding_origin.y + area.y);
            let size = Size::new(area.width, area.height);
            let sa = p.static_align.map(|mut sa| {
                if sa.align_in_cb {
                    sa.rect = Rect::new(0.0, 0.0, size.width, size.height);
                } else {
                    sa.rect.x -= origin.x;
                    sa.rect.y -= origin.y;
                }
                sa
            });
            (origin, size, sa)
        } else {
            let sa = p.static_align.map(|mut sa| {
                sa.rect.x -= padding_origin.x;
                sa.rect.y -= padding_origin.y;
                sa
            });
            (padding_origin, padding_size, sa)
        };
        // Positions resolve in the unfragmented flow, so anchors are where it puts them.
        let (mut f, origin, scrolls, hidden) = if anchors_apply(p.b, scopes) {
            let Some(placed) = place_in(ctx, frag, scopes, &p, cb_ws, origin, size, sa, PositioningContext::Box) else { continue };
            placed
        } else {
            let static_pos = Point::new(p.static_pos.x - origin.x, p.static_pos.y - origin.y);
            let static_bounds = frag.grid_abspos.as_ref().and(sa)
                .filter(|s| s.align_in_cb && (s.safe_x.is_some() || s.safe_y.is_some()))
                .map(|_| Rect::new(
                    padding_origin.x - origin.x,
                    padding_origin.y - origin.y,
                    padding_size.width,
                    padding_size.height,
                ));
            let f = layout_abspos_with_cb(ctx, p.b, size, cb_ws, static_pos, sa, p.rtl_static, static_bounds);
            (f, origin, false, false)
        };
        if p.b.inline_content && p.b.style.inherited.writing_mode().is_vertical() && !crate::multicol::is_multicol(p.b) {
            crate::multicol_frag::vertical_inline(ctx,p.b,&mut f,false);
        }
        f.non_viewport_fixed = fixed && (captures_fixed || scrolls);
        if p.inherited_opacity < 1.0 {
            Arc::make_mut(&mut f.style).box_style.fx_mut().opacity *= p.inherited_opacity;
        }
        f.stacking_parent_order = p.stacking_parent_order;
        f.flex_order = p.flex_order;
        f.pos = Point::new(f.pos.x + origin.x, f.pos.y + origin.y);
        let at = f.pos;
        for mut q in resolve_node(ctx, &mut f, false, child_in_fg, own_cb, inline_cb_rel_offsets, scopes) {
            q.stacking_parent_order = q.stacking_parent_order.or(p.stacking_parent_order);
            q.static_pos = Point::new(q.static_pos.x + at.x, q.static_pos.y + at.y);
            if let Some(sa) = &mut q.static_align {
                sa.rect.x += at.x;
                sa.rect.y += at.y;
                sa.align_in_cb = false;
            }
            q.inline_owner = None;
            queue_positioned(&mut pending, q, scopes);
        }
        if hidden {
            hide(&mut f);
        }
        frag.children.push(f);
        added_abs = true;
    }
    if added_abs {
        sort_out_of_flow_children(&mut frag.children);
    }
    out
}

fn sort_out_of_flow_children(children: &mut [Frag<'_>]) {
    children.sort_by_key(|c| if c.style.is_out_of_flow() { (1u8, c.flex_order, c.order) } else { (0u8, 0, 0) });
    if children.iter().any(|c| c.style.is_out_of_flow() && c.flex_order != 0) {
        let mut orders: Vec<u32> = children.iter().filter(|c| c.style.is_out_of_flow()).map(|c| c.order).collect();
        orders.sort_unstable();
        for (c, o) in children.iter_mut().filter(|c| c.style.is_out_of_flow()).zip(orders) {
            c.order = o;
        }
    }
}

pub(crate) fn finalize_escaping_for_multicol<'a>(p: &mut AbsPending<'a>) {
    p.inline_owner = None;
    if p.static_align.is_none() && !in_top_layer(p.b) {
        p.static_align = Some(StaticAlign {
            rect: Rect::new(p.static_pos.x, p.static_pos.y, 0.0, 0.0),
            x: u8::from(p.rtl_static) as f32,
            y: 0.0,
            safe_x: None,
            safe_y: None,
            align_in_cb: false,
        });
    }
}

pub(crate) fn apply_inline_cb_rel_offsets(frags: &mut [Frag<'_>], offsets: &[(LayoutNodeId, Point)]) {
    if offsets.is_empty() {
        return;
    }
    for f in frags {
        if f.style.is_out_of_flow() {
            if let Some(&(_, off)) = offsets.iter().find(|&&(ord, _)| Some(ord) == f.id) {
                f.pos.x += off.x;
                f.pos.y += off.y;
            }
        }
        apply_inline_cb_rel_offsets(&mut f.children, offsets);
    }
}
