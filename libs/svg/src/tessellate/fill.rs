//! Fill body triangulation, AA fringe emission, and per-contour winding sign probing.

use super::{poly_area, InternalFillRule, Tessellator, VPoint, VVertex};
use crate::path::LineJoin;

impl Tessellator {
    /// Opt-in fast path for `fill()`: derive AA fill-side signs from contour winding
    /// instead of point-in-fill probing (safe for normalized, non-self-intersecting rings).
    pub fn set_trust_fill_winding(&mut self, on: bool) {
        self.trust_fill_winding = on;
    }

    /// Generates fill geometry into `verts` and `indices` (clears them first).
    pub fn fill(
        &mut self,
        aa: f32,
        line_join: LineJoin,
        miter_limit: f32,
        gpu_expand_fill: bool,
        verts: &mut Vec<VVertex>,
        indices: &mut Vec<u32>,
    ) {
        let aa = if aa.is_finite() && aa >= 0.0 { aa } else { 0.0 };
        let woff = aa * 0.5;
        self.calculate_joins(woff, line_join, miter_limit);
        verts.clear();
        indices.clear();

        let mut valid_paths: Vec<(usize, usize, f32)> = self
            .paths
            .iter()
            .filter(|sp| sp.count >= 3)
            .map(|sp| (sp.first, sp.count, 1.0))
            .collect();
        if valid_paths.is_empty() {
            return;
        }

        let fill_rule = if self.uses_nonzero_fill() {
            InternalFillRule::NonZero
        } else {
            InternalFillRule::EvenOdd
        };
        let body_inset_woff = if matches!(fill_rule, InternalFillRule::EvenOdd) {
            0.0
        } else {
            woff
        };

        self.compute_fill_signs(&mut valid_paths, fill_rule);

        let fill_base = verts.len() as u32;
        for &(first, count, sign) in &valid_paths {
            for j in 0..count {
                let pt = self.points[first + j];
                if gpu_expand_fill {
                    let nx = -pt.dmx * sign;
                    let ny = -pt.dmy * sign;
                    verts.push(VVertex { x: pt.x, y: pt.y, u: 0.5, v: nx, stroke_dist: ny, clip_radius: 0.0 });
                } else {
                    let vx = pt.x + pt.dmx * body_inset_woff * sign;
                    let vy = pt.y + pt.dmy * body_inset_woff * sign;
                    verts.push(VVertex::new(
                        if vx.is_finite() { vx } else { pt.x },
                        if vy.is_finite() { vy } else { pt.y },
                        0.5,
                        1.0,
                    ));
                }
            }
        }

        {
            let all_fill_verts = &verts[fill_base as usize..];
            let tess = &mut self.sweep;
            tess.reset(fill_rule);
            let mut offset = 0usize;
            for &(_first, count, _) in &valid_paths {
                if offset + count <= all_fill_verts.len() {
                    tess.push_ring(&all_fill_verts[offset..offset + count], fill_base + offset as u32);
                }
                offset += count;
            }
            tess.tessellate_into(indices);
        }

        if woff > 0.0 {
            self.emit_fill_fringe(&valid_paths, woff, body_inset_woff, gpu_expand_fill, verts, indices);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_fill_fringe(
        &self,
        valid_paths: &[(usize, usize, f32)],
        woff: f32,
        body_inset_woff: f32,
        gpu_expand_fill: bool,
        verts: &mut Vec<VVertex>,
        indices: &mut Vec<u32>,
    ) {
        for &(first, count, sign) in valid_paths {
            let fringe_base = verts.len() as u32;
            for j in 0..count {
                let p1 = self.points[first + j];
                if gpu_expand_fill {
                    let nx = -p1.dmx * sign;
                    let ny = -p1.dmy * sign;
                    verts.push(VVertex { x: p1.x, y: p1.y, u: 0.5, v: nx, stroke_dist: ny, clip_radius: 0.0 });
                    verts.push(VVertex { x: p1.x, y: p1.y, u: 0.0, v: nx, stroke_dist: ny, clip_radius: 0.0 });
                } else {
                    let ix = p1.x + p1.dmx * body_inset_woff * sign;
                    let iy = p1.y + p1.dmy * body_inset_woff * sign;
                    let ox = p1.x - p1.dmx * woff * sign;
                    let oy = p1.y - p1.dmy * woff * sign;
                    verts.push(VVertex::new(
                        if ix.is_finite() { ix } else { p1.x },
                        if iy.is_finite() { iy } else { p1.y },
                        0.5,
                        1.0,
                    ));
                    verts.push(VVertex::new(
                        if ox.is_finite() { ox } else { p1.x },
                        if oy.is_finite() { oy } else { p1.y },
                        0.0,
                        1.0,
                    ));
                }
            }
            for j in 0..count as u32 {
                let j1 = if j + 1 < count as u32 { j + 1 } else { 0 };
                let a = fringe_base + j * 2;
                let b = fringe_base + j1 * 2;
                indices.extend_from_slice(&[a, a + 1, b, a + 1, b + 1, b]);
            }
        }
    }

    /// Appends ONLY the AA fringe of the flattened path into `verts` / `indices`.
    pub fn fill_fringe_into(
        &mut self,
        aa: f32,
        line_join: LineJoin,
        miter_limit: f32,
        gpu_expand_fill: bool,
        verts: &mut Vec<VVertex>,
        indices: &mut Vec<u32>,
    ) {
        let woff = if aa.is_finite() && aa > 0.0 { aa * 0.5 } else { return };
        self.calculate_joins(woff, line_join, miter_limit);
        let mut valid_paths: Vec<(usize, usize, f32)> = self
            .paths
            .iter()
            .filter(|sp| sp.count >= 3)
            .map(|sp| (sp.first, sp.count, 1.0))
            .collect();
        if valid_paths.is_empty() {
            return;
        }
        let fill_rule = if self.uses_nonzero_fill() {
            InternalFillRule::NonZero
        } else {
            InternalFillRule::EvenOdd
        };
        let body_inset_woff = if matches!(fill_rule, InternalFillRule::EvenOdd) { 0.0 } else { woff };
        self.compute_fill_signs(&mut valid_paths, fill_rule);
        self.emit_fill_fringe(&valid_paths, woff, body_inset_woff, gpu_expand_fill, verts, indices);
    }

    fn compute_fill_signs(&self, valid_paths: &mut [(usize, usize, f32)], fill_rule: InternalFillRule) {
        if self.trust_fill_winding && valid_paths.len() >= 2 {
            let mut areas: Vec<f32> = Vec::with_capacity(valid_paths.len());
            let mut max_area = -1.0f32;
            let mut fill_sign = 1.0f32;
            for &(first, count, _) in valid_paths.iter() {
                let area = poly_area(&self.points[first..first + count]);
                areas.push(area);
                if area.abs() > max_area {
                    max_area = area.abs();
                    fill_sign = if area >= 0.0 { 1.0 } else { -1.0 };
                }
            }
            for (vp, &area) in valid_paths.iter_mut().zip(&areas) {
                vp.2 = fill_sign;
                let sliver = area.abs() < max_area * 1e-2;
                let hole_wound = (area >= 0.0) != (fill_sign >= 0.0);
                if sliver && hole_wound {
                    vp.2 = 0.0;
                }
            }
            if valid_paths.iter().any(|vp| vp.2 == 0.0) {
                self.probe_fill_signs_inner(valid_paths, fill_rule, true);
            }
        } else {
            self.probe_fill_signs_inner(valid_paths, fill_rule, false);
        }
    }

    fn probe_fill_signs_inner(
        &self,
        valid_paths: &mut [(usize, usize, f32)],
        fill_rule: InternalFillRule,
        only_sentinels: bool,
    ) {
        let bboxes: Vec<[f32; 4]> = valid_paths
            .iter()
            .map(|&(first, count, _)| {
                let (mut min_x, mut min_y) = (f32::MAX, f32::MAX);
                let (mut max_x, mut max_y) = (f32::MIN, f32::MIN);
                for pt in &self.points[first..first + count] {
                    min_x = min_x.min(pt.x);
                    min_y = min_y.min(pt.y);
                    max_x = max_x.max(pt.x);
                    max_y = max_y.max(pt.y);
                }
                [min_x, min_y, max_x, max_y]
            })
            .collect();
        let bboxes_opt = Some(bboxes.as_slice());

        for i in 0..valid_paths.len() {
            if only_sentinels && valid_paths[i].2 != 0.0 {
                continue;
            }
            let (first, count, _) = valid_paths[i];
            let mut sign = 1.0f32;
            let mut found = false;

            for j in 0..count {
                let j1 = (j + 1) % count;
                let p0 = self.points[first + j];
                let p1 = self.points[first + j1];
                let mut ex = p1.x - p0.x;
                let mut ey = p1.y - p0.y;
                let e_len = ex.hypot(ey);
                if !(e_len.is_finite() && e_len > 1e-6) {
                    continue;
                }
                ex /= e_len;
                ey /= e_len;
                let (nx, ny) = (ey, -ex);
                let (mx, my) = ((p0.x + p1.x) * 0.5, (p0.y + p1.y) * 0.5);
                let base_eps = (p0.len.max(p1.len) * 1e-3).max(1e-4);

                for s in [1.0f32, 4.0, 16.0] {
                    let eps = base_eps * s;
                    let plus_filled = point_in_fill_rule(mx + nx * eps, my + ny * eps, &self.points, valid_paths, bboxes_opt, fill_rule);
                    let minus_filled = point_in_fill_rule(mx - nx * eps, my - ny * eps, &self.points, valid_paths, bboxes_opt, fill_rule);
                    if plus_filled != minus_filled {
                        sign = if plus_filled { 1.0 } else { -1.0 };
                        found = true;
                        break;
                    }
                }
                if found {
                    break;
                }
            }
            if !found {
                let area = poly_area(&self.points[first..first + count]);
                sign = if area >= 0.0 { 1.0 } else { -1.0 };
            }
            valid_paths[i].2 = sign;
        }
    }
}

fn contour_winding_at_point(px: f32, py: f32, pts: &[VPoint], first: usize, count: usize) -> i32 {
    if count < 3 || !(px.is_finite() && py.is_finite()) {
        return 0;
    }
    let mut winding = 0i32;
    for i in 0..count {
        let j = (i + 1) % count;
        let (x0, y0) = (pts[first + i].x, pts[first + i].y);
        let (x1, y1) = (pts[first + j].x, pts[first + j].y);
        if y0 <= py {
            if y1 > py {
                let is_left = (f64::from(x1) - f64::from(x0)) * (f64::from(py) - f64::from(y0))
                    - (f64::from(px) - f64::from(x0)) * (f64::from(y1) - f64::from(y0));
                if is_left > 0.0 {
                    winding += 1;
                }
            }
        } else if y1 <= py {
            let is_left = (f64::from(x1) - f64::from(x0)) * (f64::from(py) - f64::from(y0))
                - (f64::from(px) - f64::from(x0)) * (f64::from(y1) - f64::from(y0));
            if is_left < 0.0 {
                winding -= 1;
            }
        }
    }
    winding
}

fn point_in_fill_rule(
    px: f32,
    py: f32,
    pts: &[VPoint],
    contours: &[(usize, usize, f32)],
    bboxes: Option<&[[f32; 4]]>,
    fill_rule: InternalFillRule,
) -> bool {
    let mut winding = 0i32;
    for (k, &(first, count, _)) in contours.iter().enumerate() {
        if let Some(bboxes) = bboxes {
            let bb = &bboxes[k];
            if px < bb[0] || py < bb[1] || px > bb[2] || py > bb[3] {
                continue;
            }
        }
        winding += contour_winding_at_point(px, py, pts, first, count);
    }
    match fill_rule {
        InternalFillRule::NonZero => winding != 0,
        InternalFillRule::EvenOdd => (winding & 1) != 0,
    }
}
