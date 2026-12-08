//! Shared pure-Rust SVG 2 geometry pipeline for BOTH GPU and software backends:
//! - Shape-to-path builders (`rect_to_path` with distinct `rx`/`ry`, `ellipse_to_path`).
//! - Bounded, finite-checked Bezier flattening (`flatten_path`).
//! - Stroke dashing (`dash_subpaths`) with zero-length dash support for dotted lines.
//! - Consistent-winding stroke outline expansion (`expand_stroke_outline`) fixing join winding holes.
//! - Exact SVG 2 two-circle radial gradient solver (`eval_radial_t`) and `apply_spread`.

use crate::path::{LineCap, LineJoin, PathCmd, VectorPath};
use crate::values::SpreadMethod;
use std::f32::consts::{PI, TAU};

const KAPPA: f32 = 0.552_284_8;
const MAX_DASH_SEGMENTS: usize = 65_536;

/// A flattened 2D polyline subpath.
#[derive(Clone, Debug, PartialEq)]
pub struct Polyline {
    pub pts: Vec<[f32; 2]>,
    pub closed: bool,
}

/// Converts an SVG `<rect>` with distinct `rx`/`ry` corner radii into a `VectorPath`.
pub fn rect_to_path(x: f32, y: f32, w: f32, h: f32, rx: f32, ry: f32) -> VectorPath {
    let mut path = VectorPath::new();
    if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0) {
        return path;
    }
    let rx = if rx.is_finite() { rx.max(0.0).min(w * 0.5) } else { 0.0 };
    let ry = if ry.is_finite() { ry.max(0.0).min(h * 0.5) } else { 0.0 };
    if rx <= 1e-5 || ry <= 1e-5 {
        path.rect(x, y, w, h);
        return path;
    }
    let (kx, ky) = (rx * KAPPA, ry * KAPPA);
    let (x2, y2) = (x + w, y + h);
    path.move_to(x + rx, y);
    path.line_to(x2 - rx, y);
    path.bezier_to(x2 - rx + kx, y, x2, y + ry - ky, x2, y + ry);
    path.line_to(x2, y2 - ry);
    path.bezier_to(x2, y2 - ry + ky, x2 - rx + kx, y2, x2 - rx, y2);
    path.line_to(x + rx, y2);
    path.bezier_to(x + rx - kx, y2, x, y2 - ry + ky, x, y2 - ry);
    path.line_to(x, y + ry);
    path.bezier_to(x, y + ry - ky, x + rx - kx, y, x + rx, y);
    path.close();
    path
}

/// Converts an SVG `<ellipse>` (or `<circle>` when `rx == ry`) into a `VectorPath`.
pub fn ellipse_to_path(cx: f32, cy: f32, rx: f32, ry: f32) -> VectorPath {
    let mut path = VectorPath::new();
    if !(cx.is_finite() && cy.is_finite() && rx.is_finite() && ry.is_finite() && rx > 0.0 && ry > 0.0) {
        return path;
    }
    let (kx, ky) = (rx * KAPPA, ry * KAPPA);
    path.move_to(cx + rx, cy);
    path.bezier_to(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry);
    path.bezier_to(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy);
    path.bezier_to(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry);
    path.bezier_to(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy);
    path.close();
    path
}

/// Flattens a `VectorPath` into polylines within chord tolerance `tol`, enforcing `max_vertices`
/// and filtering non-finite coordinates.
pub fn flatten_path(path: &VectorPath, tol: f32, max_vertices: usize) -> Vec<Polyline> {
    let tol = if tol.is_finite() && tol > 1e-4 { tol } else { 0.25 };
    let cap = max_vertices.max(1);
    let mut out: Vec<Polyline> = Vec::new();
    let mut total = 0usize;
    let mut cur = [0.0f32; 2];

    for cmd in &path.cmds {
        if total >= cap {
            break;
        }
        match *cmd {
            PathCmd::MoveTo(x, y) => {
                if !(x.is_finite() && y.is_finite()) {
                    continue;
                }
                out.push(Polyline { pts: vec![[x, y]], closed: false });
                total += 1;
                cur = [x, y];
            }
            PathCmd::LineTo(x, y) => {
                if !(x.is_finite() && y.is_finite()) {
                    continue;
                }
                if let Some(sub) = out.last_mut() {
                    sub.pts.push([x, y]);
                    total += 1;
                }
                cur = [x, y];
            }
            PathCmd::BezierTo(cx1, cy1, cx2, cy2, x, y) => {
                if !(cx1.is_finite() && cy1.is_finite() && cx2.is_finite() && cy2.is_finite() && x.is_finite() && y.is_finite()) {
                    continue;
                }
                if let Some(sub) = out.last_mut() {
                    flatten_cubic(cur, [cx1, cy1], [cx2, cy2], [x, y], tol, 0, cap, &mut total, &mut sub.pts);
                }
                cur = [x, y];
            }
            PathCmd::Close => {
                if let Some(sub) = out.last_mut() {
                    sub.closed = true;
                    if let Some(&first) = sub.pts.first() {
                        cur = first;
                    }
                }
            }
            PathCmd::Winding(_) => {}
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn flatten_cubic(
    p0: [f32; 2],
    p1: [f32; 2],
    p2: [f32; 2],
    p3: [f32; 2],
    tol: f32,
    depth: u8,
    cap: usize,
    total: &mut usize,
    out: &mut Vec<[f32; 2]>,
) {
    if *total >= cap {
        return;
    }
    let d1 = (3.0 * p1[0] - 2.0 * p0[0] - p3[0]).abs().max((3.0 * p2[0] - p0[0] - 2.0 * p3[0]).abs());
    let d2 = (3.0 * p1[1] - 2.0 * p0[1] - p3[1]).abs().max((3.0 * p2[1] - p0[1] - 2.0 * p3[1]).abs());
    if depth >= 10 || (d1 + d2) <= 16.0 * tol || !(d1.is_finite() && d2.is_finite()) {
        out.push(p3);
        *total += 1;
        return;
    }
    let mid = |a: [f32; 2], b: [f32; 2]| [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])];
    let (p01, p12, p23) = (mid(p0, p1), mid(p1, p2), mid(p2, p3));
    let (p012, p123) = (mid(p01, p12), mid(p12, p23));
    let m = mid(p012, p123);
    if !(m[0].is_finite() && m[1].is_finite()) {
        out.push(p3);
        *total += 1;
        return;
    }
    flatten_cubic(p0, p01, p012, m, tol, depth + 1, cap, total, out);
    flatten_cubic(m, p123, p23, p3, tol, depth + 1, cap, total, out);
}

/// Computes `[min_x, min_y, max_x, max_y]` of all finite points across `subpaths`.
pub fn subpaths_bbox(subpaths: &[Polyline]) -> Option<[f32; 4]> {
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for sub in subpaths {
        for &[x, y] in &sub.pts {
            if x.is_finite() && y.is_finite() {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    (min_x <= max_x && min_y <= max_y).then_some([min_x, min_y, max_x, max_y])
}

/// Computes signed area of a closed polygon in `f64` precision.
/// Positive = CCW in standard Cartesian coordinates.
pub fn signed_area(pts: &[[f32; 2]]) -> f32 {
    if pts.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0f64;
    let n = pts.len();
    for i in 0..n {
        let a = pts[i];
        let b = pts[(i + 1) % n];
        sum += f64::from(a[0]) * f64::from(b[1]) - f64::from(b[0]) * f64::from(a[1]);
    }
    (sum * 0.5) as f32
}

/// Tests whether `(px, py)` lies inside `subpaths` under NonZero (`even_odd = false`) or EvenOdd (`even_odd = true`).
pub fn point_in_subpaths(px: f32, py: f32, subpaths: &[Polyline], even_odd: bool) -> bool {
    if !(px.is_finite() && py.is_finite()) {
        return false;
    }
    let mut winding = 0i32;
    for sub in subpaths {
        let n = sub.pts.len();
        if n < 3 {
            continue;
        }
        for i in 0..n {
            let a = sub.pts[i];
            let b = sub.pts[(i + 1) % n];
            if a[1] <= py {
                if b[1] > py {
                    let left = (f64::from(b[0]) - f64::from(a[0])) * (f64::from(py) - f64::from(a[1]))
                        - (f64::from(px) - f64::from(a[0])) * (f64::from(b[1]) - f64::from(a[1]));
                    if left > 0.0 {
                        winding += 1;
                    }
                }
            } else if b[1] <= py {
                let left = (f64::from(b[0]) - f64::from(a[0])) * (f64::from(py) - f64::from(a[1]))
                    - (f64::from(px) - f64::from(a[0])) * (f64::from(b[1]) - f64::from(a[1]));
                if left < 0.0 {
                    winding -= 1;
                }
            }
        }
    }
    if even_odd { (winding & 1) != 0 } else { winding != 0 }
}

/// Splits flattened `subpaths` according to SVG `stroke-dasharray` and `stroke-dashoffset`.
/// Properly emits zero-length dash polylines (`[p, p]`) for zero-length ON dashes (e.g. `"0 10"`),
/// so `LineCap::Round` / `LineCap::Square` render dotted lines per SVG 2 §13.5.4.
pub fn dash_subpaths(subpaths: &[Polyline], pattern: &[f32], offset: f32) -> Vec<Polyline> {
    if pattern.is_empty() || pattern.iter().any(|&v| !v.is_finite() || v < 0.0) {
        return subpaths.to_vec();
    }
    let pat: Vec<f32> = if pattern.len() % 2 == 1 {
        pattern.iter().chain(pattern.iter()).copied().collect()
    } else {
        pattern.to_vec()
    };
    let period: f32 = pat.iter().sum();
    if !(period.is_finite() && period > 1e-6) {
        return Vec::new();
    }
    let offset = if offset.is_finite() { offset } else { 0.0 };
    let mut out = Vec::new();

    for sub in subpaths {
        if out.len() >= MAX_DASH_SEGMENTS {
            break;
        }
        if sub.pts.len() < 2 {
            if sub.pts.len() == 1 && pat[0] >= 0.0 {
                out.push(Polyline { pts: vec![sub.pts[0], sub.pts[0]], closed: false });
            }
            continue;
        }
        let mut pts = sub.pts.clone();
        if sub.closed && pts.first() != pts.last() {
            pts.push(pts[0]);
        }

        let mut phase = offset.rem_euclid(period);
        let mut idx = 0usize;
        let mut steps = 0usize;
        while phase > 0.0 && phase >= pat[idx] && steps < pat.len() {
            phase -= pat[idx];
            idx = (idx + 1) % pat.len();
            steps += 1;
        }
        let mut rem = (pat[idx] - phase).max(0.0);
        let mut on = idx % 2 == 0;
        let first_dash_idx = out.len();
        let started_on = on && rem > 1e-6;
        let mut cur_dash: Vec<[f32; 2]> = Vec::new();

        // Handle leading zero-length dashes at the starting point of the subpath.
        let mut zero_guard = 0usize;
        while rem <= 1e-6 && zero_guard < pat.len() {
            if on && out.len() < MAX_DASH_SEGMENTS {
                out.push(Polyline { pts: vec![pts[0], pts[0]], closed: false });
            }
            idx = (idx + 1) % pat.len();
            on = idx % 2 == 0;
            rem = pat[idx];
            zero_guard += 1;
        }

        for seg in pts.windows(2) {
            if out.len() >= MAX_DASH_SEGMENTS {
                break;
            }
            let (mut a, b) = (seg[0], seg[1]);
            let mut seg_len = (b[0] - a[0]).hypot(b[1] - a[1]);
            if !(seg_len.is_finite() && seg_len > 1e-6) {
                continue;
            }
            let (dx, dy) = ((b[0] - a[0]) / seg_len, (b[1] - a[1]) / seg_len);
            while seg_len > 1e-6 && out.len() < MAX_DASH_SEGMENTS {
                let take = seg_len.min(rem);
                let next = [a[0] + dx * take, a[1] + dy * take];
                if on && take > 0.0 {
                    if cur_dash.is_empty() {
                        cur_dash.push(a);
                    }
                    cur_dash.push(next);
                }
                a = next;
                seg_len -= take;
                rem -= take;
                if rem <= 1e-6 {
                    if on && cur_dash.len() >= 2 {
                        out.push(Polyline { pts: std::mem::take(&mut cur_dash), closed: false });
                    }
                    idx = (idx + 1) % pat.len();
                    on = idx % 2 == 0;
                    rem = pat[idx];
                    // Emit zero-length ON dashes immediately at `a`.
                    let mut zg = 0usize;
                    while rem <= 1e-6 && zg < pat.len() && out.len() < MAX_DASH_SEGMENTS {
                        if on {
                            out.push(Polyline { pts: vec![a, a], closed: false });
                        }
                        idx = (idx + 1) % pat.len();
                        on = idx % 2 == 0;
                        rem = pat[idx];
                        zg += 1;
                    }
                }
            }
        }

        if on && cur_dash.len() >= 2 && out.len() < MAX_DASH_SEGMENTS {
            if sub.closed && started_on {
                if out.len() > first_dash_idx {
                    let first = &mut out[first_dash_idx].pts;
                    cur_dash.pop();
                    cur_dash.extend_from_slice(first);
                    *first = cur_dash;
                } else {
                    cur_dash.pop();
                    out.push(Polyline { pts: cur_dash, closed: true });
                }
            } else {
                out.push(Polyline { pts: cur_dash, closed: false });
            }
        }
    }
    out
}

fn ensure_positive_winding(mut pts: Vec<[f32; 2]>) -> Polyline {
    if signed_area(&pts) < 0.0 {
        pts.reverse();
    }
    Polyline { pts, closed: true }
}

fn adaptive_circle_segments(radius: f32) -> usize {
    if !(radius.is_finite() && radius > 0.0) {
        return 12;
    }
    let step = 2.0 * (radius / (radius + 0.25)).clamp(-1.0, 1.0).acos();
    if step > 1e-4 {
        ((TAU / step).ceil() as usize).clamp(12, 64)
    } else {
        16
    }
}

fn add_circle_fan(out: &mut Vec<Polyline>, c: [f32; 2], r: f32) {
    let segs = adaptive_circle_segments(r);
    let mut pts = Vec::with_capacity(segs);
    for i in 0..segs {
        let (s, co) = (TAU * i as f32 / segs as f32).sin_cos();
        pts.push([c[0] + r * co, c[1] + r * s]);
    }
    out.push(ensure_positive_winding(pts));
}

fn add_cap(out: &mut Vec<Polyline>, p: [f32; 2], dir: [f32; 2], n: [f32; 2], hw: f32, cap: LineCap) {
    match cap {
        LineCap::Butt => {}
        LineCap::Square => {
            let e = [p[0] + dir[0] * hw, p[1] + dir[1] * hw];
            out.push(ensure_positive_winding(vec![
                [p[0] - n[0], p[1] - n[1]],
                [e[0] - n[0], e[1] - n[1]],
                [e[0] + n[0], e[1] + n[1]],
                [p[0] + n[0], p[1] + n[1]],
            ]));
        }
        LineCap::Round => add_circle_fan(out, p, hw),
    }
}

#[allow(clippy::too_many_arguments)]
fn add_join(
    out: &mut Vec<Polyline>,
    v: [f32; 2],
    t0: [f32; 2],
    n0: [f32; 2],
    t1: [f32; 2],
    n1: [f32; 2],
    hw: f32,
    join: LineJoin,
    miter_limit: f32,
) {
    let cross = t0[0] * t1[1] - t0[1] * t1[0];
    if !cross.is_finite() || cross.abs() < 1e-5 {
        return;
    }
    let sign = if cross > 0.0 { -1.0 } else { 1.0 };
    let p0 = [v[0] + sign * n0[0], v[1] + sign * n0[1]];
    let p1 = [v[0] + sign * n1[0], v[1] + sign * n1[1]];
    match join {
        LineJoin::Bevel => {
            out.push(ensure_positive_winding(vec![v, p0, p1]));
        }
        LineJoin::Round => {
            // Emit an adaptive arc sector from p0 to p1 around v with consistent positive winding.
            let a0 = (p0[1] - v[1]).atan2(p0[0] - v[0]);
            let a1 = (p1[1] - v[1]).atan2(p1[0] - v[0]);
            let mut sweep = a1 - a0;
            if sweep > PI {
                sweep -= TAU;
            } else if sweep < -PI {
                sweep += TAU;
            }
            let full_segs = adaptive_circle_segments(hw);
            let segs = ((sweep.abs() / TAU * full_segs as f32).ceil() as usize).clamp(2, 64);
            let mut pts = Vec::with_capacity(segs + 2);
            pts.push(v);
            for k in 0..=segs {
                let ang = a0 + sweep * (k as f32 / segs as f32);
                let (s, c) = ang.sin_cos();
                pts.push([v[0] + hw * c, v[1] + hw * s]);
            }
            out.push(ensure_positive_winding(pts));
        }
        LineJoin::Miter => {
            let k = ((p1[0] - p0[0]) * t1[1] - (p1[1] - p0[1]) * t1[0]) / cross;
            let m = [p0[0] + t0[0] * k, p0[1] + t0[1] * k];
            let dist = (m[0] - v[0]).hypot(m[1] - v[1]);
            if dist.is_finite() && dist <= miter_limit * hw {
                out.push(ensure_positive_winding(vec![v, p0, m, p1]));
            } else {
                out.push(ensure_positive_winding(vec![v, p0, p1]));
            }
        }
    }
}

/// Expands flattened `subpaths` into filled stroke polygons with **strictly consistent positive
/// winding** across all segment quads, caps, and joins (eliminating join winding holes under NonZero!).
/// Also renders zero-length subpaths (e.g. zero-length dashes) with round/square caps.
pub fn expand_stroke_outline(
    subpaths: &[Polyline],
    half_width: f32,
    cap: LineCap,
    join: LineJoin,
    miter_limit: f32,
) -> Vec<Polyline> {
    if !(half_width.is_finite() && half_width > 0.0) {
        return Vec::new();
    }
    let miter_limit = if miter_limit.is_finite() && miter_limit >= 1.0 { miter_limit } else { 4.0 };
    let mut polys = Vec::new();

    for sub in subpaths {
        if sub.pts.is_empty() {
            continue;
        }
        let n = sub.pts.len();
        let mut segs: Vec<([f32; 2], [f32; 2], [f32; 2], [f32; 2])> = Vec::new();
        if n >= 2 {
            let count = if sub.closed { n } else { n - 1 };
            for i in 0..count {
                let (a, b) = (sub.pts[i], sub.pts[(i + 1) % n]);
                if !(a[0].is_finite() && a[1].is_finite() && b[0].is_finite() && b[1].is_finite()) {
                    continue;
                }
                let len = (b[0] - a[0]).hypot(b[1] - a[1]);
                if len <= 1e-6 {
                    continue;
                }
                let t = [(b[0] - a[0]) / len, (b[1] - a[1]) / len];
                let nr = [-t[1] * half_width, t[0] * half_width];
                segs.push((a, b, t, nr));
                polys.push(ensure_positive_winding(vec![
                    [a[0] - nr[0], a[1] - nr[1]],
                    [b[0] - nr[0], b[1] - nr[1]],
                    [b[0] + nr[0], b[1] + nr[1]],
                    [a[0] + nr[0], a[1] + nr[1]],
                ]));
            }
        }
        if segs.is_empty() {
            // Zero-length subpath (including zero-length dash `[p, p]`): emit round/square dot!
            let p = sub.pts[0];
            if p[0].is_finite() && p[1].is_finite() {
                match cap {
                    LineCap::Butt => {}
                    LineCap::Round => add_circle_fan(&mut polys, p, half_width),
                    LineCap::Square => {
                        polys.push(ensure_positive_winding(vec![
                            [p[0] - half_width, p[1] - half_width],
                            [p[0] + half_width, p[1] - half_width],
                            [p[0] + half_width, p[1] + half_width],
                            [p[0] - half_width, p[1] + half_width],
                        ]));
                    }
                }
            }
            continue;
        }
        if !sub.closed {
            if let (Some(&(a, _, t0, n0)), Some(&(_, b, t1, n1))) = (segs.first(), segs.last()) {
                add_cap(&mut polys, a, [-t0[0], -t0[1]], n0, half_width, cap);
                add_cap(&mut polys, b, t1, n1, half_width, cap);
            }
        }
        let join_count = if sub.closed { segs.len() } else { segs.len() - 1 };
        for i in 0..join_count {
            let (_, v, t0, n0) = segs[i];
            let (_, _, t1, n1) = segs[(i + 1) % segs.len()];
            add_join(&mut polys, v, t0, n0, t1, n1, half_width, join, miter_limit);
        }
    }
    polys
}

/// Exact SVG 2 two-circle radial gradient parameter `t` at point `p`, given outer circle `(c, r)`
/// and focal circle `(f, fr)`.
/// Solves `(|dc|^2 - dr^2) t^2 - 2 (dp·dc + fr·dr) t + (|dp|^2 - fr^2) = 0` in `f64`,
/// clamping `f` inside `0.999 * r` of `c` when `fr == 0` (SVG 1.1 §13.2.3).
pub fn eval_radial_t(p: [f32; 2], c: [f32; 2], mut f: [f32; 2], r: f32, fr: f32) -> Option<f32> {
    if !(p[0].is_finite() && p[1].is_finite() && c[0].is_finite() && c[1].is_finite()
        && f[0].is_finite() && f[1].is_finite() && r.is_finite() && fr.is_finite()
        && r >= 0.0 && fr >= 0.0)
    {
        return None;
    }
    if fr <= 1e-6 {
        if r <= 1e-6 {
            return None;
        }
        let fxc = f64::from(f[0]) - f64::from(c[0]);
        let fyc = f64::from(f[1]) - f64::from(c[1]);
        let dist = fxc.hypot(fyc);
        let max_dist = f64::from(r) * 0.999;
        if dist >= max_dist && dist > 0.0 {
            let scale = max_dist / dist;
            f[0] = (f64::from(c[0]) + fxc * scale) as f32;
            f[1] = (f64::from(c[1]) + fyc * scale) as f32;
        }
    }

    let dcx = f64::from(c[0]) - f64::from(f[0]);
    let dcy = f64::from(c[1]) - f64::from(f[1]);
    let dpx = f64::from(p[0]) - f64::from(f[0]);
    let dpy = f64::from(p[1]) - f64::from(f[1]);
    let fr64 = f64::from(fr);
    let dr = f64::from(r) - fr64;

    let a = dcx * dcx + dcy * dcy - dr * dr;
    let b = dpx * dcx + dpy * dcy + fr64 * dr;
    let cc = dpx * dpx + dpy * dpy - fr64 * fr64;

    if a.abs() < 1e-12 {
        if b.abs() < 1e-12 {
            return None;
        }
        let t = cc / (2.0 * b);
        if t.is_finite() && fr64 + t * dr >= -1e-6 {
            return Some(t as f32);
        }
        return None;
    }

    let disc = b * b - a * cc;
    if disc < -1e-9 {
        return None;
    }
    let sqrt_d = disc.max(0.0).sqrt();
    let t0 = (b + sqrt_d) / a;
    let t1 = (b - sqrt_d) / a;

    let mut best: Option<f64> = None;
    for t in [t0, t1] {
        if t.is_finite() && fr64 + t * dr >= -1e-5 {
            best = Some(match best {
                Some(prev) => prev.max(t),
                None => t,
            });
        }
    }
    best.map(|t| if t.abs() < 1e-7 { 0.0 } else { t as f32 })
}

/// Applies SVG gradient `SpreadMethod` (`Pad`, `Repeat`, `Reflect`) to parameter `t`.
pub fn apply_spread(t: f32, spread: SpreadMethod) -> f32 {
    if !t.is_finite() {
        return 0.0;
    }
    match spread {
        SpreadMethod::Pad => t.clamp(0.0, 1.0),
        SpreadMethod::Repeat => t.rem_euclid(1.0),
        SpreadMethod::Reflect => {
            let m = t.rem_euclid(2.0);
            if m > 1.0 { 2.0 - m } else { m }
        }
    }
}
