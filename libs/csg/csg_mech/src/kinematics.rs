//! Mechanical Forward and Inverse Kinematics (FK/IK) for articulated rigid-body
//! assemblies built from `m.hinge`, `m.ball`, `m.slider`, `m.bearing`, `m.chain`,
//! `m.bond`, and `m.anchor`.
//!
//! Pure rigid-body kinematics (no mesh skinning or deformation): every part moves
//! by an exact SE(3) rigid transform in model-frame millimetres. Works directly
//! from either a [`Plan`] (sub-millisecond, zero collision-hull build) or a
//! [`sim::Assembly`].

use crate::geom::*;
use crate::joint::JointGeom;
use crate::sim::{Assembly, JointKind};
use crate::Plan;
use std::collections::{HashMap, VecDeque};
use std::f64::consts::PI;

/// Rigid 3D transform `p' = rot * p + trans` in model-frame millimetres.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rigid3 {
    pub rot: [[f64; 3]; 3],
    pub trans: P3,
}

impl Default for Rigid3 {
    fn default() -> Self {
        Self::identity()
    }
}

impl Rigid3 {
    pub const fn identity() -> Self {
        Self {
            rot: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            trans: [0.0, 0.0, 0.0],
        }
    }

    pub fn translation(t: P3) -> Self {
        Self {
            rot: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            trans: t,
        }
    }

    pub fn about_pivot(pivot: P3, rot: [[f64; 3]; 3]) -> Self {
        let rp = mat_vec(&rot, pivot);
        Self {
            rot,
            trans: sub(pivot, rp),
        }
    }

    pub fn apply_point(&self, p: P3) -> P3 {
        add(mat_vec(&self.rot, p), self.trans)
    }

    pub fn apply_dir(&self, d: P3) -> P3 {
        mat_vec(&self.rot, d)
    }

    pub fn mul(&self, rhs: &Self) -> Self {
        Self {
            rot: mat_mul(&self.rot, &rhs.rot),
            trans: add(mat_vec(&self.rot, rhs.trans), self.trans),
        }
    }

    pub fn inverse(&self) -> Self {
        let rt = mat_transpose(&self.rot);
        let neg_t = scale(self.trans, -1.0);
        Self {
            rot: rt,
            trans: mat_vec(&rt, neg_t),
        }
    }

    pub fn to_affine3x4(&self) -> [[f64; 4]; 3] {
        [
            [self.rot[0][0], self.rot[0][1], self.rot[0][2], self.trans[0]],
            [self.rot[1][0], self.rot[1][1], self.rot[1][2], self.trans[1]],
            [self.rot[2][0], self.rot[2][1], self.rot[2][2], self.trans[2]],
        ]
    }
}

fn mat_vec(m: &[[f64; 3]; 3], v: P3) -> P3 {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

fn mat_mul(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    std::array::from_fn(|r| {
        std::array::from_fn(|c| a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c])
    })
}

fn mat_transpose(m: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    std::array::from_fn(|r| std::array::from_fn(|c| m[c][r]))
}

/// Rotation matrix for an angle (radians) around unit `axis`.
pub fn rot_axis_angle(axis: P3, ang: f64) -> [[f64; 3]; 3] {
    if ang.abs() < 1e-12 {
        return [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    }
    let k = norm(axis);
    let cols = [
        rotate([1.0, 0.0, 0.0], k, ang),
        rotate([0.0, 1.0, 0.0], k, ang),
        rotate([0.0, 0.0, 1.0], k, ang),
    ];
    std::array::from_fn(|r| std::array::from_fn(|c| cols[c][r]))
}

/// Swing-twist rotation matrix for a spherical joint in local orthonormal frame `(u, v, axis)`.
/// `swing_x` tilts about `u`, `swing_y` tilts about `v` (combined exponential map), then `twist`
/// rotates about `axis`.
pub fn rot_swing_twist(u: P3, v: P3, axis: P3, swing_x: f64, swing_y: f64, twist: f64) -> [[f64; 3]; 3] {
    let swing_ang = (swing_x * swing_x + swing_y * swing_y).sqrt();
    let r_swing = if swing_ang > 1e-12 {
        let s_axis = add(scale(u, swing_x / swing_ang), scale(v, swing_y / swing_ang));
        rot_axis_angle(s_axis, swing_ang)
    } else {
        [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
    };
    let r_twist = rot_axis_angle(axis, twist);
    mat_mul(&r_swing, &r_twist)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RigJointKind {
    /// 1-DOF rotation about `axis` (radians). `continuous` is true for bearings / unconstrained hinges.
    Revolute { lower: f64, upper: f64, continuous: bool },
    /// 1-DOF linear slide along `axis` (mm).
    Prismatic { lower: f64, upper: f64 },
    /// 3-DOF ball-and-socket: swing within `cone` half-angle + optional twist `[lo, hi]` (radians).
    Spherical { cone: f64, twist: Option<(f64, f64)> },
    /// Compliant flexible bend (`one_way` = 1-DOF about `axis`, else 2-DOF swing about `u, v`).
    Flex { one_way: bool },
    /// Rigid weld (0 DOF).
    Weld,
}

impl RigJointKind {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Revolute { continuous: true, .. } => "bearing",
            Self::Revolute { .. } => "hinge",
            Self::Prismatic { .. } => "slider",
            Self::Spherical { .. } => "ball",
            Self::Flex { .. } => "flex",
            Self::Weld => "weld",
        }
    }

    pub fn dof_count(&self) -> usize {
        match self {
            Self::Revolute { .. } | Self::Prismatic { .. } => 1,
            Self::Spherical { .. } => 3,
            Self::Flex { one_way: true } => 1,
            Self::Flex { one_way: false } => 2,
            Self::Weld => 0,
        }
    }

    pub fn is_movable(&self) -> bool {
        self.dof_count() > 0
    }
}

/// Per-joint coordinate value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum JointValue {
    /// Radians for Revolute / 1-way Flex, millimetres for Prismatic.
    Scalar(f64),
    /// `[swing_x, swing_y, twist]` in radians for Spherical (or `[swing_x, swing_y, 0]` for 2-way Flex).
    Ball([f64; 3]),
    /// Weld (0 DOF).
    Fixed,
}

impl JointValue {
    pub fn zero_for(kind: RigJointKind) -> Self {
        match kind {
            RigJointKind::Revolute { .. } | RigJointKind::Prismatic { .. } | RigJointKind::Flex { one_way: true } => {
                Self::Scalar(0.0)
            }
            RigJointKind::Spherical { .. } | RigJointKind::Flex { one_way: false } => Self::Ball([0.0; 3]),
            RigJointKind::Weld => Self::Fixed,
        }
    }

    pub fn scalar(&self) -> f64 {
        match *self {
            Self::Scalar(v) => v,
            Self::Ball([sx, sy, _]) => (sx * sx + sy * sy).sqrt(),
            Self::Fixed => 0.0,
        }
    }

    pub fn ball(&self) -> [f64; 3] {
        match *self {
            Self::Ball(b) => b,
            Self::Scalar(v) => [v, 0.0, 0.0],
            Self::Fixed => [0.0; 3],
        }
    }

    pub fn clamp(self, kind: RigJointKind) -> Self {
        match (self, kind) {
            (Self::Scalar(v), RigJointKind::Revolute { lower, upper, continuous }) => {
                if !v.is_finite() {
                    return Self::Scalar(0.0);
                }
                if continuous {
                    let wrapped = (v + PI).rem_euclid(2.0 * PI) - PI;
                    Self::Scalar(wrapped)
                } else {
                    Self::Scalar(v.clamp(lower, upper))
                }
            }
            (Self::Scalar(v), RigJointKind::Prismatic { lower, upper }) => {
                Self::Scalar(if v.is_finite() { v.clamp(lower, upper) } else { 0.0 })
            }
            (Self::Scalar(v), RigJointKind::Flex { one_way: true }) => {
                let lim = 120.0_f64.to_radians();
                Self::Scalar(if v.is_finite() { v.clamp(-lim, lim) } else { 0.0 })
            }
            (Self::Ball([mut sx, mut sy, mut tw]), RigJointKind::Spherical { cone, twist }) => {
                if !sx.is_finite() { sx = 0.0; }
                if !sy.is_finite() { sy = 0.0; }
                if !tw.is_finite() { tw = 0.0; }
                let s = (sx * sx + sy * sy).sqrt();
                if s > cone && s > 1e-12 {
                    let k = cone / s;
                    sx *= k;
                    sy *= k;
                }
                tw = match twist {
                    Some((lo, hi)) => tw.clamp(lo, hi),
                    None => (tw + PI).rem_euclid(2.0 * PI) - PI,
                };
                Self::Ball([sx, sy, tw])
            }
            (Self::Ball([mut sx, mut sy, _]), RigJointKind::Flex { one_way: false }) => {
                let lim = 120.0_f64.to_radians();
                if !sx.is_finite() { sx = 0.0; }
                if !sy.is_finite() { sy = 0.0; }
                let s = (sx * sx + sy * sy).sqrt();
                if s > lim && s > 1e-12 {
                    let k = lim / s;
                    sx *= k;
                    sy *= k;
                }
                Self::Ball([sx, sy, 0.0])
            }
            _ => Self::zero_for(kind),
        }
    }
}

/// One joint in a [`KinematicRig`], oriented from `parent` toward `child` in the spanning tree.
#[derive(Clone, Debug, PartialEq)]
pub struct RigJoint {
    pub index: usize,
    pub name: String,
    /// Original declared body pair `(a, b)`.
    pub a: usize,
    pub b: usize,
    /// Spanning-tree parent body (closer to root).
    pub parent: usize,
    /// Spanning-tree child body (farther from root).
    pub child: usize,
    /// `+1.0` when `child == b` (standard `B` relative to `A`), `-1.0` when reversed.
    pub sign: f64,
    /// Rest pivot in model-frame mm.
    pub pivot: P3,
    /// Unit rest axis in model frame.
    pub axis: P3,
    /// Orthonormal tangent axes completing right-handed `(u, v, axis)`.
    pub u: P3,
    pub v: P3,
    pub kind: RigJointKind,
    /// Nominal mechanical radius (mm) for viewport gizmo sizing.
    pub radius: f64,
    /// False if this joint closes a kinematic loop (excluded from spanning-tree FK).
    pub in_tree: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RigBody {
    pub name: String,
    /// Approximate rest centre (model-frame mm) for heuristics / scale.
    pub center: P3,
    /// Connected component index.
    pub component: usize,
    /// Index of incoming spanning-tree joint (`None` for component root).
    pub parent_joint: Option<usize>,
    /// Parent body index (`None` for component root).
    pub parent_body: Option<usize>,
}

/// Complete kinematic topology of a mechanical assembly (supports branching trees and multiple
/// disconnected assemblies on the same plate).
#[derive(Clone, Debug)]
pub struct KinematicRig {
    pub bodies: Vec<RigBody>,
    pub joints: Vec<RigJoint>,
    /// Root body index per connected component.
    pub roots: Vec<usize>,
    /// True if component `c`'s root is fixed-anchored (`m.anchor(..., {fixed: true})`).
    pub root_fixed: Vec<bool>,
    /// Bodies in BFS topological order (parents always precede children).
    pub topo_order: Vec<usize>,
    /// Characteristic length scale of the rig in mm (for adaptive IK damping).
    pub scale_mm: f64,
}

/// Mutable kinematic pose coordinates for a [`KinematicRig`].
#[derive(Clone, Debug, PartialEq)]
pub struct PoseState {
    pub values: Vec<JointValue>,
    pub locked: Vec<bool>,
    /// Optional root rigid displacement per connected component (identity at rest).
    pub root_transforms: Vec<Rigid3>,
}

impl PoseState {
    pub fn rest(rig: &KinematicRig) -> Self {
        Self {
            values: rig.joints.iter().map(|j| JointValue::zero_for(j.kind)).collect(),
            locked: vec![false; rig.joints.len()],
            root_transforms: vec![Rigid3::identity(); rig.roots.len()],
        }
    }

    pub fn reset(&mut self, rig: &KinematicRig) {
        for (v, j) in self.values.iter_mut().zip(&rig.joints) {
            *v = JointValue::zero_for(j.kind);
        }
        for xf in &mut self.root_transforms {
            *xf = Rigid3::identity();
        }
    }

    pub fn is_rest(&self) -> bool {
        let joints_zero = self.values.iter().all(|v| match *v {
            JointValue::Scalar(x) => x.abs() < 1e-9,
            JointValue::Ball(b) => b.iter().all(|x| x.abs() < 1e-9),
            JointValue::Fixed => true,
        });
        let roots_id = self.root_transforms.iter().all(|xf| {
            let t = len(xf.trans);
            let r_err = (xf.rot[0][0] - 1.0).abs() + (xf.rot[1][1] - 1.0).abs() + (xf.rot[2][2] - 1.0).abs();
            t < 1e-9 && r_err < 1e-9
        });
        joints_zero && roots_id
    }

    pub fn set_scalar(&mut self, rig: &KinematicRig, joint: usize, value: f64) {
        if let Some(j) = rig.joints.get(joint) {
            self.values[joint] = JointValue::Scalar(value).clamp(j.kind);
        }
    }

    pub fn set_ball(&mut self, rig: &KinematicRig, joint: usize, angles: [f64; 3]) {
        if let Some(j) = rig.joints.get(joint) {
            self.values[joint] = JointValue::Ball(angles).clamp(j.kind);
        }
    }
}

/// Live world-space joint frame computed by [`KinematicRig::solve_fk`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JointFrame {
    pub pivot: P3,
    pub axis: P3,
    pub u: P3,
    pub v: P3,
}

/// Full evaluated kinematic pose in model-frame mm.
#[derive(Clone, Debug)]
pub struct KinematicFrame {
    /// Per-body rigid transform mapping rest model-frame points to current posed points.
    pub bodies: Vec<Rigid3>,
    /// Per-joint live world-space pivot and orthonormal frame `(u, v, axis)`.
    pub joints: Vec<JointFrame>,
}

/// Pin constraint holding a body-local point fixed at a world point during IK.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IkPin {
    pub body: usize,
    pub local_point: P3,
    pub world_target: P3,
}

/// Request for [`KinematicRig::solve_ik`].
#[derive(Clone, Debug)]
pub struct IkRequest<'a> {
    /// Grabbed / end-effector body index.
    pub body: usize,
    /// Grabbed point in `body`'s rest model frame (mm).
    pub local_point: P3,
    /// Desired world-space position for `local_point` in model-frame mm.
    pub target: P3,
    /// Optional extra pinned bodies to hold stationary while solving.
    pub pins: &'a [IkPin],
    /// Allow unanchored component root to translate when pins are active (e.g. crouching torso
    /// while feet are pinned).
    pub allow_root_translate: bool,
    /// Maximum DLS iterations (typical: 28–40).
    pub max_iters: usize,
}

impl<'a> IkRequest<'a> {
    pub fn new(body: usize, local_point: P3, target: P3) -> Self {
        Self {
            body,
            local_point,
            target,
            pins: &[],
            allow_root_translate: true,
            max_iters: 36,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IkResult {
    pub converged: bool,
    /// Distance in mm between reached point and requested target.
    pub residual_mm: f64,
    pub iterations: usize,
    pub reached: P3,
}

struct RawJoint {
    name: String,
    a: usize,
    b: usize,
    pivot: P3,
    axis: P3,
    kind: RigJointKind,
    radius: f64,
}

impl KinematicRig {
    /// Build a kinematic rig directly from a [`sim::Assembly`].
    pub fn from_assembly(asm: &Assembly) -> Self {
        let names: Vec<String> = asm.bodies.iter().map(|b| b.name.clone()).collect();
        let centers: Vec<P3> = asm.bodies.iter().map(|b| b.mass.com).collect();
        let anchors: Vec<(usize, bool)> = asm
            .anchors
            .iter()
            .map(|a| (a.body, matches!(a.kind, crate::sim::AnchorKind::Fixed)))
            .collect();
        let raw: Vec<RawJoint> = asm
            .joints
            .iter()
            .map(|j| {
                let kind = match j.kind {
                    JointKind::Revolute { lower, upper } => RigJointKind::Revolute {
                        lower,
                        upper,
                        continuous: j.kind.turns_freely(),
                    },
                    JointKind::Prismatic { lower, upper } => RigJointKind::Prismatic { lower, upper },
                    JointKind::Spherical { cone, twist } => RigJointKind::Spherical { cone, twist },
                    JointKind::Flex { one_way, .. } => RigJointKind::Flex { one_way },
                    JointKind::Weld => RigJointKind::Weld,
                };
                RawJoint {
                    name: j.name.clone(),
                    a: j.a,
                    b: j.b,
                    pivot: j.pivot,
                    axis: norm(j.axis),
                    kind,
                    radius: j.friction.radius.max(4.0),
                }
            })
            .collect();
        Self::build(names, centers, &anchors, raw)
    }

    /// Build a kinematic rig directly from a [`Plan`] in sub-millisecond time without
    /// constructing collision hulls or mass properties.
    pub fn from_plan(
        plan: &Plan,
        part_names: &[String],
        joint_names: &[String],
        part_centers: &[P3],
    ) -> Self {
        let n = part_names.len();
        let centers: Vec<P3> = (0..n)
            .map(|i| part_centers.get(i).copied().unwrap_or([0.0; 3]))
            .collect();
        let anchors: Vec<(usize, bool)> = plan
            .anchors
            .iter()
            .filter(|a| a.part < n)
            .map(|a| (a.part, a.hole.is_none()))
            .collect();
        let mut raw = Vec::new();
        for (i, (geom, decl)) in plan.joints.iter().zip(&plan.decls).enumerate() {
            let (a, b) = decl.parts();
            if a >= n || b >= n {
                continue;
            }
            let name = joint_names
                .get(i)
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| format!("joint_{}", i + 1));
            let (pivot, axis, kind, radius) = match geom {
                JointGeom::Hinge { at, axis, r_plate, limits, .. } => {
                    let (lower, upper, continuous) = match limits {
                        Some((lo, hi)) => (*lo, *hi, (hi - lo) >= 2.0 * PI - 1e-6),
                        None => (-PI, PI, true),
                    };
                    (*at, norm(*axis), RigJointKind::Revolute { lower, upper, continuous }, r_plate.max(4.0))
                }
                JointGeom::Ball { c, r, axis, cone, twist, .. } => (
                    *c,
                    norm(*axis),
                    RigJointKind::Spherical { cone: *cone, twist: *twist },
                    r.max(4.0),
                ),
                JointGeom::Slider(way) => (
                    way.at,
                    norm(way.axis),
                    RigJointKind::Prismatic { lower: way.travel.0, upper: way.travel.1 },
                    (way.rail.1 - way.rail.0).abs().max(6.0) * 0.5,
                ),
                JointGeom::Bearing(race) => (
                    race.c,
                    norm(race.up),
                    RigJointKind::Revolute { lower: -PI, upper: PI, continuous: true },
                    race.reach.max(6.0),
                ),
            };
            raw.push(RawJoint { name, a, b, pivot, axis, kind, radius });
        }
        // Include rigid bonds as Weld joints and flexible bonds as Flex joints so bonded parts
        // move rigidly with their parent link.
        let mut bonded_pairs = HashMap::<(usize, usize), ()>::new();
        for flex in &plan.flexes {
            if flex.a < n && flex.b < n {
                bonded_pairs.insert((flex.a.min(flex.b), flex.a.max(flex.b)), ());
                raw.push(RawJoint {
                    name: format!("flex_{}_{}", flex.a, flex.b),
                    a: flex.a,
                    b: flex.b,
                    pivot: flex.pivot,
                    axis: norm(flex.axis),
                    kind: RigJointKind::Flex { one_way: flex.one_way() },
                    radius: 5.0,
                });
            }
        }
        for bond in &plan.bonds {
            for &p in &bond.parts {
                if bond.to < n && p < n && bond.to != p {
                    let key = (bond.to.min(p), bond.to.max(p));
                    if !bonded_pairs.contains_key(&key) {
                        bonded_pairs.insert(key, ());
                        let pivot = scale(add(centers[bond.to], centers[p]), 0.5);
                        raw.push(RawJoint {
                            name: format!("weld_{}_{}", bond.to, p),
                            a: bond.to,
                            b: p,
                            pivot,
                            axis: [0.0, 1.0, 0.0],
                            kind: RigJointKind::Weld,
                            radius: 4.0,
                        });
                    }
                }
            }
        }
        // Brake shoes ride rigidly with hinge body A (fork) so shoes stay seated while posing.
        for decl in &plan.decls {
            if let Some(shoe) = decl.shoe() {
                let (a, _) = decl.parts();
                if a < n && shoe < n && a != shoe {
                    let key = (a.min(shoe), a.max(shoe));
                    if !bonded_pairs.contains_key(&key) {
                        bonded_pairs.insert(key, ());
                        raw.push(RawJoint {
                            name: format!("shoe_{shoe}"),
                            a,
                            b: shoe,
                            pivot: centers[shoe],
                            axis: [0.0, 1.0, 0.0],
                            kind: RigJointKind::Weld,
                            radius: 3.0,
                        });
                    }
                }
            }
        }
        Self::build(part_names.to_vec(), centers, &anchors, raw)
    }

    fn build(
        names: Vec<String>,
        centers: Vec<P3>,
        anchors: &[(usize, bool)],
        raw_joints: Vec<RawJoint>,
    ) -> Self {
        let nb = names.len();
        let mut adj: Vec<Vec<(usize, usize)>> = vec![Vec::new(); nb];
        for (ji, rj) in raw_joints.iter().enumerate() {
            if rj.a < nb && rj.b < nb && rj.a != rj.b {
                adj[rj.a].push((rj.b, ji));
                adj[rj.b].push((rj.a, ji));
            }
        }

        let mut visited = vec![false; nb];
        let mut bodies: Vec<RigBody> = (0..nb)
            .map(|i| RigBody {
                name: names[i].clone(),
                center: centers[i],
                component: 0,
                parent_joint: None,
                parent_body: None,
            })
            .collect();
        let mut joint_orient: Vec<Option<(usize, usize, bool)>> = vec![None; raw_joints.len()];
        let mut roots = Vec::new();
        let mut root_fixed = Vec::new();
        let mut topo_order = Vec::with_capacity(nb);

        for start in 0..nb {
            if visited[start] {
                continue;
            }
            // Discover connected component.
            let mut comp_nodes = Vec::new();
            let mut q = VecDeque::new();
            visited[start] = true;
            q.push_back(start);
            while let Some(u) = q.pop_front() {
                comp_nodes.push(u);
                for &(v, _) in &adj[u] {
                    if !visited[v] {
                        visited[v] = true;
                        q.push_back(v);
                    }
                }
            }

            // Pick best root: fixed anchor > any anchor > highest movable joint degree > lowest index.
            let fixed_root = comp_nodes
                .iter()
                .copied()
                .find(|&b| anchors.iter().any(|&(ab, fixed)| ab == b && fixed));
            let any_anchor = comp_nodes
                .iter()
                .copied()
                .find(|&b| anchors.iter().any(|&(ab, _)| ab == b));
            let root = fixed_root
                .or(any_anchor)
                .unwrap_or_else(|| {
                    comp_nodes
                        .iter()
                        .copied()
                        .max_by_key(|&b| {
                            let movable_deg = adj[b]
                                .iter()
                                .filter(|&&(_, ji)| raw_joints[ji].kind.is_movable())
                                .count();
                            let total_deg = adj[b].len();
                            (movable_deg, total_deg, usize::MAX - b)
                        })
                        .unwrap_or(start)
                });

            let comp_idx = roots.len();
            roots.push(root);
            root_fixed.push(fixed_root.is_some());

            // BFS spanning tree from root.
            let mut in_tree_body = HashMap::<usize, ()>::new();
            let mut bfs = VecDeque::new();
            in_tree_body.insert(root, ());
            bfs.push_back(root);
            while let Some(u) = bfs.pop_front() {
                bodies[u].component = comp_idx;
                topo_order.push(u);
                for &(v, ji) in &adj[u] {
                    if !in_tree_body.contains_key(&v) {
                        in_tree_body.insert(v, ());
                        bodies[v].parent_body = Some(u);
                        bodies[v].parent_joint = Some(ji);
                        joint_orient[ji] = Some((u, v, true));
                        bfs.push_back(v);
                    } else if joint_orient[ji].is_none() {
                        // Closing edge of a kinematic cycle.
                        joint_orient[ji] = Some((u, v, false));
                    }
                }
            }
        }

        let joints: Vec<RigJoint> = raw_joints
            .into_iter()
            .enumerate()
            .map(|(index, rj)| {
                let (parent, child, in_tree) = joint_orient[index].unwrap_or((rj.a, rj.b, false));
                let sign = if child == rj.b { 1.0 } else { -1.0 };
                let axis = norm(rj.axis);
                let (u, v) = basis(axis);
                RigJoint {
                    index,
                    name: rj.name,
                    a: rj.a,
                    b: rj.b,
                    parent,
                    child,
                    sign,
                    pivot: rj.pivot,
                    axis,
                    u,
                    v,
                    kind: rj.kind,
                    radius: rj.radius,
                    in_tree,
                }
            })
            .collect();

        // Compute characteristic scale in mm across body centers and joint pivots.
        let mut lo = [f64::INFINITY; 3];
        let mut hi = [f64::NEG_INFINITY; 3];
        for p in bodies.iter().map(|b| b.center).chain(joints.iter().map(|j| j.pivot)) {
            for k in 0..3 {
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
        let diag = if lo[0].is_finite() { len(sub(hi, lo)) } else { 50.0 };
        let scale_mm = diag.clamp(10.0, 2000.0);

        Self {
            bodies,
            joints,
            roots,
            root_fixed,
            topo_order,
            scale_mm,
        }
    }

    pub fn movable_joint_count(&self) -> usize {
        self.joints.iter().filter(|j| j.in_tree && j.kind.is_movable()).count()
    }

    pub fn joint_by_name(&self, name: &str) -> Option<usize> {
        self.joints
            .iter()
            .position(|j| j.name.eq_ignore_ascii_case(name))
            .or_else(|| {
                let lower = name.to_ascii_lowercase();
                self.joints.iter().position(|j| j.name.to_ascii_lowercase().ends_with(&lower))
            })
    }

    pub fn body_by_name(&self, name: &str) -> Option<usize> {
        self.bodies
            .iter()
            .position(|b| b.name.eq_ignore_ascii_case(name))
            .or_else(|| {
                let lower = name.to_ascii_lowercase();
                self.bodies.iter().position(|b| {
                    let bn = b.name.to_ascii_lowercase();
                    bn == lower || bn.ends_with(&format!("/{lower}")) || bn.contains(&lower)
                })
            })
    }

    /// Forward Kinematics: evaluate every body's SE(3) rigid transform and every joint's
    /// live world pivot and orthonormal frame in O(N) time.
    pub fn solve_fk(&self, state: &PoseState) -> KinematicFrame {
        let mut body_xf = vec![Rigid3::identity(); self.bodies.len()];
        for &b in &self.topo_order {
            let bd = &self.bodies[b];
            match (bd.parent_body, bd.parent_joint) {
                (Some(parent), Some(ji)) => {
                    let j = &self.joints[ji];
                    let val = state
                        .values
                        .get(ji)
                        .copied()
                        .unwrap_or_else(|| JointValue::zero_for(j.kind))
                        .clamp(j.kind);
                    let local = joint_local_transform(j, val);
                    body_xf[b] = body_xf[parent].mul(&local);
                }
                _ => {
                    body_xf[b] = state
                        .root_transforms
                        .get(bd.component)
                        .copied()
                        .unwrap_or_else(Rigid3::identity);
                }
            }
        }
        let joints = self
            .joints
            .iter()
            .map(|j| {
                let pxf = body_xf[j.parent];
                JointFrame {
                    pivot: pxf.apply_point(j.pivot),
                    axis: norm(pxf.apply_dir(j.axis)),
                    u: norm(pxf.apply_dir(j.u)),
                    v: norm(pxf.apply_dir(j.v)),
                }
            })
            .collect();
        KinematicFrame { bodies: body_xf, joints }
    }

    /// Return the sequence of spanning-tree joint indices on the path from component root down
    /// to `body` (inclusive of `body`'s incoming joint).
    pub fn ancestor_joints(&self, body: usize) -> Vec<usize> {
        let mut path = Vec::new();
        let mut cur = body;
        while let Some(ji) = self.bodies.get(cur).and_then(|b| b.parent_joint) {
            path.push(ji);
            cur = self.bodies[cur].parent_body.unwrap();
        }
        path.reverse();
        path
    }

    /// True if body `descendant` lies in the moving subtree of `joint_idx`.
    fn joint_affects_body(&self, joint_idx: usize, mut body: usize) -> bool {
        let child = self.joints[joint_idx].child;
        loop {
            if body == child {
                return true;
            }
            match self.bodies[body].parent_body {
                Some(p) => body = p,
                None => return false,
            }
        }
    }

    /// Inverse Kinematics: solve joint coordinates via Damped Least-Squares (Levenberg-Marquardt)
    /// Jacobian IK with joint-limit projection, per-joint locking, and optional pinned-limb
    /// constraints.
    pub fn solve_ik(&self, state: &mut PoseState, req: &IkRequest<'_>) -> IkResult {
        if req.body >= self.bodies.len() {
            return IkResult {
                converged: false,
                residual_mm: 0.0,
                iterations: 0,
                reached: req.target,
            };
        }
        let comp = self.bodies[req.body].component;
        // Filter pins belonging to this connected component (ignoring a pin on the dragged body itself).
        let active_pins: Vec<IkPin> = req
            .pins
            .iter()
            .copied()
            .filter(|p| p.body < self.bodies.len() && self.bodies[p.body].component == comp && p.body != req.body)
            .collect();

        // Determine active DOF variables.
        #[derive(Clone, Copy)]
        enum Dof {
            Revolute(usize),
            Prismatic(usize),
            Spherical(usize, usize), // (joint_idx, sub 0=sx 1=sy 2=tw)
            Flex(usize, usize),      // (joint_idx, sub 0 or 1)
            RootTrans(usize, usize), // (comp, axis 0..3)
            RootRot(usize, usize),   // (comp, axis 0..3)
        }

        let mut active_joints = Vec::<usize>::new();
        if active_pins.is_empty() {
            // Single-chain drag: joints from component root down to dragged body.
            for ji in self.ancestor_joints(req.body) {
                let j = &self.joints[ji];
                if j.in_tree && j.kind.is_movable() && !state.locked.get(ji).copied().unwrap_or(false) {
                    active_joints.push(ji);
                }
            }
        } else {
            // Check if all pins are strict ancestors of `req.body` (in which case we stop at the
            // deepest pinned ancestor — fast single chain!).
            let drag_ancestors = self.ancestor_joints(req.body);
            let mut ancestor_bodies = vec![req.body];
            let mut cur = req.body;
            while let Some(p) = self.bodies[cur].parent_body {
                ancestor_bodies.push(p);
                cur = p;
            }
            let all_pins_are_ancestors = active_pins.iter().all(|pin| ancestor_bodies.contains(&pin.body));
            if all_pins_are_ancestors {
                // Stop chain at the nearest pinned ancestor above `req.body`.
                let mut cur = req.body;
                let mut chain = Vec::new();
                while let Some(ji) = self.bodies[cur].parent_joint {
                    let j = &self.joints[ji];
                    if j.in_tree && j.kind.is_movable() && !state.locked.get(ji).copied().unwrap_or(false) {
                        chain.push(ji);
                    }
                    let parent = self.bodies[cur].parent_body.unwrap();
                    if active_pins.iter().any(|p| p.body == parent) {
                        break;
                    }
                    cur = parent;
                }
                chain.reverse();
                active_joints = chain;
            } else {
                // Multi-branch constrained solve: include joints on paths to dragged body and all pins.
                let mut seen = vec![false; self.joints.len()];
                for &ji in &drag_ancestors {
                    seen[ji] = true;
                }
                for pin in &active_pins {
                    for ji in self.ancestor_joints(pin.body) {
                        seen[ji] = true;
                    }
                }
                for (ji, j) in self.joints.iter().enumerate() {
                    if seen[ji] && j.in_tree && j.kind.is_movable() && !state.locked.get(ji).copied().unwrap_or(false) {
                        active_joints.push(ji);
                    }
                }
            }
        }

        let mut dofs = Vec::<Dof>::new();
        for &ji in &active_joints {
            match self.joints[ji].kind {
                RigJointKind::Revolute { .. } => dofs.push(Dof::Revolute(ji)),
                RigJointKind::Prismatic { .. } => dofs.push(Dof::Prismatic(ji)),
                RigJointKind::Spherical { .. } => {
                    dofs.push(Dof::Spherical(ji, 0));
                    dofs.push(Dof::Spherical(ji, 1));
                    dofs.push(Dof::Spherical(ji, 2));
                }
                RigJointKind::Flex { one_way: true } => dofs.push(Dof::Flex(ji, 0)),
                RigJointKind::Flex { one_way: false } => {
                    dofs.push(Dof::Flex(ji, 0));
                    dofs.push(Dof::Flex(ji, 1));
                }
                RigJointKind::Weld => {}
            }
        }

        // Only include non-ancestor pins as explicit tasks; ancestor pins are already fixed by
        // stopping the chain below them.
        let mut ancestor_bodies = vec![req.body];
        let mut cur = req.body;
        while let Some(p) = self.bodies[cur].parent_body {
            ancestor_bodies.push(p);
            cur = p;
        }
        let task_pins: Vec<IkPin> = if active_pins.iter().all(|p| ancestor_bodies.contains(&p.body)) {
            Vec::new()
        } else {
            active_pins
        };

        // If the user pinned limbs (e.g. feet) and drags the root/torso on an unanchored figure,
        // allow the component root to translate & rotate so the body can crouch/lean naturally
        // while pinned limbs stay planted.
        if req.allow_root_translate && !self.root_fixed[comp] && !task_pins.is_empty() {
            dofs.push(Dof::RootTrans(comp, 0));
            dofs.push(Dof::RootTrans(comp, 1));
            dofs.push(Dof::RootTrans(comp, 2));
            dofs.push(Dof::RootRot(comp, 0));
            dofs.push(Dof::RootRot(comp, 1));
            dofs.push(Dof::RootRot(comp, 2));
        }

        let initial_frame = self.solve_fk(state);
        let initial_reached = initial_frame.bodies[req.body].apply_point(req.local_point);
        if dofs.is_empty() {
            return IkResult {
                converged: len(sub(req.target, initial_reached)) < 0.1,
                residual_mm: len(sub(req.target, initial_reached)),
                iterations: 0,
                reached: initial_reached,
            };
        }

        // Build tasks: index 0 = dragged effector (weight 1.0), 1.. = pinned bodies (weight 4.0).
        struct Task {
            body: usize,
            local_point: P3,
            target: P3,
            weight: f64,
        }
        let mut tasks = Vec::with_capacity(1 + task_pins.len());
        tasks.push(Task {
            body: req.body,
            local_point: req.local_point,
            target: req.target,
            weight: 1.0,
        });
        for pin in &task_pins {
            tasks.push(Task {
                body: pin.body,
                local_point: pin.local_point,
                target: pin.world_target,
                weight: 4.0,
            });
        }

        let n_rows = tasks.len() * 3;
        let n_cols = dofs.len();

        // Precompute which DOFs affect which tasks.
        let mut affects = vec![vec![false; tasks.len()]; n_cols];
        for (c, &dof) in dofs.iter().enumerate() {
            for (ti, task) in tasks.iter().enumerate() {
                affects[c][ti] = match dof {
                    Dof::Revolute(ji) | Dof::Prismatic(ji) | Dof::Spherical(ji, _) | Dof::Flex(ji, _) => {
                        self.joint_affects_body(ji, task.body)
                    }
                    Dof::RootTrans(rc, _) | Dof::RootRot(rc, _) => self.bodies[task.body].component == rc,
                };
            }
        }

        // Scale angular vs translational columns so damping behaves uniformly across mm & radians.
        let rot_scale = self.scale_mm.max(20.0);
        let mut lambda = 0.05 * self.scale_mm;
        let max_step_mm = (self.scale_mm * 0.45).max(20.0);
        let start_state = state.clone();

        let eval_objective = |st: &PoseState| -> (f64, P3, f64) {
            let fr = self.solve_fk(st);
            let mut cost = 0.0;
            let mut primary_pos = [0.0; 3];
            let mut primary_err = 0.0;
            for (ti, task) in tasks.iter().enumerate() {
                let p = fr.bodies[task.body].apply_point(task.local_point);
                let err = sub(task.target, p);
                let d2 = dot(err, err);
                if ti == 0 {
                    primary_pos = p;
                    primary_err = d2.sqrt();
                }
                cost += (task.weight * task.weight) * d2;
            }
            (cost, primary_pos, primary_err)
        };

        let (mut cur_cost, mut reached, mut residual) = eval_objective(state);
        let mut iters = 0;
        let mut kicked = false;

        for it in 0..req.max_iters.max(1) {
            iters = it + 1;
            if cur_cost.sqrt() < 0.05 {
                return IkResult {
                    converged: true,
                    residual_mm: residual,
                    iterations: iters,
                    reached,
                };
            }

            let frame = self.solve_fk(state);
            let mut err_vec = vec![0.0; n_rows];
            let mut task_pts = Vec::with_capacity(tasks.len());
            for (ti, task) in tasks.iter().enumerate() {
                let p = frame.bodies[task.body].apply_point(task.local_point);
                task_pts.push(p);
                let mut e = sub(task.target, p);
                let el = len(e);
                if el > max_step_mm {
                    e = scale(e, max_step_mm / el);
                }
                err_vec[ti * 3] = e[0] * task.weight;
                err_vec[ti * 3 + 1] = e[1] * task.weight;
                err_vec[ti * 3 + 2] = e[2] * task.weight;
            }

            // Build weighted Jacobian J (n_rows × n_cols), row-major.
            let mut jac = vec![0.0; n_rows * n_cols];
            for (c, &dof) in dofs.iter().enumerate() {
                for (ti, task) in tasks.iter().enumerate() {
                    if !affects[c][ti] {
                        continue;
                    }
                    let e_pt = task_pts[ti];
                    let col = match dof {
                        Dof::Revolute(ji) => {
                            let j = &self.joints[ji];
                            let jf = frame.joints[ji];
                            let ax = scale(jf.axis, j.sign);
                            cross(ax, sub(e_pt, jf.pivot))
                        }
                        Dof::Prismatic(ji) => {
                            let j = &self.joints[ji];
                            let jf = frame.joints[ji];
                            scale(jf.axis, j.sign * rot_scale)
                        }
                        Dof::Spherical(ji, sub_idx) => {
                            let j = &self.joints[ji];
                            let jf = frame.joints[ji];
                            let [sx, sy, _] = state.values[ji].ball();
                            let s_ang = (sx * sx + sy * sy).sqrt();
                            let r_sw = if s_ang > 1e-12 {
                                let s_ax = add(
                                    scale(jf.u, (sx * j.sign) / s_ang),
                                    scale(jf.v, (sy * j.sign) / s_ang),
                                );
                                rot_axis_angle(s_ax, s_ang)
                            } else {
                                [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
                            };
                            let ax = match sub_idx {
                                0 => scale(jf.u, j.sign),
                                1 => scale(jf.v, j.sign),
                                _ => scale(mat_vec(&r_sw, jf.axis), j.sign),
                            };
                            cross(ax, sub(e_pt, jf.pivot))
                        }
                        Dof::Flex(ji, sub_idx) => {
                            let j = &self.joints[ji];
                            let jf = frame.joints[ji];
                            let ax = match (j.kind, sub_idx) {
                                (RigJointKind::Flex { one_way: true }, _) => scale(jf.axis, j.sign),
                                (_, 0) => scale(jf.u, j.sign),
                                _ => scale(jf.v, j.sign),
                            };
                            cross(ax, sub(e_pt, jf.pivot))
                        }
                        Dof::RootTrans(_, axis_idx) => {
                            let mut v = [0.0; 3];
                            v[axis_idx] = rot_scale;
                            v
                        }
                        Dof::RootRot(rc, axis_idx) => {
                            let root_body = self.roots[rc];
                            let pivot = frame.bodies[root_body].apply_point(self.bodies[root_body].center);
                            let mut ax = [0.0; 3];
                            ax[axis_idx] = 1.0;
                            cross(ax, sub(e_pt, pivot))
                        }
                    };
                    let w = task.weight;
                    jac[(ti * 3) * n_cols + c] = col[0] * w;
                    jac[(ti * 3 + 1) * n_cols + c] = col[1] * w;
                    jac[(ti * 3 + 2) * n_cols + c] = col[2] * w;
                }
            }

            // Form DOF-space Levenberg-Marquardt normal equations:
            //   (J^T J + lambda^2 I) dq = J^T e
            // Guaranteed SPD and a true descent direction for any rank/task count.
            let lam2 = lambda * lambda;
            let mut jtj = vec![0.0; n_cols * n_cols];
            let mut jte = vec![0.0; n_cols];
            for c in 0..n_cols {
                let mut rhs = 0.0;
                for r in 0..n_rows {
                    rhs += jac[r * n_cols + c] * err_vec[r];
                }
                jte[c] = rhs;
                for c2 in 0..=c {
                    let mut s = 0.0;
                    for r in 0..n_rows {
                        s += jac[r * n_cols + c] * jac[r * n_cols + c2];
                    }
                    if c == c2 {
                        s += lam2;
                    }
                    jtj[c * n_cols + c2] = s;
                    jtj[c2 * n_cols + c] = s;
                }
            }
            let Some(mut dq) = cholesky_solve(&jtj, &jte, n_cols) else {
                lambda *= 4.0;
                continue;
            };

            // For redundant chains (n_cols > n_rows), add gentle null-space regularization
            // `(I - (J^T J + lam^2 I)^-1 J^T J) z` pulling smoothly toward `start_state`.
            if n_cols > n_rows {
                let mut z = vec![0.0; n_cols];
                for (c, &dof) in dofs.iter().enumerate() {
                    z[c] = match dof {
                        Dof::Revolute(ji) => (start_state.values[ji].scalar() - state.values[ji].scalar()) * 0.03,
                        Dof::Prismatic(ji) => (start_state.values[ji].scalar() - state.values[ji].scalar()) / rot_scale * 0.03,
                        Dof::Spherical(ji, sub_idx) | Dof::Flex(ji, sub_idx) => {
                            (start_state.values[ji].ball()[sub_idx] - state.values[ji].ball()[sub_idx]) * 0.03
                        }
                        Dof::RootTrans(rc, ax) => {
                            (start_state.root_transforms[rc].trans[ax] - state.root_transforms[rc].trans[ax]) / rot_scale * 0.03
                        }
                        Dof::RootRot(_, _) => 0.0,
                    };
                }
                let mut jtz = vec![0.0; n_cols];
                for c in 0..n_cols {
                    let mut s = 0.0;
                    for c2 in 0..n_cols {
                        let a_ij = jtj[c * n_cols + c2] - if c == c2 { lam2 } else { 0.0 };
                        s += a_ij * z[c2];
                    }
                    jtz[c] = s;
                }
                if let Some(proj) = cholesky_solve(&jtj, &jtz, n_cols) {
                    for c in 0..n_cols {
                        dq[c] += z[c] - proj[c];
                    }
                }
            }

            // Uniformly scale `dq` so the descent direction is strictly preserved while keeping
            // every rotational/translational step within a safe trust region.
            let mut max_ratio = 1.0_f64;
            for (c, &dof) in dofs.iter().enumerate() {
                let ratio = match dof {
                    Dof::Revolute(_) | Dof::Spherical(_, _) | Dof::Flex(_, _) | Dof::RootRot(_, _) => dq[c].abs() / 0.35,
                    Dof::Prismatic(_) | Dof::RootTrans(_, _) => (dq[c].abs() * rot_scale) / max_step_mm,
                };
                if ratio > max_ratio {
                    max_ratio = ratio;
                }
            }
            if max_ratio > 1.0 {
                let inv_s = 1.0 / max_ratio;
                for v in &mut dq {
                    *v *= inv_s;
                }
            }

            // Apply candidate step and verify objective decrease.
            let mut cand = state.clone();
            for (c, &dof) in dofs.iter().enumerate() {
                let d = dq[c];
                match dof {
                    Dof::Revolute(ji) => {
                        let cur_v = cand.values[ji].scalar();
                        cand.values[ji] = JointValue::Scalar(cur_v + d).clamp(self.joints[ji].kind);
                    }
                    Dof::Flex(ji, 0) if matches!(self.joints[ji].kind, RigJointKind::Flex { one_way: true }) => {
                        let cur_v = cand.values[ji].scalar();
                        cand.values[ji] = JointValue::Scalar(cur_v + d).clamp(self.joints[ji].kind);
                    }
                    Dof::Prismatic(ji) => {
                        let cur_v = cand.values[ji].scalar();
                        cand.values[ji] = JointValue::Scalar(cur_v + d * rot_scale).clamp(self.joints[ji].kind);
                    }
                    Dof::Spherical(ji, sub_idx) | Dof::Flex(ji, sub_idx) => {
                        let mut b = cand.values[ji].ball();
                        b[sub_idx] += d;
                        cand.values[ji] = JointValue::Ball(b).clamp(self.joints[ji].kind);
                    }
                    Dof::RootTrans(rc, axis_idx) => {
                        cand.root_transforms[rc].trans[axis_idx] += d * rot_scale;
                    }
                    Dof::RootRot(rc, axis_idx) => {
                        let root_body = self.roots[rc];
                        let pivot = frame.bodies[root_body].apply_point(self.bodies[root_body].center);
                        let mut ax = [0.0; 3];
                        ax[axis_idx] = 1.0;
                        let dr = Rigid3::about_pivot(pivot, rot_axis_angle(ax, d));
                        cand.root_transforms[rc] = dr.mul(&cand.root_transforms[rc]);
                    }
                }
            }

            let (cand_cost, cand_reached, cand_res) = eval_objective(&cand);
            if cand_cost < cur_cost - 1e-9 {
                let delta = cur_cost - cand_cost;
                *state = cand;
                cur_cost = cand_cost;
                reached = cand_reached;
                residual = cand_res;
                lambda = (lambda * 0.6).max(0.002 * self.scale_mm);
                if delta < 1e-7 && residual < 0.05 {
                    break;
                }
            } else {
                // Break collinear dead-centre singularities (e.g., pulling straight along a fully
                // extended arm or straight leg) with a tiny alternating bend kick once per solve.
                if !kicked && residual > 0.5 {
                    kicked = true;
                    let mut nudged = state.clone();
                    for (idx, &dof) in dofs.iter().enumerate() {
                        let sign = if idx % 2 == 0 { 1.0 } else { -1.0 };
                        match dof {
                            Dof::Revolute(ji) => {
                                let v = nudged.values[ji].scalar() + 0.12 * sign;
                                nudged.values[ji] = JointValue::Scalar(v).clamp(self.joints[ji].kind);
                            }
                            Dof::Spherical(ji, 0) => {
                                let mut b = nudged.values[ji].ball();
                                b[0] += 0.12 * sign;
                                nudged.values[ji] = JointValue::Ball(b).clamp(self.joints[ji].kind);
                            }
                            _ => {}
                        }
                    }
                    *state = nudged;
                    let (nc, nr, nres) = eval_objective(state);
                    cur_cost = nc;
                    reached = nr;
                    residual = nres;
                    lambda = 0.05 * self.scale_mm;
                    continue;
                }
                lambda = (lambda * 2.5).min(50.0 * self.scale_mm);
                if lambda >= 49.0 * self.scale_mm {
                    break;
                }
            }
        }

        IkResult {
            converged: residual < 0.5,
            residual_mm: residual,
            iterations: iters,
            reached,
        }
    }
}

fn joint_local_transform(j: &RigJoint, val: JointValue) -> Rigid3 {
    match j.kind {
        RigJointKind::Revolute { .. } | RigJointKind::Flex { one_way: true } => {
            let ang = val.scalar() * j.sign;
            Rigid3::about_pivot(j.pivot, rot_axis_angle(j.axis, ang))
        }
        RigJointKind::Prismatic { .. } => {
            let off = val.scalar() * j.sign;
            Rigid3::translation(scale(j.axis, off))
        }
        RigJointKind::Spherical { .. } | RigJointKind::Flex { one_way: false } => {
            let [sx, sy, tw] = val.ball();
            let rot = rot_swing_twist(j.u, j.v, j.axis, sx * j.sign, sy * j.sign, tw * j.sign);
            Rigid3::about_pivot(j.pivot, rot)
        }
        RigJointKind::Weld => Rigid3::identity(),
    }
}

/// Solve symmetric positive-definite `A * x = b` (`n × n`) by Cholesky factorization `L L^T = A`.
fn cholesky_solve(a: &[f64], b: &[f64], n: usize) -> Option<Vec<f64>> {
    let mut l = vec![0.0; n * n];
    for i in 0..n {
        for j in 0..=i {
            let mut sum = a[i * n + j];
            for k in 0..j {
                sum -= l[i * n + k] * l[j * n + k];
            }
            if i == j {
                if sum <= 1e-18 || !sum.is_finite() {
                    return None;
                }
                l[i * n + j] = sum.sqrt();
            } else {
                l[i * n + j] = sum / l[j * n + j];
            }
        }
    }
    let mut y = vec![0.0; n];
    for i in 0..n {
        let mut sum = b[i];
        for k in 0..i {
            sum -= l[i * n + k] * y[k];
        }
        y[i] = sum / l[i * n + i];
    }
    let mut x = vec![0.0; n];
    for i in (0..n).rev() {
        let mut sum = y[i];
        for k in (i + 1)..n {
            sum -= l[k * n + i] * x[k];
        }
        x[i] = sum / l[i * n + i];
    }
    Some(x)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mass::MassProps;
    use crate::sim::{AnchorSpec, BodySpec, Friction, JointSpec};

    fn dummy_body(name: &str, com: P3) -> BodySpec {
        BodySpec {
            name: name.into(),
            mass: MassProps {
                volume: 1.0,
                mass: 1.0,
                com,
                inertia: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            },
            hulls: Vec::new(),
            tubes: Vec::new(),
            balls: Vec::new(),
            rods: Vec::new(),
            field: None,
        }
    }

    fn make_2link_arm() -> Assembly {
        Assembly {
            bodies: vec![
                dummy_body("base", [0.0, 0.0, 0.0]),
                dummy_body("upper", [20.0, 0.0, 0.0]),
                dummy_body("forearm", [60.0, 0.0, 0.0]),
            ],
            joints: vec![
                JointSpec {
                    name: "shoulder".into(),
                    a: 0,
                    b: 1,
                    pivot: [0.0, 0.0, 0.0],
                    axis: [0.0, 1.0, 0.0],
                    kind: JointKind::Revolute { lower: -PI * 0.75, upper: PI * 0.75 },
                    friction: Friction::default(),
                    collide: false,
                    brake: None,
                    motor: None,
                },
                JointSpec {
                    name: "elbow".into(),
                    a: 1,
                    b: 2,
                    pivot: [40.0, 0.0, 0.0],
                    axis: [0.0, 1.0, 0.0],
                    kind: JointKind::Revolute { lower: -PI * 0.75, upper: PI * 0.75 },
                    friction: Friction::default(),
                    collide: false,
                    brake: None,
                    motor: None,
                },
            ],
            anchors: vec![AnchorSpec {
                body: 0,
                pivot: [0.0, 0.0, 0.0],
                kind: crate::sim::AnchorKind::Fixed,
                friction: Friction::default(),
            }],
            up: [0.0, 1.0, 0.0],
            ..Default::default()
        }
    }

    #[test]
    fn fk_matches_exact_planar_arm_geometry() {
        let asm = make_2link_arm();
        let rig = KinematicRig::from_assembly(&asm);
        let mut st = PoseState::rest(&rig);
        st.set_scalar(&rig, 0, PI * 0.5); // shoulder +90° around +Y: +X -> -Z
        st.set_scalar(&rig, 1, -PI * 0.5); // elbow -90°: back toward +X
        let frame = rig.solve_fk(&st);
        let tip = frame.bodies[2].apply_point([80.0, 0.0, 0.0]);
        // Upper link goes from (0,0,0) to (0,0,-40); forearm goes +40 in +X -> (40, 0, -40)
        assert!((tip[0] - 40.0).abs() < 1e-6, "tip.x={}", tip[0]);
        assert!(tip[1].abs() < 1e-6, "tip.y={}", tip[1]);
        assert!((tip[2] + 40.0).abs() < 1e-6, "tip.z={}", tip[2]);
    }

    #[test]
    fn ik_solves_2link_arm_and_respects_joint_limits() {
        let asm = make_2link_arm();
        let rig = KinematicRig::from_assembly(&asm);
        let mut st = PoseState::rest(&rig);
        let target = [40.0, 0.0, -40.0];
        let res = rig.solve_ik(&mut st, &IkRequest::new(2, [80.0, 0.0, 0.0], target));
        assert!(res.converged, "2-link IK must converge: res={res:?}");
        assert!(res.residual_mm < 0.1, "residual={} mm", res.residual_mm);
        for (v, j) in st.values.iter().zip(&rig.joints) {
            if let RigJointKind::Revolute { lower, upper, .. } = j.kind {
                let a = v.scalar();
                assert!(a >= lower - 1e-9 && a <= upper + 1e-9, "joint {} exceeded limits: {a}", j.name);
            }
        }
    }

    #[test]
    fn ik_solves_3dof_ball_and_prismatic_slider_chain() {
        let asm = Assembly {
            bodies: vec![
                dummy_body("rail", [0.0, 0.0, 0.0]),
                dummy_body("carriage", [0.0, 0.0, 0.0]),
                dummy_body("head", [0.0, 30.0, 0.0]),
            ],
            joints: vec![
                JointSpec {
                    name: "slide".into(),
                    a: 0,
                    b: 1,
                    pivot: [0.0, 0.0, 0.0],
                    axis: [1.0, 0.0, 0.0],
                    kind: JointKind::Prismatic { lower: -50.0, upper: 50.0 },
                    friction: Friction::default(),
                    collide: false,
                    brake: None,
                    motor: None,
                },
                JointSpec {
                    name: "neck".into(),
                    a: 1,
                    b: 2,
                    pivot: [0.0, 10.0, 0.0],
                    axis: [0.0, 1.0, 0.0],
                    kind: JointKind::Spherical { cone: 60.0_f64.to_radians(), twist: Some((-0.8, 0.8)) },
                    friction: Friction::default(),
                    collide: false,
                    brake: None,
                    motor: None,
                },
            ],
            anchors: vec![AnchorSpec {
                body: 0,
                pivot: [0.0, 0.0, 0.0],
                kind: crate::sim::AnchorKind::Fixed,
                friction: Friction::default(),
            }],
            up: [0.0, 1.0, 0.0],
            ..Default::default()
        };
        let rig = KinematicRig::from_assembly(&asm);
        let mut st = PoseState::rest(&rig);
        let target = [32.0, 35.0, 12.0];
        let res = rig.solve_ik(&mut st, &IkRequest::new(2, [0.0, 40.0, 0.0], target));
        assert!(res.converged, "slider+ball IK must converge: res={res:?}");
        assert!(res.residual_mm < 0.25, "residual={}", res.residual_mm);
        let slide_mm = st.values[0].scalar();
        assert!((-50.0..=50.0).contains(&slide_mm), "slider limit respected: {slide_mm}");
        let [sx, sy, _] = st.values[1].ball();
        assert!((sx * sx + sy * sy).sqrt() <= 60.0_f64.to_radians() + 1e-6, "ball cone limit respected");
    }

    #[test]
    fn ik_respects_locked_joints_and_multi_branch_root_selection() {
        // Humanoid torso (degree 3) with head, left arm, right arm, no explicit anchor.
        let asm = Assembly {
            bodies: vec![
                dummy_body("head", [0.0, 0.0, 30.0]),
                dummy_body("torso", [0.0, 0.0, 0.0]),
                dummy_body("l_upper", [-20.0, 0.0, 10.0]),
                dummy_body("l_fore", [-50.0, 0.0, 10.0]),
                dummy_body("r_upper", [20.0, 0.0, 10.0]),
            ],
            joints: vec![
                JointSpec {
                    name: "neck".into(),
                    a: 1, b: 0, pivot: [0.0, 0.0, 20.0], axis: [0.0, 1.0, 0.0],
                    kind: JointKind::Revolute { lower: -0.7, upper: 0.7 },
                    friction: Friction::default(), collide: false, brake: None, motor: None,
                },
                JointSpec {
                    name: "l_shoulder".into(),
                    a: 1, b: 2, pivot: [-10.0, 0.0, 10.0], axis: [0.0, 1.0, 0.0],
                    kind: JointKind::Revolute { lower: -2.0, upper: 2.0 },
                    friction: Friction::default(), collide: false, brake: None, motor: None,
                },
                JointSpec {
                    name: "l_elbow".into(),
                    a: 2, b: 3, pivot: [-35.0, 0.0, 10.0], axis: [0.0, 1.0, 0.0],
                    kind: JointKind::Revolute { lower: -2.0, upper: 2.0 },
                    friction: Friction::default(), collide: false, brake: None, motor: None,
                },
                JointSpec {
                    name: "r_shoulder".into(),
                    a: 1, b: 4, pivot: [10.0, 0.0, 10.0], axis: [0.0, 1.0, 0.0],
                    kind: JointKind::Revolute { lower: -2.0, upper: 2.0 },
                    friction: Friction::default(), collide: false, brake: None, motor: None,
                },
            ],
            anchors: Vec::new(),
            up: [0.0, 1.0, 0.0],
            ..Default::default()
        };
        let rig = KinematicRig::from_assembly(&asm);
        assert_eq!(rig.roots, vec![1], "highest-degree trunk body (torso=1) chosen as root");
        let mut st = PoseState::rest(&rig);
        // Lock l_shoulder (joint 1): dragging l_fore (body 3) must move ONLY l_elbow (joint 2).
        st.locked[1] = true;
        let _ = rig.solve_ik(&mut st, &IkRequest::new(3, [-60.0, 0.0, 10.0], [-35.0, 0.0, 35.0]));
        assert!(st.values[1].scalar().abs() < 1e-9, "locked shoulder must stay at 0");
        assert!(st.values[2].scalar().abs() > 0.5, "unlocked elbow must rotate toward target");
        assert!(st.values[0].scalar().abs() < 1e-9 && st.values[3].scalar().abs() < 1e-9, "other branches untouched");
    }

    #[test]
    fn ik_keeps_pinned_foot_planted_while_dragging_torso() {
        let asm = Assembly {
            bodies: vec![
                dummy_body("torso", [0.0, 60.0, 0.0]),
                dummy_body("thigh", [0.0, 40.0, 0.0]),
                dummy_body("shin", [0.0, 15.0, 0.0]),
            ],
            joints: vec![
                JointSpec {
                    name: "hip".into(),
                    a: 0, b: 1, pivot: [0.0, 55.0, 0.0], axis: [1.0, 0.0, 0.0],
                    kind: JointKind::Revolute { lower: -2.0, upper: 2.0 },
                    friction: Friction::default(), collide: false, brake: None, motor: None,
                },
                JointSpec {
                    name: "knee".into(),
                    a: 1, b: 2, pivot: [0.0, 30.0, 0.0], axis: [1.0, 0.0, 0.0],
                    kind: JointKind::Revolute { lower: -2.0, upper: 2.0 },
                    friction: Friction::default(), collide: false, brake: None, motor: None,
                },
            ],
            anchors: Vec::new(),
            up: [0.0, 1.0, 0.0],
            ..Default::default()
        };
        let rig = KinematicRig::from_assembly(&asm);
        let mut st = PoseState::rest(&rig);
        let foot_local = [0.0, 0.0, 0.0];
        let pin = IkPin { body: 2, local_point: foot_local, world_target: foot_local };
        // Pull torso downward by 12 mm (crouch) while foot stays pinned at (0, 0, 0).
        let req = IkRequest {
            body: 0,
            local_point: [0.0, 60.0, 0.0],
            target: [0.0, 48.0, 0.0],
            pins: &[pin],
            allow_root_translate: true,
            max_iters: 48,
        };
        let res = rig.solve_ik(&mut st, &req);
        let fr = rig.solve_fk(&st);
        let foot_after = fr.bodies[2].apply_point(foot_local);
        assert!(res.residual_mm < 1.0, "torso crouched to target: res={res:?}");
        assert!(len(sub(foot_after, foot_local)) < 1.0, "pinned foot stayed planted: {foot_after:?}");
    }
}
