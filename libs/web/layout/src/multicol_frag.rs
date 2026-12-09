#![forbid(unsafe_code)]

//! Partition the measured fragment tree at row break positions. A slice keeps
//! its source's children, including the child indices named by its line items.
use crate::bfc::Ctx;
use crate::box_tree::{BoxNode, InlineItem};
use crate::paintable::{Frag, FragItem, FragLine, PaintContent};
use makepad_web_css::ComputedStyle;
use makepad_web_types::{BorderStyle, EdgeSizes, Point, Rect, Size};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

#[derive(Clone, Copy)]
pub(super) struct Axis { pub vertical: bool, pub rl: bool }

impl Axis {
    pub fn new(style: &ComputedStyle) -> Self {
        let mode = style.inherited.writing_mode();
        Self { vertical: mode.is_vertical(), rl: mode.is_block_rtl() }
    }
    pub fn size(self, inline: f32, block: f32) -> Size {
        if self.vertical { Size::new(block, inline) } else { Size::new(inline, block) }
    }
    pub fn block(self, s: Size) -> f32 { if self.vertical { s.width } else { s.height } }
    pub fn point(self, inline: f32, block: f32) -> Point {
        if self.vertical { Point::new(block, inline) } else { Point::new(inline, block) }
    }
    pub fn start(self, parent: Size, at: Point, size: Size) -> f32 {
        if self.vertical && self.rl { parent.width - at.x - size.width }
        else if self.vertical { at.x } else { at.y }
    }
    pub fn rect_start(self, parent: Size, r: Rect) -> f32 {
        self.start(parent, Point::new(r.x, r.y), Size::new(r.width, r.height))
    }
    pub fn rect_extent(self, r: Rect) -> f32 { if self.vertical { r.width } else { r.height } }
    pub fn offset(self, extent: f32, start: f32, end: f32) -> Point {
        self.point(0.0, if self.vertical && self.rl { extent-end } else { start })
    }
}

pub(super) fn shift(p: &mut Point, by: Point) { p.x += by.x; p.y += by.y; }
pub(super) fn shift_rect(r: &mut Rect, by: Point) { r.x += by.x; r.y += by.y; }

pub(super) fn column_at(cuts: &[f32], at: f32) -> usize {
    cuts[1..cuts.len()-1].partition_point(|b| *b <= at)
}

pub(super) fn overflow_extent(f: &Frag<'_>, axis: Axis, start: f32) -> f32 {
    f.children.iter().fold(start + axis.block(f.size), |end, c| {
        end.max(overflow_extent(c, axis, start + axis.start(f.size, c.pos, c.size)))
    })
}

fn shell<'a>(f: &Frag<'a>) -> Frag<'a> {
    let mut s = Frag::bare(f.id, f.order, f.style.clone());
    s.content = f.content.clone();
    s.margin = f.margin;
    s.trimmed_margins = f.trimmed_margins;
    s.border = f.border;
    s.padding = f.padding;
    s.flex_order = f.flex_order;
    s.stacking_parent_order = f.stacking_parent_order;
    s.non_viewport_fixed = f.non_viewport_fixed;
    s.is_ib_rel_wrapper = f.is_ib_rel_wrapper;
    s.is_fieldset = f.is_fieldset;
    s.definite_height = f.definite_height;
    s.intrinsic_size = f.intrinsic_size;
    s.grid_area_size = f.grid_area_size;
    s.grid_tracks = f.grid_tracks.clone();
    s.inline_parent = f.inline_parent;
    s.fragment_index = f.fragment_index;
    s.fragment_count = f.fragment_count;
    s
}

fn cut_edge(f: &mut Frag<'_>, side: usize) {
    fn edge(e: &mut EdgeSizes, side: usize) -> &mut f32 {
        match side { 0 => &mut e.top, 1 => &mut e.right, 2 => &mut e.bottom, _ => &mut e.left }
    }
    *edge(&mut f.margin, side) = 0.0;
    *edge(&mut f.padding, side) = 0.0;
    let border = std::mem::take(edge(&mut f.border, side));
    if f.style.box_style.border_style[side] != BorderStyle::None || border != 0.0 {
        let bs = &mut Arc::make_mut(&mut f.style).box_style;
        *edge(&mut bs.border_width, side) = 0.0;
        bs.border_style[side] = BorderStyle::None;
    }
}

struct Slicer<'s> { cuts: &'s [f32], axis: Axis, discard: bool }

impl Slicer<'_> {
    // Returned positions are physical coordinates in the stitched row. Keeping
    // this frame of reference until attaching a child avoids nested offset drift.
    fn split<'a>(&self, mut f: Frag<'a>, origin: Point, start: f32, required: &[usize]) -> BTreeMap<usize, Frag<'a>> {
        let axis = self.axis;
        let extent = axis.block(f.size);
        let extent = if extent.is_finite() { extent.max(0.0) } else { 0.0 };
        let end = start + extent;
        let last = *self.cuts.last().unwrap();
        let col = |at| column_at(self.cuts, at);
        let first = col(start);
        let until = self.cuts[1..].partition_point(|b| *b < end).min(self.cuts.len()-2).max(first);
        let window = |k: usize| {
            let lo = if k == 0 { 0.0 } else { (self.cuts[k] - start).clamp(0.0, extent) };
            let hi = if k+2 == self.cuts.len() && !self.discard { extent } else { (self.cuts[k+1]-start).clamp(lo, extent) };
            (lo, hi)
        };
        let build = |k: usize| {
            let (lo, hi) = window(k);
            let mut s = shell(&f);
            s.pos = origin;
            shift(&mut s.pos, axis.offset(extent, lo, hi));
            s.size = f.size;
            if axis.vertical { s.size.width = hi-lo; } else { s.size.height = hi-lo; }
            s
        };
        let mut pieces = BTreeMap::new();
        if start < last || !self.discard || last == 0.0 {
            for k in first..=until { pieces.insert(k, build(k)); }
        }
        for &k in required { pieces.entry(k).or_insert_with(|| build(k)); }
        let mut needs = vec![Vec::new(); f.children.len()];
        for l in &f.lines {
            let at = start + axis.rect_start(f.size, l.rect);
            if self.discard && at >= last { continue }
            let k = col(at);
            for item in &l.items {
                let idx = match item {
                    FragItem::Text(t) => t.owner,
                    FragItem::InlineBox { child, .. } | FragItem::Atomic { child } => Some(*child),
                };
                if let Some(i) = idx {
                    if needs[i].last() != Some(&k) { needs[i].push(k); }
                }
            }
        }
        let mut indices = HashMap::new();
        let children = std::mem::take(&mut f.children);
        for (i,c) in children.into_iter().enumerate() {
            let child_start = start + axis.start(f.size, c.pos, c.size);
            let at = Point::new(origin.x+c.pos.x, origin.y+c.pos.y);
            for (k, mut child) in self.split(c, at, child_start, &needs[i]) {
                let parent = pieces.entry(k).or_insert_with(|| {
                    let mut p = shell(&f);
                    p.size = f.size;
                    if axis.vertical { p.size.width = 0.0; } else { p.size.height = 0.0; }
                    p.pos = origin;
                    let boundary = self.cuts[k]-start;
                    shift(&mut p.pos, axis.offset(extent, boundary, boundary));
                    p
                });
                child.pos.x -= parent.pos.x;
                child.pos.y -= parent.pos.y;
                child.inline_parent = child.inline_parent.and_then(|owner| indices.get(&(k,owner)).copied());
                indices.insert((k,i), parent.children.len());
                parent.children.push(child);
            }
        }

        for mut line in std::mem::take(&mut f.lines) {
            let at = start + axis.rect_start(f.size, line.rect);
            if self.discard && at >= last { continue }
            let k = col(at);
            let Some(s) = pieces.get_mut(&k) else { continue };
            let delta = Point::new(origin.x-s.pos.x, origin.y-s.pos.y);
            shift_rect(&mut line.rect, delta);
            line.baseline += delta.y;
            for item in &mut line.items {
                match item {
                    FragItem::Text(t) => {
                        t.owner = t.owner.and_then(|i| indices.get(&(k,i)).copied());
                        shift_rect(&mut t.rect, delta);
                    }
                    FragItem::InlineBox { child, rect } => {
                        *child = indices[&(k,*child)];
                        shift_rect(rect, delta);
                    }
                    FragItem::Atomic { child } => *child = indices[&(k,*child)],
                }
            }
            s.lines.push(line);
        }
        let slice_count = until-first+1;
        for (&k, s) in &mut pieces {
            let (lo, hi) = window(k);
            let pos = axis.offset(extent, lo, hi);
            let side = if axis.vertical { if axis.rl { 1 } else { 3 } } else { 0 };
            if k != first { cut_edge(s, side); }
            if k != until { cut_edge(s, (side+2)%4); }
            if slice_count > 1 {
                s.fragment_count = slice_count as u16;
                s.fragment_index = k.saturating_sub(first).min(slice_count-1) as u16;
            }
            let baseline = |v: Option<f32>| v.filter(|v| *v >= lo && *v <= hi).map(|v| v-lo);
            s.first_baseline = baseline(f.first_baseline);
            s.last_baseline = baseline(f.last_baseline);
            if !axis.vertical {
                let inflow = |c: &&Frag<'_>| !c.style.is_out_of_flow() && c.content != PaintContent::Inline;
                s.first_baseline = s.lines.first().map(|l| l.baseline)
                    .or_else(|| s.children.iter().filter(inflow).find_map(|c| c.first_baseline.map(|v| c.pos.y+v))).or(s.first_baseline);
                s.last_baseline = s.lines.last().map(|l| l.baseline)
                    .or_else(|| s.children.iter().rev().filter(inflow).find_map(|c| c.last_baseline.map(|v| c.pos.y+v))).or(s.last_baseline);
            }
            if k == first {
                s.marker = f.marker.take();
                s.marker_image = f.marker_image.take();
                s.grid_abspos = f.grid_abspos.take();
                s.mt = f.mt;
            }
            if k == until { s.mb = f.mb; }
            s.collapse_through = f.collapse_through;
            s.mb_has_clearance = f.mb_has_clearance;
            s.flow_height = if slice_count == 1 { f.flow_height } else { s.size.height };
            s.hung_inline_max_right = f.hung_inline_max_right.map(|v| v-pos.x);
        }
        // Table borders and nested multicol metadata use content-relative coordinates.
        for (r, rule) in f.collapsed_edges.into_iter().map(|r| (r,false)).chain(f.column_rules.into_iter().map(|r| (r,true))) {
            for (&k,s) in &mut pieces {
                if let Some(rect) = self.strip(r.rect, f.size, start, k, f.border, f.padding, s) {
                    let r = crate::paintable::CollapsedSeg { rect, ..r };
                    if rule { s.column_rules.push(r); } else { s.collapsed_edges.push(r); }
                }
            }
        }
        for r in f.column_boxes {
            for (&k,s) in &mut pieces {
                if let Some(rect) = self.strip(r, f.size, start, k, f.border, f.padding, s) { s.column_boxes.push(rect) }
            }
        }
        pieces
    }

    fn strip(&self, mut r: Rect, size: Size, start: f32, k: usize, border: EdgeSizes, pad: EdgeSizes, s: &Frag<'_>) -> Option<Rect> {
        shift_rect(&mut r, Point::new(border.left+pad.left, border.top+pad.top));
        let p = self.axis.rect_start(size,r);
        let lo = (self.cuts[k]-start).max(0.0);
        let hi = (self.cuts[k+1]-start).min(self.axis.block(size));
        let a = p.max(lo);
        let b = (p+self.axis.rect_extent(r)).min(hi);
        if b <= a { return None }
        let at = self.axis.offset(self.axis.block(size),a,b);
        let origin = self.axis.offset(self.axis.block(size),lo,hi);
        if self.axis.vertical { r.x = at.x-origin.x; r.width = b-a; }
        else { r.y = at.y-origin.y; r.height = b-a; }
        shift_rect(&mut r, Point::new(-s.border.left-s.padding.left,-s.border.top-s.padding.top));
        Some(r)
    }
}

pub(super) fn slice<'a>(flow: Frag<'a>, cuts: &[f32], axis: Axis, discard: bool) -> BTreeMap<usize, Frag<'a>> {
    Slicer { cuts, axis, discard }.split(flow, Point::ZERO, 0.0, &[])
}

/// The IFC measures along a logical horizontal line. Move line boxes, inline paint fragments,
/// glyphs and static anchors together into physical columns through the vertical BFC's own
/// measurement view and projection ([`crate::bfc_wm::column_lines`]).
pub(super) fn vertical_inline<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, f: &mut Frag<'a>, natural: bool) {
    let inline = (f.size.height-f.padding.vertical()-f.border.vertical()).max(0.0);
    let given = (!natural).then(|| (f.size.width-f.padding.horizontal()-f.border.horizontal()).max(0.0));
    let (block, first, last) = crate::bfc_wm::column_lines(ctx,b,f,inline,given);
    if natural { f.size.width = block+f.border.horizontal()+f.padding.horizontal(); }
    (f.first_baseline, f.last_baseline) = (first, last);
}

fn index_vertical<'a>(b: &'a BoxNode<'a>, map: &mut HashMap<u32,&'a BoxNode<'a>>) {
    map.insert(b.order,b);
    for c in &b.children { index_vertical(c,map); }
    for i in &b.inline {
        if let InlineItem::Atomic(c) | InlineItem::Float(c) = i { index_vertical(c,map); }
    }
}
fn visit_vertical<'a>(ctx: &mut Ctx, f: &mut Frag<'a>, map: &HashMap<u32,&'a BoxNode<'a>>) {
    if let Some(b) = map.get(&f.order) {
        if crate::multicol::is_multicol(b) { return }
        if b.inline_content && b.style.inherited.writing_mode().is_vertical() && f.content == PaintContent::Box {
            vertical_inline(ctx,b,f,false);
        }
    }
    for c in &mut f.children { visit_vertical(ctx,c,map); }
}

pub(super) fn vertical_subtree<'a>(ctx: &mut Ctx, node: &'a BoxNode<'a>, frag: &mut Frag<'a>) {
    let mut map = HashMap::new();
    index_vertical(node, &mut map);
    visit_vertical(ctx, frag, &map);
}

pub(super) fn vertical_descendants<'a>(ctx: &mut Ctx, nodes: &'a [BoxNode<'a>], flow: &mut Frag<'a>) {
    let mut map = HashMap::new();
    for b in nodes { index_vertical(b,&mut map); }
    for c in &mut flow.children { visit_vertical(ctx,c,&map); }
}

pub(super) fn baseline_carrier<'a>(style: Arc<ComputedStyle>, at: Point, value: f32) -> Frag<'a> {
    let mut f = Frag::bare(None,0,style);
    f.pos = at;
    f.lines.push(FragLine { rect: Rect::new(0.,value,0.,0.), avail:0., baseline:value, items:Vec::new(), soft_hyphens:Vec::new(),
        shaping: None, projection: None });
    f
}
