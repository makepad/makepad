#![forbid(unsafe_code)]
//! Line clamping in vertical writing modes (CSS Overflow 4 §5), split out of `bfc_wm`. A leaf
//! clamps its logical lines before they become columns. A container finds its clamp point in one
//! walk through its continuing descendants, in flow order, and cuts there in a second: the leaf
//! holding the point lays its lines out again under the kept count, so its block ellipsis is
//! placed before projection; later content is hidden, and each box on the way back up shrinks to
//! what it keeps.

use super::{handles, layout_vertical, shift_x, vertical_lines, Cb, Fill, Flow, VerticalLines};
use crate::bfc::{box_edges, clamp, min_max, Ctx, EPS};
use crate::box_tree::BoxNode;
use crate::line_clamp_prune::{continues_flow, hide_child_into, hide_ifc_overflow, shift_abs};
use crate::paintable::{Collapse, Frag, FragItem};
use makepad_web_css::{Float, LineClamp, WritingMode};
use makepad_web_types::{Point, Rect, Size};
use std::collections::HashMap;
use std::sync::Arc;

/// Where a container's clamp cuts one of its leaves: the lines kept, and the block ellipsis of the
/// last one when the clamp point follows it.
pub(super) struct LeafCut {
    pub keep: usize,
    pub ellipsis: Option<Arc<str>>,
}

/// The lines of the vertical leaf `b` at inline size `h`, clamped by its own clamp (an `auto` clamp
/// fills `limit`) or cut as its container's clamp directs. The clamp and its ellipsis run in
/// line-breaker coordinates: atoms take their logical rectangles and margins for the pass, and the
/// rectangles projected afterwards are where the ellipsis fitter left them; an atom it dropped
/// stays hidden, and the out-of-flow boxes it hoists keep its coordinates until projection.
pub(super) fn clamped_lines<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, h: f32, basis: Option<f32>, limit: f32,
    cut: Option<&LeafCut>, shared: Option<(&mut super::FloatContext, Point)>) -> Option<VerticalLines<'a>> {
    let own = crate::bfc::effective_clamp(&b.style.box_style);
    let enclosing_split = ctx.clamp.split_spaces;
    ctx.clamp.split_spaces = cut.is_some() || own.is_some();
    let lines = vertical_lines(ctx, b, h, basis, shared);
    ctx.clamp.split_spaces = enclosing_split;
    let mut lines = lines?;
    if cut.is_none() && own.is_none() { return Some(lines); }
    let ws = b.style.inherited.writing_space();
    let mut line_of = vec![Rect::ZERO; lines.children.len()];
    for l in &lines.lines {
        for item in &l.items {
            if let FragItem::Atomic { child } = item { line_of[*child] = l.rect; }
        }
    }
    let mut physical = Vec::with_capacity(lines.children.len());
    let mut holder = HashMap::new();
    for (i, (c, r)) in lines.children.iter_mut().zip(&lines.atoms).enumerate() {
        physical.push(c.margin);
        let Some(r) = *r else { continue };
        (c.pos, c.size) = (Point::new(r.x, r.y), Size::new(r.width, r.height));
        c.margin = crate::writing_flex_pos::line_margins(ws, c.margin);
        pending(c, (i, r), &mut holder);
    }
    if let Some(cut) = cut {
        cut_leaf(ctx, b, &mut lines, cut);
    } else if let Some(own) = own {
        let last_tabs = last_tabs(&lines);
        let mut inner = crate::bfc::Inner::empty();
        (inner.lines, inner.children, inner.abs, inner.height) = (lines.lines, lines.children, lines.abs, lines.extent);
        if let Some(extent) = crate::line_clamp::apply_line_clamp_tabbed(ctx, &mut inner, &b.style, h, &own, limit,
            Some(&last_tabs)) {
            inner.height = extent;
        }
        (lines.lines, lines.children, lines.abs, lines.extent) = (inner.lines, inner.children, inner.abs, inner.height);
    }
    let mut used = vec![false; lines.children.len()];
    for item in lines.lines.iter().flat_map(|l| &l.items) {
        if let FragItem::Atomic { child } = item { used[*child] = true; }
    }
    for (((c, r), used), margin) in lines.children.iter_mut().zip(&mut lines.atoms).zip(used).zip(physical) {
        if r.is_none() { continue; }
        *r = used.then(|| Rect::new(c.pos.x, c.pos.y, c.size.width, c.size.height));
        if used { (c.size, c.margin) = (Size::new(c.size.height, c.size.width), margin); }
    }
    for mut p in std::mem::take(&mut lines.abs) {
        let Some(&(i, r)) = holder.get(&p.b.order) else {
            lines.abs.push(p);
            continue;
        };
        // Hoisted from the hidden atom `i`, it was shifted by the atom's logical position.
        let at = lines.children[i].pos;
        shift_abs(&mut p, Point::new(-at.x, -at.y));
        lines.escaped.push((p, line_of[i], r));
    }
    Some(lines)
}

/// The index of each line's last run ending in a tab stop, from the lines' tab runs: a justified
/// block ellipsis expands only the separators after it.
fn last_tabs(lines: &VerticalLines<'_>) -> Vec<Option<usize>> {
    let mut last = vec![None; lines.lines.len()];
    for &(l, i) in lines.tabs.iter().flat_map(|tabs| tabs.keys()) {
        if let Some(slot) = last.get_mut(l) { *slot = (*slot).max(Some(i)); }
    }
    last
}

/// Records the atom (its index and logical rectangle) that holds each out-of-flow box pending in `f`.
fn pending(f: &Frag<'_>, atom: (usize, Rect), holder: &mut HashMap<u32, (usize, Rect)>) {
    for p in &f.abs { holder.insert(p.b.order, atom); }
    for c in &f.children { pending(c, atom, holder); }
}

/// Keeps `cut.keep` lines and ends the last with the ellipsis, as a line-count clamp does for a
/// leaf it passes through (`LineCut` in `line_clamp`); the ellipsis needs no content after it here.
fn cut_leaf<'a>(ctx: &mut Ctx, b: &BoxNode<'_>, lines: &mut VerticalLines<'a>, cut: &LeafCut) {
    let last_tabs = last_tabs(lines);
    let dropped = lines.lines.split_off(cut.keep.max(1).min(lines.lines.len()));
    let Some((line, preceding)) = lines.lines.split_last_mut() else { return };
    if let Some(ellipsis) = cut.ellipsis.as_deref().filter(|e| !e.is_empty()) {
        let last_tab = last_tabs.get(preceding.len()).copied().flatten();
        crate::line_ellipsis::block_ellipsize_tabbed(ctx, &b.style, line, &mut lines.children, &dropped, preceding,
            ellipsis, last_tab);
    }
    let bottom = line.rect.bottom();
    hide_ifc_overflow(&lines.lines, &mut lines.children, &mut lines.abs, Some(bottom));
    lines.extent = bottom;
}

/// Clamps a vertical container's flow (laid out in a content box `h` tall and, when definite, `w`
/// wide) to the lines `line_clamp` allows; an `auto` clamp fills `limit`. Hidden content hoists its
/// out-of-flow boxes into the flow, at the block offset of their position.
pub(super) fn clamp_flow<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, flow: &mut Flow<'a>, line_clamp: &LineClamp,
    limit: f32, h: f32, w: Option<f32>) {
    if line_clamp.lines.is_none() && flow.extent <= limit + EPS { return; }
    let mode = b.style.inherited.writing_mode();
    let rl = mode.is_block_rtl();
    let mut finder = Finder { left: line_clamp.lines.map(|n| n as usize), limit, next: 0, kept: None,
        ellipsis: None, cut: false, auto: b.style.box_style.line_clamp_auto(), mode, rl };
    finder.walk(&flow.children, b, &flow.offsets, 0.0, Collapse::default(), w);
    if !finder.cut { return; }
    let mut cutter = Cutter { kept: finder.kept, ellipsis: finder.ellipsis, next: 0, clamp: line_clamp, mode, rl };
    let mut boxes = in_flow(b);
    let mut last = None;
    for i in 0..flow.children.len() {
        let node = boxes.next().filter(|n| n.order == flow.children[i].order);
        let (off, width) = (flow.offsets[i], flow.children[i].size.width);
        match cutter.cut_child(ctx, &mut flow.children[i], node, h, w) {
            Cut::Hide => {
                // Placement resolves a flow offset to x; the hoisted positions are local to this child.
                let mut hoisted = Vec::new();
                hide_child_into(&mut flow.children[i], &mut hoisted);
                for p in hoisted {
                    flow.abs_offsets.push(off + if rl { width - p.static_pos.x } else { p.static_pos.x });
                    flow.abs.push(p);
                }
            }
            _ if flow.children[i].style.box_style.float == Float::None => last = Some(i),
            _ => {}
        }
    }
    flow.extent = last.map_or(0.0, |i| {
        let f = &flow.children[i];
        flow.offsets[i] + f.size.width + if rl { f.margin.left } else { f.margin.right }
    });
    flow.end = Collapse::default();
}

/// The in-flow children of `b`, which its flow lays out one fragment each, in order.
fn in_flow<'n, 'a>(b: &'n BoxNode<'a>) -> impl Iterator<Item = &'n BoxNode<'a>> {
    b.children.iter().filter(|c| !c.is_out_of_flow())
}

/// What one in-flow child is to the clamp: a leaf whose lines it counts, a container it walks
/// through, a box it keeps or hides whole (an independent or orthogonal formatting context), a
/// float, or an empty block.
enum Unit<'n, 'a> {
    Leaf(&'n BoxNode<'a>),
    Container(&'n BoxNode<'a>),
    Box,
    Float,
    Empty,
}

fn unit<'n, 'a>(c: &Frag<'_>, node: Option<&'n BoxNode<'a>>, mode: WritingMode) -> Unit<'n, 'a> {
    if c.style.box_style.float != Float::None { return Unit::Float; }
    let node = node.filter(|n| handles(n) && !crate::multicol::is_multicol(n) && continues_flow(c)
        && c.style.inherited.writing_mode() == mode);
    match node {
        Some(n) if n.inline_content && !c.lines.is_empty() => Unit::Leaf(n),
        Some(n) if !n.inline_content && !c.children.is_empty() => Unit::Container(n),
        Some(_) if c.size.width <= 0.0 => Unit::Empty,
        _ => Unit::Box,
    }
}

/// The block-axis distance of `c`'s border-box block-start edge from its parent `p`'s.
fn block_start(p: &Frag<'_>, c: &Frag<'_>, rl: bool) -> f32 {
    if rl { p.size.width - c.pos.x - c.size.width } else { c.pos.x }
}

/// What closes `c` after its content: the block-end padding and border, and the margins that
/// collapse with it (`child_tail` along the block axis). Also returns the margin outside `c`.
fn tail(c: &Frag<'_>, rl: bool, bp: f32, mb: Collapse) -> (f32, Collapse, Collapse) {
    let (p, b, m) = if rl { (c.padding.left, c.border.left, c.margin.left) } else { (c.padding.right, c.border.right, c.margin.right) };
    let outer = mb.join(Collapse::of(m));
    if p == 0.0 && b == 0.0 { (bp, outer, outer) } else { (bp + outer.value() + p + b, Collapse::default(), outer) }
}

/// Pass 1: numbers the clamp's units in flow order (each line of a leaf, each box) and finds the
/// last one kept, whether it takes the ellipsis, and whether any content follows it.
struct Finder {
    /// Lines a count clamp still keeps; `None` for `auto`.
    left: Option<usize>,
    limit: f32,
    next: usize,
    kept: Option<usize>,
    ellipsis: Option<usize>,
    cut: bool,
    /// A count clamp that is `auto` too also ends at the last unit that fits `limit`.
    auto: bool,
    mode: WritingMode,
    rl: bool,
}

impl Finder {
    /// Walks `kids` of `node`, each `bases[i]` from the clamp container's content block-start;
    /// `bp` and `mb` close the boxes around them, and `cb` is their widths' percentage basis.
    fn walk(&mut self, kids: &[Frag<'_>], node: &BoxNode<'_>, bases: &[f32], bp: f32, mb: Collapse, cb: Option<f32>) {
        let mut boxes = in_flow(node);
        for (c, &base) in kids.iter().zip(bases) {
            let n = boxes.next().filter(|n| n.order == c.order);
            if self.cut { return; }
            let (c_bp, c_mb, outer) = tail(c, self.rl, bp, mb);
            let u = unit(c, n, self.mode);
            let end = |width: f32| base + width + bp + outer.value();
            let mut whole = None;
            if let (None, Unit::Leaf(n) | Unit::Container(n)) = (self.left, &u) {
                // As the horizontal finder does: a continuing box that fits whole is kept whole,
                // without clamping inside its overflow, and one whose smallest border box cannot
                // fit is cut before.
                if end(c.size.width) <= self.limit + EPS {
                    whole = Some(std::mem::replace(&mut self.limit, f32::INFINITY));
                } else if end(min_box_width(c, n, cb)) > self.limit + EPS {
                    self.cut = true;
                    return;
                }
            }
            match u {
                Unit::Leaf(_) => {
                    for l in &c.lines {
                        let end = if self.rl { c.size.width - l.rect.x } else { l.rect.right() };
                        if !self.take(base + end + c_bp + c_mb.value(), true) { return; }
                    }
                }
                Unit::Container(n) if self.left != Some(0) => {
                    let bases: Vec<f32> = c.children.iter().map(|k| base + block_start(c, k, self.rl)).collect();
                    self.walk(&c.children, n, &bases, c_bp, c_mb, inner_basis(c, cb));
                }
                Unit::Container(_) | Unit::Box => {
                    if !self.take(end(c.size.width), false) { return; }
                }
                Unit::Float | Unit::Empty => {}
            }
            if let Some(limit) = whole { self.limit = limit; }
        }
    }

    /// Counts one unit ending `end` from the content block-start; false once it is past the clamp point.
    fn take(&mut self, end: f32, line: bool) -> bool {
        let tok = self.next;
        self.next += 1;
        let fits = match &mut self.left {
            Some(0) => false,
            Some(_) if self.auto && end > self.limit + EPS => false,
            Some(n) => {
                *n -= usize::from(line);
                true
            }
            None => end <= self.limit + EPS,
        };
        if fits {
            (self.kept, self.ellipsis) = (Some(tok), line.then_some(tok));
        } else {
            self.cut = true;
        }
        fits
    }
}

/// How the cut left one child.
enum Cut {
    Kept,
    Changed,
    Hide,
}

/// Pass 2: walks the same units, keeping those up to `kept`.
struct Cutter<'c> {
    kept: Option<usize>,
    ellipsis: Option<usize>,
    next: usize,
    clamp: &'c LineClamp,
    mode: WritingMode,
    rl: bool,
}

impl Cutter<'_> {
    /// True once every kept unit has been walked.
    fn past(&self) -> bool {
        self.kept.is_none_or(|k| self.next > k)
    }

    /// Cuts one child of a container whose content box is `h` tall and, when definite, `w` wide.
    fn cut_child<'a>(&mut self, ctx: &mut Ctx, c: &mut Frag<'a>, node: Option<&'a BoxNode<'a>>, h: f32, w: Option<f32>) -> Cut {
        match unit(c, node, self.mode) {
            Unit::Leaf(n) => {
                let first = self.next;
                self.next += c.lines.len();
                let keep = self.kept.map_or(0, |k| (k + 1).saturating_sub(first).min(c.lines.len()));
                let ellipsized = self.ellipsis.is_some_and(|t| (first..self.next).contains(&t));
                if keep == 0 { return Cut::Hide; }
                if keep == c.lines.len() && !ellipsized { return Cut::Kept; }
                let cut = LeafCut { keep, ellipsis: self.clamp.ellipsis.clone().filter(|_| ellipsized) };
                let (cb, e) = (Cb { w, h: Some(h), parallel: true }, box_edges(&n.style, h));
                let Some(mut g) = layout_vertical(ctx, n, cb, None, Fill::Forced(c.size.height), e, false, Some(&cut), None)
                else { return Cut::Kept };
                (g.pos, g.margin, g.trimmed_margins) = (c.pos, c.margin, c.trimmed_margins);
                *c = g;
                Cut::Changed
            }
            Unit::Container(_) | Unit::Box | Unit::Float | Unit::Empty if self.past() => Cut::Hide,
            Unit::Container(n) => if self.cut_nested(ctx, c, n, w) { Cut::Changed } else { Cut::Kept },
            Unit::Box => {
                self.next += 1;
                Cut::Kept
            }
            Unit::Float | Unit::Empty => Cut::Kept,
        }
    }

    /// Cuts inside a placed container `p` (its width's percentage basis `cb`), then shrinks it to its
    /// kept content. True when it changed.
    fn cut_nested<'a>(&mut self, ctx: &mut Ctx, p: &mut Frag<'a>, n: &'a BoxNode<'a>, cb: Option<f32>) -> bool {
        let h = (p.size.height - p.padding.vertical() - p.border.vertical()).max(0.0);
        let w = inner_basis(p, cb);
        let mut abs = std::mem::take(&mut p.abs);
        let mut boxes = in_flow(n);
        let (mut changed, mut hidden) = (false, vec![false; p.children.len()]);
        for (i, c) in p.children.iter_mut().enumerate() {
            let node = boxes.next().filter(|b| b.order == c.order);
            let old = c.size.width;
            match self.cut_child(ctx, c, node, h, w) {
                Cut::Kept => {}
                Cut::Changed => {
                    // A column keeps its block-start edge, which is on the right in vertical-rl.
                    if self.rl { c.pos.x += old - c.size.width; }
                    changed = true;
                }
                Cut::Hide => {
                    hide_child_into(c, &mut abs);
                    (changed, hidden[i]) = (true, true);
                }
            }
        }
        p.abs = abs;
        if changed { shrink(p, n, &hidden, self.rl, cb); }
        changed
    }
}

/// Shrinks a content-width container (its width's percentage basis `cb`) to the block end of its kept
/// in-flow children. In vertical-rl the block-start edge is on the right, so its content moves with it.
fn shrink(p: &mut Frag<'_>, n: &BoxNode<'_>, hidden: &[bool], rl: bool, cb: Option<f32>) {
    let bs = &p.style.box_style;
    let pb_w = p.padding.horizontal() + p.border.horizontal();
    if keeps_width(p, n, cb) { return; }
    let start = if rl { p.size.width - p.border.right - p.padding.right } else { p.border.left + p.padding.left };
    let extent = p.children.iter().zip(hidden).filter(|(c, &h)| !h && c.style.box_style.float == Float::None)
        .map(|(c, _)| if rl {
            start - c.pos.x + c.margin.left
        } else {
            c.pos.x + c.size.width + c.margin.right - start
        })
        .fold(0.0f32, f32::max);
    let (lo, hi) = min_max(&bs.limits.min_width, &bs.limits.max_width, cb, pb_w, bs.limits.box_sizing);
    let shrunk = (p.size.width - pb_w) - clamp(extent, lo, hi);
    if shrunk <= EPS { return; }
    p.size.width -= shrunk;
    if rl { shift_x(p, -shrunk); }
}

/// True when `c`'s `width` resolved during layout against the percentage basis `cb`, as the
/// vertical flow resolves it: a length, or `stretch` with a target (`stretch(40px)` needs no
/// basis). Any other value, and a percentage with no definite basis, behaved as `auto` (CSS
/// Sizing 3 §5.2.1, Sizing 4 §3.1).
fn width_resolved(c: &Frag<'_>, cb: Option<f32>) -> bool {
    let w = &c.style.box_style.width;
    crate::sizing_l4::stretch_target(w, cb).is_some() || w.resolve_opt(cb).is_some()
}

/// The percentage basis of `c`'s children: its content width when its own width resolved.
fn inner_basis(c: &Frag<'_>, cb: Option<f32>) -> Option<f32> {
    width_resolved(c, cb).then(|| (c.size.width - c.padding.horizontal() - c.border.horizontal()).max(0.0))
}

/// True when a cut leaves `c`'s width as laid out: a resolved or ratio-derived block size.
fn keeps_width(c: &Frag<'_>, n: &BoxNode<'_>, cb: Option<f32>) -> bool {
    let pb = [c.padding.horizontal() + c.border.horizontal(), c.padding.vertical() + c.border.vertical()];
    width_resolved(c, cb) || crate::sizing::contained_size_with_ratio(n, [None, None], pb, false)[0].is_some()
}

/// The smallest border-box width a cut can leave `c` (`min_box_height` along this block axis), its
/// minimum resolved against the basis `cb` it was laid out with.
fn min_box_width(c: &Frag<'_>, n: &BoxNode<'_>, cb: Option<f32>) -> f32 {
    if keeps_width(c, n, cb) { return c.size.width; }
    let bs = &c.style.box_style;
    let pb = c.padding.horizontal() + c.border.horizontal();
    min_max(&bs.limits.min_width, &bs.limits.max_width, cb, pb, bs.limits.box_sizing).0 + pb
}
