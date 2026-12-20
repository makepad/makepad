#![forbid(unsafe_code)]

//! Partition the measured fragment tree at row break positions. A slice keeps
//! its source's children, including the child indices named by its line items.
use crate::bfc::Ctx;
use crate::box_tree::{BoxNode, InlineItem};
use crate::multicol_balance::monolithic;
use crate::paintable::{Frag, FragItem, FragLine, PaintContent};
use makepad_web_css::{BoxStyle, BreakInside, ComputedStyle, Display, LengthOrAuto, Overflow};
use makepad_web_types::{BorderStyle, EdgeSizes, Point, Rect, Size};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

#[derive(Clone, Copy)]
pub(super) struct Axis { pub vertical: bool, pub rl: bool }

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Frame { Logical, Physical }

impl Axis {
    pub fn new(style: &ComputedStyle) -> Self {
        let mode = style.inherited.writing_mode();
        Self { vertical: mode.is_vertical(), rl: mode.is_block_rtl() }
    }
    pub fn size(self, inline: f32, block: f32) -> Size {
        if self.vertical { Size::new(block, inline) } else { Size::new(inline, block) }
    }
    pub fn block(self, s: Size) -> f32 { if self.vertical { s.width } else { s.height } }
    pub fn block_sizes(self, bs: &BoxStyle) -> (&LengthOrAuto, &LengthOrAuto, &LengthOrAuto) {
        if self.vertical { (&bs.width, &bs.limits.min_width, &bs.limits.max_width) }
        else { (&bs.height, &bs.limits.min_height, &bs.limits.max_height) }
    }
    pub fn definite(self, f: &Frag<'_>) -> bool {
        if self.vertical { !f.style.box_style.width.is_auto() } else { f.definite_height }
    }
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

    /// Map vertical geometry to the walker's frame (block progression down,
    /// inline positions increasing rightward), or back after the walk. Each
    /// parent supplies its own extent, including growth across column breaks.
    /// Keep the styles physical: the walker reads their block-axis properties.
    pub fn map_walk(self, f: &mut Frag<'_>, target: Frame) {
        if !self.vertical { return }
        let into = target == Frame::Logical;
        let extent = if into { f.size.width } else { f.size.height };
        let pb = |e: EdgeSizes| if into { e.horizontal() } else { e.vertical() };
        let content = (extent - pb(f.border) - pb(f.padding)).max(0.0);
        let turn = |r: &mut Rect, size: f32| {
            if self.rl && into { r.x = size - r.x - r.width; }
            *r = Rect::new(r.y, r.x, r.height, r.width);
            if self.rl && !into { r.x = size - r.x - r.width; }
        };
        for e in [&mut f.margin, &mut f.border, &mut f.padding] {
            if self.rl && into { std::mem::swap(&mut e.left, &mut e.right); }
            *e = EdgeSizes { top: e.left, right: e.bottom, bottom: e.right, left: e.top };
            if self.rl && !into { std::mem::swap(&mut e.left, &mut e.right); }
        }
        f.size = Size::new(f.size.height, f.size.width);
        for c in &mut f.children {
            let mut r = Rect::new(c.pos.x, c.pos.y, c.size.width, c.size.height);
            turn(&mut r, extent);
            c.pos = Point::new(r.x, r.y);
            self.map_walk(c, target);
        }
        for a in &mut f.abs {
            let mut r = Rect::new(a.static_pos.x, a.static_pos.y, 0., 0.);
            turn(&mut r, extent);
            a.static_pos = Point::new(r.x, r.y);
            if let Some(sa) = &mut a.static_align { turn(&mut sa.rect, extent); }
        }
        for line in &mut f.lines {
            turn(&mut line.rect, extent);
            if !into && line.projection.is_some() { line.baseline = line.rect.bottom(); }
            for item in &mut line.items {
                match item {
                    FragItem::Text(t) => turn(&mut t.rect, extent),
                    FragItem::InlineBox { rect, .. } => turn(rect, extent),
                    FragItem::Atomic { .. } => {}
                }
            }
        }
        for rule in &mut f.column_rules {
            turn(&mut rule.rect, content);
            rule.horizontal = !rule.horizontal;
        }
    }
}

pub(super) fn shift(p: &mut Point, by: Point) { p.x += by.x; p.y += by.y; }
pub(super) fn shift_rect(r: &mut Rect, by: Point) { r.x += by.x; r.y += by.y; }

/// Inline fragments travel with their line. Their own content (such as
/// overhanging ruby annotations) has no separate column breaks.
pub(super) fn line_children(f: &Frag<'_>) -> Vec<bool> {
    let mut in_line = vec![false; f.children.len()];
    for item in f.lines.iter().flat_map(|l| &l.items) {
        if let FragItem::InlineBox { child, .. } | FragItem::Atomic { child } = item { in_line[*child] = true }
    }
    in_line
}

pub(super) fn column_at(cuts: &[f32], at: f32) -> usize {
    cuts[1..cuts.len()-1].partition_point(|b| *b <= at)
}

/// `overflow: clip` in the block axis: nothing past the box's edge takes space
/// in the fragmented flow. (Scroll containers are unbreakable as a whole.)
pub(super) fn clips_block(f: &Frag<'_>, axis: Axis) -> bool {
    let bs = &f.style.box_style;
    (if axis.vertical { bs.overflow_x } else { bs.overflow_y }) == Overflow::Clip
}

pub(super) fn overflow_extent(f: &Frag<'_>, axis: Axis, start: f32, frame: Frame) -> f32 {
    let geometry = if frame == Frame::Physical { axis } else { Axis { vertical: false, rl: false } };
    let end = start + geometry.block(f.size);
    if clips_block(f, axis) { return end }
    f.children.iter().fold(end, |end, c| {
        end.max(overflow_extent(c, axis, start + geometry.start(f.size, c.pos, c.size), frame))
    })
}

/// How far the out-of-flow boxes in `f` reach from its block-start edge.
pub(super) fn positioned_extent(f: &Frag<'_>, axis: Axis, start: f32) -> f32 {
    if clips_block(f, axis) { return 0.0 }
    f.children.iter().fold(0.0, |end, c| {
        let at = start + axis.start(f.size, c.pos, c.size);
        end.max(if c.style.is_out_of_flow() { overflow_extent(c, axis, at, Frame::Physical) } else { positioned_extent(c, axis, at) })
    })
}

pub(super) fn shell<'a>(f: &Frag<'a>) -> Frag<'a> {
    let mut s = Frag::bare(f.id, f.order, f.style.clone());
    s.content = f.content.clone();
    s.margin = f.margin;
    s.trimmed_margins = f.trimmed_margins;
    s.border = f.border;
    s.padding = f.padding;
    s.flex_order = f.flex_order;
    s.stacking_parent_order = f.stacking_parent_order;
    s.non_viewport_fixed = f.non_viewport_fixed;
    s.anchor_scroll = f.anchor_scroll;
    s.is_ib_rel_wrapper = f.is_ib_rel_wrapper;
    s.is_fieldset = f.is_fieldset;
    s.is_legend = f.is_legend;
    s.definite_height = f.definite_height;
    s.intrinsic_size = f.intrinsic_size;
    s.grid_area_size = f.grid_area_size;
    s.grid_tracks = f.grid_tracks.clone();
    s.inline_parent = f.inline_parent;
    s.fragment_index = f.fragment_index;
    s.fragment_count = f.fragment_count;
    s.continuation_start = f.continuation_start;
    s
}

/// A resolved section contains its captured positioned descendants. Boxes
/// whose containing block was outside the section have already escaped.
fn repeat_box<'a>(f: &Frag<'a>) -> Frag<'a> {
    let mut copy = shell(f);
    copy.pos = f.pos;
    copy.size = f.size;
    copy.lines = f.lines.clone();
    copy.first_baseline = f.first_baseline;
    copy.last_baseline = f.last_baseline;
    copy.children = f.children.iter().map(repeat_box).collect();
    copy
}

fn cut_edge(f: &mut Frag<'_>, side: usize) {
    fn edge(e: &mut EdgeSizes, side: usize) -> &mut f32 {
        match side { 0 => &mut e.top, 1 => &mut e.right, 2 => &mut e.bottom, _ => &mut e.left }
    }
    *edge(&mut f.margin, side) = 0.0;
    // `box-decoration-break: clone` keeps the border and padding on every fragment.
    if f.style.box_style.clones_decorations() { return }
    *edge(&mut f.padding, side) = 0.0;
    let border = std::mem::take(edge(&mut f.border, side));
    if f.style.box_style.paint.border_style[side] != BorderStyle::None || border != 0.0 {
        let bs = &mut Arc::make_mut(&mut f.style).box_style;
        *edge(&mut bs.border_width, side) = 0.0;
        bs.paint_mut().border_style[side] = BorderStyle::None;
    }
}

struct Slicer<'s> {
    cuts: &'s [f32],
    axis: Axis,
    discard: bool,
    columns: &'s [f32],
    /// Boxes drawn above their column's top, by paint order, with that column's start.
    raised: HashMap<u32, f32>,
}

impl Slicer<'_> {
    /// The block size of the `k`th fragmentainer; those past the list are as tall as its last.
    fn column(&self, k: usize) -> f32 {
        self.columns.get(k).or(self.columns.last()).copied().unwrap_or(0.0)
    }

    // Returned positions are physical coordinates in the stitched row. Keeping
    // this frame of reference until attaching a child avoids nested offset drift.
    /// `floor` is the first column `f` can belong to, whatever its position says.
    fn split<'a>(&self, mut f: Frag<'a>, origin: Point, start: f32, floor: usize, required: &[usize],
        reserved: (f32, f32)) -> BTreeMap<usize, Frag<'a>> {
        let axis = self.axis;
        let extent = axis.block(f.size);
        let extent = if extent.is_finite() { extent.max(0.0) } else { 0.0 };
        let end = start + extent;
        let last = *self.cuts.last().unwrap();
        let floor = self.raised.get(&f.order).map_or(floor, |&top| column_at(self.cuts, top).max(floor));
        let col = |at| column_at(self.cuts, at).max(floor);
        let first = col(start);
        if f.keeps_column {
            f.pos = origin;
            return BTreeMap::from([(first, f)]);
        }
        // What overflows a monolithic box is not parted either: the box goes whole into the
        // column that holds it. One with no block size at a column's end stays there.
        if required.is_empty() && !f.children.is_empty() && monolithic(&f) {
            let mut k = first;
            if extent == 0.0 && k > 0 && start <= self.cuts[k] && overflow_extent(&f, axis, start, Frame::Physical) > start { k -= 1 }
            if end <= self.cuts[k+1] + 0.5 {
                f.pos = origin;
                return BTreeMap::from([(k, f)]);
            }
        }
        let until = self.cuts[1..].partition_point(|b| *b < end).min(self.cuts.len()-2).max(first);
        let window = |k: usize| {
            let lo = if k <= first { 0.0 } else { (self.cuts[k] + reserved.0 - start).clamp(0.0, extent) };
            let hi = if k+2 == self.cuts.len() && !self.discard { extent } else {
                let footer = if k < until { reserved.1 } else { 0.0 };
                (self.cuts[k+1] - footer - start).clamp(lo, extent)
            };
            (lo, hi)
        };
        // CSS Fragmentation 3 §5.4: an automatically sized in-flow box that continues past
        // a fragmentainer fills the rest of it, whatever pushed its content on early.
        let grows = !f.style.is_out_of_flow() && matches!(f.content, PaintContent::Box)
            && axis.block_sizes(&f.style.box_style).0.is_auto();
        let build = |k: usize| {
            let (lo, hi) = window(k);
            let hi = if grows && k < until { hi.max(self.cuts[k] + self.column(k) - reserved.1 - start) } else { hi };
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
        let mut children = std::mem::take(&mut f.children);
        // The walker reserved positions for repeated sections. Their space
        // separates slices of the body even when a section is transparent.
        let mut body = reserved;
        if f.style.box_style.display == Display::Table {
            let mut repeated = |group| {
                let mut sections = children.iter_mut().filter(|c| c.style.box_style.display == group);
                let Some(first) = sections.next() else { return 0.0 };
                let mut height = 0.0;
                for section in sections.filter(|c| c.order == first.order) {
                    height = axis.block(first.size);
                    section.children = first.children.iter().map(repeat_box).collect();
                }
                height
            };
            body.0 += repeated(Display::TableHeaderGroup);
            body.1 += repeated(Display::TableFooterGroup);
        }
        for (i,mut c) in children.into_iter().enumerate() {
            let child_start = start + axis.start(f.size, c.pos, c.size);
            if c.style.is_out_of_flow() { self.strut(&mut c, child_start, true); }
            let at = Point::new(origin.x+c.pos.x, origin.y+c.pos.y);
            let room = if c.style.is_out_of_flow() { (0.0, 0.0) }
                else if c.style.box_style.display == Display::TableRowGroup { body } else { reserved };
            for (k, mut child) in self.split(c, at, child_start, floor, &needs[i], room) {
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
        let split_flow = pieces.len() > 1;
        let start_border = if !axis.vertical { f.border.top } else if axis.rl { f.border.right } else { f.border.left };
        let mut consumed = 0.0f32;
        for (&k, s) in &mut pieces {
            let (lo, hi) = window(k);
            let pos = axis.offset(extent, lo, hi);
            let side = if axis.vertical { if axis.rl { 1 } else { 3 } } else { 0 };
            if k != first { cut_edge(s, side); }
            if k != until { cut_edge(s, (side+2)%4); }
            // Overflow can continue past a definite block size in empty shells.
            // Keep the distance to their column, including any intervening gap
            // in the flow, but never the physical gap between columns.
            if k > first && s.content == PaintContent::Box {
                let offset = if reserved != (0.0, 0.0) && k <= until { consumed } else { consumed.max(self.cuts[k] - start) };
                s.continuation_start += (offset - start_border).max(0.);
            }
            consumed += axis.block(s.size);
            if slice_count > 1 {
                s.fragment_count = slice_count.min(crate::multicol::MAX_COLUMNS) as u16;
                s.fragment_index = k.saturating_sub(first).min(s.fragment_count as usize - 1) as u16;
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
                s.marker_leading = f.marker_leading;
                s.marker_image = f.marker_image.take();
                s.grid_abspos = f.grid_abspos.take();
                s.mt = f.mt;
            }
            if k == until { s.mb = f.mb; }
            s.collapse_through = f.collapse_through;
            s.mb_has_clearance = f.mb_has_clearance;
            // Descendants in later columns contribute their own overflow. The
            // unsplit flow height would repeat it in every overflow-only shell.
            s.flow_height = if split_flow { s.size.height } else { f.flow_height };
            s.hung_inline_max_right = f.hung_inline_max_right.map(|v| v-pos.x);
        }
        // Table borders and nested multicol metadata use content-relative coordinates.
        let caps = if !axis.vertical && slice_count > 1 && !f.column_rules.is_empty() {
            f.style.gap_decorations().map(|d| {
                let a = usize::from(f.style.inherited.writing_mode().is_vertical());
                [0, 1].map(|i| d.axes[a].insets[i].as_ref().map_or(0., |lp| lp.resolve(0.)))
            })
        } else { None };
        let bounds = |mut strip: Rect| {
            shift_rect(&mut strip, Point::new(f.border.left+f.padding.left, f.border.top+f.padding.top));
            let top = start + axis.rect_start(f.size,strip);
            (top, top + axis.rect_extent(strip))
        };
        for (r, rule) in f.collapsed_edges.into_iter().map(|r| (r,false)).chain(f.column_rules.into_iter().map(|r| (r,true))) {
            let (top, bottom) = bounds(r.rect);
            if bottom <= top { continue }
            for (&k,s) in pieces.range_mut(col(top)..=col(bottom)) {
                if let Some(mut rect) = self.strip(r.rect, f.size, start, k, f.border, f.padding, s) {
                    // Cutting a rule creates a new cap on either side of the break.
                    if let Some([a,b]) = caps.filter(|_| rule && !r.horizontal) {
                        if top < self.cuts[k] { rect.y += a; rect.height -= a; }
                        if bottom > self.cuts[k+1] { rect.height -= b; }
                        if rect.height <= 0. { continue; }
                    }
                    let r = crate::paintable::CollapsedSeg { rect, ..r };
                    if rule { s.column_rules.push(r); } else { s.collapsed_edges.push(r); }
                }
            }
        }
        for r in f.column_boxes {
            let (top, bottom) = bounds(r);
            if bottom <= top { continue }
            for (&k,s) in pieces.range_mut(col(top)..=col(bottom)) {
                if let Some(rect) = self.strip(r, f.size, start, k, f.border, f.padding, s) { s.column_boxes.push(rect) }
            }
        }
        pieces
    }

    /// CSS Fragmentation 3 §4: an out-of-flow box fragments on its own. A line or an
    /// unbreakable box in it that straddles a column boundary, yet fits a column, moves to
    /// the next column with everything after it; an automatically sized box grows by the
    /// space that adds. Returns the growth. Flows whose block axis runs left skip this.
    ///
    /// There is no break before the content the box starts with (`leads`): that stays and
    /// overflows its column, and what follows it starts the next one.
    fn strut(&self, f: &mut Frag<'_>, start: f32, leads: bool) -> f32 {
        let axis = self.axis;
        if axis.vertical && axis.rl { return 0.0 }
        let mut moved = vec![false; f.children.len()];
        let mut delta = 0.0;
        let edge = if axis.vertical { f.border.left + f.padding.left } else { f.border.top + f.padding.top };
        // Where the column after content that stayed and overflowed starts.
        let mut resume = None;
        for (n, (at, child, i)) in self.flow_items(f).into_iter().enumerate() {
            let resumed = resume.is_some();
            if let Some(next) = resume.take() { delta += next - (start + at + delta) }
            let leads = leads && n == 0 && at <= edge + 0.5;
            let p = start + at + delta;
            let size = match child {
                None => Some(axis.rect_extent(f.lines[i].rect)),
                Some(c) => self.leading(&f.children[c]),
            };
            let k = column_at(self.cuts, p);
            if let Some(size) = size.filter(|size| k + 2 < self.cuts.len() && p + size > self.cuts[k+1] + 0.5) {
                // So does monolithic content taller than the column it resumes in.
                if (leads || resumed && size > self.column(k)) && child.is_some_and(|c| monolithic(&f.children[c])) {
                    f.children[child.unwrap_or_default()].keeps_column = true;
                    resume = Some(self.cuts[k+1]);
                } else if !(leads && child.is_some_and(|c| starts_monolithic(&f.children[c])))
                    && p > self.cuts[k] && size <= self.column(k) {
                    delta += self.cuts[k+1] - p;
                }
            }
            let mut grow = 0.0;
            match child {
                Some(c) => {
                    let c = &mut f.children[c];
                    *if axis.vertical { &mut c.pos.x } else { &mut c.pos.y } += delta;
                    if !unbreakable(c) { grow = self.strut(c, start + at + delta, leads) }
                }
                None if delta != 0.0 => {
                    let line = &mut f.lines[i];
                    let along = |r: &mut Rect| *if axis.vertical { &mut r.x } else { &mut r.y } += delta;
                    along(&mut line.rect);
                    if !axis.vertical { line.baseline += delta }
                    for item in &mut line.items {
                        let child = match item {
                            FragItem::Text(t) => { along(&mut t.rect); continue }
                            FragItem::InlineBox { child, rect } => { along(rect); *child }
                            FragItem::Atomic { child } => *child,
                        };
                        if !std::mem::replace(&mut moved[child], true) {
                            let c = &mut f.children[child];
                            *if axis.vertical { &mut c.pos.x } else { &mut c.pos.y } += delta;
                        }
                    }
                }
                None => {}
            }
            delta += grow;
        }
        let auto = axis.block_sizes(&f.style.box_style).0.is_auto();
        // A positioned box whose last content stayed in its column and overflows it ends with
        // that column: what overflowed counts as laid out there.
        if let Some(column_end) = resume.filter(|_| auto && f.style.is_out_of_flow()) {
            let used = (column_end - start).max(0.0);
            if used < axis.block(f.size) {
                if axis.vertical { f.size.width = used } else { f.size.height = used }
                return 0.0;
            }
        }
        if delta <= 0.0 || !auto { return 0.0 }
        if axis.vertical { f.size.width += delta } else { f.size.height += delta }
        delta
    }

    /// The lines and block-level in-flow children of `f` in block order, as
    /// `(start, child, index)`; `child` is `None` for line `index`.
    fn flow_items(&self, f: &Frag<'_>) -> Vec<(f32, Option<usize>, usize)> {
        let axis = self.axis;
        let in_line = line_children(f);
        let mut items: Vec<_> = f.lines.iter().enumerate().map(|(i, l)| (axis.rect_start(f.size, l.rect), None, i)).collect();
        items.extend(f.children.iter().enumerate().filter(|(i, c)| !in_line[*i] && !c.style.is_out_of_flow())
            .map(|(i, c)| (axis.start(f.size, c.pos, c.size), Some(i), i)));
        items.sort_by(|a, b| a.0.total_cmp(&b.0));
        items
    }

    /// The extent from the block-start edge of `f` that cannot break: all of an
    /// unbreakable box, or the run down to the end of its first line when no gap at its
    /// content edge offers a break (CSS Fragmentation 3 §4.1, class C).
    fn leading(&self, f: &Frag<'_>) -> Option<f32> {
        if unbreakable(f) { return Some(self.axis.block(f.size)) }
        let edge = if self.axis.vertical { f.border.left + f.padding.left } else { f.border.top + f.padding.top };
        let &(at, child, i) = self.flow_items(f).first()?;
        if at > edge { return None }
        match child {
            None => Some(at + self.axis.rect_extent(f.lines[i].rect)),
            Some(c) => self.leading(&f.children[c]).map(|l| at + l),
        }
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

/// Whether the first content of `f` is monolithic.
pub(super) fn starts_monolithic(f: &Frag<'_>) -> bool {
    monolithic(f) || (f.lines.is_empty()
        && f.children.iter().find(|c| !c.style.is_out_of_flow()).is_some_and(starts_monolithic))
}

fn unbreakable(f: &Frag<'_>) -> bool {
    monolithic(f) || f.style.box_style.multicol()
        .is_some_and(|m| matches!(m.break_inside, BreakInside::Avoid | BreakInside::AvoidColumn))
}

/// `columns` are the fragmentainers' block sizes.
pub(super) fn slice<'a>(flow: Frag<'a>, cuts: &[f32], axis: Axis, discard: bool, columns: &[f32], raised: &[(u32, f32)]) -> BTreeMap<usize, Frag<'a>> {
    Slicer { cuts, axis, discard, columns, raised: raised.iter().copied().collect() }.split(flow, Point::ZERO, 0.0, 0, &[], (0.0, 0.0))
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
