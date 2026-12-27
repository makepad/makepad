//! GPU stroke strip generation, inner-fold collapse, caps, and bevel/round/miter joins.

use super::{Tessellator, VPoint, VVertex, PT_BEVEL, PT_INNERBEVEL, PT_LEFT};
use crate::path::{LineCap, LineJoin};

impl Tessellator {
    /// Collapses inner stroke folds when an open path bends tighter than half stroke width.
    fn collapse_inner_folds(&mut self, hw: f32) {
        self.inner_pivots.clear();
        self.inner_pivots.resize(self.points.len(), None);
        for pi in 0..self.paths.len() {
            let (first, count, closed) = (self.paths[pi].first, self.paths[pi].count, self.paths[pi].closed);
            if closed || count < 4 {
                continue;
            }
            let side = |point: &VPoint| if (point.flags & PT_LEFT) != 0 { hw } else { -hw };
            let inner = |point: &VPoint| {
                let s = side(point);
                (point.x + point.dmx * s, point.y + point.dmy * s)
            };
            let folded = |points: &[VPoint], k: usize| {
                if k == 0 || k + 1 >= count - 1 {
                    return false;
                }
                let (a, b) = (&points[first + k], &points[first + k + 1]);
                if (a.flags & PT_LEFT) != (b.flags & PT_LEFT) {
                    return false;
                }
                let (ia, ib) = (inner(a), inner(b));
                (ib.0 - ia.0) * a.dx + (ib.1 - ia.1) * a.dy <= 0.0
            };
            let mut k = 1;
            while k + 1 < count - 1 {
                if !folded(&self.points, k) {
                    k += 1;
                    continue;
                }
                let mut a = k;
                let mut b = k + 1;
                while b + 1 < count - 1 && folded(&self.points, b) {
                    b += 1;
                }
                let s = side(&self.points[first + a]);
                let mut pivot = None;
                for _ in 0..count {
                    let lead = self.points[first + a - 1];
                    let trail = self.points[first + b];
                    let from = (self.points[first + a].x + lead.dy * s, self.points[first + a].y - lead.dx * s);
                    let to = (trail.x + trail.dy * s, trail.y - trail.dx * s);
                    let denom = lead.dx * trail.dy - lead.dy * trail.dx;
                    let corner = if denom.abs() > 1e-4 {
                        let t = ((to.0 - from.0) * trail.dy - (to.1 - from.1) * trail.dx) / denom;
                        let cx = from.0 + lead.dx * t;
                        let cy = from.1 + lead.dy * t;
                        if cx.is_finite() && cy.is_finite() {
                            (cx, cy)
                        } else {
                            ((from.0 + to.0) * 0.5, (from.1 + to.1) * 0.5)
                        }
                    } else {
                        ((from.0 + to.0) * 0.5, (from.1 + to.1) * 0.5)
                    };
                    pivot = Some(corner);
                    let same_side = |point: &VPoint| side(point) == s;
                    if a > 1 && same_side(&self.points[first + a - 1]) {
                        let before = inner(&self.points[first + a - 1]);
                        if (corner.0 - before.0) * lead.dx + (corner.1 - before.1) * lead.dy < 0.0 {
                            a -= 1;
                            continue;
                        }
                    }
                    if b + 1 < count - 1 && same_side(&self.points[first + b + 1]) {
                        let after = inner(&self.points[first + b + 1]);
                        if (after.0 - corner.0) * trail.dx + (after.1 - corner.1) * trail.dy < 0.0 {
                            b += 1;
                            continue;
                        }
                    }
                    break;
                }
                if let Some(corner) = pivot.as_mut() {
                    let lead = self.points[first + a - 1];
                    let trail = self.points[first + b];
                    let next = self.points[first + b + 1];
                    let after = (next.x + trail.dy * s, next.y - trail.dx * s);
                    if (after.0 - corner.0) * trail.dx + (after.1 - corner.1) * trail.dy < 0.0 {
                        *corner = after;
                    }
                    let before = (lead.x + lead.dy * s, lead.y - lead.dx * s);
                    if (corner.0 - before.0) * lead.dx + (corner.1 - before.1) * lead.dy < 0.0 {
                        *corner = before;
                    }
                }
                for j in a..=b {
                    self.inner_pivots[first + j] = pivot;
                }
                k = b + 1;
            }
        }
    }

    /// Generates stroke geometry into `verts` and `indices` (clears them first).
    #[allow(clippy::too_many_arguments)]
    pub fn stroke(
        &mut self,
        w: f32,
        line_cap: LineCap,
        line_join: LineJoin,
        miter_limit: f32,
        aa: f32,
        verts: &mut Vec<VVertex>,
        indices: &mut Vec<u32>,
    ) {
        self.stroke_ends(w, line_cap, line_cap, line_join, miter_limit, aa, verts, indices);
    }

    /// Like `stroke`, with independent start and end caps.
    #[allow(clippy::too_many_arguments)]
    pub fn stroke_ends(
        &mut self,
        w: f32,
        start_cap: LineCap,
        end_cap: LineCap,
        line_join: LineJoin,
        miter_limit: f32,
        aa: f32,
        verts: &mut Vec<VVertex>,
        indices: &mut Vec<u32>,
    ) {
        self.stroke_ends_impl(w, start_cap, end_cap, line_join, miter_limit, aa, verts, indices, None);
    }

    /// Like `stroke_ends`, recording per-vertex centerline anchor points for shader re-expansion.
    #[allow(clippy::too_many_arguments)]
    pub fn stroke_ends_anchored(
        &mut self,
        w: f32,
        start_cap: LineCap,
        end_cap: LineCap,
        line_join: LineJoin,
        miter_limit: f32,
        aa: f32,
        verts: &mut Vec<VVertex>,
        indices: &mut Vec<u32>,
        anchors: &mut Vec<[f32; 2]>,
    ) {
        anchors.clear();
        self.stroke_ends_impl(w, start_cap, end_cap, line_join, miter_limit, aa, verts, indices, Some(anchors));
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_ends_impl(
        &mut self,
        w: f32,
        start_cap: LineCap,
        end_cap: LineCap,
        line_join: LineJoin,
        miter_limit: f32,
        aa: f32,
        verts: &mut Vec<VVertex>,
        indices: &mut Vec<u32>,
        mut anchors: Option<&mut Vec<[f32; 2]>>,
    ) {
        verts.clear();
        indices.clear();
        if !(w.is_finite() && w >= 0.0) {
            return;
        }
        let aa = if aa.is_finite() && aa >= 0.0 { aa } else { 0.0 };
        let hw = w * 0.5 + aa * 0.5;
        if !(hw.is_finite() && hw > 0.0) {
            return;
        }
        self.calculate_joins(hw, line_join, miter_limit);
        self.collapse_inner_folds(hw);

        let has_round_cap = self.paths.iter().any(|path| !path.closed)
            && (matches!(start_cap, LineCap::Round) || matches!(end_cap, LineCap::Round));
        let (u0, u1) = if aa > 0.0 || has_round_cap { (0.0, 1.0) } else { (0.5, 0.5) };

        for pi in 0..self.paths.len() {
            let (first, count, is_loop) = (self.paths[pi].first, self.paths[pi].count, self.paths[pi].closed);
            if count < 2 {
                continue;
            }
            let base = verts.len() as u32;
            self.cum_dists.clear();
            self.cum_dists.resize(count, 0.0);
            let mut d = 0.0f32;
            for j in 1..count {
                d += self.points[first + j - 1].len;
                self.cum_dists[j] = d;
            }

            if !is_loop {
                let mut dir = (0.0f32, 0.0f32);
                for j in 1..count {
                    let dx = self.points[first + j].x - self.points[first].x;
                    let dy = self.points[first + j].y - self.points[first].y;
                    let len = dx.hypot(dy);
                    if len.is_finite() && len > 1e-6 {
                        dir = (dx / len, dy / len);
                        break;
                    }
                }
                let p0 = self.points[first];
                self.emit_cap_start(verts, indices, p0.x, p0.y, dir.0, dir.1, hw, u0, u1, start_cap);
                for v in &mut verts[base as usize..] {
                    v.stroke_dist = 0.0;
                }
                if let Some(anchors) = anchors.as_deref_mut() {
                    anchors.resize(verts.len(), [p0.x, p0.y]);
                }
            }

            let (s, e) = if is_loop { (0, count) } else { (1, count - 1) };
            for j in s..e {
                let j0 = if j == 0 { count - 1 } else { j - 1 };
                let p0 = self.points[first + j0];
                let p1 = self.points[first + j];
                let dist = self.cum_dists[j];
                let flags = p1.flags;
                if (flags & (PT_BEVEL | PT_INNERBEVEL)) != 0 {
                    let vi_before = verts.len();
                    self.emit_bevel_join(
                        verts, indices, base, p0, p1, hw, hw, u0, u1, line_join, self.inner_pivots[first + j],
                    );
                    for v in &mut verts[vi_before..] {
                        v.stroke_dist = dist;
                    }
                    if let Some(anchors) = anchors.as_deref_mut() {
                        anchors.resize(verts.len(), [p1.x, p1.y]);
                    }
                } else {
                    let vi = verts.len() as u32;
                    let mut left = (p1.x + p1.dmx * hw, p1.y + p1.dmy * hw);
                    let mut right = (p1.x - p1.dmx * hw, p1.y - p1.dmy * hw);
                    if let Some(pivot) = self.inner_pivots[first + j] {
                        if (flags & PT_LEFT) != 0 { left = pivot; } else { right = pivot; }
                    }
                    verts.push(VVertex::with_dist(left.0, left.1, u0, 1.0, dist));
                    verts.push(VVertex::with_dist(right.0, right.1, u1, 1.0, dist));
                    if let Some(anchors) = anchors.as_deref_mut() {
                        anchors.resize(verts.len(), [p1.x, p1.y]);
                    }
                    if vi >= base + 2 {
                        indices.extend_from_slice(&[vi - 2, vi - 1, vi, vi - 1, vi + 1, vi]);
                    }
                }
            }

            if !is_loop {
                let p1 = self.points[first + count - 1];
                let mut dir = (0.0f32, 0.0f32);
                for j in (0..count - 1).rev() {
                    let dx = p1.x - self.points[first + j].x;
                    let dy = p1.y - self.points[first + j].y;
                    let len = dx.hypot(dy);
                    if len.is_finite() && len > 1e-6 {
                        dir = (dx / len, dy / len);
                        break;
                    }
                }
                let vi_before = verts.len();
                self.emit_cap_end(verts, indices, p1.x, p1.y, dir.0, dir.1, hw, aa, u0, u1, end_cap);
                let total_dist = self.cum_dists[count - 1];
                for v in &mut verts[vi_before..] {
                    v.stroke_dist = total_dist;
                }
                if let Some(anchors) = anchors.as_deref_mut() {
                    anchors.resize(verts.len(), [p1.x, p1.y]);
                }
            } else {
                let vi = verts.len() as u32;
                if vi >= base + 4 {
                    indices.extend_from_slice(&[vi - 2, vi - 1, base, vi - 1, base + 1, base]);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_cap_start(
        &self,
        verts: &mut Vec<VVertex>,
        indices: &mut Vec<u32>,
        px: f32, py: f32,
        dx: f32, dy: f32,
        w: f32,
        u0: f32, u1: f32,
        cap: LineCap,
    ) {
        let (dlx, dly) = (dy, -dx);
        match cap {
            LineCap::Butt | LineCap::Square => {
                verts.push(VVertex::new(px + dlx * w, py + dly * w, u0, 1.0));
                verts.push(VVertex::new(px - dlx * w, py - dly * w, u1, 1.0));
            }
            LineCap::Round => {
                let vi = verts.len() as u32;
                verts.push(VVertex::new(px + dlx * w - dx * w, py + dly * w - dy * w, u0, 2.0));
                verts.push(VVertex::new(px - dlx * w - dx * w, py - dly * w - dy * w, u1, 2.0));
                verts.push(VVertex::new(px + dlx * w, py + dly * w, u0, 1.0));
                verts.push(VVertex::new(px - dlx * w, py - dly * w, u1, 1.0));
                indices.extend_from_slice(&[vi, vi + 1, vi + 2, vi + 1, vi + 3, vi + 2]);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_cap_end(
        &self,
        verts: &mut Vec<VVertex>,
        indices: &mut Vec<u32>,
        px: f32, py: f32,
        dx: f32, dy: f32,
        w: f32, aa: f32,
        u0: f32, u1: f32,
        cap: LineCap,
    ) {
        let (dlx, dly) = (dy, -dx);
        let vi = verts.len() as u32;
        match cap {
            LineCap::Butt => {
                verts.push(VVertex::new(px + dlx * w, py + dly * w, u0, 1.0));
                verts.push(VVertex::new(px - dlx * w, py - dly * w, u1, 1.0));
                verts.push(VVertex::new(px + dlx * w + dx * aa, py + dly * w + dy * aa, u0, 0.0));
                verts.push(VVertex::new(px - dlx * w + dx * aa, py - dly * w + dy * aa, u1, 0.0));
            }
            LineCap::Square => {
                verts.push(VVertex::new(px + dlx * w, py + dly * w, u0, 1.0));
                verts.push(VVertex::new(px - dlx * w, py - dly * w, u1, 1.0));
                verts.push(VVertex::new(px + dlx * w + dx * (w - aa), py + dly * w + dy * (w - aa), u0, 0.0));
                verts.push(VVertex::new(px - dlx * w + dx * (w - aa), py - dly * w + dy * (w - aa), u1, 0.0));
            }
            LineCap::Round => {
                verts.push(VVertex::new(px + dlx * w, py + dly * w, u0, 1.0));
                verts.push(VVertex::new(px - dlx * w, py - dly * w, u1, 1.0));
                if vi >= 2 {
                    indices.extend_from_slice(&[vi - 2, vi - 1, vi, vi - 1, vi + 1, vi]);
                }
                verts.push(VVertex::new(px + dlx * w + dx * w, py + dly * w + dy * w, u0, 2.0));
                verts.push(VVertex::new(px - dlx * w + dx * w, py - dly * w + dy * w, u1, 2.0));
                indices.extend_from_slice(&[vi, vi + 1, vi + 2, vi + 1, vi + 3, vi + 2]);
                return;
            }
        }
        if vi >= 2 {
            indices.extend_from_slice(&[vi - 2, vi - 1, vi, vi - 1, vi + 1, vi]);
        }
        let n = (verts.len() as u32 - vi) / 2;
        for i in 1..n {
            let a = vi + (i - 1) * 2;
            let b = vi + i * 2;
            indices.extend_from_slice(&[a, a + 1, b, a + 1, b + 1, b]);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_bevel_join(
        &self,
        verts: &mut Vec<VVertex>,
        indices: &mut Vec<u32>,
        base: u32,
        p0: VPoint,
        p1: VPoint,
        lw: f32, rw: f32,
        u0: f32, u1: f32,
        line_join: LineJoin,
        inner_pivot: Option<(f32, f32)>,
    ) {
        let vi = verts.len() as u32;
        let (dlx0, dly0) = (p0.dy, -p0.dx);
        let (dlx1, dly1) = (p1.dy, -p1.dx);
        let left_inner = (p1.flags & PT_LEFT) != 0;
        let (inner_w, outer_w, inner_u, outer_u) = if left_inner {
            (lw, -rw, u0, u1)
        } else {
            (-rw, lw, u1, u0)
        };
        let (inner0, inner1) = if let Some(pivot) = inner_pivot {
            (pivot, pivot)
        } else if (p1.flags & PT_INNERBEVEL) != 0 {
            ((p1.x + dlx0 * inner_w, p1.y + dly0 * inner_w), (p1.x + dlx1 * inner_w, p1.y + dly1 * inner_w))
        } else {
            let pt = (p1.x + p1.dmx * inner_w, p1.y + p1.dmy * inner_w);
            (pt, pt)
        };
        let mut push_pair = |inner: (f32, f32), inner_u: f32, outer: (f32, f32)| {
            if left_inner {
                verts.push(VVertex::new(inner.0, inner.1, inner_u, 1.0));
                verts.push(VVertex::new(outer.0, outer.1, outer_u, 1.0));
            } else {
                verts.push(VVertex::new(outer.0, outer.1, outer_u, 1.0));
                verts.push(VVertex::new(inner.0, inner.1, inner_u, 1.0));
            }
        };
        if (p1.flags & PT_BEVEL) == 0 {
            let outer = (p1.x + p1.dmx * outer_w, p1.y + p1.dmy * outer_w);
            push_pair(inner0, inner_u, outer);
            push_pair(inner1, inner_u, outer);
        } else {
            let outer0 = (p1.x + dlx0 * outer_w, p1.y + dly0 * outer_w);
            let outer1 = (p1.x + dlx1 * outer_w, p1.y + dly1 * outer_w);
            push_pair(inner0, inner_u, outer0);
            if matches!(line_join, LineJoin::Round) {
                let radius = outer_w.abs();
                let a0 = (dly0 * outer_w).atan2(dlx0 * outer_w);
                let mut sweep = (dly1 * outer_w).atan2(dlx1 * outer_w) - a0;
                if sweep > std::f32::consts::PI {
                    sweep -= std::f32::consts::TAU;
                } else if sweep < -std::f32::consts::PI {
                    sweep += std::f32::consts::TAU;
                }
                let step = 2.0 * (radius / (radius + self.tess_tol)).clamp(-1.0, 1.0).acos();
                let segments = if step > 1e-4 { ((sweep.abs() / step).ceil() as usize).clamp(1, 64) } else { 1 };
                let (inner_mid, mid_u) = if inner0 == inner1 { (inner0, inner_u) } else { ((p1.x, p1.y), 0.5) };
                for k in 1..segments {
                    let angle = a0 + sweep * k as f32 / segments as f32;
                    push_pair(inner_mid, mid_u, (p1.x + angle.cos() * radius, p1.y + angle.sin() * radius));
                }
            }
            push_pair(inner1, inner_u, outer1);
        }
        let end = verts.len() as u32;
        let mut pair = if vi >= base + 2 { vi - 2 } else { vi };
        while pair + 2 < end {
            indices.extend_from_slice(&[pair, pair + 1, pair + 2, pair + 1, pair + 3, pair + 2]);
            pair += 2;
        }
    }
}

#[cfg(test)]
mod stroke_tests {
    use super::*;
    use crate::path::{LineCap, LineJoin, VectorPath};

    fn straight_stroke(cap: LineCap) -> (Vec<VVertex>, Vec<u32>) {
        let mut path = VectorPath::new();
        path.move_to(0.0, 0.0);
        path.line_to(20.0, 0.0);
        let mut tess = Tessellator::default();
        tess.flatten(&path, 0.25);
        let (mut verts, mut indices) = (Vec::new(), Vec::new());
        tess.stroke(10.0, cap, LineJoin::Miter, 4.0, 1.0, &mut verts, &mut indices);
        (verts, indices)
    }

    #[test]
    fn round_caps_emit_one_carrier_pair_per_end() {
        let (verts, indices) = straight_stroke(LineCap::Round);
        assert_eq!(verts.len(), 2 * 2 + 2 * 2);
        assert_eq!(indices.len(), 3 * 6);
        assert_eq!(
            verts.iter().map(|vertex| vertex.v).collect::<Vec<_>>(),
            [2.0, 2.0, 1.0, 1.0, 1.0, 1.0, 2.0, 2.0]
        );
        assert!(verts.iter().all(|v| !(v.x == 0.0 && v.y == 0.0) && !(v.x == 20.0 && v.y == 0.0)));
        assert!(indices.iter().all(|&index| index < verts.len() as u32));
    }

    #[test]
    fn butt_start_emits_no_dead_feather_vertices() {
        let (verts, indices) = straight_stroke(LineCap::Butt);
        let mut referenced = vec![false; verts.len()];
        for &index in &indices {
            referenced[index as usize] = true;
        }
        assert_eq!(verts.len(), 2 + 4);
        assert!(referenced.into_iter().all(|is_referenced| is_referenced));
    }

    fn covers(verts: &[VVertex], indices: &[u32], p: (f32, f32)) -> bool {
        let side = |a: (f32, f32), b: (f32, f32), c: (f32, f32)| (a.0 - c.0) * (b.1 - c.1) - (b.0 - c.0) * (a.1 - c.1);
        indices.chunks(3).any(|tri| {
            let q = |k: u32| (verts[k as usize].x, verts[k as usize].y);
            let (a, b, c) = (q(tri[0]), q(tri[1]), q(tri[2]));
            let (d1, d2, d3) = (side(p, a, b), side(p, b, c), side(p, c, a));
            !((d1 < 0.0 || d2 < 0.0 || d3 < 0.0) && (d1 > 0.0 || d2 > 0.0 || d3 > 0.0))
        })
    }

    #[test]
    fn a_join_never_connects_to_the_previous_subpath() {
        let mut path = VectorPath::new();
        crate::path_data::parse_path_data(
            "M3.75 13.25h4.5l1.5 2.5h4.5l1.5-2.5h4.5 M6.9 5.25h10.2a1.5 1.5 0 0 1 1.4 1l1.75 6v5.5a1.5 1.5 0 0 1-1.5 1.5H5.25a1.5 1.5 0 0 1-1.5-1.5v-5.5l1.75-6a1.5 1.5 0 0 1 1.4-1z",
            &mut path,
        );
        let mut tess = Tessellator::default();
        tess.flatten(&path, 0.25);
        let (mut verts, mut indices) = (Vec::new(), Vec::new());
        tess.stroke(1.5, LineCap::Round, LineJoin::Round, 4.0, 1.0, &mut verts, &mut indices);
        assert!(!covers(&verts, &indices, (13.6, 9.25)), "the empty middle of the box is drawn");
        assert!(covers(&verts, &indices, (12.0, 5.25)), "the box's top edge is drawn");
        assert!(covers(&verts, &indices, (12.0, 15.75)), "the tray line is drawn");
    }
}
