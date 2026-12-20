#![forbid(unsafe_code)]

//! Size the columns of each row, lay its flow thread out once, and place the
//! resulting fragments and spanners in the container's physical content box.
use crate::bfc::{clamp, layout_box, BoxEdges, Constraint, Ctx, Inner, WidthMode};
use crate::box_tree::{BoxKind, BoxNode};
use crate::margin_trim::BlockTrim;
use crate::multicol_abspos as positioned;
use crate::multicol_balance::Breaks;
use crate::multicol_frag::{self as fragmentation, shift, shift_rect, Axis, Frame};
use crate::paintable::{AbsPending, Collapse, CollapsedSeg, Frag, StaticAlign};
use makepad_web_css::{Clear, LengthOrAuto, MulticolStyle, PropId};
use makepad_web_types::{Point, Rect, Size};
use makepad_web_css::FastMap;
use std::sync::Arc;

/// Largest count representable by Frag::fragment_count.
pub(super) const MAX_COLUMNS: usize = u16::MAX as usize;

pub(crate) fn is_multicol(b: &BoxNode<'_>) -> bool {
    matches!(b.kind, BoxKind::Block | BoxKind::TableCell { .. } | BoxKind::TableCaption)
        && b.style.box_style.ext.as_deref().is_some_and(|ext|
            [PropId::ColumnWidth, PropId::ColumnCount, PropId::ColumnHeight].iter().any(|id| ext.extra(*id).is_some_and(|v| v != "auto")))
}

pub(super) fn spanner(b: &BoxNode<'_>) -> bool {
    !b.inline_level && !b.is_float() && !b.is_out_of_flow()
        && b.style.box_style.ext.as_deref().and_then(|e| e.extra(PropId::ColumnSpan)) == Some("all")
}

fn used_column_gap(b: &BoxNode<'_>, basis: f32) -> f32 {
    let bs = &b.style.box_style;
    if bs.column_gap_is_normal() { b.style.inherited.font_size } else { bs.limits.column_gap.resolve(basis).max(0.0) }
}

fn geometry(p: MulticolStyle, inline: f32, gap: f32) -> (usize, f32) {
    let fit = p.column_width.map(|w| ((inline + gap) / (w.max(1.0) + gap)).floor().max(1.0) as u32);
    // `column-height` alone makes a single column.
    let count = match (p.column_count, fit) {
        (None, None) => 1,
        (count, fit) => count.unwrap_or(u32::MAX).min(fit.unwrap_or(u32::MAX)).max(1),
    };
    (count as usize, ((inline + gap) / count as f32 - gap).max(0.0))
}

fn intrinsic(b: &BoxNode<'_>, (lo, hi): (f32,f32)) -> (f32,f32) {
    let p = b.style.multicol().unwrap();
    let n = p.column_count.unwrap_or(1).max(1) as f32;
    let gaps = (n-1.0)*used_column_gap(b, 0.);
    let min = if let Some(w) = p.column_width { lo.min(w) } else { lo*n+gaps };
    (min, p.column_width.unwrap_or(0.0).max(hi)*n+gaps)
}

/// The max-content width of a multicol box with nothing in its columns.
pub(crate) fn empty_width(b: &BoxNode<'_>) -> f32 {
    intrinsic(b, (0.0, 0.0)).1
}

pub(super) fn intrinsic_widths(ctx: &mut Ctx, b: &BoxNode<'_>) -> (f32,f32) {
    if let Some(width) = crate::sizing::contained_width(b) {
        use makepad_web_css::ContainIntrinsicAxis;
        return match b.style.box_style.contain_intrinsic(true) {
            ContainIntrinsicAxis::Length(_) | ContainIntrinsicAxis::AutoLength(_) => (width, width),
            _ => intrinsic(b, (0.0, 0.0)),
        };
    }
    if b.inline_content { return intrinsic(b, crate::inline_segs::intrinsic_inline(ctx,b)) }
    let mut row = (0.0f32,0.0f32);
    let mut span = row;
    for c in b.children.iter().filter(|c| !c.is_out_of_flow()) {
        let widths = crate::bfc::outer_intrinsic_widths(ctx,c);
        let pair = if spanner(c) { &mut span } else { &mut row };
        pair.0 = pair.0.max(widths.0);
        pair.1 = pair.1.max(widths.1);
    }
    let row = intrinsic(b,row);
    (row.0.max(span.0),row.1.max(span.1))
}

pub(super) fn intrinsic_vertical_inline(ctx: &mut Ctx, b: &BoxNode<'_>, block: Option<f32>) -> (f32,f32) {
    intrinsic(b,crate::bfc_wm::inline_contributions(ctx,b,block))
}

pub(super) fn intrinsic_vertical_widths(ctx: &mut Ctx, b: &BoxNode<'_>, own: Option<f32>) -> (f32,f32) {
    let h = own.unwrap_or_else(|| intrinsic_vertical_inline(ctx,b,None).1);
    let out = layout_rows(ctx,b,h,None,None);
    (out.inner.height,out.inner.height)
}

#[derive(Default)]
pub(super) struct ColumnGeometry { pub boxes: Vec<Rect>, pub rules: Vec<CollapsedSeg> }

pub(super) struct Rows<'a> {
    pub inner: Inner<'a>,
    pub geometry: ColumnGeometry,
    decorations: Option<crate::gap_rules::ColumnRules>,
}

fn thread<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, children: &'a [BoxNode<'a>], trim: BlockTrim,
    axis: Axis, width: f32, height: Option<f32>) -> Frag<'a> {
    if axis.vertical && !b.inline_content {
        let mut f = crate::bfc_wm::vertical_row(ctx,b,children,trim,width,height);
        fragmentation::vertical_descendants(ctx,children,&mut f);
        return f
    }
    let mut f = Frag::bare(None,b.order,Arc::new(b.style.anonymous_block()));
    f.definite_height = height.is_some();
    if axis.vertical {
        f.size = axis.size(width,0.);
        fragmentation::vertical_inline(ctx,b,&mut f,true);
        return f
    }
    let mut floats = Default::default();
    let inner = if b.inline_content {
        crate::ifc::layout_inline(ctx,b,width,height,&mut floats,Point::ZERO)
    } else {
        crate::bfc_floats::layout_children(ctx,b,children,trim,width,height,None,false,true,
            Default::default(),&mut floats,Point::ZERO,true)
    };
    f.size = Size::new(width,inner.height.max(floats.clear_y(Clear::Both)));
    f.first_baseline = inner.first_baseline;
    f.last_baseline = inner.last_baseline;
    f.lines = inner.lines;
    f.children = inner.children;
    f.abs = inner.abs;
    f
}

struct RowStyle {
    axis: Axis, p: MulticolStyle, inline: f32, width: f32, gap: f32, count: usize,
    reverse: bool, discard: bool,
    /// Columns past the count start a new row below, `row_gap` apart.
    wrap: bool, row_gap: f32,
    /// The `text-box-trim` sides of the columns being set.
    trim: (bool, bool),
    /// Inside another multicol: the room left in its current column, and its column height.
    outer: Option<(f32, f32)>,
}

impl RowStyle {
    fn new(b: &BoxNode<'_>, inline: f32) -> Self {
        let p = b.style.multicol().unwrap();
        let gap = used_column_gap(b, inline);
        let (count,width) = geometry(p,inline,gap);
        let ws = b.style.inherited.writing_space();
        let row_gap = b.style.box_style.limits.row_gap.resolve(0.0).max(0.0);
        Self { p, gap, count, width, inline, axis: Axis::new(&b.style), row_gap,
            wrap: p.column_wrap.unwrap_or(p.column_height.is_some()),
            trim: crate::text_box_trim::sides(&b.style),
            outer: None,
            reverse: ws.mode.is_inline_reversed(ws.dir),
            discard: b.style.box_style.ext.as_deref().and_then(|e| e.extra(PropId::Continue)) == Some("discard") }
    }

    fn rect(&self, k: usize, height: f32, offset: f32) -> Rect {
        // Compute the offset from the whole row. Rounding a single column's
        // pitch before multiplying drifts past the row edge in overflow columns.
        let pitch = ((self.inline as f64 + self.gap as f64) / self.count as f64).max(self.gap as f64);
        let u = (pitch * k as f64) as f32;
        let u = if self.reverse { self.inline-self.width-u } else { u };
        let v = if self.axis.rl && self.axis.vertical { -offset-height } else { offset };
        let at = self.axis.point(u,v);
        let s = self.axis.size(self.width,height);
        Rect::new(at.x,at.y,s.width,s.height)
    }

    /// Start and remaining space in a wrapping row. A spanner that cannot
    /// fit moves to a fresh row, where it may extend through the gap.
    fn row_space(&self, at: f32, needed: f32) -> Option<(f32, f32)> {
        let height = self.p.column_height.filter(|_| self.wrap)?;
        let pitch = height + self.row_gap;
        let phase = if pitch > 0.0 { at % pitch } else { 0.0 };
        if phase > 0.0 && (phase >= height - 0.01 || phase + needed > height + 0.01) {
            Some((at + pitch - phase, height))
        } else {
            Some((at, height - phase))
        }
    }

    /// `max` is the definite room left for the row; `cap` is the room a `max-height` leaves
    /// an automatic height, which sequential filling (`column-fill: auto`) fills up to.
    fn emit_row<'a>(&self, ctx: &mut Ctx, mut flow: Frag<'a>, max: Option<f32>, cap: Option<f32>, balance: bool,
        spanner_follows: bool, nested: &FastMap<u32, &'a BoxNode<'a>>, result: &mut Rows<'a>) -> bool {
        let axis = self.axis;
        let size = flow.size;
        let mut breaks = Breaks::measure(&flow, axis, self.discard);
        // Where the in-flow content ends.
        let mut in_flow = breaks.extent;
        // Side-by-side content and cloned decorations move as they break, so such a flow places itself.
        let trim = if axis.vertical || self.wrap { Default::default() } else {
            crate::multicol_walk::Trim::of(&flow, self.trim, &mut |style| {
                let metrics = ctx.measurer.font_metrics(&style.inherited.font());
                style.text_box_edges(metrics.ascent, metrics.descent)
            })
        };
        let walked = !self.wrap && (!trim.is_empty()
            || crate::multicol_walk::any(&flow, max.or(cap).is_some(), !balance && max.or(cap).is_some())
            || !axis.vertical && crate::multicol_walk::truncates_margins(&flow, max.or(cap).unwrap_or(f32::INFINITY)));
        if walked { axis.map_walk(&mut flow, Frame::Logical); }
        let flowed = if walked { crate::multicol_walk::fragment(&mut flow, &trim, f32::MAX, false, None).end } else { breaks.extent };
        // Positioned boxes of a flow cut as measured are placed now: balancing covers them.
        let mut placed_abs = None;
        if !walked {
            let row_cb = if axis.vertical { (size.width,Some(self.width)) } else { (self.width,max) };
            placed_abs = Some(positioned::resolve_inner_positioned(ctx,&mut flow,row_cb));
            if balance { breaks.reach(fragmentation::positioned_extent(&flow,axis,0.0)) }
        }
        // A wrapping row is `column-height` tall, or as tall as the container.
        let row_height = self.outer.map(|o| o.1).or(self.p.column_height).or(max.filter(|_| self.wrap));
        let limit_height = |h: f32| self.p.column_height.map_or(h, |c| h.min(c));
        let height = match (max, cap) {
            _ if self.wrap && row_height.is_some() => row_height.unwrap_or_default(),
            (Some(max), _) if !balance => limit_height(max),
            (None, Some(cap)) if !balance => limit_height(flowed.min(cap)),
            _ if !balance && self.p.column_height.is_some() => limit_height(f32::INFINITY),
            _ => {
                let balanced = if walked { crate::multicol_walk::balanced(&mut flow, &trim, self.count) }
                    else { breaks.with_positioned(&flow, axis).balanced(self.count, self.discard) };
                limit_height(balanced.min(max.or(cap).unwrap_or(f32::INFINITY)))
            }
        };
        // The room left in the outer column this run starts in.
        let room = self.outer.map(|(first, rest)| {
            let top = result.inner.height;
            if top < first - 0.01 { first - top } else { rest - (top - first) % rest }
        });
        // Rows `column-height` tall repeat down the container, so a run after a
        // spanner starts with what is left of the row the spanner ends in.
        let (first_top, mut first_height) = self.row_space(result.inner.height, 0.0)
            .unwrap_or((result.inner.height, height));
        let mut raised = Vec::new();
        let placed = walked.then(|| {
            let mut nest = |f: &mut Frag<'a>, first: f32, rest: f32| {
                let Some(&node) = nested.get(&f.order) else { return false };
                axis.map_walk(f, Frame::Physical);
                let placed = refragment(ctx, node, f, first, rest);
                axis.map_walk(f, Frame::Logical);
                placed
            };
            let columns = crate::multicol_walk::fragment(&mut flow, &trim, height, true, Some(&mut nest));
            axis.map_walk(&mut flow, Frame::Physical);
            raised = columns.raised;
            columns.cuts
        });
        let size = flow.size;
        let abs = placed_abs.unwrap_or_else(|| {
            let row_cb = if axis.vertical { (size.width,Some(self.width)) } else { (self.width,max) };
            positioned::resolve_inner_positioned(ctx,&mut flow,row_cb)
        });
        let extent = fragmentation::overflow_extent(&flow,axis,0.0,Frame::Physical);
        if walked { in_flow = axis.block(size) }
        let placed_positioned = crate::multicol_walk::positioned(&flow);
        // The used count governs wrapping, not how far the overflow runs.
        // Beyond the representable fragment count keep the tail in the last slice.
        let limit = if self.discard { self.count } else { MAX_COLUMNS };
        // Forced breaks alone wrap an unconstrained container into rows.
        let forced_rows = self.wrap && row_height.is_none() && breaks.forced_count() >= self.count;
        let first_limit = if first_height < height { self.count } else { limit };
        let mut cuts = placed.unwrap_or_else(|| breaks.cuts(0.0,if forced_rows { f32::MAX } else { first_height },first_limit,self.discard,extent));
        // Positioned boxes are placed after the walk; what they overflow takes columns too.
        while walked && height > 0.0 && cuts.len() <= limit && cuts[cuts.len()-1] < extent-0.5 {
            cuts.push(cuts[cuts.len()-1]+height);
        }
        // Each column's block size, where rows differ.
        let mut heights = vec![height];
        let mut row_sizes = Vec::new();
        if let Some(room) = room {
            first_height = room;
            let (edges, rows) = breaks.rows(room, height, max, self.count, limit, extent);
            cuts = edges;
            row_sizes = rows;
        } else if first_height < height {
            // The shortened first row kept any excess in its last column: recut after it.
            let full = breaks.cuts(0.0,first_height,limit,self.discard,extent);
            if full.len() > self.count+1 {
                let tail = breaks.cuts(full[self.count],height,limit,self.discard,extent);
                cuts = full[..self.count].to_vec();
                cuts.extend(tail);
            }
        }
        // The last row of a wrapping run balances; before a spanner it is also
        // only as tall as its columns.
        let mut last_row = None;
        if let Some(size) = row_sizes.last().copied() {
            // The last row balances, and is only as tall as its columns when the box is.
            let first = (row_sizes.len()-1)*self.count;
            let from = cuts[first.min(cuts.len()-1)];
            if balance && cuts.len() <= first+self.count+1 {
                let last = breaks.balanced_from(from,self.count,extent);
                if last < size {
                    let tail = breaks.cuts(from,last,self.count,self.discard,extent);
                    cuts.truncate(first);
                    cuts.extend(tail);
                }
            }
            if max.is_none() {
                let used = cuts[first..].windows(2).map(|w| w[1]-w[0]).fold(0.0, f32::max);
                *row_sizes.last_mut().unwrap() = used.min(size);
            }
            heights = (0..cuts.len()-1).map(|k| row_sizes[(k/self.count).min(row_sizes.len()-1)]).collect();
        } else if self.wrap && row_height.is_some() && balance {
            let first = (cuts.len()-2)/self.count*self.count;
            let room = if first == 0 { first_height } else { height };
            let last = breaks.balanced_from(cuts[first],self.count,extent);
            if last < room {
                let tail = breaks.cuts(cuts[first],last,self.count,self.discard,extent);
                cuts.truncate(first);
                cuts.extend(tail);
                if spanner_follows { last_row = Some(last) }
            }
        }
        // Rows of a given `column-height` in an outer multicol are placed on their own.
        let nested_rows = self.outer.zip(self.p.column_height).filter(|_| !walked).map(|(outer, row)|
            NestedRows::new(&breaks, self, row, outer, first_top, extent));
        if let Some(rows) = &nested_rows {
            cuts = rows.cuts.clone();
            row_sizes.clear();
            last_row = None;
            heights = rows.cells.iter().map(|&(_, band)| rows.bands[band].1).collect();
        }
        let flow_end = *cuts.last().unwrap();
        let offset = first_top;
        let rows = if let Some(nested) = &nested_rows { nested.bands.len() }
            else if !row_sizes.is_empty() { row_sizes.len() }
            else if self.wrap { (cuts.len()-1).div_ceil(self.count) } else { 1 };
        // Each row's block offset and height.
        let mut bands = Vec::with_capacity(rows);
        let mut bottom = 0.0f32;
        for r in 0..rows {
            if let Some(nested) = &nested_rows {
                let (top, size) = nested.bands[r];
                bands.push((top, size));
                bottom = top + size;
                continue;
            }
            let size = if let Some(&size) = row_sizes.get(r) {
                size
            } else if forced_rows {
                cuts.windows(2).skip(r*self.count).take(self.count).map(|w| w[1]-w[0]).fold(0.0, f32::max)
            } else if r+1 == rows && last_row.is_some() {
                last_row.unwrap_or(height)
            } else if r == 0 { first_height } else { height };
            let top = if r == 0 { 0.0 } else { bottom + self.row_gap };
            bands.push((top, size));
            bottom = top + size;
        }
        // A specified row pitch reserves the whole row. Its balanced columns
        // can finish early (forced breaks), so continuations only grow to
        // the tallest column of this row, not through the unused space.
        if self.wrap && balance && row_height.is_some() && self.outer.is_none() {
            heights.clear();
            for (r, &(_, size)) in bands.iter().enumerate() {
                let first = r * self.count;
                let end = (first + self.count).min(cuts.len() - 1);
                let used = cuts[first..=end].windows(2).map(|w| w[1]-w[0]).fold(0.0, f32::max);
                heights.resize(end, used.min(size));
            }
        }
        let height = bands.iter().map(|b| b.1).fold(0.0, f32::max);
        let place = |k: usize| {
            if let Some(nested) = &nested_rows {
                let (column, band) = nested.cells[k.min(nested.cells.len()-1)];
                let (top, size) = bands[band];
                return (column, self.rect(column,size,offset+top), size);
            }
            // The last of the rows inside an outer multicol also holds the columns past the count.
            let row = if !row_sizes.is_empty() { (k / self.count).min(rows-1) } else { k / self.count };
            let (column, row) = if self.wrap { (k - row * self.count, row) } else { (k, 0) };
            let (top, size) = bands[row.min(rows-1)];
            (column, self.rect(column,size,offset+top), size)
        };
        let mut columns = fragmentation::slice(flow,&cuts,axis,self.discard,&heights,&raised);
        let mut first: Option<f32> = None;
        let mut last: Option<f32> = None;
        let mut starts_run = true;
        for (k, mut f) in std::mem::take(&mut columns) {
            let (column, r, height) = place(k);
            let thread_at = axis.offset(axis.block(size),cuts[k],cuts[k]+height);
            shift(&mut f.pos,Point::new(r.x-thread_at.x,r.y-thread_at.y));
            let (a,z) = if axis.vertical {
                (vertical_baseline(&f,true,axis),vertical_baseline(&f,false,axis))
            } else { (f.first_baseline,f.last_baseline) };
            let relative = axis.start(axis.size(self.width,height),Point::new(f.pos.x-r.x,f.pos.y-r.y),f.size);
            if let Some(v) = a { first = Some(first.map_or(v+relative,|p| p.min(v+relative))); }
            if let Some(v) = z { last = Some(last.map_or(v+relative,|p| p.max(v+relative))); }
            if let Some(rules) = &mut result.decorations {
                // A sized final row is ruled to the block end even when balanced short.
                let length = max.filter(|_| !spanner_follows && room.is_none() && !self.wrap).map_or(height, |max| max.max(height));
                let at = axis.rect_start(Size::ZERO, r);
                let at_break = self.outer.is_some_and(|(first, rest)| {
                    at >= first && rest > 0. && (at - first) % rest < 0.01
                });
                rules.column(column, at..at+length, starts_run, at_break);
                starts_run = false;
            }
            result.geometry.boxes.push(r);
            positioned::apply_inline_cb_rel_offsets(std::slice::from_mut(&mut f),&abs.inline_cb_rel_offsets);
            result.inner.children.push(f);
        }
        for mut p in abs.escaping {
            if !axis.vertical { align_in_flow(ctx, &mut p, Size::new(self.width, max.unwrap_or(0.0))) }
            let anchor = axis.start(size,p.static_pos,Size::ZERO);
            if self.discard && anchor > flow_end { continue }
            let mut k = fragmentation::column_at(&cuts,anchor);
            // A static anchor immediately after a full final column starts in the next one.
            // Balanced columns have no room after them to start, and an anchor past the
            // in-flow content sits in out-of-flow content, which ends in its own column.
            if !balance && anchor >= flow_end && anchor <= in_flow+0.5 && height > 0.
                && anchor-cuts[k] >= height && k+1 < limit {
                k += 1;
            }
            let (_, r, height) = place(k);
            let start = cuts[k];
            let at = axis.offset(axis.block(size),start,start+height);
            let by = Point::new(r.x-at.x,r.y-at.y);
            shift(&mut p.static_pos,by);
            if let Some(sa) = &mut p.static_align { shift_rect(&mut sa.rect,by); }
            positioned::finalize_escaping_for_multicol(&mut p);
            result.inner.abs.push(p);
        }
        // Inside an outer multicol, rows that only out-of-flow content reaches take outer
        // columns without adding to this box's height.
        if room.is_some() && nested_rows.is_none() && extent > in_flow+0.5 && placed_positioned {
            bottom = if in_flow <= 0.01 { 0.0 } else {
                // The row the content ends in goes on to the outer column's end.
                let (top, size) = bands[(fragmentation::column_at(&cuts,in_flow-0.01)/self.count).min(rows-1)];
                top + size
            };
        }
        if result.inner.first_baseline.is_none() { result.inner.first_baseline = first.map(|v| v+offset); }
        if let Some(v) = last { result.inner.last_baseline = Some(v+offset); }
        result.inner.height = first_top + bottom;
        self.discard && flow_end < extent
    }
}

/// A static position aligned in a box of the flow (a flex container's `justify-content` or
/// `align-self`) is resolved in the unfragmented flow, so the box takes the column it falls in
/// (CSS Break 3 §4).
fn align_in_flow<'a>(ctx: &mut Ctx, p: &mut AbsPending<'a>, cb: Size) {
    let Some(sa) = p.static_align.filter(|sa| sa.y != 0.0 && sa.rect.height > 0.0 && !sa.align_in_cb) else { return };
    let inset = &p.b.style.box_style.pos.inset;
    if inset.top.resolve(cb.height).is_some() || inset.bottom.resolve(cb.height).is_some() { return }
    let f = crate::positioned::layout_abspos(ctx, p.b, cb, false, p.static_pos, Some(sa), p.rtl_static);
    p.static_pos.y = f.pos.y - f.margin.top;
    p.static_align = Some(StaticAlign { rect: Rect::new(sa.rect.x, p.static_pos.y, sa.rect.width, 0.0), y: 0.0, safe_y: None, ..sa });
}

fn vertical_baseline(f: &Frag<'_>, first: bool, axis: Axis) -> Option<f32> {
    if !f.style.inherited.writing_mode().is_vertical() { return None }
    let line = if first { f.lines.first() } else { f.lines.last() };
    if let Some(l) = line { return Some(axis.rect_start(f.size,l.rect)+l.rect.width*0.5) }
    let export = |c: &Frag<'_>| {
        if c.style.is_out_of_flow() || c.style.box_style.float != makepad_web_css::Float::None { return None }
        vertical_baseline(c,first,axis).map(|p| p+axis.start(f.size,c.pos,c.size))
    };
    if first { f.children.iter().find_map(export) } else { f.children.iter().rev().find_map(export) }
}

/// `cap` bounds an automatic block size (`max-height`); `height` is a definite one.
pub(super) fn layout_rows<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, inline: f32, height: Option<f32>, cap: Option<f32>) -> Rows<'a> {
    set_rows(ctx,b,RowStyle::new(b,inline),height,cap)
}

/// The multicol boxes below `b`, by their order.
fn index_nested<'a>(b: &'a BoxNode<'a>, map: &mut FastMap<u32, &'a BoxNode<'a>>) {
    for c in &b.children {
        if is_multicol(c) { map.insert(c.order,c); }
        index_nested(c,map);
    }
}

/// The columns of rows `column-height` tall inside an outer multicol.
struct NestedRows {
    cuts: Vec<f32>,
    /// The column and band of each cut piece.
    cells: Vec<(usize, usize)>,
    /// The block offset and size of each part of a row, from the first row's start.
    bands: Vec<(f32, f32)>,
}

impl NestedRows {
    /// The outer columns have `first` room and then `rest` each, and the rows start at `top`.
    /// A row that does not fit moves to the next outer column, one taller than that goes on
    /// through the following ones, and a row gap at an outer break is dropped.
    fn new(breaks: &Breaks, style: &RowStyle, row: f32, (first, rest): (f32, f32), top: f32, extent: f32) -> Self {
        let (row, rest) = (row.max(1.0), rest.max(1.0));
        let boundary = |v: f32| if v < first-0.01 { first }
            else { first + (((v-first+0.01)/rest).floor()+1.0)*rest };
        let starts = |v: f32| v < 0.01 && first >= rest-0.01
            || v >= first-0.01 && (boundary(v)-v-rest).abs() < 0.01;
        let mut out = Self { cuts: vec![0.0], cells: Vec::new(), bands: Vec::new() };
        let (mut y, mut from) = (top, 0.0);
        while out.cells.len() < MAX_COLUMNS {
            if row > boundary(y)-y+0.01 && !starts(y) { y = boundary(y); }
            // The column edges of this row.
            let columns = |height: f32| {
                let mut edges = vec![from];
                for _ in 0..style.count {
                    let start = edges[edges.len()-1];
                    if start >= extent { break }
                    let end = breaks.cuts(start, height, 1, true, extent)[1];
                    if end <= start { break }
                    edges.push(end);
                }
                edges
            };
            let mut size = row;
            let mut edges = columns(size);
            // A last row that outer columns break anyway is balanced.
            if edges[edges.len()-1] >= extent && size > boundary(y)-y+0.01 {
                size = breaks.balanced_from(from, style.count, extent).min(row);
                edges = columns(size);
            }
            let band = out.bands.len();
            let mut low = 0.0;
            while low < size-0.01 {
                let high = size.min(boundary(y+low)-y);
                out.bands.push((y+low-top, high-low));
                low = high;
            }
            for (column, edge) in edges.windows(2).enumerate() {
                for (k, &(at, height)) in out.bands[band..].iter().enumerate() {
                    let start = edge[0] + at+top-y;
                    if start >= edge[1] { break }
                    let last = band+k+1 == out.bands.len();
                    out.cuts.push(if last { edge[1] } else { edge[1].min(start+height) });
                    out.cells.push((column, band+k));
                }
            }
            let end = edges[edges.len()-1];
            if end >= extent || end <= from { break }
            from = end;
            let bottom = y+size;
            y = if starts(bottom) { bottom } else { boundary(bottom).min(bottom+style.row_gap) };
        }
        if out.cells.is_empty() {
            out.cuts.push(0.0);
            out.cells.push((0, 0));
            if out.bands.is_empty() { out.bands.push((0.0, 0.0)); }
        }
        out
    }
}

/// Sets the nested multicol `f`, laid out from `b`, again so that its rows of columns end
/// where the columns of the outer multicol do (CSS Multicol 2 §nesting): `first` is the
/// content height left in the outer column it starts in, `rest` that of the later ones.
fn refragment<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, f: &mut Frag<'a>, first: f32, rest: f32) -> bool {
    let axis = Axis::new(&b.style);
    let content = Size::new((f.size.width-f.border.horizontal()-f.padding.horizontal()).max(0.0),
        (f.size.height-f.border.vertical()-f.padding.vertical()).max(0.0));
    let inline = if axis.vertical { content.height } else { content.width };
    let mut row = RowStyle::new(b,inline);
    // A bounded box shares its existing block size between rows.
    let (_, min, max) = axis.block_sizes(&b.style.box_style);
    let bounded = axis.definite(f) || !max.is_auto();
    // Rows of a given height are set for a box that grows with them.
    let sized_rows = row.p.column_height.is_some() && row.wrap;
    if sized_rows && bounded || !sized_rows && (row.wrap || row.p.column_height.is_some()) {
        return false
    }
    row.outer = Some((first,rest));
    if !sized_rows { (row.wrap, row.row_gap) = (true, 0.0); }
    let height = bounded.then(|| axis.block(content));
    let mut rows = set_rows(ctx,b,row,height,None);
    let origin = Point::new(f.border.left+f.padding.left, f.border.top+f.padding.top);
    let min = match min { LengthOrAuto::Length(l) => l.resolve(0.0), _ => 0.0 };
    if axis.vertical {
        let w = height.unwrap_or_else(|| rows.inner.height.max(min));
        f.size.width = w + f.border.horizontal() + f.padding.horizontal();
        place_vertical_rows(b, f, rows, origin, w);
        return true;
    }
    for c in &mut rows.inner.children { shift(&mut c.pos,origin); }
    for p in &mut rows.inner.abs {
        shift(&mut p.static_pos,origin);
        if let Some(sa) = &mut p.static_align { shift_rect(&mut sa.rect,origin); }
    }
    if height.is_none() {
        f.size.height = rows.inner.height.max(min)+f.border.vertical()+f.padding.vertical();
    }
    f.children = rows.inner.children;
    f.abs = rows.inner.abs;
    f.column_boxes = drop_empty_columns(rows.geometry.boxes, Axis::new(&b.style));
    f.column_rules = rows.geometry.rules;
    true
}

fn set_rows<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, mut row: RowStyle, height: Option<f32>, cap: Option<f32>) -> Rows<'a> {
    let inline = row.inline;
    let mut nested = FastMap::default();
    index_nested(b,&mut nested);
    // The height the earlier parts of a box split around a spanner have used.
    let mut split_used: FastMap<u32, f32> = FastMap::default();
    let decorations = crate::gap_rules::ColumnRules::new(&b.style, inline, row.count, row.width, row.gap);
    let mut out = Rows { inner:Inner::empty(), geometry:ColumnGeometry::default(), decorations };
    let trim = crate::margin_trim::block_trim(b);
    let axis = row.axis;
    let n = b.children.len();
    let first_inflow = b.children.iter().position(|c| !c.is_out_of_flow());
    let last_inflow = b.children.iter().rposition(|c| !c.is_out_of_flow());
    let mut pending_spanner: Option<Collapse> = None;
    let mut i = 0;
    while i < n || (i == 0 && n == 0) {
        if let Some(c) = b.children.get(i).filter(|c| spanner(c)) {
            let mut f = if axis.vertical {
                // A spanner is a child in this vertical flow. Its inline size fills
                // the row, and its block margins stay on the physical x axis.
                let edges = crate::bfc::box_edges(&c.style, inline);
                let (mut f, _) = crate::bfc_wm::layout_child(ctx, c, inline, height, edges, true, crate::align_util::BlockJustify::Normal);
                fragmentation::vertical_subtree(ctx, c, &mut f);
                f
            } else {
                let constraint = Constraint { cb_width: inline, cb_height: height, forced_height: None,
                    width: WidthMode::Stretch, independent: true };
                layout_box(ctx, c, &constraint)
            };
            let (ms,me) = if axis.vertical && axis.rl { (f.margin.right, f.margin.left) }
                else if axis.vertical { (f.margin.left,f.margin.right) } else { (f.margin.top,f.margin.bottom) };
            let mut before = ms;
            let mut after = me;
            if trim.start && first_inflow == Some(i) {
                before = 0.;
                if !axis.vertical { f.trimmed_margins.top = std::mem::take(&mut f.margin.top); }
                else if axis.rl { f.trimmed_margins.right = std::mem::take(&mut f.margin.right); }
                else { f.trimmed_margins.left = std::mem::take(&mut f.margin.left); }
            }
            if trim.end && last_inflow == Some(i) {
                after = 0.;
                if !axis.vertical { f.trimmed_margins.bottom = std::mem::take(&mut f.margin.bottom); }
                else if axis.rl { f.trimmed_margins.left = std::mem::take(&mut f.margin.left); }
                else { f.trimmed_margins.right = std::mem::take(&mut f.margin.right); }
            }
            let gap = pending_spanner.take().map_or(before, |prev| prev.join(Collapse::of(before)).value());
            let at = out.inner.height + gap;
            let used = axis.block(f.size);
            let at = row.row_space(at, used).map_or(at, |(start, _)| start);
            f.pos = axis.point(if axis.vertical { f.margin.top } else { f.margin.left },
                if axis.vertical && axis.rl { -at-used } else { at });
            let baseline = |first| if axis.vertical { vertical_baseline(&f,first,axis) }
                else if first { f.first_baseline } else { f.last_baseline };
            if out.inner.first_baseline.is_none() { out.inner.first_baseline = baseline(true).map(|v| at+v); }
            if let Some(v) = baseline(false) { out.inner.last_baseline = Some(at+v); }
            out.inner.height = at + used;
            pending_spanner = (!(trim.end && last_inflow == Some(i))).then(|| Collapse::of(after));
            out.inner.children.push(f);
            i += 1;
        } else {
            if let Some(after) = pending_spanner.take() {
                out.inner.height = (out.inner.height + after.value()).max(0.0);
            }
            let end = b.children[i..].iter().position(spanner).map_or(n,|j| i+j);
            let trim = BlockTrim {
                start: trim.start && first_inflow.is_some_and(|first| (i..end).contains(&first)),
                end: trim.end && last_inflow.is_some_and(|last| (i..end).contains(&last)),
            };
            let mut flow = thread(ctx,b,&b.children[i..end],trim,axis,row.width,height);
            if !axis.vertical { share_split_heights(b,i..end,&mut flow,&mut split_used) }
            let own = crate::text_box_trim::sides(&b.style);
            row.trim = (own.0 && first_inflow.is_none_or(|first| (i..end).contains(&first)),
                own.1 && last_inflow.is_none_or(|last| (i..end).contains(&last)));
            let remaining = height.map(|h| (h-out.inner.height).max(0.0));
            let cap = cap.map(|h| (h-out.inner.height).max(0.0));
            if row.emit_row(ctx,flow,remaining,cap,end < n || row.p.column_fill_balance,end < n,&nested,&mut out) { break }
            i = end;
            if i == n { break }
        }
    }
    if let Some(after) = pending_spanner {
        out.inner.height = (out.inner.height + after.value()).max(0.0);
    }
    if let Some(rules) = out.decorations.take() { out.geometry.rules = rules.paint(); }
    // Columns and spanners form one alignment subject. Compute its shift
    // only after balancing the final row, in logical block coordinates.
    if let Some(size) = height {
        let by = crate::align_util::block_align_content_offset(&b.style.box_style, size, out.inner.height);
        if by != 0.0 {
            let delta = axis.offset(0.0, by, by);
            for c in &mut out.inner.children { shift(&mut c.pos, delta); }
            for p in &mut out.inner.abs {
                shift(&mut p.static_pos, delta);
                if let Some(sa) = &mut p.static_align { shift_rect(&mut sa.rect, delta); }
            }
            for rect in &mut out.geometry.boxes { shift_rect(rect, delta); }
            for rule in &mut out.geometry.rules {
                // A last-row rule extended beyond the balanced columns
                // still ends at the edge of the container.
                let r = &mut rule.rect;
                let end = axis.rect_start(Size::ZERO, *r) + axis.rect_extent(*r);
                shift_rect(r, delta);
                if by > 0.0 && end > out.inner.height && (end-size).abs() <= crate::bfc::EPS {
                    if axis.vertical {
                        if axis.rl { r.x += by; }
                        r.width -= by;
                    } else { r.height -= by; }
                }
            }
            out.inner.first_baseline = out.inner.first_baseline.map(|v| v+by);
            out.inner.last_baseline = out.inner.last_baseline.map(|v| v+by);
        }
    }
    out.inner.collapse_through = false;
    out.inner.content_min_height = out.inner.height;
    out
}

/// A box with a height that spanners split shares it between its parts (CSS Multicol 1
/// §spanning): each takes what its content needs, the last one what is left.
fn share_split_heights(b: &BoxNode<'_>, run: std::ops::Range<usize>, flow: &mut Frag<'_>,
    used: &mut FastMap<u32, f32>) {
    for i in run.clone() {
        let c = &b.children[i];
        if c.style.box_style.height.is_auto() { continue }
        let same = |o: &BoxNode<'_>| o.order == c.order && o.id == c.id && !spanner(o);
        let earlier = b.children[..run.start].iter().any(same);
        let later = b.children[run.end..].iter().any(same);
        if !earlier && !later { continue }
        let Some(at) = flow.children.iter().position(|f| f.order == c.order && f.id == c.id) else { continue };
        let f = &mut flow.children[at];
        let total = f.size.height;
        let size = if later {
            let content = f.lines.iter().map(|l| l.rect.y+l.rect.height)
                .chain(f.children.iter().filter(|c| !c.style.is_out_of_flow()).map(|c| c.pos.y+c.size.height+c.margin.bottom))
                .fold(f.border.top+f.padding.top, f32::max) + f.padding.bottom + f.border.bottom;
            let size = content.min((total - used.get(&c.order).copied().unwrap_or(0.0)).max(0.0));
            *used.entry(c.order).or_default() += size;
            size
        } else {
            (total - used.get(&c.order).copied().unwrap_or(0.0)).max(0.0)
        };
        let by = size - total;
        f.size.height = size;
        for after in &mut flow.children[at+1..] { after.pos.y += by; }
        flow.size.height = (flow.size.height + by).max(0.0);
    }
}

fn drop_empty_columns(mut boxes: Vec<Rect>, axis: Axis) -> Vec<Rect> {
    let mut first = true;
    boxes.retain(|r| std::mem::take(&mut first) || axis.rect_extent(*r) != 0.0);
    boxes
}

pub(super) fn layout_vertical_multicol<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, h: f32, spec: Option<f32>,
    lo: f32, hi: f32, e: BoxEdges) -> Frag<'a> {
    let rows = layout_rows(ctx,b,h,spec,None);
    let w = spec.unwrap_or_else(|| clamp(rows.inner.height,lo,hi));
    let rl = b.style.inherited.writing_mode().is_block_rtl();
    let origin = Point::new(e.padding.left+e.border.left,e.padding.top+e.border.top);
    let mut f = Frag::new(b);
    f.margin = e.margin;
    f.mt = Collapse::of(if rl { e.margin.right } else { e.margin.left });
    f.mb = Collapse::of(if rl { e.margin.left } else { e.margin.right });
    f.border = e.border;
    f.padding = e.padding;
    f.size = Size::new(w+e.pb_width(),h+e.pb_height());
    f.definite_height = true;
    place_vertical_rows(b, &mut f, rows, origin, w);
    f
}

fn place_vertical_rows<'a>(b: &BoxNode<'_>, f: &mut Frag<'a>, mut rows: Rows<'a>, origin: Point, w: f32) {
    let offset = Point::new(if b.style.inherited.writing_mode().is_block_rtl() { w } else { 0. },0.);
    let content = Point::new(origin.x+offset.x,origin.y);
    for c in &mut rows.inner.children { shift(&mut c.pos,content); }
    for p in &mut rows.inner.abs { shift(&mut p.static_pos,content); if let Some(sa) = &mut p.static_align { shift_rect(&mut sa.rect,content); } }
    for r in &mut rows.geometry.boxes { shift_rect(r,offset); }
    for r in &mut rows.geometry.rules { shift_rect(&mut r.rect,offset); }
    f.abs = rows.inner.abs;
    f.column_boxes = drop_empty_columns(rows.geometry.boxes, Axis::new(&b.style));
    f.column_rules = rows.geometry.rules;
    f.children = rows.inner.children;
    let style = Arc::new(b.style.anonymous_block());
    if let Some(v) = rows.inner.first_baseline { f.children.insert(0,fragmentation::baseline_carrier(style.clone(),content,v)); }
    if let Some(v) = rows.inner.last_baseline { f.children.push(fragmentation::baseline_carrier(style,content,v)); }
}
