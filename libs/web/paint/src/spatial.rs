//! Spatial acceleration for `PaintableTree`: precomputed stacking order,
//! conservative visual subtree bounds, and 1D Y-interval BVHs.
#![forbid(unsafe_code)]

use crate::effects::{filter_bounds, filter_ops, node_paint_transform};
use crate::painter::overflow_clip;
use crate::stacking::{
    compute_paint_order, is_context, is_flex_or_grid, is_float, is_hoisted, is_viewport_fixed, z_of,
};
use makepad_web_css::{ComputedStyle, Display, Position, PropId};
use makepad_web_layout::{LineItem, PaintContent, PaintNode, PaintableTree};
use makepad_web_types::{Point, Rect};
use std::collections::HashMap;

/// Minimum children/lines/hoisted entries before building a 1D Y-interval BVH.
const BVH_THRESHOLD: usize = 32;
/// Entries stored per BVH leaf (visited linearly in exact paint order).
const BVH_LEAF: usize = 16;

pub(crate) const FLAG_FIXED: u8 = 1 << 0;
pub(crate) const FLAG_STICKY: u8 = 1 << 1;
pub(crate) const FLAG_FIXED_BG: u8 = 1 << 2;
pub(crate) const FLAG_FIXED_SUBTREE: u8 = 1 << 3;
pub(crate) const FLAG_STICKY_SUBTREE: u8 = 1 << 4;
pub(crate) const FLAG_FIXED_BG_SUBTREE: u8 = 1 << 5;
pub(crate) const FLAG_FLOAT_SUBTREE: u8 = 1 << 6;
pub(crate) const FLAG_SCROLL_SUBTREE: u8 = 1 << 7;

/// Axis-aligned bounding box in `(x0, y0, x1, y1)` form; empty when `x1 < x0 || y1 < y0`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Bounds {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Bounds {
    pub(crate) const EMPTY: Self = Self {
        x0: f32::INFINITY,
        y0: f32::INFINITY,
        x1: f32::NEG_INFINITY,
        y1: f32::NEG_INFINITY,
    };

    pub(crate) const UNBOUNDED: Self = Self {
        x0: f32::NEG_INFINITY,
        y0: f32::NEG_INFINITY,
        x1: f32::INFINITY,
        y1: f32::INFINITY,
    };

    #[inline]
    pub(crate) fn is_empty(self) -> bool {
        !(self.x0 <= self.x1 && self.y0 <= self.y1)
    }

    #[inline]
    pub(crate) fn from_rect(r: Rect) -> Self {
        if !(r.x.is_finite() && r.y.is_finite() && r.width.is_finite() && r.height.is_finite()) {
            return Self::UNBOUNDED;
        }
        if r.width < 0.0 || r.height < 0.0 {
            return Self::EMPTY;
        }
        Self { x0: r.x, y0: r.y, x1: r.x + r.width, y1: r.y + r.height }
    }

    #[inline]
    pub(crate) fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    #[inline]
    pub(crate) fn expand(self, pad: f32) -> Self {
        if self.is_empty() {
            return self;
        }
        Self { x0: self.x0 - pad, y0: self.y0 - pad, x1: self.x1 + pad, y1: self.y1 + pad }
    }

    #[inline]
    pub(crate) fn intersect(self, other: Self) -> Self {
        if self.is_empty() || other.is_empty() {
            return Self::EMPTY;
        }
        let x0 = self.x0.max(other.x0);
        let y0 = self.y0.max(other.y0);
        let x1 = self.x1.min(other.x1);
        let y1 = self.y1.min(other.y1);
        if x1 < x0 || y1 < y0 { Self::EMPTY } else { Self { x0, y0, x1, y1 } }
    }

    #[inline]
    pub(crate) fn contains_point(self, p: Point) -> bool {
        !self.is_empty() && p.x >= self.x0 && p.x <= self.x1 && p.y >= self.y0 && p.y <= self.y1
    }

    pub(crate) fn map_affine(self, m: [f32; 6]) -> Self {
        if self.is_empty() {
            return Self::EMPTY;
        }
        if !(self.x0.is_finite() && self.y0.is_finite() && self.x1.is_finite() && self.y1.is_finite()) {
            return Self::UNBOUNDED;
        }
        let pts = [
            makepad_web_css::map_point(m, Point::new(self.x0, self.y0)),
            makepad_web_css::map_point(m, Point::new(self.x1, self.y0)),
            makepad_web_css::map_point(m, Point::new(self.x1, self.y1)),
            makepad_web_css::map_point(m, Point::new(self.x0, self.y1)),
        ];
        let mut out = Self::EMPTY;
        for p in pts {
            if !p.x.is_finite() || !p.y.is_finite() {
                return Self::UNBOUNDED;
            }
            out.x0 = out.x0.min(p.x);
            out.y0 = out.y0.min(p.y);
            out.x1 = out.x1.max(p.x);
            out.y1 = out.y1.max(p.y);
        }
        out
    }

    #[inline]
    pub(crate) fn to_rect(self) -> Rect {
        if self.is_empty() {
            Rect::ZERO
        } else {
            Rect::new(self.x0, self.y0, (self.x1 - self.x0).max(0.0), (self.y1 - self.y0).max(0.0))
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct BvhNode {
    min_y: f32,
    max_y: f32,
    start: u32,
    end: u32,
    /// `0` for leaves; otherwise index of the right child (left child is `idx + 1`).
    right: u32,
}

/// Flat pre-order binary 1D Y-interval BVH over a paint-order slice `[0..count)`.
/// Queries visit all intersecting indices in exact ascending (paint) order.
#[derive(Clone, Debug)]
pub(crate) struct IntervalBvh {
    nodes: Vec<BvhNode>,
}

impl IntervalBvh {
    pub(crate) fn build(ranges: &[(f32, f32)]) -> Option<Self> {
        if ranges.len() < BVH_THRESHOLD {
            return None;
        }
        let cap = (ranges.len() / BVH_LEAF + 1) * 2 + 2;
        let mut nodes = Vec::with_capacity(cap);
        Self::build_node(ranges, 0, ranges.len(), &mut nodes);
        Some(Self { nodes })
    }

    fn build_node(ranges: &[(f32, f32)], start: usize, end: usize, nodes: &mut Vec<BvhNode>) -> (f32, f32) {
        let idx = nodes.len();
        nodes.push(BvhNode { min_y: f32::INFINITY, max_y: f32::NEG_INFINITY, start: start as u32, end: end as u32, right: 0 });
        if end - start <= BVH_LEAF {
            let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
            for &(y0, y1) in &ranges[start..end] {
                if y0 <= y1 {
                    lo = lo.min(y0);
                    hi = hi.max(y1);
                }
            }
            nodes[idx].min_y = lo;
            nodes[idx].max_y = hi;
            return (lo, hi);
        }
        let mid = start + (end - start) / 2;
        let (l0, l1) = Self::build_node(ranges, start, mid, nodes);
        let right = nodes.len() as u32;
        let (r0, r1) = Self::build_node(ranges, mid, end, nodes);
        let (lo, hi) = (l0.min(r0), l1.max(r1));
        nodes[idx].min_y = lo;
        nodes[idx].max_y = hi;
        nodes[idx].right = right;
        (lo, hi)
    }

    #[inline]
    pub(crate) fn visit_y(&self, y0: f32, y1: f32, mut f: impl FnMut(usize)) {
        if !self.nodes.is_empty() {
            self.visit_rec(0, y0, y1, &mut f);
        }
    }

    fn visit_rec(&self, idx: usize, y0: f32, y1: f32, f: &mut impl FnMut(usize)) {
        let node = self.nodes[idx];
        if !(node.min_y <= node.max_y) || node.max_y < y0 || node.min_y > y1 {
            return;
        }
        if node.right == 0 {
            for i in node.start..node.end {
                f(i as usize);
            }
            return;
        }
        self.visit_rec(idx + 1, y0, y1, f);
        self.visit_rec(node.right as usize, y0, y1, f);
    }
}

/// Precomputed hoisted children of a stacking context in exact z + paint order.
#[derive(Clone, Debug)]
pub(crate) struct StackingEntry {
    pub hoisted: Vec<usize>,
    /// Conservative bounds of each hoisted entry in this stacking context's coordinate space.
    pub hoisted_bounds: Vec<Bounds>,
    /// Index where non-negative z-index entries begin (`hoisted[..split]` have `z < 0`).
    pub split: usize,
    pub hoisted_blends: bool,
    pub neg_bvh: Option<IntervalBvh>,
    pub pos_bvh: Option<IntervalBvh>,
}

/// Cached spatial and stacking acceleration structure for a `PaintableTree`.
/// Built once after layout in O(N), then reused across scroll frames and hit tests.
#[derive(Clone, Debug)]
pub struct PaintIndex {
    pub(crate) node_count: usize,
    pub(crate) reparented: HashMap<usize, Vec<usize>>,
    pub(crate) backdrop_descendant: Vec<bool>,
    pub(crate) flags: Vec<u8>,
    pub(crate) own_bounds: Vec<Bounds>,
    pub(crate) subtree_bounds: Vec<Bounds>,
    pub(crate) child_bvh: HashMap<usize, IntervalBvh>,
    pub(crate) line_bvh: HashMap<usize, IntervalBvh>,
    pub(crate) flex_order: HashMap<usize, Vec<usize>>,
    pub(crate) stacking: HashMap<usize, StackingEntry>,
    pub has_any_fixed: bool,
    pub has_any_sticky: bool,
    pub has_any_fixed_bg: bool,
    pub has_any_inner_scroll: bool,
    /// A box paints as a plane of a 3D rendering context: windowed painting and indexed hit
    /// testing defer to the full walks.
    pub(crate) has_3d: bool,
}

pub(crate) fn node_clips_overflow(i: usize, n: &PaintNode) -> bool {
    i != 0
        && n.style.box_style.clips_overflow()
        && !matches!(n.content, PaintContent::Form(_) | PaintContent::Inline)
        && !matches!(
            n.style.box_style.display,
            Display::TableRow
                | Display::TableRowGroup
                | Display::TableHeaderGroup
                | Display::TableFooterGroup
                | Display::TableColumn
                | Display::TableColumnGroup
        )
}

pub(crate) fn has_fixed_bg(n: &PaintNode) -> bool {
    let bs = &n.style.box_style;
    bs.has_background_image()
        && bs
            .ext
            .as_deref()
            .and_then(|e| e.extra(PropId::BackgroundAttachment))
            .is_some_and(|raw| raw.contains("fixed"))
}

fn text_shadow_reach(style: &ComputedStyle) -> (f32, f32, f32, f32) {
    let (mut l, mut t, mut r, mut b) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for s in style.inherited.text_shadow.iter() {
        let blur = s.blur.max(0.0) * 1.5 + 1.0;
        l = l.min(s.x - blur);
        t = t.min(s.y - blur);
        r = r.max(s.x + blur);
        b = b.max(s.y + blur);
    }
    (l, t, r, b)
}

fn text_run_bounds(tree: &PaintableTree, t: &makepad_web_layout::TextFragment) -> Bounds {
    let em = tree.fragment_font(t).size_px.max(1.0);
    let mut b = Bounds::from_rect(Rect::new(
        t.rect.x - em,
        t.rect.y - em,
        t.rect.width + em * 2.0,
        t.rect.height.max(em) + em * 2.0,
    ));
    let (sl, st, sr, sb) = text_shadow_reach(&tree.nodes[t.owner].style);
    if sl != 0.0 || st != 0.0 || sr != 0.0 || sb != 0.0 {
        b = Bounds { x0: b.x0 + sl, y0: b.y0 + st, x1: b.x1 + sr, y1: b.y1 + sb };
    }
    if t.decoration.underline || t.decoration.overline || t.decoration.line_through {
        let auto = (em / 16.0).max(1.0);
        let thick = t.decoration.thickness.unwrap_or(auto).max(0.0);
        let off = t.decoration.underline_offset.unwrap_or(auto);
        b.y0 = b.y0.min(t.rect.y + off.min(0.0) - thick * 3.0);
        b.y1 = b.y1.max(t.rect.bottom() + off.max(0.0) + thick * 4.0);
    }
    b
}

fn compute_own_bounds(tree: &PaintableTree, i: usize) -> Bounds {
    let n = &tree.nodes[i];
    let bs = &n.style.box_style;
    let mut b = if n.border_box.width > 0.0 || n.border_box.height > 0.0 {
        Bounds::from_rect(n.border_box)
    } else {
        Bounds::EMPTY
    };
    for s in &bs.box_shadow {
        if !s.inset {
            let reach = s.spread.max(0.0) + s.blur.max(0.0) * 1.5 + 2.0;
            let sr = Rect::new(
                n.border_box.x + s.offset_x - reach,
                n.border_box.y + s.offset_y - reach,
                n.border_box.width + reach * 2.0,
                n.border_box.height + reach * 2.0,
            );
            b = b.union(Bounds::from_rect(sr));
        }
    }
    if crate::background::has_outline(&n.style) {
        let outset = (bs.outline_offset + bs.outline_width).max(0.0) + 1.0;
        let or = Rect::new(
            n.border_box.x - outset,
            n.border_box.y - outset,
            n.border_box.width + outset * 2.0,
            n.border_box.height + outset * 2.0,
        );
        b = b.union(Bounds::from_rect(or));
    }
    if let Some(m) = &n.marker {
        b = b.union(text_run_bounds(tree, m));
    }
    for edge in &n.collapsed_edges {
        b = b.union(Bounds::from_rect(edge.rect).expand(2.0));
    }
    for line in &n.lines {
        b = b.union(Bounds::from_rect(line.rect));
        for item in &line.items {
            match item {
                LineItem::Text(t) => b = b.union(text_run_bounds(tree, t)),
                LineItem::InlineBox { node, rect } => {
                    let ib = &tree.nodes[*node];
                    let ib_bs = &ib.style.box_style;
                    b = b.union(Bounds::from_rect(*rect));
                    for s in &ib_bs.box_shadow {
                        if !s.inset {
                            let reach = s.spread.max(0.0) + s.blur.max(0.0) * 1.5 + 2.0;
                            b = b.union(Bounds::from_rect(Rect::new(
                                rect.x + s.offset_x - reach,
                                rect.y + s.offset_y - reach,
                                rect.width + reach * 2.0,
                                rect.height + reach * 2.0,
                            )));
                        }
                    }
                    if crate::background::has_outline(&ib.style) {
                        let outset = (ib_bs.outline_offset + ib_bs.outline_width).max(0.0) + 1.0;
                        b = b.union(Bounds::from_rect(*rect).expand(outset));
                    }
                }
                LineItem::Atomic { .. } => {}
            }
        }
    }
    b
}

/// Conservative containing-block travel box for a `position: sticky` node.
/// Returns `None` if nested inside another sticky box (conservative fallback).
fn sticky_travel_containing(tree: &PaintableTree, i: usize) -> Option<Rect> {
    let n = &tree.nodes[i];
    let mut parent = n.parent?;
    // Check for nested sticky ancestors; keep them unbounded conservatively.
    let mut anc = Some(parent);
    let mut scrollport = None;
    while let Some(a) = anc {
        let an = &tree.nodes[a];
        let bs = &an.style.box_style;
        if a != 0 && bs.is_scroll_container() {
            scrollport = Some(a);
            break;
        }
        if is_viewport_fixed(tree, a) {
            break;
        }
        if bs.position == Position::Sticky && an.parent.is_some() {
            return None;
        }
        anc = an.parent;
    }
    while (tree.nodes[parent].id.is_none() || tree.nodes[parent].is_ib_wrapper())
        && tree.nodes[parent].content == PaintContent::Box
        && tree.nodes[parent].style.box_style.display == Display::Block
        && matches!(
            tree.nodes[parent].style.box_style.position,
            Position::Static | Position::Relative | Position::Sticky
        )
    {
        let Some(p) = tree.nodes[parent].parent else { break };
        parent = p;
    }
    let table = match n.style.box_style.display {
        Display::TableCell
        | Display::TableRow
        | Display::TableRowGroup
        | Display::TableHeaderGroup
        | Display::TableFooterGroup => std::iter::successors(Some(parent), |&a| tree.nodes[a].parent)
            .find(|&a| matches!(tree.nodes[a].style.box_style.display, Display::Table | Display::InlineTable)),
        _ => None,
    };
    if let Some(t) = table {
        return Some(tree.nodes[t].border_box);
    }
    let cb = &tree.nodes[parent];
    if Some(parent) == scrollport {
        let u = Bounds::from_rect(cb.content_box).union(Bounds::from_rect(cb.overflow_rect));
        Some(u.to_rect())
    } else {
        Some(cb.content_box)
    }
}

fn expand_sticky_bounds(tree: &PaintableTree, i: usize, b: Bounds) -> Bounds {
    let Some(containing) = sticky_travel_containing(tree, i) else {
        return Bounds::UNBOUNDED;
    };
    let box_r = tree.nodes[i].border_box;
    let dx_lo = (containing.x - box_r.x).min(0.0);
    let dx_hi = (containing.right() - box_r.right()).max(0.0);
    let dy_lo = (containing.y - box_r.y).min(0.0);
    let dy_hi = (containing.bottom() - box_r.bottom()).max(0.0);
    if b.is_empty() {
        return Bounds::from_rect(containing);
    }
    Bounds { x0: b.x0 + dx_lo, y0: b.y0 + dy_lo, x1: b.x1 + dx_hi, y1: b.y1 + dy_hi }
}

fn collect_hoisted(tree: &PaintableTree, i: usize, out: &mut Vec<usize>) {
    for &c in &tree.nodes[i].children {
        if tree.nodes[c].stacking_parent.is_some() {
            continue;
        }
        if is_hoisted(tree, c) {
            out.push(c);
        }
        if !is_context(tree, c) {
            collect_hoisted(tree, c, out);
        }
    }
}

/// Bounds of hoisted box `c` as seen by its enclosing stacking context `sc`,
/// accounting for any intermediate scroll container clipping `c`.
fn hoisted_bounds_in_sc(tree: &PaintableTree, sc: usize, c: usize, subtree_bounds: &[Bounds], flags: &[u8]) -> Bounds {
    if (flags[c] & FLAG_FIXED_SUBTREE) != 0 {
        return Bounds::UNBOUNDED;
    }
    let mut b = subtree_bounds[c];
    let mut cur = c;
    while let Some(a) = tree.nodes[cur].parent {
        if a == sc {
            break;
        }
        if tree.nodes[cur].stacking_parent == Some(sc) {
            break;
        }
        let an = &tree.nodes[a];
        if node_clips_overflow(a, an) {
            let clip = Bounds::from_rect(overflow_clip(an).0);
            if an.style.box_style.is_scroll_container() {
                // Scrolled descendants can move anywhere inside the scroll container's padding box.
                b = clip;
            } else {
                b = b.intersect(clip);
            }
        }
        cur = a;
    }
    b
}

impl PaintIndex {
    pub fn build(tree: &PaintableTree) -> Self {
        let len = tree.nodes.len();
        if len == 0 {
            return Self {
                node_count: 0,
                reparented: HashMap::new(),
                backdrop_descendant: Vec::new(),
                flags: Vec::new(),
                own_bounds: Vec::new(),
                subtree_bounds: Vec::new(),
                child_bvh: HashMap::new(),
                line_bvh: HashMap::new(),
                flex_order: HashMap::new(),
                stacking: HashMap::new(),
                has_any_fixed: false,
                has_any_sticky: false,
                has_any_fixed_bg: false,
                has_any_inner_scroll: false,
                has_3d: false,
            };
        }

        let paint_order = compute_paint_order(tree);
        let mut reparented = HashMap::<usize, Vec<usize>>::new();
        let mut backdrop_descendant = vec![false; len];
        let mut flags = vec![0u8; len];
        let mut own_bounds = vec![Bounds::EMPTY; len];
        let mut subtree_bounds = vec![Bounds::EMPTY; len];

        for (i, n) in tree.nodes.iter().enumerate() {
            if let Some(sc) = n.stacking_parent {
                reparented.entry(sc).or_default().push(i);
            }
            let bs = &n.style.box_style;
            let mut f = 0u8;
            if i != 0 && is_viewport_fixed(tree, i) {
                f |= FLAG_FIXED | FLAG_FIXED_SUBTREE;
            }
            if bs.position == Position::Sticky {
                f |= FLAG_STICKY | FLAG_STICKY_SUBTREE;
            }
            if has_fixed_bg(n) {
                f |= FLAG_FIXED_BG | FLAG_FIXED_BG_SUBTREE;
            }
            if is_float(tree, i) {
                f |= FLAG_FLOAT_SUBTREE;
            }
            if i != 0 && bs.is_scroll_container() {
                f |= FLAG_SCROLL_SUBTREE;
            }
            flags[i] = f;
            own_bounds[i] = compute_own_bounds(tree, i);
        }

        // Single reverse pre-order pass: backdrop flags + subtree visual bounds + subtree flags.
        let mut line_bvh = HashMap::new();
        for i in (0..len).rev() {
            let n = &tree.nodes[i];
            let bs = &n.style.box_style;
            if backdrop_descendant[i] || !bs.backdrop_filter.is_empty() {
                if let Some(p) = n.parent {
                    backdrop_descendant[p] = true;
                }
                if let Some(sc) = n.stacking_parent {
                    backdrop_descendant[sc] = true;
                }
            }

            let mut child_b = Bounds::EMPTY;
            let mut sub_flags = flags[i];
            for &c in &n.children {
                if tree.nodes[c].stacking_parent.is_some() {
                    continue;
                }
                child_b = child_b.union(subtree_bounds[c]);
                sub_flags |= flags[c]
                    & (FLAG_FIXED_SUBTREE
                        | FLAG_STICKY_SUBTREE
                        | FLAG_FIXED_BG_SUBTREE
                        | FLAG_FLOAT_SUBTREE
                        | FLAG_SCROLL_SUBTREE);
            }
            if node_clips_overflow(i, n) {
                let clip = Bounds::from_rect(overflow_clip(n).0);
                if bs.is_scroll_container() && !child_b.is_empty() {
                    child_b = clip;
                } else {
                    child_b = child_b.intersect(clip);
                }
            }
            let mut b = own_bounds[i].union(child_b);
            if let Some(reps) = reparented.get(&i) {
                for &c in reps {
                    b = b.union(subtree_bounds[c]);
                    sub_flags |= flags[c]
                        & (FLAG_FIXED_SUBTREE
                            | FLAG_STICKY_SUBTREE
                            | FLAG_FIXED_BG_SUBTREE
                            | FLAG_FLOAT_SUBTREE
                            | FLAG_SCROLL_SUBTREE);
                }
            }
            if !bs.filter.is_empty() && !b.is_empty() {
                let ops = filter_ops(&bs.filter);
                b = Bounds::from_rect(filter_bounds(b.to_rect(), &ops)).expand(1.0);
            }
            if let Some(m) = node_paint_transform(n) {
                b = b.map_affine(m);
            }
            if (flags[i] & FLAG_STICKY) != 0 {
                b = expand_sticky_bounds(tree, i, b);
            }
            if (flags[i] & FLAG_FIXED) != 0 {
                b = Bounds::UNBOUNDED;
            }
            subtree_bounds[i] = b;
            flags[i] = sub_flags;

            // Build line BVH for blocks with many line boxes.
            if n.lines.len() >= BVH_THRESHOLD {
                let mut ranges = Vec::with_capacity(n.lines.len());
                for line in &n.lines {
                    let mut lb = Bounds::from_rect(line.rect);
                    let mut fixed_line = false;
                    for item in &line.items {
                        match item {
                            LineItem::Text(t) => lb = lb.union(text_run_bounds(tree, t)),
                            LineItem::InlineBox { node, rect } => {
                                let ib = &tree.nodes[*node];
                                let ib_bs = &ib.style.box_style;
                                lb = lb.union(Bounds::from_rect(*rect));
                                for s in &ib_bs.box_shadow {
                                    if !s.inset {
                                        let reach = s.spread.max(0.0) + s.blur.max(0.0) * 1.5 + 2.0;
                                        lb = lb.union(Bounds::from_rect(Rect::new(
                                            rect.x + s.offset_x - reach,
                                            rect.y + s.offset_y - reach,
                                            rect.width + reach * 2.0,
                                            rect.height + reach * 2.0,
                                        )));
                                    }
                                }
                                if crate::background::has_outline(&ib.style) {
                                    let outset = (ib_bs.outline_offset + ib_bs.outline_width).max(0.0) + 1.0;
                                    lb = lb.union(Bounds::from_rect(*rect).expand(outset));
                                }
                            }
                            LineItem::Atomic { node } => {
                                if (flags[*node] & FLAG_FIXED_SUBTREE) != 0 {
                                    fixed_line = true;
                                } else {
                                    lb = lb.union(subtree_bounds[*node]);
                                }
                            }
                        }
                    }
                    ranges.push(if fixed_line { (f32::NEG_INFINITY, f32::INFINITY) } else { (lb.y0, lb.y1) });
                }
                if let Some(bvh) = IntervalBvh::build(&ranges) {
                    line_bvh.insert(i, bvh);
                }
            }
        }

        // Build child BVHs, flex order lists, and per-stacking-context sorted hoisted lists + BVHs.
        let mut child_bvh = HashMap::new();
        let mut flex_order = HashMap::new();
        let mut stacking = HashMap::new();
        let mut ranges = Vec::new();
        for i in 0..len {
            let n = &tree.nodes[i];
            if n.children.len() >= BVH_THRESHOLD {
                ranges.clear();
                ranges.reserve(n.children.len());
                for &c in &n.children {
                    if tree.nodes[c].stacking_parent.is_some() {
                        ranges.push((f32::INFINITY, f32::NEG_INFINITY));
                    } else if (flags[c] & FLAG_FIXED_SUBTREE) != 0 {
                        ranges.push((f32::NEG_INFINITY, f32::INFINITY));
                    } else {
                        let sb = subtree_bounds[c];
                        ranges.push((sb.y0, sb.y1));
                    }
                }
                if let Some(bvh) = IntervalBvh::build(&ranges) {
                    child_bvh.insert(i, bvh);
                }
            }
            if is_flex_or_grid(n.style.box_style.display) {
                let mut items: Vec<usize> = n
                    .children
                    .iter()
                    .copied()
                    .filter(|&c| tree.nodes[c].content != PaintContent::Inline && !is_hoisted(tree, c))
                    .collect();
                if items.iter().any(|&c| tree.nodes[c].style.box_style.order != 0) {
                    items.sort_by_key(|&c| (tree.nodes[c].style.box_style.order, tree.nodes[c].tree_order));
                    flex_order.insert(i, items);
                }
            }
            if is_context(tree, i) {
                let mut hoisted = Vec::new();
                collect_hoisted(tree, i, &mut hoisted);
                if let Some(children) = reparented.get(&i) {
                    for &c in children {
                        hoisted.push(c);
                        if !is_context(tree, c) {
                            collect_hoisted(tree, c, &mut hoisted);
                        }
                    }
                }
                if !hoisted.is_empty() {
                    hoisted.sort_by_key(|&c| (z_of(tree, c), paint_order[c]));
                    let split = hoisted.iter().position(|&c| z_of(tree, c) >= 0).unwrap_or(hoisted.len());
                    let hoisted_blends = hoisted
                        .iter()
                        .any(|&c| tree.nodes[c].style.box_style.mix_blend_mode != makepad_web_types::BlendMode::Normal);
                    let mut hoisted_bounds = Vec::with_capacity(hoisted.len());
                    for &c in &hoisted {
                        hoisted_bounds.push(hoisted_bounds_in_sc(tree, i, c, &subtree_bounds, &flags));
                    }
                    let neg_bvh = if split >= BVH_THRESHOLD {
                        let r: Vec<(f32, f32)> = hoisted_bounds[..split].iter().map(|b| (b.y0, b.y1)).collect();
                        IntervalBvh::build(&r)
                    } else {
                        None
                    };
                    let pos_bvh = if hoisted.len() - split >= BVH_THRESHOLD {
                        let r: Vec<(f32, f32)> = hoisted_bounds[split..].iter().map(|b| (b.y0, b.y1)).collect();
                        IntervalBvh::build(&r)
                    } else {
                        None
                    };
                    stacking.insert(i, StackingEntry { hoisted, hoisted_bounds, split, hoisted_blends, neg_bvh, pos_bvh });
                }
            }
        }

        let root_flags = flags[0];
        let has_any_fixed_bg = (root_flags & FLAG_FIXED_BG_SUBTREE) != 0
            || tree.canvas_background_node.is_some_and(|src| has_fixed_bg(&tree.nodes[src]));
        Self {
            node_count: len,
            reparented,
            backdrop_descendant,
            flags,
            own_bounds,
            subtree_bounds,
            child_bvh,
            line_bvh,
            flex_order,
            stacking,
            has_any_fixed: (root_flags & FLAG_FIXED_SUBTREE) != 0,
            has_any_sticky: (root_flags & FLAG_STICKY_SUBTREE) != 0,
            has_any_fixed_bg,
            has_any_inner_scroll: (root_flags & FLAG_SCROLL_SUBTREE) != 0,
            has_3d: (0..len).any(|i| crate::software::transform_3d::role(tree, i).plane),
        }
    }
}
