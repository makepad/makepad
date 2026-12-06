//! Nominal UFACTORY 850 URDF joint transforms and 6-DOF damped-least-squares IK.
//! Positions are base-frame mm, angles are radians, +Z is up and every joint turns
//! about its local +Z.
//! Source: xArm-Developer/xarm_ros at cf51617d98bc55a88d9aa735acfa43a0bbb8e425,
//! xarm_description/{config/kinematics/default/uf850_default_kinematics.yaml,
//! urdf/uf850/uf850.urdf.xacro,meshes/uf850/visual}. Vendor notice is in
//! resources/UF850-LICENSE.txt. A unit's calibrated kinematics can differ.

pub type Point = [f64; 3];
pub type Bounds = (Point, Point);

pub const JOINT_LIMITS: [(f64, f64); 6] = [
    (-std::f64::consts::TAU, std::f64::consts::TAU),
    (-2.3038346, 2.3038346),
    (-4.2236968, 0.061087),
    (-std::f64::consts::TAU, std::f64::consts::TAU),
    (-2.1642, 2.1642),
    (-std::f64::consts::TAU, std::f64::consts::TAU),
];

pub const IK_POS_TOL_MM: f64 = 0.5;
pub const IK_ROT_TOL_RAD: f64 = 0.01;
pub const IK_MAX_STEP_JUMP_RAD: f64 = 45.0 * std::f64::consts::PI / 180.0;
pub const WIRE_LIMIT_MARGIN_RAD: f64 = 1e-4;

// Each row is XYZ (mm), then extrinsic roll/pitch/yaw in radians. Preserve
// the precision of the vendor's model so its rendered CAD and FK agree.
const URDF_ORIGINS: [(Point, Point); 6] = [
    ([0., 0., 364.], [0., 0., 0.]),
    ([0., 0., 0.], [1.5708, -1.5708, 0.]),
    ([390., 0., 0.], [-3.1416, 0., -1.5708]),
    ([150., 426., 0.], [-1.5708, 0., 0.]),
    ([0., 0., 0.], [-1.5708, 0., 0.]),
    ([0., -90., 0.], [1.5708, 0., 0.]),
];

// Extrema of the published link-local visual meshes rounded outwards to mm.
pub(crate) const LINK_LOCAL_BOUNDS: [Bounds; 7] = [
    ([-95., -95., 0.], [95., 95., 185.]),
    ([-61., -60., -179.], [61., 126., 60.]),
    ([-61., -60., -50.], [440., 60., 113.]),
    ([-50., -51., -45.], [195., 160., 121.]),
    ([-45., -116., -266.], [45., 45., 38.]),
    ([-42., -60., -51.], [42., 73., 42.]),
    ([-42., -47., -30.], [42., 42., 0.]),
];

#[derive(Clone, Copy)]
pub(crate) struct Frame {
    pub(crate) origin: Point,
    /// World-space unit vectors of the link's local X/Y/Z.
    pub(crate) axes: [Point; 3],
}

impl Frame {
    const IDENTITY: Self = Self {
        origin: [0.; 3],
        axes: [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]],
    };
    fn rotate(&self, v: Point) -> Point {
        std::array::from_fn(|i| {
            self.axes[0][i] * v[0] + self.axes[1][i] * v[1] + self.axes[2][i] * v[2]
        })
    }
    pub(crate) fn point(&self, v: Point) -> Point {
        let r = self.rotate(v);
        std::array::from_fn(|i| self.origin[i] + r[i])
    }
    fn turn(&mut self, axis: usize, radians: f64) {
        let j = (axis + 1) % 3;
        let k = (axis + 2) % 3;
        let (a, b) = (self.axes[j], self.axes[k]);
        let (s, c) = radians.sin_cos();
        self.axes[j] = std::array::from_fn(|i| c * a[i] + s * b[i]);
        self.axes[k] = std::array::from_fn(|i| -s * a[i] + c * b[i]);
    }
}

pub(crate) fn frames(q: [f64; 6]) -> [Frame; 7] {
    let mut out = [Frame::IDENTITY; 7];
    for (i, (xyz, rpy)) in URDF_ORIGINS.iter().enumerate() {
        let mut f = out[i];
        f.origin = f.point(*xyz);
        f.turn(2, rpy[2]);
        f.turn(1, rpy[1]);
        f.turn(0, rpy[0]);
        f.turn(2, q[i]);
        out[i + 1] = f;
    }
    out
}

/// Mount origin, J1 through J6. J6 is at the bare flange. J1/J2 and J4/J5
/// have coincident origins in the nominal URDF.
pub fn joint_origins(q: [f64; 6]) -> [Point; 7] {
    frames(q).map(|frame| frame.origin)
}

/// Bare flange origin (mm) and world-space orientation axes (columns of R).
pub fn flange_frame(q: [f64; 6]) -> (Point, [Point; 3]) {
    let f = frames(q)[6];
    (f.origin, f.axes)
}

/// Extrinsic XYZ roll/pitch/yaw (radians) to world rotation axes (columns of R = Rz(y) Ry(p) Rx(r)).
pub fn rpy_to_axes(rpy: [f64; 3]) -> [Point; 3] {
    let mut f = Frame::IDENTITY;
    f.turn(2, rpy[2]);
    f.turn(1, rpy[1]);
    f.turn(0, rpy[0]);
    f.axes
}

/// World rotation axes (columns of R = Rz(y) Ry(p) Rx(r)) to extrinsic XYZ roll/pitch/yaw (radians).
pub fn frame_to_rpy(axes: [Point; 3]) -> [f64; 3] {
    let cp = axes[0][0].hypot(axes[0][1]);
    let pitch = (-axes[0][2]).atan2(cp);
    if cp > 1e-6 {
        let roll = axes[1][2].atan2(axes[2][2]);
        let yaw = axes[0][1].atan2(axes[0][0]);
        [roll, pitch, yaw]
    } else {
        let yaw = (-axes[1][0]).atan2(axes[1][1]);
        [0.0, pitch, yaw]
    }
}

/// Matrix product `left * right` of two rotation matrices stored as column axes.
pub fn compose_axes(left: [Point; 3], right: [Point; 3]) -> [Point; 3] {
    std::array::from_fn(|c| {
        std::array::from_fn(|r| {
            left[0][r] * right[c][0] + left[1][r] * right[c][1] + left[2][r] * right[c][2]
        })
    })
}

/// Conservative base-frame AABBs of the seven bare links at ONE pose.
/// The boxes include the link offsets around each axis, including the elbow.
pub fn link_boxes(q: [f64; 6]) -> [Bounds; 7] {
    let frames = frames(q);
    std::array::from_fn(|i| {
        let (min, max) = LINK_LOCAL_BOUNDS[i];
        let center = std::array::from_fn(|j| (min[j] + max[j]) * 0.5);
        let half: Point = std::array::from_fn(|j| (max[j] - min[j]) * 0.5);
        let f = frames[i];
        let c = f.point(center);
        let h: Point = std::array::from_fn(|j| (0..3).map(|k| f.axes[k][j].abs() * half[k]).sum());
        (
            std::array::from_fn(|j| c[j] - h[j]),
            std::array::from_fn(|j| c[j] + h[j]),
        )
    })
}

#[derive(Clone, Copy, Debug)]
pub struct IkTarget {
    pub xyz: Point,
    pub axes: [Point; 3],
    pub lock_orientation: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct IkSolution {
    pub joints: [f64; 6],
    pub pos_err_mm: f64,
    pub rot_err_rad: f64,
    pub iterations: usize,
    #[allow(dead_code)]
    pub converged: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum IkError {
    InvalidInput,
    Unreachable { pos_err_mm: f64, rot_err_rad: f64 },
    JointLimit { joint: usize, pos_err_mm: f64, rot_err_rad: f64 },
    SingularityFlip { joint: usize, delta_deg: f64, limit_deg: f64 },
}

fn dot3(a: Point, b: Point) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross3(a: Point, b: Point) -> Point {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn norm3(a: Point) -> f64 {
    dot3(a, a).sqrt()
}

fn sub3(a: Point, b: Point) -> Point {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn axes_valid(axes: [Point; 3]) -> bool {
    for c in 0..3 {
        if axes[c].iter().any(|x| !x.is_finite()) {
            return false;
        }
        if (norm3(axes[c]) - 1.0).abs() > 1e-2 {
            return false;
        }
    }
    dot3(axes[0], axes[1]).abs() < 1e-2
        && dot3(axes[1], axes[2]).abs() < 1e-2
        && dot3(axes[2], axes[0]).abs() < 1e-2
        && dot3(cross3(axes[0], axes[1]), axes[2]) > 0.9
}

fn orientation_error(cur: [Point; 3], tgt: [Point; 3]) -> (Point, f64) {
    let mut s = [0.0; 3];
    let mut trace = 0.0;
    for k in 0..3 {
        let c = cross3(cur[k], tgt[k]);
        for i in 0..3 {
            s[i] += 0.5 * c[i];
        }
        trace += dot3(cur[k], tgt[k]);
    }
    let sin_th = norm3(s);
    let cos_th = ((trace - 1.0) * 0.5).clamp(-1.0, 1.0);
    let rot_err_rad = sin_th.atan2(cos_th);
    let ew = if sin_th > 1e-6 {
        let scale = rot_err_rad / sin_th;
        [s[0] * scale, s[1] * scale, s[2] * scale]
    } else if cos_th < 0.0 {
        let mut best = [1.0, 0.0, 0.0];
        let mut best_n = 0.0;
        for k in 0..3 {
            let v = [cur[k][0] + tgt[k][0], cur[k][1] + tgt[k][1], cur[k][2] + tgt[k][2]];
            let n = norm3(v);
            if n > best_n {
                best_n = n;
                best = v;
            }
        }
        if best_n > 1e-9 {
            let scale = std::f64::consts::PI / best_n;
            [best[0] * scale, best[1] * scale, best[2] * scale]
        } else {
            [std::f64::consts::PI, 0.0, 0.0]
        }
    } else {
        s
    };
    (ew, rot_err_rad)
}

fn axis_angle_axes(axis: Point, angle: f64) -> [Point; 3] {
    let n = norm3(axis);
    if n < 1e-12 || angle.abs() < 1e-12 {
        return Frame::IDENTITY.axes;
    }
    let u = [axis[0] / n, axis[1] / n, axis[2] / n];
    let (s, c) = angle.sin_cos();
    let t = 1.0 - c;
    let rot = |v: Point| -> Point {
        let uxv = cross3(u, v);
        let udv = dot3(u, v);
        std::array::from_fn(|i| v[i] * c + uxv[i] * s + u[i] * udv * t)
    };
    [rot([1., 0., 0.]), rot([0., 1., 0.]), rot([0., 0., 1.])]
}

fn clamp_wire(q: [f64; 6]) -> [f64; 6] {
    std::array::from_fn(|i| {
        let (lo, hi) = JOINT_LIMITS[i];
        q[i].clamp(lo + WIRE_LIMIT_MARGIN_RAD, hi - WIRE_LIMIT_MARGIN_RAD)
    })
}

/// Analytical 6x6 geometric Jacobian in world frame:
/// rows 0..3 = linear velocity (mm/rad), rows 3..6 = angular velocity (rad/rad).
pub(crate) fn geometric_jacobian(chain: &[Frame; 7]) -> [[f64; 6]; 6] {
    let pe = chain[6].origin;
    let mut jac = [[0.0; 6]; 6];
    for i in 0..6 {
        let zi = chain[i + 1].axes[2];
        let pi = chain[i + 1].origin;
        let jv = cross3(zi, sub3(pe, pi));
        for r in 0..3 {
            jac[r][i] = jv[r];
            jac[r + 3][i] = zi[r];
        }
    }
    jac
}

fn solve_linear_6x6(mut a: [[f64; 6]; 6], mut b: [f64; 6]) -> Option<[f64; 6]> {
    for col in 0..6 {
        let mut pivot_row = col;
        let mut pivot_val = a[col][col].abs();
        for row in (col + 1)..6 {
            let v = a[row][col].abs();
            if v > pivot_val {
                pivot_val = v;
                pivot_row = row;
            }
        }
        if !pivot_val.is_finite() || pivot_val < 1e-12 {
            return None;
        }
        if pivot_row != col {
            a.swap(col, pivot_row);
            b.swap(col, pivot_row);
        }
        let diag = a[col][col];
        for row in (col + 1)..6 {
            let factor = a[row][col] / diag;
            a[row][col] = 0.0;
            for k in (col + 1)..6 {
                a[row][k] -= factor * a[col][k];
            }
            b[row] -= factor * b[col];
        }
    }
    let mut x = [0.0; 6];
    for row in (0..6).rev() {
        let mut sum = b[row];
        for k in (row + 1)..6 {
            sum -= a[row][k] * x[k];
        }
        x[row] = sum / a[row][row];
        if !x[row].is_finite() {
            return None;
        }
    }
    Some(x)
}

fn eval_error(chain: &[Frame; 7], target: IkTarget) -> ([f64; 6], f64, f64, f64) {
    const POS_SCALE: f64 = 0.001;
    let dp = sub3(target.xyz, chain[6].origin);
    let pos_err_mm = norm3(dp);
    let (ew, rot_err_rad) = if target.lock_orientation {
        orientation_error(chain[6].axes, target.axes)
    } else {
        ([0.0; 3], 0.0)
    };
    let e = [
        dp[0] * POS_SCALE,
        dp[1] * POS_SCALE,
        dp[2] * POS_SCALE,
        ew[0],
        ew[1],
        ew[2],
    ];
    let rows = if target.lock_orientation { 6 } else { 3 };
    let cost = 0.5 * (0..rows).map(|r| e[r] * e[r]).sum::<f64>();
    (e, pos_err_mm, rot_err_rad, cost)
}

fn scaled_jacobian_and_grad(chain: &[Frame; 7], e: &[f64; 6], lock_orientation: bool) -> ([[f64; 6]; 6], [f64; 6]) {
    const POS_SCALE: f64 = 0.001;
    let mut jac = geometric_jacobian(chain);
    for r in 0..3 {
        for c in 0..6 {
            jac[r][c] *= POS_SCALE;
        }
    }
    let rows = if lock_orientation { 6 } else { 3 };
    let mut h = [[0.0; 6]; 6];
    let mut g = [0.0; 6];
    for i in 0..6 {
        let mut gi = 0.0;
        for r in 0..rows {
            gi += jac[r][i] * e[r];
        }
        g[i] = gi;
        for j in i..6 {
            let mut hij = 0.0;
            for r in 0..rows {
                hij += jac[r][i] * jac[r][j];
            }
            h[i][j] = hij;
            h[j][i] = hij;
        }
    }
    (h, g)
}

pub fn solve_ik(
    target: IkTarget,
    seed: [f64; 6],
    max_joint_jump_rad: Option<f64>,
) -> Result<IkSolution, IkError> {
    if target.xyz.iter().any(|x| !x.is_finite())
        || seed.iter().any(|x| !x.is_finite())
        || (target.lock_orientation && !axes_valid(target.axes))
    {
        return Err(IkError::InvalidInput);
    }

    const MAX_ITERS: usize = 64;
    const MAX_ITER_STEP_RAD: f64 = 0.25;
    const STOP_POS_MM: f64 = 1e-3;
    const STOP_ROT_RAD: f64 = 1e-5;
    let mut q = clamp_wire(seed);
    let mut lambda = 1e-3_f64;
    let mut iters = 0;

    for iter in 0..MAX_ITERS {
        iters = iter;
        let chain = frames(q);
        let (e, pos_err_mm, rot_err_rad, cost) = eval_error(&chain, target);
        if pos_err_mm <= STOP_POS_MM && (!target.lock_orientation || rot_err_rad <= STOP_ROT_RAD) {
            return finalize_solution(q, seed, pos_err_mm, rot_err_rad, iter, max_joint_jump_rad);
        }
        let (h, g) = scaled_jacobian_and_grad(&chain, &e, target.lock_orientation);
        let mut accepted = false;
        for _ in 0..6 {
            let mut a = h;
            let damp = lambda + 1e-9;
            for i in 0..6 {
                a[i][i] += damp;
            }
            if let Some(mut dq) = solve_linear_6x6(a, g) {
                let max_step = dq.iter().map(|v| v.abs()).fold(0.0_f64, f64::max);
                if max_step > MAX_ITER_STEP_RAD {
                    let s = MAX_ITER_STEP_RAD / max_step;
                    for v in &mut dq {
                        *v *= s;
                    }
                }
                let q_next = clamp_wire(std::array::from_fn(|i| q[i] + dq[i]));
                let next_chain = frames(q_next);
                let (_, _, _, next_cost) = eval_error(&next_chain, target);
                if next_cost < cost {
                    q = q_next;
                    lambda = (lambda * 0.3).max(1e-7);
                    accepted = true;
                    break;
                }
            }
            lambda = (lambda * 5.0).min(1e3);
            if lambda >= 1e3 {
                break;
            }
        }
        if !accepted {
            break;
        }
    }

    let chain = frames(q);
    let (e, pos_err_mm, rot_err_rad, _) = eval_error(&chain, target);
    if pos_err_mm <= IK_POS_TOL_MM && (!target.lock_orientation || rot_err_rad <= IK_ROT_TOL_RAD) {
        return finalize_solution(q, seed, pos_err_mm, rot_err_rad, iters, max_joint_jump_rad);
    }
    let (_, g) = scaled_jacobian_and_grad(&chain, &e, target.lock_orientation);
    for i in 0..6 {
        let (lo, hi) = JOINT_LIMITS[i];
        let lo_w = lo + WIRE_LIMIT_MARGIN_RAD;
        let hi_w = hi - WIRE_LIMIT_MARGIN_RAD;
        if (q[i] <= lo_w + 1e-3 && g[i] < -1e-5) || (q[i] >= hi_w - 1e-3 && g[i] > 1e-5) {
            return Err(IkError::JointLimit { joint: i, pos_err_mm, rot_err_rad });
        }
    }
    Err(IkError::Unreachable { pos_err_mm, rot_err_rad })
}

fn finalize_solution(
    q: [f64; 6],
    seed: [f64; 6],
    pos_err_mm: f64,
    rot_err_rad: f64,
    iterations: usize,
    max_joint_jump_rad: Option<f64>,
) -> Result<IkSolution, IkError> {
    if let Some(limit) = max_joint_jump_rad {
        let mut worst_j = 0;
        let mut worst_d = 0.0_f64;
        for i in 0..6 {
            let d = (q[i] - seed[i]).abs();
            if d > worst_d {
                worst_d = d;
                worst_j = i;
            }
        }
        if worst_d > limit {
            return Err(IkError::SingularityFlip {
                joint: worst_j,
                delta_deg: worst_d.to_degrees(),
                limit_deg: limit.to_degrees(),
            });
        }
    }
    Ok(IkSolution {
        joints: q,
        pos_err_mm,
        rot_err_rad,
        iterations,
        converged: true,
    })
}

/// Subdivide a large Cartesian delta into <= 25 mm / <= 0.25 rad substeps for
/// continuous branch tracking across 3D handle drags and slider jumps.
pub fn solve_ik_tracked(
    target: IkTarget,
    seed: [f64; 6],
    max_step_jump_rad: f64,
) -> Result<IkSolution, IkError> {
    if target.xyz.iter().any(|x| !x.is_finite())
        || seed.iter().any(|x| !x.is_finite())
        || (target.lock_orientation && !axes_valid(target.axes))
    {
        return Err(IkError::InvalidInput);
    }
    let (start_xyz, start_axes) = flange_frame(seed);
    let dist_mm = norm3(sub3(target.xyz, start_xyz));
    let (rot_vec, ang_rad) = if target.lock_orientation {
        orientation_error(start_axes, target.axes)
    } else {
        ([0.0; 3], 0.0)
    };
    let steps = (dist_mm / 25.0).max(ang_rad / 0.25).ceil().clamp(1.0, 32.0) as usize;
    let mut q_cur = clamp_wire(seed);
    let mut last = None;
    for s in 1..=steps {
        let t = s as f64 / steps as f64;
        let sub_xyz = std::array::from_fn(|i| start_xyz[i] + (target.xyz[i] - start_xyz[i]) * t);
        let sub_axes = if target.lock_orientation && s < steps {
            compose_axes(axis_angle_axes(rot_vec, ang_rad * t), start_axes)
        } else {
            target.axes
        };
        let sol = solve_ik(
            IkTarget {
                xyz: sub_xyz,
                axes: sub_axes,
                lock_orientation: target.lock_orientation,
            },
            q_cur,
            Some(max_step_jump_rad),
        )?;
        q_cur = sol.joints;
        last = Some(sol);
    }
    Ok(last.unwrap())
}

fn wrap_near(angle: f64, reference: f64, lo: f64, hi: f64) -> f64 {
    let k = ((reference - angle) / std::f64::consts::TAU).round();
    let mut best = angle + k * std::f64::consts::TAU;
    if best < lo {
        best += std::f64::consts::TAU;
    } else if best > hi {
        best -= std::f64::consts::TAU;
    }
    best.clamp(lo + WIRE_LIMIT_MARGIN_RAD, hi - WIRE_LIMIT_MARGIN_RAD)
}

/// Full-workspace IK solver: tries continuous tracked IK first so normal drags
/// stay on the same arm branch, then falls back to analytical-aimed multi-seed
/// search across the entire UF850 360° reach envelope, picking minimum joint travel.
pub fn solve_ik_full_space(
    target: IkTarget,
    seed: [f64; 6],
    max_step_jump_rad: f64,
) -> Result<IkSolution, IkError> {
    match solve_ik_tracked(target, seed, max_step_jump_rad) {
        Ok(sol) => return Ok(sol),
        Err(IkError::InvalidInput) => return Err(IkError::InvalidInput),
        Err(first_err) => {
            let (lo0, hi0) = JOINT_LIMITS[0];
            let r_xy = target.xyz[0].hypot(target.xyz[1]);
            let az = if r_xy > 1e-3 {
                target.xyz[1].atan2(target.xyz[0])
            } else {
                seed[0]
            };
            let j1_fwd = wrap_near(az, seed[0], lo0, hi0);
            let j1_rev = wrap_near(az + std::f64::consts::PI, seed[0], lo0, hi0);
            let postures: [[f64; 5]; 6] = [
                [-0.45, -1.25, 0.0, 0.75, 0.0],
                [0.45, -1.25, 0.0, 0.75, 0.0],
                [-0.95, -0.55, 0.0, 0.50, 0.0],
                [0.95, -0.55, 0.0, 0.50, 0.0],
                [0.0, -2.05, 0.0, 1.05, 0.0],
                [0.25, -1.65, 0.0, -0.85, 0.0],
            ];
            let mut best: Option<(f64, f64, IkSolution)> = None;
            for j1 in [j1_fwd, j1_rev] {
                for p in postures {
                    let cand = [j1, p[0], p[1], p[2], p[3], p[4]];
                    if let Ok(sol) = solve_ik(target, cand, None) {
                        let max_d = sol
                            .joints
                            .iter()
                            .zip(seed.iter())
                            .map(|(&a, &b)| (a - b).abs())
                            .fold(0.0_f64, f64::max);
                        let l2_d: f64 = sol
                            .joints
                            .iter()
                            .zip(seed.iter())
                            .map(|(&a, &b)| (a - b) * (a - b))
                            .sum();
                        let better = match &best {
                            None => true,
                            Some((bm, bl, _)) => {
                                max_d < *bm - 1e-6 || ((max_d - *bm).abs() <= 1e-6 && l2_d < *bl)
                            }
                        };
                        if better {
                            best = Some((max_d, l2_d, sol));
                        }
                    }
                }
            }
            best.map(|(_, _, sol)| sol).ok_or(first_err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{valid_pose, STUDIO_POSE};

    #[test]
    fn nominal_zero_and_base_rotation() {
        let p = joint_origins([0.; 6]);
        assert_eq!(p[0], [0.; 3]);
        assert_eq!(p[1], [0., 0., 364.]);
        assert_eq!(p[2], p[1]);
        assert_eq!(p[4], p[5]);
        assert!((p[3][2] - 754.).abs() < 0.01);
        let mut q = [0.; 6];
        q[0] = std::f64::consts::FRAC_PI_2;
        let turned = joint_origins(q);
        for (a, b) in p.iter().zip(turned) {
            assert!(
                (b[0] + a[1]).abs() < 0.01
                    && (b[1] - a[0]).abs() < 0.01
                    && (b[2] - a[2]).abs() < 0.01
            );
        }
        assert!(
            (p[6][0] - 150.).abs() < 0.02 && p[6][1].abs() < 0.02 && (p[6][2] - 238.).abs() < 0.02,
            "{:?}",
            p[6]
        );
    }

    #[test]
    fn link_boxes_include_every_local_corner_at_a_rotated_pose() {
        let q = [0.2, -0.7, -1.1, 0.4, 0.3, 1.2];
        for ((f, (lo, hi)), (a, b)) in frames(q)
            .into_iter()
            .zip(LINK_LOCAL_BOUNDS)
            .zip(link_boxes(q))
        {
            for mask in 0..8 {
                let p = f.point(std::array::from_fn(|k| {
                    if mask & (1 << k) == 0 {
                        lo[k]
                    } else {
                        hi[k]
                    }
                }));
                assert!((0..3).all(|k| p[k] >= a[k] - 1e-8 && p[k] <= b[k] + 1e-8));
            }
        }
    }

    #[test]
    fn rpy_round_trip_and_gimbal_lock() {
        let cases = [
            [0.0, 0.0, 0.0],
            [0.4, -0.7, 1.2],
            [-2.5, 0.85, -1.9],
            [1.1, std::f64::consts::FRAC_PI_2, -0.6],
            [-0.9, -std::f64::consts::FRAC_PI_2, 1.4],
        ];
        for rpy in cases {
            let a = rpy_to_axes(rpy);
            let b = rpy_to_axes(frame_to_rpy(a));
            for c in 0..3 {
                for r in 0..3 {
                    assert!((a[c][r] - b[c][r]).abs() < 1e-10, "case {rpy:?}");
                }
            }
        }
    }

    #[test]
    fn geometric_jacobian_matches_finite_differences() {
        let eps = 1e-6;
        for q in [STUDIO_POSE, [0.35, -0.6, -1.4, -0.5, 0.8, 0.9]] {
            let chain = frames(q);
            let jac = geometric_jacobian(&chain);
            let r0 = chain[6].axes;
            for i in 0..6 {
                let mut qp = q;
                let mut qm = q;
                qp[i] += eps;
                qm[i] -= eps;
                let fp = frames(qp)[6];
                let fm = frames(qm)[6];
                for r in 0..3 {
                    let fd_v = (fp.origin[r] - fm.origin[r]) / (2.0 * eps);
                    assert!((jac[r][i] - fd_v).abs() < 1e-5, "Jv[{r}][{i}]");
                }
                let (ew, _) = orientation_error(r0, fp.axes);
                let (ewm, _) = orientation_error(r0, fm.axes);
                for r in 0..3 {
                    let fd_w = (ew[r] - ewm[r]) / (2.0 * eps);
                    assert!((jac[r + 3][i] - fd_w).abs() < 1e-6, "Jw[{r}][{i}]");
                }
            }
        }
    }

    #[test]
    fn ik_round_trip_multiple_poses() {
        let poses = [
            STUDIO_POSE,
            [0.1, 0.8, -1.82, 0.2, 0.55, 0.0],
            [0.0, -0.25, -3.30, 0.15, 0.7, 0.3],
            [-0.8, 0.35, -1.1, 0.9, -0.8, -0.7],
            [1.2, -0.4, -2.0, -0.6, 1.1, 0.5],
        ];
        let delta = 15.0_f64.to_radians();
        for (idx, p) in poses.into_iter().enumerate() {
            let (xyz, axes) = flange_frame(p);
            let seed = std::array::from_fn(|i| {
                let s = if (i + idx) % 2 == 0 { delta } else { -delta };
                let (lo, hi) = JOINT_LIMITS[i];
                (p[i] + s).clamp(lo + 0.02, hi - 0.02)
            });
            let sol = solve_ik(IkTarget { xyz, axes, lock_orientation: true }, seed, None)
                .unwrap_or_else(|e| panic!("pose {idx} failed: {e:?}"));
            assert!(sol.converged);
            assert!(sol.pos_err_mm < 0.05, "pos_err={}", sol.pos_err_mm);
            assert!(sol.rot_err_rad < 1e-3, "rot_err={}", sol.rot_err_rad);
            assert!(valid_pose(sol.joints.map(|v| (v as f32) as f64)));
        }
    }

    #[test]
    fn ik_cartesian_steps_xyz_and_rpy_accurate() {
        let (base_xyz, base_axes) = flange_frame(STUDIO_POSE);
        for axis in 0..3 {
            for sign in [-50.0, 50.0] {
                let mut xyz = base_xyz;
                xyz[axis] += sign;
                let sol = solve_ik(
                    IkTarget { xyz, axes: base_axes, lock_orientation: true },
                    STUDIO_POSE,
                    Some(IK_MAX_STEP_JUMP_RAD),
                )
                .unwrap();
                assert!(sol.pos_err_mm < 0.1);
                assert!(sol.rot_err_rad < 1e-3);
            }
        }
        let step = 15.0_f64.to_radians();
        for axis in 0..3 {
            for sign in [-step, step] {
                let mut drpy = [0.0; 3];
                drpy[axis] = sign;
                let axes = compose_axes(rpy_to_axes(drpy), base_axes);
                let sol = solve_ik(
                    IkTarget { xyz: base_xyz, axes, lock_orientation: true },
                    STUDIO_POSE,
                    Some(IK_MAX_STEP_JUMP_RAD),
                )
                .unwrap();
                assert!(sol.pos_err_mm < 0.1);
                assert!(sol.rot_err_rad < 1e-3);
            }
        }
    }

    #[test]
    fn ik_position_only_converges_and_holds_j6() {
        let (mut xyz, axes) = flange_frame(STUDIO_POSE);
        xyz[0] += 80.0;
        let sol = solve_ik(
            IkTarget { xyz, axes, lock_orientation: false },
            STUDIO_POSE,
            Some(IK_MAX_STEP_JUMP_RAD),
        )
        .unwrap();
        assert!(sol.pos_err_mm < 0.1);
        assert!((sol.joints[5] - STUDIO_POSE[5]).abs() < 1e-9);
    }

    #[test]
    fn ik_rejects_unreachable_target() {
        let (_, axes) = flange_frame(STUDIO_POSE);
        let err = solve_ik(
            IkTarget { xyz: [1200.0, 0.0, 400.0], axes, lock_orientation: true },
            STUDIO_POSE,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, IkError::Unreachable { .. }), "{err:?}");
    }

    #[test]
    fn ik_reports_joint_limit_blocking() {
        let seed = [0.0, -0.3, 0.05, 0.0, 0.6, 0.0];
        let (xyz, _) = flange_frame(seed);
        // Push target outward in the direction that requires J3 > +0.061 rad
        let mut q_past = seed;
        q_past[2] = 0.45;
        let (tgt_xyz, tgt_axes) = flange_frame(q_past);
        let err = solve_ik(
            IkTarget { xyz: tgt_xyz, axes: tgt_axes, lock_orientation: true },
            seed,
            None,
        )
        .unwrap_err();
        assert!(
            matches!(err, IkError::JointLimit { joint: 2, .. } | IkError::Unreachable { .. }),
            "from {xyz:?} to {tgt_xyz:?}: {err:?}"
        );
    }

    #[test]
    fn ik_rejects_wrist_singularity_flip() {
        // Near wrist singularity q[4] = 0.02 rad; flip target orientation across singularity
        let seed = [0.0, -0.5, -1.2, 0.0, 0.02, 0.0];
        let (xyz, axes) = flange_frame(seed);
        let mut flipped_q = seed;
        flipped_q[3] = 1.6;
        flipped_q[4] = 0.12;
        flipped_q[5] = -1.6;
        let (_, tgt_axes) = flange_frame(flipped_q);
        let err = solve_ik(
            IkTarget { xyz, axes: tgt_axes, lock_orientation: true },
            seed,
            Some(IK_MAX_STEP_JUMP_RAD),
        )
        .unwrap_err();
        assert!(matches!(err, IkError::SingularityFlip { .. }), "got {err:?}");
        // Without jump guard, the same target converges
        let sol = solve_ik(
            IkTarget { xyz, axes: tgt_axes, lock_orientation: true },
            seed,
            None,
        )
        .unwrap();
        assert!(sol.converged);
        let _ = axes;
    }

    #[test]
    fn full_space_reaches_360_envelope() {
        let seed = STUDIO_POSE;
        let (_, axes) = flange_frame(seed);
        // Front, back, left, right, overhead, low, close-in across full UF850 sphere
        let points: [Point; 8] = [
            [650.0, 0.0, 400.0],
            [-650.0, 0.0, 400.0],
            [0.0, 650.0, 400.0],
            [0.0, -650.0, 400.0],
            [200.0, 150.0, 1050.0],
            [500.0, -350.0, 80.0],
            [-450.0, -450.0, 600.0],
            [220.0, 0.0, 320.0],
        ];
        for xyz in points {
            let sol = solve_ik_full_space(
                IkTarget { xyz, axes, lock_orientation: false },
                seed,
                IK_MAX_STEP_JUMP_RAD,
            )
            .unwrap_or_else(|e| panic!("failed at {xyz:?}: {e:?}"));
            assert!(valid_pose(sol.joints), "invalid pose at {xyz:?}");
            let (got, _) = flange_frame(sol.joints);
            let err = norm3(sub3(got, xyz));
            assert!(err <= IK_POS_TOL_MM, "pos err {err:.3} mm at {xyz:?}");
        }
    }
}
