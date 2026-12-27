//! Modular, panic-free GPU vector tessellator (`Tessellator`, `VVertex`, `compute_clip_radii`).
//! Enforces `max_path_vertices` cap and filters non-finite coordinates before sweep-line fill or stroke.

mod fill;
mod stroke;
mod sweep;

use crate::path::*;
use sweep::SweepTessellator;

pub const DEFAULT_MAX_PATH_VERTICES: usize = 262_144;

/// Output vertex: position + texcoord for AA + distance along stroke + clip radius.
#[derive(Clone, Copy, Default, Debug)]
pub struct VVertex {
    pub x: f32,
    pub y: f32,
    pub u: f32,
    pub v: f32,
    pub stroke_dist: f32,
    /// Maximum distance from this vertex to any other vertex it shares a triangle with.
    pub clip_radius: f32,
}

impl VVertex {
    pub(crate) fn new(x: f32, y: f32, u: f32, v: f32) -> Self {
        Self { x, y, u, v, stroke_dist: 0.0, clip_radius: 0.0 }
    }

    pub(crate) fn with_dist(x: f32, y: f32, u: f32, v: f32, stroke_dist: f32) -> Self {
        Self { x, y, u, v, stroke_dist, clip_radius: 0.0 }
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct VPoint {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) dx: f32,
    pub(crate) dy: f32,
    pub(crate) len: f32,
    pub(crate) dmx: f32,
    pub(crate) dmy: f32,
    pub(crate) flags: u8,
}

pub(crate) const PT_CORNER: u8 = 1;
pub(crate) const PT_LEFT: u8 = 2;
pub(crate) const PT_BEVEL: u8 = 4;
pub(crate) const PT_INNERBEVEL: u8 = 8;

#[derive(Debug)]
pub(crate) struct SubPath {
    pub(crate) first: usize,
    pub(crate) count: usize,
    pub(crate) closed: bool,
    pub(crate) winding: Winding,
    pub(crate) has_explicit_winding: bool,
    pub(crate) convex: bool,
    pub(crate) nbevel: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum InternalFillRule {
    #[default]
    EvenOdd,
    NonZero,
}

#[derive(Default, Debug)]
pub struct Tessellator {
    pub(crate) points: Vec<VPoint>,
    pub(crate) paths: Vec<SubPath>,
    pub(crate) cum_dists: Vec<f32>,
    pub(crate) inner_pivots: Vec<Option<(f32, f32)>>,
    pub(crate) sweep: SweepTessellator,
    pub(crate) trust_fill_winding: bool,
    pub(crate) path_fill_rule: Option<crate::path::FillRule>,
    /// Maximum flattened vertices permitted (0 = `DEFAULT_MAX_PATH_VERTICES`).
    max_path_vertices: usize,
    /// Tolerance of the last `flatten()`, which the arcs of round joins use too.
    tess_tol: f32,
}

impl Tessellator {
    /// Sets the maximum number of flattened vertices produced by `flatten()`.
    pub fn set_max_path_vertices(&mut self, max_vertices: usize) {
        self.max_path_vertices = max_vertices;
    }

    pub fn max_path_vertices(&self) -> usize {
        if self.max_path_vertices == 0 {
            DEFAULT_MAX_PATH_VERTICES
        } else {
            self.max_path_vertices
        }
    }

    /// Bounding box of flattened points: `(min_x, min_y, max_x, max_y)`.
    pub fn bounds(&self) -> (f32, f32, f32, f32) {
        let (mut min_x, mut min_y) = (f32::MAX, f32::MAX);
        let (mut max_x, mut max_y) = (f32::MIN, f32::MIN);
        for pt in &self.points {
            if pt.x.is_finite() && pt.y.is_finite() {
                min_x = min_x.min(pt.x);
                min_y = min_y.min(pt.y);
                max_x = max_x.max(pt.x);
                max_y = max_y.max(pt.y);
            }
        }
        (min_x, min_y, max_x, max_y)
    }

    /// Segments of the most recently flattened path, without allocating.
    pub fn flattened_segments(
        &self,
        close_for_fill: bool,
    ) -> impl Iterator<Item = ([f32; 2], [f32; 2])> + '_ {
        let min_points = if close_for_fill { 3 } else { 2 };
        self.paths.iter().flat_map(move |path| {
            let count = if path.count < min_points {
                0
            } else if close_for_fill || path.closed {
                path.count
            } else {
                path.count - 1
            };
            (0..count).map(move |i| {
                let a = self.points[path.first + i];
                let b = self.points[path.first + (i + 1) % path.count];
                ([a.x, a.y], [b.x, b.y])
            })
        })
    }

    /// Number of flattened contours with enough points to contribute to a fill.
    pub fn fill_contour_count(&self) -> usize {
        self.paths.iter().filter(|path| path.count >= 3).count()
    }

    /// Matches `fill()`'s rule after `flatten()` has applied explicit contour winding.
    pub fn uses_nonzero_fill(&self) -> bool {
        if let Some(rule) = self.path_fill_rule {
            return matches!(rule, crate::path::FillRule::NonZero);
        }
        self.paths
            .iter()
            .any(|path| path.count >= 3 && path.has_explicit_winding)
    }

    /// Flattens `path` into line segments within `tess_tol`, filtering non-finite coordinates
    /// and respecting `max_path_vertices`.
    pub fn flatten(&mut self, path: &VectorPath, tess_tol: f32) {
        self.points.clear();
        self.paths.clear();
        self.path_fill_rule = path.fill_rule;
        let dist_tol = 0.01f32;
        let tess_tol = if tess_tol.is_finite() && tess_tol > 1e-6 { tess_tol } else { 0.25 };
        self.tess_tol = tess_tol;
        let cap = self.max_path_vertices();

        for cmd in &path.cmds {
            if self.points.len() >= cap {
                break;
            }
            match *cmd {
                PathCmd::MoveTo(x, y) => {
                    if !(x.is_finite() && y.is_finite()) {
                        continue;
                    }
                    self.paths.push(SubPath {
                        first: self.points.len(),
                        count: 0,
                        closed: false,
                        winding: Winding::CCW,
                        has_explicit_winding: false,
                        convex: false,
                        nbevel: 0,
                    });
                    self.add_point(x, y, PT_CORNER, dist_tol, cap);
                }
                PathCmd::LineTo(x, y) => {
                    if !(x.is_finite() && y.is_finite()) {
                        continue;
                    }
                    self.add_point(x, y, PT_CORNER, dist_tol, cap);
                }
                PathCmd::BezierTo(cx1, cy1, cx2, cy2, x, y) => {
                    if !(cx1.is_finite() && cy1.is_finite() && cx2.is_finite() && cy2.is_finite()
                        && x.is_finite() && y.is_finite())
                    {
                        continue;
                    }
                    if let Some(last) = self.points.last().copied() {
                        self.tesselate_bezier(
                            last.x, last.y, cx1, cy1, cx2, cy2, x, y, 0, PT_CORNER, tess_tol, cap,
                        );
                    }
                }
                PathCmd::Close => {
                    if let Some(p) = self.paths.last_mut() {
                        p.closed = true;
                    }
                }
                PathCmd::Winding(w) => {
                    if let Some(p) = self.paths.last_mut() {
                        p.winding = w;
                        p.has_explicit_winding = true;
                    }
                }
            }
        }
        self.prepare_points(dist_tol);
    }

    fn add_point(&mut self, x: f32, y: f32, flags: u8, dist_tol: f32, cap: usize) {
        if !(x.is_finite() && y.is_finite()) || self.points.len() >= cap {
            return;
        }
        if let Some(p) = self.paths.last_mut() {
            if p.count > 0 {
                if let Some(last) = self.points.last_mut() {
                    let dx = x - last.x;
                    let dy = y - last.y;
                    if dx * dx + dy * dy < dist_tol * dist_tol {
                        last.flags |= flags;
                        return;
                    }
                }
            }
            self.points.push(VPoint { x, y, flags, ..Default::default() });
            p.count += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn tesselate_bezier(
        &mut self,
        x1: f32, y1: f32,
        x2: f32, y2: f32,
        x3: f32, y3: f32,
        x4: f32, y4: f32,
        level: usize,
        flags: u8,
        tess_tol: f32,
        cap: usize,
    ) {
        if level > 10 || self.points.len() >= cap {
            return;
        }
        let x12 = (x1 + x2) * 0.5;
        let y12 = (y1 + y2) * 0.5;
        let x23 = (x2 + x3) * 0.5;
        let y23 = (y2 + y3) * 0.5;
        let x34 = (x3 + x4) * 0.5;
        let y34 = (y3 + y4) * 0.5;
        let x123 = (x12 + x23) * 0.5;
        let y123 = (y12 + y23) * 0.5;
        let dx = x4 - x1;
        let dy = y4 - y1;
        let d2 = ((x2 - x4) * dy - (y2 - y4) * dx).abs();
        let d3 = ((x3 - x4) * dy - (y3 - y4) * dx).abs();
        let err = (d2 + d3) * (d2 + d3);
        let lim = tess_tol * (dx * dx + dy * dy);
        if !err.is_finite() || !lim.is_finite() || err < lim {
            self.add_point(x4, y4, flags, 0.01, cap);
            return;
        }
        let x234 = (x23 + x34) * 0.5;
        let y234 = (y23 + y34) * 0.5;
        let x1234 = (x123 + x234) * 0.5;
        let y1234 = (y123 + y234) * 0.5;
        if !(x1234.is_finite() && y1234.is_finite()) {
            self.add_point(x4, y4, flags, 0.01, cap);
            return;
        }
        self.tesselate_bezier(x1, y1, x12, y12, x123, y123, x1234, y1234, level + 1, 0, tess_tol, cap);
        self.tesselate_bezier(x1234, y1234, x234, y234, x34, y34, x4, y4, level + 1, flags, tess_tol, cap);
    }

    fn prepare_points(&mut self, dist_tol: f32) {
        for i in 0..self.paths.len() {
            let p = &mut self.paths[i];
            if p.count < 2 {
                continue;
            }
            let first = p.first;
            let count = p.count;
            {
                let last = &self.points[first + count - 1];
                let fst = &self.points[first];
                let dx = fst.x - last.x;
                let dy = fst.y - last.y;
                if dx * dx + dy * dy < dist_tol * dist_tol {
                    p.count -= 1;
                    p.closed = true;
                }
            }
            let count = p.count;
            if count < 2 {
                continue;
            }
            if count > 2 && p.has_explicit_winding {
                let area = poly_area(&self.points[first..first + count]);
                match p.winding {
                    Winding::CCW if area < 0.0 => self.points[first..first + count].reverse(),
                    Winding::CW if area > 0.0 => self.points[first..first + count].reverse(),
                    _ => {}
                }
            }
            for j in 0..count {
                let j1 = if j + 1 < count { j + 1 } else { 0 };
                let p0 = self.points[first + j];
                let p1 = self.points[first + j1];
                let mut dx = p1.x - p0.x;
                let mut dy = p1.y - p0.y;
                let len = dx.hypot(dy);
                if len.is_finite() && len > 1e-6 {
                    let il = 1.0 / len;
                    dx *= il;
                    dy *= il;
                } else {
                    dx = 0.0;
                    dy = 0.0;
                }
                self.points[first + j].dx = if dx.is_finite() { dx } else { 0.0 };
                self.points[first + j].dy = if dy.is_finite() { dy } else { 0.0 };
                self.points[first + j].len = if len.is_finite() { len } else { 0.0 };
            }
        }
    }

    pub(crate) fn calculate_joins(&mut self, w: f32, line_join: LineJoin, miter_limit: f32) {
        let iw = if w.is_finite() && w > 0.0 { 1.0 / w } else { 0.0 };
        let miter_limit = if miter_limit.is_finite() && miter_limit >= 1.0 { miter_limit } else { 4.0 };
        for i in 0..self.paths.len() {
            let (first, count) = (self.paths[i].first, self.paths[i].count);
            if count < 2 {
                continue;
            }
            let mut nleft = 0usize;
            let mut nbevel = 0usize;
            for j in 0..count {
                let j0 = if j == 0 { count - 1 } else { j - 1 };
                let p0_dx = self.points[first + j0].dx;
                let p0_dy = self.points[first + j0].dy;
                let p1_dx = self.points[first + j].dx;
                let p1_dy = self.points[first + j].dy;
                let (dlx0, dly0) = (p0_dy, -p0_dx);
                let (dlx1, dly1) = (p1_dy, -p1_dx);
                let mut dmx = (dlx0 + dlx1) * 0.5;
                let mut dmy = (dly0 + dly1) * 0.5;
                let dmr2 = dmx * dmx + dmy * dmy;
                if dmr2.is_finite() && dmr2 > 1e-6 {
                    let s = (1.0 / dmr2).min(600.0);
                    dmx *= s;
                    dmy *= s;
                }
                self.points[first + j].dmx = if dmx.is_finite() { dmx } else { 0.0 };
                self.points[first + j].dmy = if dmy.is_finite() { dmy } else { 0.0 };
                let mut flags = self.points[first + j].flags & PT_CORNER;
                let cross = p1_dx * p0_dy - p0_dx * p1_dy;
                if cross > 0.0 {
                    nleft += 1;
                    flags |= PT_LEFT;
                }
                let p0_len = self.points[first + j0].len;
                let p1_len = self.points[first + j].len;
                let limit = (p0_len.min(p1_len) * iw).max(1.01);
                if dmr2 * limit * limit < 1.0 {
                    flags |= PT_INNERBEVEL;
                }
                if (flags & PT_CORNER) != 0
                    && (dmr2 * miter_limit * miter_limit < 1.0
                        || matches!(line_join, LineJoin::Bevel | LineJoin::Round))
                {
                    flags |= PT_BEVEL;
                }
                if (flags & (PT_BEVEL | PT_INNERBEVEL)) != 0 {
                    nbevel += 1;
                }
                self.points[first + j].flags = flags;
            }
            self.paths[i].convex = nleft == count;
            self.paths[i].nbevel = nbevel;
        }
    }
}

/// Computes per-vertex `clip_radius` from triangle indices (max distance to any triangle neighbor).
pub fn compute_clip_radii(verts: &mut [VVertex], indices: &[u32]) {
    let mut i = 0;
    while i + 2 < indices.len() {
        let (ia, ib, ic) = (indices[i] as usize, indices[i + 1] as usize, indices[i + 2] as usize);
        if ia < verts.len() && ib < verts.len() && ic < verts.len() {
            let (ax, ay) = (verts[ia].x, verts[ia].y);
            let (bx, by) = (verts[ib].x, verts[ib].y);
            let (cx, cy) = (verts[ic].x, verts[ic].y);
            let dab = (ax - bx).hypot(ay - by);
            let dac = (ax - cx).hypot(ay - cy);
            let dbc = (bx - cx).hypot(by - cy);
            let ra = dab.max(dac);
            let rb = dab.max(dbc);
            let rc = dac.max(dbc);
            if ra.is_finite() && ra > verts[ia].clip_radius { verts[ia].clip_radius = ra; }
            if rb.is_finite() && rb > verts[ib].clip_radius { verts[ib].clip_radius = rb; }
            if rc.is_finite() && rc > verts[ic].clip_radius { verts[ic].clip_radius = rc; }
        }
        i += 3;
    }
}

pub(crate) fn poly_area(pts: &[VPoint]) -> f32 {
    let mut area = 0.0f64;
    let n = pts.len();
    for i in 2..n {
        area += (f64::from(pts[i].x) - f64::from(pts[0].x)) * (f64::from(pts[i - 1].y) - f64::from(pts[0].y))
            - (f64::from(pts[i - 1].x) - f64::from(pts[0].x)) * (f64::from(pts[i].y) - f64::from(pts[0].y));
    }
    (area * 0.5) as f32
}
