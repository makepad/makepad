#![forbid(unsafe_code)]

//! Size the columns of each row, lay its flow thread out once, and place the
//! resulting fragments and spanners in the container's physical content box.
use crate::bfc::{clamp, layout_box, BoxEdges, Constraint, Ctx, Inner, WidthMode};
use crate::box_tree::{BoxKind, BoxNode};
use crate::margin_trim::BlockTrim;
use crate::multicol_abspos as positioned;
use crate::multicol_balance::Breaks;
use crate::multicol_frag::{self as fragmentation, shift, shift_rect, Axis};
use crate::paintable::{Collapse, CollapsedSeg, Frag};
use makepad_web_css::{Clear, MulticolStyle, PropId};
use makepad_web_types::{Point, Rect, Size};
use std::sync::Arc;

pub(crate) fn is_multicol(b: &BoxNode<'_>) -> bool {
    matches!(b.kind, BoxKind::Block | BoxKind::TableCell { .. } | BoxKind::TableCaption)
        && b.style.box_style.ext.as_deref().is_some_and(|ext|
            [PropId::ColumnWidth, PropId::ColumnCount].iter().any(|id| ext.extra(*id).is_some_and(|v| v != "auto")))
}

pub(super) fn spanner(b: &BoxNode<'_>) -> bool {
    !b.inline_level && !b.is_float() && !b.is_out_of_flow()
        && b.style.box_style.ext.as_deref().and_then(|e| e.extra(PropId::ColumnSpan)) == Some("all")
}

fn used_column_gap(b: &BoxNode<'_>, basis: f32) -> f32 {
    let bs = &b.style.box_style;
    if bs.column_gap_is_normal() { b.style.inherited.font_size } else { bs.column_gap.resolve(basis).max(0.0) }
}

fn geometry(p: MulticolStyle, inline: f32, gap: f32) -> (usize, f32) {
    let fit = p.column_width.map(|w| ((inline + gap) / (w.max(1.0) + gap)).floor().max(1.0) as u32);
    let count = p.column_count.unwrap_or(u32::MAX).min(fit.unwrap_or(u32::MAX)).max(1);
    (count as usize, ((inline + gap) / count as f32 - gap).max(0.0))
}

fn intrinsic(b: &BoxNode<'_>, (lo, hi): (f32,f32)) -> (f32,f32) {
    let p = b.style.multicol().unwrap();
    let n = p.column_count.unwrap_or(1).max(1) as f32;
    let gaps = (n-1.0)*used_column_gap(b, 0.);
    let min = if let Some(w) = p.column_width { lo.min(w) } else { lo*n+gaps };
    (min, p.column_width.unwrap_or(0.0).max(hi)*n+gaps)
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
    let out = layout_rows(ctx,b,h,None);
    (out.inner.height,out.inner.height)
}

#[derive(Default)]
pub(super) struct ColumnGeometry { pub boxes: Vec<Rect>, pub rules: Vec<CollapsedSeg> }

pub(super) struct Rows<'a> {
    pub inner: Inner<'a>,
    pub geometry: ColumnGeometry,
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
        crate::bfc_floats::layout_children(ctx,b,children,trim,width,height,false,true,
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
}

impl RowStyle {
    fn new(b: &BoxNode<'_>, inline: f32) -> Self {
        let p = b.style.multicol().unwrap();
        let gap = used_column_gap(b, inline);
        let (count,width) = geometry(p,inline,gap);
        let ws = b.style.inherited.writing_space();
        Self { p, gap, count, width, inline, axis: Axis::new(&b.style),
            reverse: ws.mode.is_inline_reversed(ws.dir),
            discard: b.style.box_style.ext.as_deref().and_then(|e| e.extra(PropId::Continue)) == Some("discard") }
    }

    fn rect(&self, k: usize, height: f32, offset: f32) -> Rect {
        let u = (self.width+self.gap)*k as f32;
        let u = if self.reverse { self.inline-self.width-u } else { u };
        let v = if self.axis.rl && self.axis.vertical { -offset-height } else { offset };
        let at = self.axis.point(u,v);
        let s = self.axis.size(self.width,height);
        Rect::new(at.x,at.y,s.width,s.height)
    }

    fn emit_row<'a>(&self, ctx: &mut Ctx, mut flow: Frag<'a>, max: Option<f32>, balance: bool, result: &mut Rows<'a>) -> bool {
        let axis = self.axis;
        let size = flow.size;
        let breaks = Breaks::measure(&flow, axis, self.discard);
        let height = if balance || max.is_none() { breaks.balanced(self.count, self.discard).min(max.unwrap_or(f32::INFINITY)) }
            else { max.unwrap() };
        let row_cb = if axis.vertical { (size.width,Some(self.width)) } else { (self.width,max) };
        let abs = positioned::resolve_inner_positioned(ctx,&mut flow,row_cb);
        let extent = fragmentation::overflow_extent(&flow,axis,0.0);
        let limit = if self.discard { self.count } else { self.count.saturating_add(256) };
        let cuts = breaks.cuts(height,limit,self.discard,extent);
        let flow_end = *cuts.last().unwrap();
        let offset = result.inner.height;
        let mut columns = fragmentation::slice(flow,&cuts,axis,self.discard);
        let mut first: Option<f32> = None;
        let mut last: Option<f32> = None;
        let mut previous = None;
        for (k, mut f) in std::mem::take(&mut columns) {
            let r = self.rect(k,height,offset);
            let thread_at = axis.offset(axis.block(size),cuts[k],cuts[k]+height);
            shift(&mut f.pos,Point::new(r.x-thread_at.x,r.y-thread_at.y));
            let (a,z) = if axis.vertical {
                (vertical_baseline(&f,true,axis),vertical_baseline(&f,false,axis))
            } else { (f.first_baseline,f.last_baseline) };
            let relative = axis.start(axis.size(self.width,height),Point::new(f.pos.x-r.x,f.pos.y-r.y),f.size);
            if let Some(v) = a { first = Some(first.map_or(v+relative,|p| p.min(v+relative))); }
            if let Some(v) = z { last = Some(last.map_or(v+relative,|p| p.max(v+relative))); }
            if previous == Some(k.wrapping_sub(1)) && self.p.rule_width > 0. {
                let w = self.p.rule_width;
                let start = if axis.vertical { r.y } else { r.x };
                let mid = if self.reverse { start+self.width+self.gap*0.5 } else { start-self.gap*0.5 };
                let strip = if axis.vertical { Rect::new(r.x,mid-w*0.5,height,w) } else { Rect::new(mid-w*0.5,r.y,w,height) };
                result.geometry.rules.push(CollapsedSeg { rect:strip, horizontal:axis.vertical, style:self.p.rule_style,
                    color:self.p.rule_color.unwrap_or(f.style.inherited.color) });
            }
            previous = Some(k);
            result.geometry.boxes.push(r);
            positioned::apply_inline_cb_rel_offsets(std::slice::from_mut(&mut f),&abs.inline_cb_rel_offsets);
            result.inner.children.push(f);
        }
        for mut p in abs.escaping {
            let anchor = axis.start(size,p.static_pos,Size::ZERO);
            if self.discard && anchor > flow_end { continue }
            let mut k = fragmentation::column_at(&cuts,anchor);
            // A static anchor immediately after a full final column starts in the next one.
            if anchor >= flow_end && height > 0. && anchor-cuts[k] >= height && k+1 < limit {
                k += 1;
            }
            let r = self.rect(k,height,offset);
            let start = cuts[k];
            let at = axis.offset(axis.block(size),start,start+height);
            let by = Point::new(r.x-at.x,r.y-at.y);
            shift(&mut p.static_pos,by);
            if let Some(sa) = &mut p.static_align { shift_rect(&mut sa.rect,by); }
            positioned::finalize_escaping_for_multicol(&mut p);
            result.inner.abs.push(p);
        }
        if result.inner.first_baseline.is_none() { result.inner.first_baseline = first.map(|v| v+offset); }
        if let Some(v) = last { result.inner.last_baseline = Some(v+offset); }
        result.inner.height += height;
        self.discard && flow_end < extent
    }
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

pub(super) fn layout_rows<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, inline: f32, height: Option<f32>) -> Rows<'a> {
    let row = RowStyle::new(b,inline);
    let mut out = Rows { inner:Inner::empty(), geometry:ColumnGeometry::default() };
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
                let (mut f, _) = crate::bfc_wm::layout_child(ctx, c, inline, height, edges, true);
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
            let flow = thread(ctx,b,&b.children[i..end],trim,axis,row.width,height);
            let remaining = height.map(|h| (h-out.inner.height).max(0.0));
            if row.emit_row(ctx,flow,remaining,end < n || row.p.column_fill_balance,&mut out) { break }
            i = end;
            if i == n { break }
        }
    }
    if let Some(after) = pending_spanner {
        out.inner.height = (out.inner.height + after.value()).max(0.0);
    }
    out.inner.collapse_through = false;
    out.inner.content_min_height = out.inner.height;
    out
}

fn drop_empty_columns(mut boxes: Vec<Rect>, axis: Axis) -> Vec<Rect> {
    let mut first = true;
    boxes.retain(|r| std::mem::take(&mut first) || axis.rect_extent(*r) != 0.0);
    boxes
}

pub(super) fn layout_vertical_multicol<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, h: f32, spec: Option<f32>,
    lo: f32, hi: f32, e: BoxEdges) -> Frag<'a> {
    let mut rows = layout_rows(ctx,b,h,spec);
    let w = spec.unwrap_or_else(|| clamp(rows.inner.height,lo,hi));
    let rl = b.style.inherited.writing_mode().is_block_rtl();
    let origin = Point::new(e.padding.left+e.border.left,e.padding.top+e.border.top);
    let offset = Point::new(if rl { w } else { 0. },0.);
    let content = Point::new(origin.x+offset.x,origin.y);
    for c in &mut rows.inner.children { shift(&mut c.pos,content); }
    for p in &mut rows.inner.abs { shift(&mut p.static_pos,content); if let Some(sa) = &mut p.static_align { shift_rect(&mut sa.rect,content); } }
    for r in &mut rows.geometry.boxes { shift_rect(r,offset); }
    for r in &mut rows.geometry.rules { shift_rect(&mut r.rect,offset); }
    let mut f = Frag::new(b);
    f.margin = e.margin;
    f.mt = Collapse::of(if rl { e.margin.right } else { e.margin.left });
    f.mb = Collapse::of(if rl { e.margin.left } else { e.margin.right });
    f.border = e.border;
    f.padding = e.padding;
    f.size = Size::new(w+e.pb_width(),h+e.pb_height());
    f.definite_height = true;
    f.abs = rows.inner.abs;
    f.column_boxes = drop_empty_columns(rows.geometry.boxes, Axis::new(&b.style));
    f.column_rules = rows.geometry.rules;
    f.children = rows.inner.children;
    let style = Arc::new(b.style.anonymous_block());
    if let Some(v) = rows.inner.first_baseline { f.children.insert(0,fragmentation::baseline_carrier(style.clone(),content,v)); }
    if let Some(v) = rows.inner.last_baseline { f.children.push(fragmentation::baseline_carrier(style,content,v)); }
    f
}
