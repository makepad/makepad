//! Plane calibration (2- or 3-corner touch) and multi-stroke vector drawing planner
//! for the UF850 with a taped pencil or pen.
//!
//! Holding flange orientation constant (`axes_ref` captured at P0) guarantees that
//! any rigid pencil taped at an arbitrary angle/length translates by the exact same
//! Cartesian `(dx, dy, dz)` vector as the bare flange — zero TCP calibration needed.

use crate::kinematics::{
    flange_frame, solve_ik_tracked, IkTarget, IK_MAX_STEP_JUMP_RAD,
};
use crate::workspace::{Point, Pose};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawShape {
    Circle,
    Star,
    Smiley,
    Square,
    Spiral,
    Makepad,
}

impl DrawShape {
    pub fn from_index(i: usize) -> Self {
        match i {
            0 => Self::Circle,
            1 => Self::Star,
            2 => Self::Smiley,
            3 => Self::Square,
            4 => Self::Spiral,
            _ => Self::Makepad,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Circle => "Circle",
            Self::Star => "Star",
            Self::Smiley => "Smiley",
            Self::Square => "Square",
            Self::Spiral => "Spiral",
            Self::Makepad => "MAKEPAD",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DrawPlane {
    pub origin: Point,
    pub axes_ref: [Point; 3],
    pub u_hat: Point,
    pub v_hat: Point,
    pub n_hat: Point,
    pub width_mm: f64,
    pub height_mm: f64,
    pub z_offset_mm: f64,
}

fn sub(a: Point, b: Point) -> Point {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn add(a: Point, b: Point) -> Point {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn scale(a: Point, s: f64) -> Point {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn dot(a: Point, b: Point) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: Point, b: Point) -> Point {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn norm(a: Point) -> f64 {
    dot(a, a).sqrt()
}

fn normalize(a: Point) -> Option<Point> {
    let n = norm(a);
    if !n.is_finite() || n < 1e-6 {
        None
    } else {
        Some([a[0] / n, a[1] / n, a[2] / n])
    }
}

impl DrawPlane {
    /// Builds a drawing plane from 2 corners (`p0`, `p1` -> horizontal square with +Z up)
    /// or 3 corners (`p0` origin, `p1` +X right edge, `p2` +Y top edge -> arbitrary 3D plane).
    pub fn from_corners(
        p0: Point,
        axes_ref: [Point; 3],
        p1: Point,
        p2: Option<Point>,
        flip_normal: bool,
        z_offset_mm: f64,
    ) -> Result<Self, String> {
        let du = sub(p1, p0);
        let width_mm = norm(du);
        if !width_mm.is_finite() || width_mm < 20.0 {
            return Err("P0 and P1 must be at least 20 mm apart.".into());
        }
        let u_hat = normalize(du).ok_or("Invalid P0->P1 direction.")?;

        let (v_hat, height_mm, mut n_hat) = if let Some(p2) = p2 {
            let dv_raw = sub(p2, p0);
            let proj = dot(dv_raw, u_hat);
            let dv_perp = sub(dv_raw, scale(u_hat, proj));
            let h = norm(dv_perp);
            if !h.is_finite() || h < 20.0 {
                return Err("P2 must be at least 20 mm off the P0->P1 line.".into());
            }
            let v_hat = normalize(dv_perp).ok_or("Invalid P0->P2 direction.")?;
            let n_hat = normalize(cross(u_hat, v_hat)).ok_or("Degenerate plane corners.")?;
            (v_hat, h, n_hat)
        } else {
            // 2-corner mode: build a horizontal/gravity-up plane using world +Z (fallback +Y)
            let ref_up = if u_hat[2].abs() < 0.9 {
                [0.0, 0.0, 1.0]
            } else {
                [0.0, 1.0, 0.0]
            };
            let v_hat = normalize(cross(ref_up, u_hat)).ok_or("Degenerate 2-corner plane.")?;
            let n_hat = normalize(cross(u_hat, v_hat)).ok_or("Degenerate 2-corner normal.")?;
            (v_hat, width_mm, n_hat)
        };

        // Orient normal upward (+Z) by default when plane isn't purely vertical so pen lift
        // always pulls UP off a table; user can toggle flip_normal for inverted/wall planes.
        if n_hat[2] < -0.15 {
            n_hat = scale(n_hat, -1.0);
        }
        if flip_normal {
            n_hat = scale(n_hat, -1.0);
        }

        Ok(Self {
            origin: p0,
            axes_ref,
            u_hat,
            v_hat,
            n_hat,
            width_mm,
            height_mm,
            z_offset_mm,
        })
    }

    /// Fallback horizontal plane centered on the current flange pose when the user
    /// presses Draw without teaching corners first.
    pub fn centered_horizontal(q: Pose, size_mm: f64, z_offset_mm: f64) -> Self {
        let (center, axes_ref) = flange_frame(q);
        let half = size_mm * 0.5;
        Self {
            origin: [center[0] - half, center[1] - half, center[2]],
            axes_ref,
            u_hat: [1.0, 0.0, 0.0],
            v_hat: [0.0, 1.0, 0.0],
            n_hat: [0.0, 0.0, 1.0],
            width_mm: size_mm,
            height_mm: size_mm,
            z_offset_mm,
        }
    }

    /// Maps normalized plane coordinates `(u, v)` in `0..=1` plus normal lift `lift_mm`
    /// into base-frame 3D mm.
    pub fn point_at(&self, u_norm: f64, v_norm: f64, lift_mm: f64) -> Point {
        let du = scale(self.u_hat, u_norm * self.width_mm);
        let dv = scale(self.v_hat, v_norm * self.height_mm);
        let dn = scale(self.n_hat, self.z_offset_mm + lift_mm);
        add(add(add(self.origin, du), dv), dn)
    }

    /// Four 3D corner points of the plane rectangle (at touch height, lift=0) for 3D preview.
    pub fn corners_3d(&self) -> [Point; 4] {
        [
            self.point_at(0.0, 0.0, 0.0),
            self.point_at(1.0, 0.0, 0.0),
            self.point_at(1.0, 1.0, 0.0),
            self.point_at(0.0, 1.0, 0.0),
        ]
    }

    /// Tilt angle of plane normal from vertical +Z in degrees (0° = flat table, 90° = vertical wall).
    pub fn tilt_deg(&self) -> f64 {
        self.n_hat[2].abs().clamp(0.0, 1.0).acos().to_degrees()
    }
}

/// Returns normalized 2D strokes in `[0..1, 0..1]` for the selected shape.
/// Aspects that should stay circular/isotropic are scaled using `width_mm` and `height_mm`.
pub fn shape_strokes(shape: DrawShape, width_mm: f64, height_mm: f64) -> Vec<Vec<[f64; 2]>> {
    let min_dim = width_mm.min(height_mm).max(1.0);
    let rx = (0.38 * min_dim) / width_mm.max(1.0);
    let ry = (0.38 * min_dim) / height_mm.max(1.0);
    let cx = 0.5;
    let cy = 0.5;

    match shape {
        DrawShape::Circle => {
            let n = 36usize;
            let pts = (0..=n)
                .map(|i| {
                    let a = (i as f64) * std::f64::consts::TAU / (n as f64);
                    [cx + rx * a.cos(), cy + ry * a.sin()]
                })
                .collect();
            vec![pts]
        }
        DrawShape::Square => {
            vec![vec![
                [cx - rx, cy - ry],
                [cx + rx, cy - ry],
                [cx + rx, cy + ry],
                [cx - rx, cy + ry],
                [cx - rx, cy - ry],
            ]]
        }
        DrawShape::Star => {
            let mut pts = Vec::with_capacity(11);
            for i in 0..=10 {
                let r_scale = if i % 2 == 0 { 1.0 } else { 0.40 };
                let a = std::f64::consts::FRAC_PI_2 + (i as f64) * std::f64::consts::PI / 5.0;
                pts.push([cx + rx * r_scale * a.cos(), cy + ry * r_scale * a.sin()]);
            }
            vec![pts]
        }
        DrawShape::Smiley => {
            let face: Vec<[f64; 2]> = (0..=32)
                .map(|i| {
                    let a = (i as f64) * std::f64::consts::TAU / 32.0;
                    [cx + rx * a.cos(), cy + ry * a.sin()]
                })
                .collect();
            let eye = |ex: f64, ey: f64| -> Vec<[f64; 2]> {
                (0..=8)
                    .map(|i| {
                        let a = (i as f64) * std::f64::consts::TAU / 8.0;
                        [ex + rx * 0.11 * a.cos(), ey + ry * 0.11 * a.sin()]
                    })
                    .collect()
            };
            let left_eye = eye(cx - rx * 0.34, cy + ry * 0.28);
            let right_eye = eye(cx + rx * 0.34, cy + ry * 0.28);
            let smile: Vec<[f64; 2]> = (0..=16)
                .map(|i| {
                    let t = i as f64 / 16.0;
                    let a = -std::f64::consts::PI * (0.82 - 0.64 * t);
                    [cx + rx * 0.56 * a.cos(), cy - ry * 0.05 + ry * 0.52 * a.sin()]
                })
                .collect();
            vec![face, left_eye, right_eye, smile]
        }
        DrawShape::Spiral => {
            let turns = 3.0;
            let steps = 72usize;
            let pts = (0..=steps)
                .map(|i| {
                    let t = i as f64 / steps as f64;
                    let a = t * turns * std::f64::consts::TAU;
                    let r = 0.08 + 0.92 * t;
                    [cx + rx * r * a.cos(), cy + ry * r * a.sin()]
                })
                .collect();
            vec![pts]
        }
        DrawShape::Makepad => {
            // 7 clean block letters "MAKEPAD" mapped cleanly into [0.08..0.92] × [0.30..0.70]
            let glyphs: [&[&[[f64; 2]]]; 7] = [
                // M
                &[&[[0.0, 0.0], [0.0, 1.0], [0.5, 0.45], [1.0, 1.0], [1.0, 0.0]]],
                // A
                &[&[[0.0, 0.0], [0.5, 1.0], [1.0, 0.0]], &[[0.22, 0.38], [0.78, 0.38]]],
                // K
                &[&[[0.0, 0.0], [0.0, 1.0]], &[[0.95, 1.0], [0.0, 0.48], [1.0, 0.0]]],
                // E
                &[
                    &[[1.0, 1.0], [0.0, 1.0], [0.0, 0.0], [1.0, 0.0]],
                    &[[0.0, 0.52], [0.80, 0.52]],
                ],
                // P
                &[&[[0.0, 0.0], [0.0, 1.0], [0.85, 1.0], [1.0, 0.78], [0.85, 0.52], [0.0, 0.52]]],
                // A
                &[&[[0.0, 0.0], [0.5, 1.0], [1.0, 0.0]], &[[0.22, 0.38], [0.78, 0.38]]],
                // D
                &[&[[0.0, 0.0], [0.0, 1.0], [0.70, 1.0], [1.0, 0.72], [1.0, 0.28], [0.70, 0.0], [0.0, 0.0]]],
            ];
            let margin_x = 0.08;
            let span_x = 1.0 - 2.0 * margin_x;
            let cell = span_x / 7.0;
            let gw = cell * 0.74;
            let gh = (gw * width_mm * 1.45 / height_mm.max(1.0)).min(0.55);
            let y0 = 0.5 - gh * 0.5;
            let mut out = Vec::new();
            for (gi, glyph) in glyphs.iter().enumerate() {
                let x0 = margin_x + (gi as f64) * cell;
                for stroke in *glyph {
                    out.push(
                        stroke
                            .iter()
                            .map(|&[gx, gy]| [x0 + gx * gw, y0 + gy * gh])
                            .collect(),
                    );
                }
            }
            out
        }
    }
}

/// Expands 2D strokes on `plane` into a continuous 3D toolpath with pen-up (`+lift_mm`)
/// approach, touch-down, stroke trace, pen-up retract between strokes, and final hover.
pub fn build_draw_toolpath(plane: &DrawPlane, shape: DrawShape, lift_mm: f64) -> Vec<Point> {
    let strokes = shape_strokes(shape, plane.width_mm, plane.height_mm);
    let mut pts = Vec::new();
    for stroke in &strokes {
        if stroke.is_empty() {
            continue;
        }
        let first = stroke[0];
        let last = *stroke.last().unwrap();
        // Hover over stroke start
        pts.push(plane.point_at(first[0], first[1], lift_mm));
        // Touch down and trace stroke
        for &[u, v] in stroke {
            pts.push(plane.point_at(u, v, 0.0));
        }
        // Lift off paper cleanly at stroke end
        pts.push(plane.point_at(last[0], last[1], lift_mm));
    }
    // Finish hovering above plane center
    pts.push(plane.point_at(0.5, 0.5, lift_mm));
    pts
}

/// Solves a complete 3D drawing toolpath into verified joint waypoints with locked pencil orientation.
/// Always inserts a safe vertical lift (+30 mm along plane normal, keeping current wrist orientation)
/// from `start_q` before moving laterally or aligning to `plane.axes_ref`, preventing pencil/table bumps.
pub fn solve_draw_waypoints(
    start_q: Pose,
    plane: &DrawPlane,
    pts_3d: &[Point],
    check_step: impl Fn(Pose, Pose) -> Result<(), String>,
) -> Result<Vec<Pose>, String> {
    if pts_3d.is_empty() {
        return Err("Drawing toolpath is empty.".into());
    }
    let mut waypoints = Vec::with_capacity(pts_3d.len() + 2);
    let mut q_prev = start_q;

    // Step 0: lift straight off the surface (+30 mm along plane normal) while keeping current
    // wrist orientation, then gently align wrist to Corner 1 orientation while safely airborne.
    let (cur_xyz, cur_axes) = flange_frame(start_q);
    let safe_air = add(cur_xyz, scale(plane.n_hat, 30.0));
    if let Ok(lift_sol) = solve_ik_tracked(
        IkTarget {
            xyz: safe_air,
            axes: cur_axes,
            lock_orientation: true,
        },
        q_prev,
        IK_MAX_STEP_JUMP_RAD,
    ) {
        if check_step(q_prev, lift_sol.joints).is_ok() {
            waypoints.push(lift_sol.joints);
            q_prev = lift_sol.joints;
        }
    }
    if let Ok(align_sol) = solve_ik_tracked(
        IkTarget {
            xyz: safe_air,
            axes: plane.axes_ref,
            lock_orientation: true,
        },
        q_prev,
        IK_MAX_STEP_JUMP_RAD,
    ) {
        if check_step(q_prev, align_sol.joints).is_ok() {
            waypoints.push(align_sol.joints);
            q_prev = align_sol.joints;
        }
    }

    for (idx, &xyz) in pts_3d.iter().enumerate() {
        let sol = solve_ik_tracked(
            IkTarget {
                xyz,
                axes: plane.axes_ref,
                lock_orientation: true,
            },
            q_prev,
            IK_MAX_STEP_JUMP_RAD,
        )
        .map_err(|e| {
            format!(
                "Drawing blocked at step {}/{} ({:.0}, {:.0}, {:.0} mm): {:?}",
                idx + 1,
                pts_3d.len(),
                xyz[0],
                xyz[1],
                xyz[2],
                e
            )
        })?;
        check_step(q_prev, sol.joints).map_err(|e| {
            format!("Drawing path blocked at step {}/{}: {e}", idx + 1, pts_3d.len())
        })?;
        waypoints.push(sol.joints);
        q_prev = sol.joints;
    }
    Ok(waypoints)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinematics::IK_POS_TOL_MM;
    use crate::workspace::{valid_pose, STUDIO_POSE};

    #[test]
    fn three_corner_tilted_plane_and_two_corner_horizontal_plane() {
        let (origin, axes) = flange_frame(STUDIO_POSE);
        // 2-corner horizontal plane
        let p1 = [origin[0] + 100.0, origin[1], origin[2]];
        let plane2 = DrawPlane::from_corners(origin, axes, p1, None, false, 0.0).unwrap();
        assert!((plane2.width_mm - 100.0).abs() < 1e-6);
        assert!((plane2.height_mm - 100.0).abs() < 1e-6);
        assert!(plane2.n_hat[2] > 0.999);
        assert!(plane2.tilt_deg() < 0.01);

        // 3-corner tilted plane (30 deg incline)
        let p2 = [origin[0], origin[1] + 80.0 * 30f64.to_radians().cos(), origin[2] + 80.0 * 30f64.to_radians().sin()];
        let plane3 = DrawPlane::from_corners(origin, axes, p1, Some(p2), false, -1.5).unwrap();
        assert!((plane3.width_mm - 100.0).abs() < 1e-6);
        assert!((plane3.height_mm - 80.0).abs() < 1e-6);
        assert!((plane3.tilt_deg() - 30.0).abs() < 0.05);
        assert!(plane3.n_hat[2] > 0.0);
        // Touch nudge shifts along n_hat by -1.5 mm
        let p0_shifted = plane3.point_at(0.0, 0.0, 0.0);
        assert!((dot(sub(p0_shifted, origin), plane3.n_hat) + 1.5).abs() < 1e-6);
    }

    #[test]
    fn circle_and_makepad_toolpaths_solve_with_locked_orientation() {
        let plane = DrawPlane::centered_horizontal(STUDIO_POSE, 120.0, 0.0);
        for shape in [DrawShape::Circle, DrawShape::Star, DrawShape::Smiley, DrawShape::Makepad] {
            let pts = build_draw_toolpath(&plane, shape, 12.0);
            let wps = solve_draw_waypoints(STUDIO_POSE, &plane, &pts, |_, to| {
                if valid_pose(to) { Ok(()) } else { Err("invalid".into()) }
            })
            .unwrap_or_else(|e| panic!("shape {:?} failed: {e}", shape));
            assert!(wps.len() >= pts.len());
            for (q, want) in wps[wps.len() - pts.len()..].iter().zip(pts.iter()) {
                let (got, _) = flange_frame(*q);
                assert!(norm(sub(got, *want)) <= IK_POS_TOL_MM);
            }
        }
    }
}
