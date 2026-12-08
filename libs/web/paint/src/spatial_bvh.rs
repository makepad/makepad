#![forbid(unsafe_code)]

use makepad_web_types::{Point, Rect};

/// Minimum children/lines/hoisted entries before building a 1D Y-interval BVH.
pub(super) const BVH_THRESHOLD: usize = 32;
/// Entries stored per BVH leaf (visited linearly in exact paint order).
const BVH_LEAF: usize = 16;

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
pub(super) struct BvhNode {
    pub(super) min_y: f32,
    pub(super) max_y: f32,
    pub(super) start: u32,
    pub(super) end: u32,
    /// `0` for leaves; otherwise index of the right child (left child is `idx + 1`).
    pub(super) right: u32,
}

/// Flat pre-order binary 1D Y-interval BVH over a paint-order slice `[0..count)`.
/// Queries visit all intersecting indices in exact ascending (paint) order.
#[derive(Clone, Debug)]
pub(crate) struct IntervalBvh {
    pub(super) nodes: Vec<BvhNode>,
}

impl IntervalBvh {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.nodes.first().map_or(0, |n| n.end as usize)
    }

    /// Updates leaf entry `index` in place in `O(BVH_LEAF + log(len / BVH_LEAF))`
    /// time with zero allocations, preserving bit-for-bit parity with `build`.
    /// Returns `false` if `index` is out of range.
    pub(crate) fn update_index(
        &mut self,
        index: usize,
        mut range_at: impl FnMut(usize) -> (f32, f32),
    ) -> bool {
        let Some(&root) = self.nodes.first() else {
            return false;
        };
        if index < root.start as usize || index >= root.end as usize {
            return false;
        }
        self.update_rec(0, index, &mut range_at);
        true
    }

    fn update_rec(
        &mut self,
        idx: usize,
        index: usize,
        range_at: &mut impl FnMut(usize) -> (f32, f32),
    ) -> (f32, f32) {
        let node = self.nodes[idx];
        if node.right == 0 {
            let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
            for i in node.start..node.end {
                let (y0, y1) = range_at(i as usize);
                if y0 <= y1 {
                    lo = lo.min(y0);
                    hi = hi.max(y1);
                }
            }
            self.nodes[idx].min_y = lo;
            self.nodes[idx].max_y = hi;
            return (lo, hi);
        }
        let left_idx = idx + 1;
        let right_idx = node.right as usize;
        let split = self.nodes[right_idx].start as usize;
        let (l0, l1, r0, r1) = if index < split {
            let (l0, l1) = self.update_rec(left_idx, index, range_at);
            let r = self.nodes[right_idx];
            (l0, l1, r.min_y, r.max_y)
        } else {
            let l = self.nodes[left_idx];
            let (r0, r1) = self.update_rec(right_idx, index, range_at);
            (l.min_y, l.max_y, r0, r1)
        };
        let (lo, hi) = (l0.min(r0), l1.max(r1));
        self.nodes[idx].min_y = lo;
        self.nodes[idx].max_y = hi;
        (lo, hi)
    }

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
