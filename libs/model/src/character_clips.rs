//! Procedural animation for generated characters. Clips are authored as
//! functions of time that build a pose with forward kinematics, limb aims
//! and analytic two-bone IK (feet planted on the ground, hands on a
//! weapon), then sampled into ordinary keyframes. Every clip is expressed in
//! body-relative terms (stride from leg length, crouch from hip height), so
//! one clip set fits every body the generator makes.
//!
//! Clip names follow the engine vocabularies: `idle`/`walk`/`run` for gait
//! blending, the platformer state names (`jump`, `fall`, `land`, `crouch`,
//! `dash`, `hang`, `ground_pound`, `wall_slide`, `backflip`, `long_jump`,
//! `knocked_down`), `holding-right` / `holding-right-shoot` for held
//! weapons, `aim_up`/`aim_down` for aim offsets and `reload`, plus hits,
//! deaths, emotes and fighting moves.
use makepad_csg_math::portable::PortableFloat;
use super::body::{side_sign, Body};
use super::{CHARACTER_JOINTS, j};
use crate::character_mesh::{mix, norm, smooth01};
use crate::transform::*;
use crate::{AnimationChannel, AnimationClip, AnimationPath, Keyframe};
use std::f64::consts::{PI, TAU};

pub const CLIP_NAMES: &[&str] = &[
    "idle", "walk", "run", "sprint", "walk_back", "strafe_l", "strafe_r", "crouch", "crouch_move",
    "jump", "fall", "land", "holding-right", "holding-right-shoot", "aim_up", "aim_down", "reload",
    "hit_front", "hit_back", "death", "death_b", "wave", "cheer", "dance", "taunt", "salute",
    "fight_stance", "punch", "jab", "kick", "block", "knocked_down", "dash", "hang", "long_jump",
    "ground_pound", "wall_slide", "backflip", "drive", "sit", "skid", "sideflip",
    // Water: treading at rest, the front crawl moving (one phase, blended by
    // speed).
    "tread", "swim", "lean", "chat",
    // 8-way locomotion at run and crouch speeds (a shooter's backpedal and
    // strafe blend against the aim); each sorts after its gait word.
    "run_back", "strafe_run_l", "strafe_run_r", "crouch_back", "crouch_strafe_l", "crouch_strafe_r",
];
/// Clip names must not contain a gait word (`idle`, `walk`, `run`) that
/// sorts before the real gait clip: engine resolvers match by substring in
/// name order, so `crawl_idle` once became every character's idle.
/// Traversal clips (swing, zip, crawl, wall run, perch, glide, dive, launch,
/// vault, roll), authored upright in the body frame: a host tilts the body
/// onto walls and ceilings itself. Part of the default set for non-fighters.
pub const TRAVERSE_CLIP_NAMES: &[&str] = &["swing", "swing_l", "zip_pull", "crawl", "crawl_hold", "wall_run_l", "wall_run_r", "perch", "glide", "dive", "launch", "vault", "land_roll"];
/// Extra names for fighting games (see `ALIASES`); not in the default set.
pub const FIGHT_CLIP_NAMES: &[&str] = &["guard", "guard_low", "walk_fwd", "hit_high", "hit_mid", "hit_low", "down", "getup", "ko", "win", "lose", "intro", "backdash"];

type Q = [f64; 4];
const QI: Q = [0., 0., 0., 1.];
// Unit facial controls, shared with the shape-key adapter.
pub(crate) const LID_CLOSE: f64 = -38.;
pub(crate) const JAW_OPEN: f64 = -22.;
pub(crate) const SMILE_RISE: f64 = 0.035;
pub(crate) fn qx(deg: f64) -> Q { let h = deg.to_radians() * 0.5; [h.psin(), 0., 0., h.pcos()] }
pub(crate) fn qy(deg: f64) -> Q { let h = deg.to_radians() * 0.5; [0., h.psin(), 0., h.pcos()] }
pub(crate) fn qz(deg: f64) -> Q { let h = deg.to_radians() * 0.5; [0., 0., h.psin(), h.pcos()] }
fn qaxis(axis: [f64; 3], deg: f64) -> Q { let a = norm(axis); let h = deg.to_radians() * 0.5; let s = h.psin(); [a[0] * s, a[1] * s, a[2] * s, h.pcos()] }
pub(crate) fn qmul(a: Q, b: Q) -> Q { quat_mul(a, b) }
fn qinv(q: Q) -> Q { quat_inverse(q) }
fn qrot(q: Q, v: [f64; 3]) -> [f64; 3] { quat_rotate(q, v) }
fn qfrom_to(a: [f64; 3], b: [f64; 3]) -> Q {
    let (a, b) = (norm(a), norm(b));
    let d = dot(a, b);
    if d > 0.999999 { return QI; }
    if d < -0.999999 { let axis = if a[0].abs() < 0.9 { cross(a, [1., 0., 0.]) } else { cross(a, [0., 1., 0.]) }; return qaxis(axis, 180.); }
    let c = cross(a, b);
    let q = [c[0], c[1], c[2], 1. + d];
    let l = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    q.map(|v| v / l)
}
/// Rotation taking frame (a0, a1) to (b0, b1) (two orthonormal axes each).
fn qframe(a0: [f64; 3], a1: [f64; 3], b0: [f64; 3], b1: [f64; 3]) -> Q {
    let q1 = qfrom_to(a0, b0);
    let a1r = qrot(q1, a1);
    let b1p = norm(sub(b1, mul(b0, dot(b1, b0))));
    let a1p = norm(sub(a1r, mul(b0, dot(a1r, b0))));
    let ang = dot(cross(a1p, b1p), b0).patan2(dot(a1p, b1p));
    qmul(qaxis(b0, ang.to_degrees()), q1)
}
/// The ankle and toe contributions of one sole vertex project into the
/// sagittal plane. Pitch changes their contributions to ground clearance.
#[derive(Default)]
pub(crate) struct Sole {
    profile: Vec<[f64; 4]>,
}

impl Sole {
    pub(crate) fn include(&mut self, p: Vector3, ankle: Vector3, toe: Vector3, toe_weight: f64) {
        let tip = mul(sub(p, toe), toe_weight);
        let heel = sub(sub(p, ankle), tip);
        self.profile.push([heel[1], heel[2], tip[1], tip[2]]);
    }

    fn elevation(&self, pitch: f64, toe: f64) -> Option<f64> {
        let (s, c) = pitch.to_radians().psin_cos();
        let (st, ct) = (pitch + toe).to_radians().psin_cos();
        self.profile.iter().map(|[y, z, ty, tz]| s * z - c * y + st * tz - ct * ty).reduce(f64::max)
    }
}

/// Rest data the clips need: world rest positions, parents and key sizes.
pub struct RigInfo {
    pub rest: Vec<[f64; 3]>,
    pub parent: Vec<Option<usize>>,
    pub u: f64,
    pub hand_frame: [[[f64; 3]; 3]; 2],
    pub hand_len: f64,
    pub palm_w: f64,
    pub leg_len: f64,
    pub hips_y: f64,
    pub ankle_y: f64,
    pub foot_fwd: f64,
    pub(crate) soles: [Sole; 2],
    pub sh: f64,
    pub hh: f64,
}
impl RigInfo {
    pub(crate) fn new(b: &Body) -> RigInfo {
        let [hip, kn, an, ball, _, _] = b.leg[0];
        RigInfo {
            rest: b.joints.clone(), parent: CHARACTER_JOINTS.iter().map(|p| p.1).collect(), u: b.u,
            hand_frame: b.hand_frame, hand_len: b.hand_len, palm_w: b.palm_w,
            leg_len: length(sub(kn, hip)) + length(sub(an, kn)), hips_y: b.joints[0][1], ankle_y: an[1],
            foot_fwd: an[2] - ball[2], soles: Default::default(), sh: b.sh, hh: b.hh,
        }
    }
}

#[derive(Clone, Copy)]
enum Reach { Soft, Plant }

/// A pose under construction: local rotations and the root position.
#[derive(Clone)]
pub struct Pose<'a> {
    rig: &'a RigInfo,
    pub local: Vec<Q>,
    pub root: [f64; 3],
    /// Local translation offsets (face joints: brows, mouth corners).
    pub offset: Vec<[f64; 3]>,
    g_rot: Vec<Q>,
    g_pos: Vec<[f64; 3]>,
    dirty: bool,
}
impl<'a> Pose<'a> {
    pub fn new(rig: &'a RigInfo) -> Self {
        let n = rig.rest.len();
        let mut p = Pose { rig, local: vec![QI; n], root: rig.rest[0], offset: vec![[0.; 3]; n], g_rot: vec![QI; n], g_pos: rig.rest.clone(), dirty: true };
        p.fk(); p
    }
    fn fk(&mut self) {
        if !self.dirty { return; }
        for i in 0..self.local.len() {
            match self.rig.parent[i] {
                None => { self.g_rot[i] = self.local[i]; self.g_pos[i] = self.root; }
                Some(p) => {
                    self.g_rot[i] = qmul(self.g_rot[p], self.local[i]);
                    self.g_pos[i] = add(self.g_pos[p], qrot(self.g_rot[p], sub(self.rig.rest[i], self.rig.rest[p])));
                }
            }
        }
        self.dirty = false;
    }
    /// Model-space (rotation, position) of joint `i`.
    pub fn global(&mut self, i: usize) -> (Q, [f64; 3]) { self.fk(); (self.g_rot[i], self.g_pos[i]) }
    pub fn pos(&mut self, name: &str) -> [f64; 3] { self.fk(); self.g_pos[j(name) as usize] }
    pub fn grot(&mut self, name: &str) -> Q { self.fk(); self.g_rot[j(name) as usize] }
    /// Multiply a local rotation onto a joint (applied in its parent frame).
    pub fn rot(&mut self, name: &str, q: Q) -> &mut Self { let i = j(name) as usize; self.local[i] = qmul(q, self.local[i]); self.dirty = true; self }
    pub fn set(&mut self, name: &str, q: Q) -> &mut Self { self.local[j(name) as usize] = q; self.dirty = true; self }
    pub fn shift(&mut self, d: [f64; 3]) -> &mut Self { self.root = add(self.root, d); self.dirty = true; self }
    /// Set a joint's global rotation (world-aligned rest frames).
    pub fn set_global(&mut self, name: &str, g: Q) {
        self.fk();
        let i = j(name) as usize;
        let pg = self.rig.parent[i].map_or(QI, |p| self.g_rot[p]);
        self.local[i] = qmul(qinv(pg), g);
        self.dirty = true;
    }
    /// Swing a bone (joint → child) to point along `dir` (world), with the
    /// smallest rotation from where its parent carries it.
    pub fn aim(&mut self, name: &str, child: &str, dir: [f64; 3]) {
        self.fk();
        let i = j(name) as usize; let c = j(child) as usize;
        let pg = self.rig.parent[i].map_or(QI, |p| self.g_rot[p]);
        let cur = qrot(pg, sub(self.rig.rest[c], self.rig.rest[i]));
        let g = qmul(qfrom_to(cur, dir), pg);
        self.local[i] = qmul(qinv(pg), g);
        self.dirty = true;
    }
    /// Two-bone IK: place `end` at `target` bending toward `pole` (world dir).
    pub fn ik(&mut self, upper: &str, lower: &str, end: &str, target: [f64; 3], pole: [f64; 3]) {
        self.solve_ik(upper, lower, end, target, pole, Reach::Soft);
    }
    fn solve_ik(&mut self, upper: &str, lower: &str, end: &str, target: [f64; 3], pole: [f64; 3], reach: Reach) {
        self.fk();
        let (iu, il, ie) = (j(upper) as usize, j(lower) as usize, j(end) as usize);
        let l1 = length(sub(self.rig.rest[il], self.rig.rest[iu]));
        let l2 = length(sub(self.rig.rest[ie], self.rig.rest[il]));
        let a = self.g_pos[iu];
        let to = sub(target, a);
        // Reach saturates softly: a target near or past full extension keeps
        // a slight bend that changes smoothly, instead of the limb locking
        // straight and snapping bent again (a short-legged sprint's toe-off).
        let full = l1 + l2;
        let raw = length(to);
        let soft = if matches!(reach, Reach::Soft) && raw > 0.9 * full {
            0.9 * full + 0.098 * full * (1. - (-(raw - 0.9 * full) / (0.098 * full)).pexp())
        } else { raw };
        let d = soft.clamp((l1 - l2).abs() + 1e-4, full - 1e-4);
        let dt = norm(to);
        let pn = norm(sub(pole, mul(dt, dot(pole, dt))));
        let cos_a = ((l1 * l1 + d * d - l2 * l2) / (2. * l1 * d)).clamp(-1., 1.);
        let knee = add(a, add(mul(dt, l1 * cos_a), mul(pn, l1 * (1. - cos_a * cos_a).sqrt())));
        self.aim(upper, lower, sub(knee, a));
        let end_pos = add(a, mul(dt, d));
        self.aim(lower, end, sub(end_pos, knee));
    }
    /// Foot on the ground: ankle target, pitch (+ = toe up) and toe bend.
    pub fn foot(&mut self, side: usize, ankle: [f64; 3], pitch: f64, toe: f64, yaw: f64) {
        self.place_foot(side, ankle, pitch, toe, yaw, Reach::Soft);
    }
    /// In a fixed stance the foot can use the full leg length. Shortening
    /// that reach would bend even a standing leg and lift the sole.
    pub(crate) fn plant_foot(&mut self, side: usize, ankle: [f64; 3], pitch: f64, toe: f64, yaw: f64) {
        self.place_foot(side, ankle, pitch, toe, yaw, Reach::Plant);
    }
    fn place_foot(&mut self, side: usize, ankle: [f64; 3], pitch: f64, toe: f64, yaw: f64, reach: Reach) {
        let x = super::body::sfx(side);
        let sg = side_sign(side);
        let knee_dir = qrot(qy(yaw), [sg * 0.12, 0.1, -1.]);
        self.solve_ik(&format!("upper_leg_{x}"), &format!("lower_leg_{x}"), &format!("foot_{x}"), ankle, knee_dir, reach);
        self.set_global(&format!("foot_{x}"), qmul(qy(yaw), qx(pitch)));
        self.set(&format!("toe_{x}"), qx(toe));
    }
    /// Hand to a world target with the elbow toward `pole`, oriented by
    /// finger direction and palm normal (world).
    pub fn hand(&mut self, side: usize, target: [f64; 3], pole: [f64; 3], fingers: Option<([f64; 3], [f64; 3])>) {
        let x = super::body::sfx(side);
        self.ik(&format!("upper_arm_{x}"), &format!("lower_arm_{x}"), &format!("hand_{x}"), target, pole);
        if let Some((d, n)) = fingers {
            let [d0, n0, _] = self.rig.hand_frame[side];
            self.set_global(&format!("hand_{x}"), qframe(d0, n0, d, n));
        }
    }
    /// Arm hanging/swinging relative to the chest: `fwd` degrees forward,
    /// `out` degrees away from the body, elbow bend, wrist.
    pub fn arm(&mut self, side: usize, fwd: f64, out: f64, elbow: f64) {
        let x = super::body::sfx(side);
        let sg = side_sign(side);
        let chest = self.grot("chest");
        let (f, o) = (fwd.to_radians(), out.to_radians());
        let local_dir = [sg * o.psin(), -o.pcos() * f.pcos(), -o.pcos() * f.psin()];
        self.aim(&format!("upper_arm_{x}"), &format!("lower_arm_{x}"), qrot(chest, local_dir));
        // Elbow bends forward around the arm's own hinge: the rest hinge
        // (perpendicular to the rest arm and to forward) carried by the
        // upper arm's rotation. Picking the bend side per pose from "which
        // way is more forward" flipped the forearm ~140° when a back swing
        // made both sides equally forward (the run's arms snapped).
        let ua = self.grot(&format!("upper_arm_{x}"));
        let d_rest = norm(sub(self.rig.rest[j(&format!("lower_arm_{x}")) as usize], self.rig.rest[j(&format!("upper_arm_{x}")) as usize]));
        let hinge_rest = norm(cross([0., 0., -1.], d_rest));
        let bend = if dot(qrot(qaxis(hinge_rest, -45.), d_rest), [0., 0., -1.]) > dot(d_rest, [0., 0., -1.]) { -1. } else { 1. };
        let d = norm(qrot(ua, d_rest));
        let fore = qrot(qaxis(qrot(ua, hinge_rest), bend * elbow), d);
        self.aim(&format!("lower_arm_{x}"), &format!("hand_{x}"), fore);
    }
    /// Curl fingers: 0 open … 1 fist; thumb and index separately.
    pub fn fingers(&mut self, side: usize, curl: f64, index: f64, thumb: f64) {
        let x = super::body::sfx(side);
        let [d, n, _] = self.rig.hand_frame[side];
        let axis = norm(cross(d, n));
        // Finger joints' rest frames are world aligned; the curl axis is the
        // hand's own side axis carried by the hand joint.
        for (name, amount, k1, k2) in [("fingers", curl, 70., 85.), ("index", index, 65., 80.), ("thumb", thumb, 25., 45.)] {
            let ax = if name == "thumb" { norm(add(axis, mul(d, side_sign(side) * 0.6))) } else { axis };
            self.set(&format!("{name}_1_{x}"), qaxis(ax, amount * k1));
            self.set(&format!("{name}_2_{x}"), qaxis(ax, amount * k2));
        }
    }
    /// Flex around the rim, opposing the thumb across its inner edge.
    /// The palm normal points to the hub and the fingers start normal to
    /// the wheel plane, so the four knuckles line up with the tangent.
    fn steer(&mut self, side: usize) {
        let x = super::body::sfx(side);
        let [d, n, across] = self.rig.hand_frame[side];
        let axis = norm(cross(d, n));
        for (finger, first, second) in [("fingers", 65.5, 72.5), ("index", 56., 74.)] {
            self.set(&format!("{finger}_1_{x}"), qaxis(axis, first));
            self.set(&format!("{finger}_2_{x}"), qaxis(axis, second));
        }
        let base = j(&format!("thumb_1_{x}")) as usize;
        let thumb = sub(self.rig.rest[base + 1], self.rig.rest[base]);
        let sweep = mix(-0.217, -0.054, smooth01(0.168, 0.201, self.rig.hand_len));
        let opposition = qfrom_to(thumb, add(add(n, mul(d, sweep)), mul(across, 0.44)));
        let tip = add(n, sub(mul(d, 0.67), mul(across, 0.21)));
        self.set(&format!("thumb_1_{x}"), opposition);
        self.set(&format!("thumb_2_{x}"), qfrom_to(thumb, qrot(qinv(opposition), tip)));
    }
    pub fn look(&mut self, yaw: f64, pitch: f64) { self.rot("neck", qmul(qy(yaw * 0.4), qx(pitch * 0.4))); self.rot("head", qmul(qy(yaw * 0.6), qx(pitch * 0.6))); }
    pub fn blink(&mut self, amount: f64) { for x in ["l", "r"] { self.set(&format!("lid_{x}"), qx(amount * LID_CLOSE)); } }
    pub fn brows(&mut self, raise: f64, frown: f64) {
        // Rotation tilts the brow; translation carries it (a rotation about
        // its own pivot alone barely moves it).
        let h = self.rig.hh;
        for (x, sg) in [("l", -1.), ("r", 1.)] {
            let i = j(&format!("brow_{x}")) as usize;
            self.set(&format!("brow_{x}"), qz(sg * frown * 16.));
            self.offset[i] = [-sg * frown * 0.01 * h, (raise * 0.045 - frown * 0.012) * h, -frown * 0.012 * h];
        }
    }
    pub fn mouth(&mut self, open: f64, smile: f64) {
        self.set("jaw", qx(open * JAW_OPEN));
        let h = self.rig.hh;
        for (x, sg) in [("l", -1.), ("r", 1.)] {
            let i = j(&format!("mouth_{x}")) as usize;
            self.offset[i] = [sg * (smile.abs() * 0.018 + open * 0.01) * h, smile * SMILE_RISE * h, 0.];
        }
    }
}

// ── sampling ───────────────────────────────────────────────────────────

pub(crate) fn sample(name: &str, rig: &RigInfo, duration: f64, fps: f64, looped: bool, force: &[&str], f: &dyn Fn(f64, &mut Pose)) -> AnimationClip {
    let n = ((duration * fps).round() as usize).max(1);
    let mut rows: Vec<(Vec<Q>, [f64; 3], Vec<[f64; 3]>)> = Vec::with_capacity(n + 1);
    for k in 0..=n {
        let t = if looped && k == n { 0. } else { duration * k as f64 / n as f64 };
        let mut p = Pose::new(rig);
        f(t, &mut p);
        rows.push((p.local.clone(), p.root, p.offset.clone()));
    }
    let force: Vec<usize> = force.iter().map(|n| j(n) as usize).collect();
    let mut channels = Vec::new();
    for ji in 0..rig.rest.len() {
        let moving = rows.iter().any(|r| { let q = r.0[ji]; (q[3].abs() - 1.).abs() > 1e-6 });
        if !moving && !force.contains(&ji) { continue; }
        // Keep quaternions in one hemisphere so linear keys never flip.
        let mut prev = QI;
        let keys: Vec<Keyframe> = rows.iter().enumerate().map(|(k, r)| {
            let mut q = r.0[ji];
            if q[0] * prev[0] + q[1] * prev[1] + q[2] * prev[2] + q[3] * prev[3] < 0. { q = q.map(|v| -v); }
            prev = q;
            Keyframe { time: duration * k as f64 / n as f64, value: q }
        }).collect();
        channels.push(AnimationChannel { joint: ji as u32, path: AnimationPath::Rotation, keys });
    }
    for ji in 1..rig.rest.len() {
        if !rows.iter().any(|r| r.2[ji] != [0.; 3]) { continue; }
        let base = sub(rig.rest[ji], rig.rest[rig.parent[ji].unwrap_or(0)]);
        channels.push(AnimationChannel { joint: ji as u32, path: AnimationPath::Translation, keys: rows.iter().enumerate().map(|(k, r)| { let o = r.2[ji]; Keyframe { time: duration * k as f64 / n as f64, value: [base[0] + o[0], base[1] + o[1], base[2] + o[2], 0.] } }).collect() });
    }
    channels.push(AnimationChannel { joint: 0, path: AnimationPath::Translation, keys: rows.iter().enumerate().map(|(k, r)| Keyframe { time: duration * k as f64 / n as f64, value: [r.1[0], r.1[1], r.1[2], 0.] }).collect() });
    AnimationClip { name: name.into(), channels }
}

/// Catmull-Rom through (time, value) keys, clamped at the ends.
pub(crate) fn curve(t: f64, keys: &[(f64, f64)]) -> f64 {
    if t <= keys[0].0 { return keys[0].1; }
    let n = keys.len();
    if t >= keys[n - 1].0 { return keys[n - 1].1; }
    let i = (0..n - 1).find(|&i| t < keys[i + 1].0).unwrap_or(n - 2);
    let (t0, t1) = (keys[i].0, keys[i + 1].0);
    let s = (t - t0) / (t1 - t0);
    let p0 = keys[i.saturating_sub(1)].1; let p1 = keys[i].1; let p2 = keys[i + 1].1; let p3 = keys[(i + 2).min(n - 1)].1;
    let (s2, s3) = (s * s, s * s * s);
    0.5 * (2. * p1 + (-p0 + p2) * s + (2. * p0 - 5. * p1 + 4. * p2 - p3) * s2 + (-p0 + 3. * p1 - 3. * p2 + p3) * s3)
}
fn ease(t: f64) -> f64 { let t = t.clamp(0., 1.); t * t * (3. - 2. * t) }

// ── shared pieces ─────────────────────────────────────────────────────

/// Relaxed standing arms and hands.
fn relaxed(p: &mut Pose, swing: f64) {
    // Arms hang close with a soft elbow; the A-pose rest is never shown.
    for side in 0..2 { p.arm(side, 8. + swing * if side == 0 { 1. } else { -1. }, 5., 30.); p.fingers(side, 0.62, 0.5, 0.35); }
}
fn feet_planted(p: &mut Pose, spread: f64, crouch: f64, lean_knees: f64) {
    let r = p.rig;
    for side in 0..2 {
        let x = super::body::sfx(side);
        let a = r.rest[j(&format!("foot_{x}")) as usize];
        let sg = side_sign(side);
        p.foot(side, [a[0] + sg * spread, a[1], a[2] - lean_knees * 0.2 * crouch], 0., 0., sg * 6.);
    }
}

struct Gait { cycle: f64, stride: f64, duty: f64, lift: f64, bob: f64, lean: f64, arm: f64, elbow: f64, twist: f64, crouch: f64, side: f64, back: bool, knee_up: f64 }

#[derive(Clone, Copy)]
struct Footstep {
    ankle: Vector3,
    pitch: f64,
    toe: f64,
    yaw: f64,
}

impl Footstep {
    fn flat(ankle: Vector3, yaw: f64) -> Self {
        Self { ankle, pitch: 0., toe: 0., yaw }
    }

    /// Keep the heel fixed during foot strike and the metatarsal joint
    /// fixed during push-off. Both the vertical and horizontal components
    /// of the pivot offset are needed to prevent sliding.
    fn roll(mut self, rig: &RigInfo, side: usize, pitch: f64, toe: f64) -> Self {
        let pivot = if pitch > 0. {
            [0., -rig.ankle_y, 0.474 * rig.foot_fwd]
        } else {
            [0., rig.rest[16][1] - rig.ankle_y, -rig.foot_fwd]
        };
        let mut shift = qrot(qy(self.yaw), sub(pivot, qrot(qx(pitch), pivot)));
        if let Some(height) = rig.soles[side].elevation(pitch, toe) {
            shift[1] = height - rig.ankle_y;
        }
        self.ankle = add(self.ankle, shift);
        self.pitch = pitch;
        self.toe = toe;
        self
    }
}

impl Pose<'_> {
    /// Solve the common root before either leg. At full extension absorb
    /// the remaining reach in the pelvis, easing into the limit so the
    /// knee never snaps straight or pulls a planted foot off the floor.
    fn support(&mut self, steps: [Footstep; 2]) {
        let radius = self.rig.leg_len * 0.997;
        let mut lower = f64::NEG_INFINITY;
        for (i, foot) in steps.iter().enumerate() {
            let hip = self.global(13 + i * 4).1;
            let [x, y, z] = sub(hip, foot.ankle);
            lower = lower.max(y - (radius * radius - x * x - z * z).max(0.).sqrt());
        }
        let blend = radius * 0.022;
        let give = if lower.abs() < blend { 0.25 * (lower + blend).powi(2) / blend } else { lower.max(0.) };
        self.shift([0., -give, 0.]);
        for (i, foot) in steps.iter().enumerate() {
            self.plant_foot(i, foot.ankle, foot.pitch, foot.toe, foot.yaw);
        }
    }
}

impl Gait {
    fn step(&self, rig: &RigInfo, side: usize, phase: f64) -> Footstep {
        let u = rig.u;
        let sg = side_sign(side);
        let fp = (phase + side as f64 * 0.5).rem_euclid(1.);
        let lateral = self.side != 0.;
        let running = self.duty < 0.5;
        let forward = !lateral && !self.back;
        let lead = if !forward { 0.5 } else if running { 0.423 } else { 0.47 };
        let strike = if running { 7. } else { 13. };
        let push = if running { 39. } else { 32. };
        let (offset, lift, angle, flex) = if fp <= self.duty {
            let t = fp / self.duty;
            let heel = strike * (1. - ease(t / 0.19));
            let ball = push * ease((t - 0.61) / 0.39);
            (lead - t, 0., heel - ball, 1.)
        } else {
            let t = (fp - self.duty) / (1. - self.duty);
            // Match travel velocity at both ends of swing, then reverse
            // under the moving hip. The heel peaks before the passing pose.
            let rate = (1. - self.duty) / self.duty;
            let roll = |s: f64| rate * s * (1. - s).powi(4) / (1. + 10. * rate * s);
            let off = lead - 1. + ease(t) - roll(t) + roll(1. - t);
            let arc = (PI * t).psin().powi(2);
            let recovery = arc * (1. - t).powi(3);
            let height = (self.lift * arc + self.knee_up * recovery) * u;
            let pitch = mix(-push, strike, ease((t - 0.06) / 0.8));
            (off, height, pitch, 1. - ease(t / 0.37))
        };
        let pitch = if self.back { -0.55 * angle } else if lateral { 0.3 * angle } else { angle };
        let travel = if lateral { [self.side, 0., 0.] } else if self.back { [0., 0., 1.] } else { [0., 0., -1.] };
        let mut ankle = rig.rest[15 + side * 4];
        if lateral {
            ankle[2] -= sg * self.side * 0.085 * rig.leg_len;
        } else {
            ankle[0] -= sg * u * if running { 0.032 } else { 0.018 };
        }
        ankle[1] += lift;
        let yaw = -sg * if running { 2. } else { 5. };
        Footstep::flat(add(ankle, mul(travel, self.stride * offset)), yaw)
            .roll(rig, side, pitch, (-pitch).max(0.) * flex)
    }
}

/// Each foot travels at constant speed through support. Body weight shifts
/// over the stance leg while the free hip drops and the chest counterturns.
fn gait(t: f64, p: &mut Pose, g: &Gait) {
    let r = p.rig;
    let u = r.u;
    let phase = (t / g.cycle).rem_euclid(1.);
    let lateral = g.side != 0.;
    let running = g.duty < 0.5;
    let contact = TAU * (phase - g.duty * 0.5);
    let load = 0.5 + 0.5 * (2. * TAU * (phase - g.duty * if running { 0.39 } else { 0.18 })).pcos();
    let bob = g.bob * u * load;
    let shift = -contact.pcos();
    let sway = shift * u * if lateral { 0.006 } else if running { 0.013 } else { 0.027 };
    let roll = shift * if lateral { 1. } else { 3.1 };
    let twist = g.twist * contact.psin() * if g.back { -1. } else { 1. };
    p.shift([sway, -bob - g.crouch * r.leg_len, 0.]);
    p.rot("hips", qmul(qy(twist), qz(roll)));
    p.rot("spine", qmul(qz(-1.37 * roll - g.side * 4.), qx(-0.54 * g.lean - 1.38 * load)));
    p.rot("chest", qmul(qy(-twist * 1.58), qx(-0.46 * g.lean)));
    p.look(twist * 0.51, 0.79 * g.lean + 1.12 * load);
    p.support(std::array::from_fn(|i| g.step(r, i, phase)));
    for side in 0..2 {
        let x = super::body::sfx(side);
        let sg = side_sign(side);
        let hand_phase = TAU * (phase + side as f64 * 0.5 - 0.036);
        let swing = -g.arm * hand_phase.pcos() * if g.back { -0.6 } else if lateral { 0.35 } else { 1. };
        let pumping = running && !lateral && !g.back;
        // Keep the rear forearm flexed in the driving phase. In a walk
        // the elbow opens more freely as the hand trails the hip.
        let extension = if pumping { 0.061 } else { 0.17 };
        let elbow = g.elbow * (1. - extension * (hand_phase - 0.48).pcos());
        p.rot(&format!("shoulder_{x}"), qz(-sg * (2.6 - 0.067 * swing)));
        let follow = if pumping { 0.157 } else { 0.43 };
        p.arm(side, swing + g.lean * 0.76 - follow * elbow, 9.5, elbow);
        if g.elbow > 60. { p.fingers(side, 0.72, 0.62, 0.55); }
        else { p.fingers(side, 0.38, 0.27, 0.31); }
    }
}

/// A loaded hip rises as the opposite knee softens. Counterturn the
/// ribcage above it and let the clavicles settle independently.
fn at_ease(p: &mut Pose, phase: f64, weight: f64, lean: f64) {
    let r = p.rig;
    let u = r.u;
    let breath = (phase + 0.62).psin();
    let roll = weight * 6.2;
    let drop = 0.033 - 0.019 * weight * weight + 0.003 * breath;
    p.shift([0.067 * u * weight, -drop * r.leg_len, 0.011 * u]);
    p.rot("hips", qmul(qz(roll), qy(6.7 + 3.6 * weight)));
    p.rot("spine", qmul(qz(-1.31 * roll), qx(-2.8 + 0.84 * breath + lean)));
    p.rot("chest", qmul(qy(-9.8 - 3.7 * weight), qmul(qx(1.41 + 0.82 * breath), qz(-0.52 * roll))));
    p.support(std::array::from_fn(|i| {
        let sg = side_sign(i);
        let ankle = add(r.rest[15 + i * 4], [sg * 0.021 * u, 0., (sg * 0.064 - 0.033 * lean) * u]);
        Footstep::flat(ankle, -sg * (9. - 3. * sg))
    }));
    for i in 0..2 {
        let sg = side_sign(i);
        let x = super::body::sfx(i);
        let loose = 0.5 - 0.5 * sg * weight;
        p.rot(&format!("shoulder_{x}"), qz(-sg * (4.38 - loose * 2.4 - 0.47 * breath)));
        // A hanging arm stays nearly vertical as the chest tips. On the
        // loaded side it also has to clear the raised hip.
        let carry = 10.63 + sg * roll * 0.824;
        p.arm(i, -9. + 5.7 * loose - lean + 1.04 * breath, carry,
            19. + 9. * loose - 1.37 * breath);
        p.fingers(i, 0.39 + 0.089 * loose, 0.249 + 0.031 * breath, 0.33);
    }
    p.rot("neck", qz(0.39 * roll));
    p.look(6.5 * (phase + 0.8).psin() - 0.75 * weight, 2.7 - 0.77 * breath - 0.82 * lean);
}

pub(crate) fn eye_turn(time: f64) -> Q {
    let yaw = curve(time, &[(0., 0.), (0.25, 0.), (0.38, -2.95),
        (0.94, -2.3), (1.125, 0.), (1.375, 0.), (1.52, 2.6), (2.12, 2.12),
        (2.31, -0.52), (2.94, -0.42), (3.25, 0.), (4., 0.)]);
    qy(yaw)
}

fn glance(t: f64, p: &mut Pose) {
    let gaze = eye_turn(t);
    for eye in ["eye_l", "eye_r"] { p.set(eye, gaze); }
    let blink = curve(t, &[(1.13, 0.), (1.21, 1.), (1.35, 0.)])
        .max(curve(t, &[(3.26, 0.), (3.35, 1.), (3.49, 0.)]));
    p.blink(blink);
}

#[derive(Clone, Copy, Default)]
pub(crate) struct SupportFit {
    pub rise: f64,
    pub wrist: [f64; 2],
}

pub(crate) fn seat_height(rig: &RigInfo) -> f64 { 0.43f64.min(0.55 * rig.leg_len) }

/// Outward normal of the lower wrist under the folded hand.
pub(crate) const WRIST_NORMAL: Vector3 = [0., 0.8, -0.6];

pub(crate) fn supported(name: &str, rig: &RigInfo, fit: SupportFit) -> AnimationClip {
    let u = rig.u;
    if name == "lean" {
        return sample(name, rig, 4., 12., true, &[], &|t, p| {
            let phase = TAU * t / 4.;
            let sway = phase.pcos();
            at_ease(p, phase, 0.88 + 0.12 * sway, 6.5);
            let lower = add(p.pos("hips"), mul([-0.081, 0.087, -0.205], u));
            let upper = add(lower, add([rig.hand_len * 0.81, 0., 0.], mul(WRIST_NORMAL, 0.097 * u + fit.wrist[1])));
            p.hand(0, lower, [-1.2, -0.28, 0.18], Some(([0.79, -0.61, -0.05], [0., 0., 1.])));
            p.hand(1, upper, [1.23, -0.28, 0.23], Some(([-1., 0.079, -0.084], mul(WRIST_NORMAL, -1.))));
            p.fingers(0, 0.37, 0.26, 0.31);
            p.fingers(1, 0.29, 0.19, 0.34);
            p.look(12. + 4. * sway, 0.7 - 1.9 * sway);
            glance(t, p);
        });
    }
    let drive = name == "drive";
    sample(name, rig, 2.0, 10., true, &[], &move |t, p| {
        let s = (TAU * t / 2.).psin();
        // Root is above the femoral heads. Roll the pelvis back
        // onto the seat, unweighting the front hem as the hips flex.
        let seat = seat_height(rig);
        let floor = if drive { seat - 0.20 } else { 0. };
        let hip = seat + u * if drive { 0.102 } else { 0.124 } + fit.rise;
        let origin = hip + (rig.hips_y - rig.rest[13][1]);
        p.shift([0., origin - rig.hips_y, -rig.rest[0][2]]);
        p.rot("hips", qx(13.));
        p.rot("spine", qx(if drive { -12. } else { -18. }));
        p.rot("chest", qx(-1. + 0.67 * s));
        for side in 0..2 {
            let x = super::body::sfx(side);
            let sg = side_sign(side);
            let hip = p.pos(&format!("upper_leg_{x}"));
            let reach = if drive { 0.856 } else { 0.508 + 0.069 * sg };
            let yaw = -sg * if drive { 5. } else { 12. };
            let pitch = if drive { 19. - 2. * sg } else { 0. };
            let ankle = [hip[0] + sg * 0.045 * u, floor + rig.ankle_y, hip[2] - reach * rig.leg_len];
            let foot = Footstep::flat(ankle, yaw).roll(rig, side, pitch, 0.);
            p.plant_foot(side, foot.ankle, pitch, 0., yaw);
            if drive {
                // Both palms follow a common steering angle. Place
                // the grip socket on the rim, then solve the wrist.
                p.rot(&format!("shoulder_{x}"), qy(sg * 5.));
                let wheel = [0., seat + 0.42, -0.52];
                let a = (sg * 69. + 4.2 * s).to_radians();
                let spoke = qrot(qx(-25.), [a.psin(), a.pcos(), 0.]);
                let grip = add(wheel, mul(spoke, 0.18));
                let d = qrot(qx(-25.), [0., 0., -1.]);
                let [d0, n0, _] = rig.hand_frame[side];
                let rotation = qframe(d0, n0, d, mul(spoke, -1.));
                let wrist = sub(grip, qrot(rotation, grip_offset(rig, side)));
                p.solve_ik(&format!("upper_arm_{x}"), &format!("lower_arm_{x}"), &format!("hand_{x}"),
                    wrist, [sg * 0.59, -1., 0.18], Reach::Plant);
                p.set_global(&format!("hand_{x}"), rotation);
                p.steer(side);
            } else {
                let knee = p.pos(&format!("lower_leg_{x}"));
                let wrist = add(lerp(hip, knee, 0.52 + sg * 0.06), [sg * 0.018 * u, 0.132 * u + fit.wrist[side], 0.]);
                let hand = norm([-sg * 0.31, -0.083, -1.]);
                p.hand(side, wrist, [sg * 0.43, -1., 0.74], Some((hand, [-sg * 0.3, -1., 0.])));
                p.fingers(side, 0.18, 0.11, 0.23);
            }
        }
        p.look(if drive { 2.7 * s } else { -8. + 5. * s }, if drive { -1. } else { 3. });
        p.blink(curve(t, &[(1.0, 0.), (1.08, 1.), (1.16, 0.)]));
    })
}

// ── the clip set ──────────────────────────────────────────────────────

/// State names served by an existing clip.
const ALIASES: &[(&str, &str)] = &[
    ("strafe", "strafe_r"), ("aim", "holding-right"), ("fire", "holding-right-shoot"), ("hit", "hit_front"),
    ("guard", "block"), ("guard_low", "crouch"), ("walk_fwd", "walk"), ("hit_high", "hit_front"), ("hit_mid", "hit_front"),
    ("hit_low", "hit_back"), ("down", "knocked_down"), ("ko", "death"), ("win", "cheer"), ("lose", "death_b"), ("intro", "taunt"), ("backdash", "walk_back")];

pub fn clip(name: &str, rig: &RigInfo) -> Option<AnimationClip> {
    if let Some((_, base)) = ALIASES.iter().find(|(a, _)| *a == name) {
        let mut c = clip(base, rig)?;
        c.name = name.into();
        return Some(c);
    }
    if name == "getup" {
        // The knockdown played backwards.
        let mut c = clip("knocked_down", rig)?;
        let d = c.channels.iter().flat_map(|ch| ch.keys.last()).map(|k| k.time).fold(0., f64::max);
        for ch in &mut c.channels { ch.keys.reverse(); for k in &mut ch.keys { k.time = d - k.time; } }
        c.name = name.into();
        return Some(c);
    }
    let u = rig.u;
    let leg = rig.leg_len / u;
    let walk = Gait { cycle: 1.05, stride: 0.62 * rig.leg_len, duty: 0.6, lift: 0.055, bob: 0.014, lean: 3.,
        arm: 19., elbow: 22., twist: 7.5, crouch: 0.006, side: 0., back: false, knee_up: 0.043 };
    // Preserve speed (stride / duty / cycle) with a shorter contact and
    // a longer airborne recovery. Sample heel strike and toe-off exactly.
    let run = Gait { cycle: 0.68, stride: 1.25 * rig.leg_len * (9. / 32.) / 0.38, duty: 9. / 32.,
        lift: 0.119, bob: 0.043, lean: 10., arm: 33., elbow: 81., twist: 9., crouch: 0.043,
        side: 0., back: false, knee_up: 0.146 };
    Some(match name {
        "idle" | "chat" => sample(name, rig, 4.0, 12., true, &[], &|t, p| {
            let phase = TAU * t / 4.;
            let sway = phase.pcos();
            let load = sway * (1.5 - 0.5 * sway * sway);
            if name == "chat" {
                at_ease(p, phase, -0.75 - 0.25 * sway, 0.);
                let accent = 0.5 - 0.5 * (2. * phase).pcos();
                p.arm(1, -5. + 16. * accent, 9. + 4. * sway, 75. + 21. * accent);
                let [d, n, _] = rig.hand_frame[1];
                let gesture = norm([-0.42, 0.47 * accent - 0.14, -1.]);
                p.set_global("hand_r", qframe(d, n, gesture, [-0.85, 0.46 + 0.83 * accent, 0.]));
                p.fingers(1, 0.42 - 0.16 * accent, 0.26 - 0.14 * accent, 0.26);
                p.look(12. - 5. * sway, 1.85 * (phase * 3.).psin());
                p.mouth(0.13 * accent * (1. + (phase * 12.).psin()), 0.32);
            } else {
                at_ease(p, phase, load, 0.);
            }
            glance(t, p);
        }),
        "walk" => sample(name, rig, walk.cycle, 40. / walk.cycle, true, &[], &|t, p| gait(t, p, &walk)),
        "run" => sample(name, rig, run.cycle, 64. / run.cycle, true, &[], &|t, p| gait(t, p, &run)),
        "sprint" => {
            let duty = (0.33 * leg / 0.88).clamp(0.31, 0.33);
            let g = Gait { cycle: 0.58, stride: 1.55 * rig.leg_len * 0.2 / duty, duty: 0.2, lift: 0.175, bob: 0.048,
                lean: 17., arm: 39., elbow: 89., twist: 11., crouch: 0.048, knee_up: 0.21, ..run };
            sample(name, rig, g.cycle, 80. / g.cycle, true, &[], &move |t, p| gait(t, p, &g))
        }
        "walk_back" => {
            let g = Gait { back: true, stride: 0.5 * rig.leg_len, cycle: 0.86, lean: -4., arm: 13.,
                crouch: 0.021, elbow: 31., ..walk };
            sample(name, rig, g.cycle, 40. / g.cycle, true, &[], &move |t, p| gait(t, p, &g))
        }
        "strafe_l" | "strafe_r" => {
            let s = if name == "strafe_l" { -1. } else { 1. };
            let g = Gait { cycle: 0.72, stride: 0.75 * rig.leg_len, duty: 0.45, lift: 0.09, bob: 0.024, lean: 7., arm: 15., elbow: 48., twist: 4., crouch: 0.075, side: s, back: false, knee_up: 0.02 };
            sample(name, rig, g.cycle, 24., true, &[], &move |t, p| { gait(t, p, &g); p.rot("spine", qz(-s * 3.)); })
        }
        "crouch" => sample(name, rig, 2.4, 10., true, &[], &|t, p| {
            let br = (TAU * t / 2.4).psin();
            p.shift([0., -0.3 * rig.leg_len - 0.004 * u * br, 0.02 * u]);
            p.rot("hips", qx(-8.));
            p.rot("spine", qx(-10. - 1. * br));
            p.rot("chest", qx(-6.));
            p.look(0., 14.);
            for side in 0..2 { p.arm(side, 30., 12., 50.); p.fingers(side, 0.5, 0.4, 0.3); }
            feet_planted(p, 0.035 * u, 1., 0.);
        }),
        "crouch_move" => { let g = Gait { cycle: 0.85, stride: 0.8 * rig.leg_len, duty: 0.56, lift: 0.06, bob: 0.012, lean: 18., arm: 12., elbow: 50., twist: 5., crouch: 0.28, side: 0., back: false, knee_up: 0. }; sample(name, rig, g.cycle, 24., true, &[], &move |t, p| { gait(t, p, &g); p.look(0., -6.); }) }
        // Run-speed backpedal and strafes, and the crouch's back and side
        // steps: the 8-way blend mixes two neighbours against the aim. A
        // sideways run opens the hips toward the travel and turns the chest
        // back onto the aim.
        "run_back" => {
            let g = Gait { back: true, cycle: 0.62, stride: 1.2 * rig.leg_len * 0.275 / 0.36, duty: 0.275,
                lift: 0.09, bob: 0.026, lean: -5., arm: 16., elbow: 70., twist: 6., crouch: 0.06, side: 0., knee_up: 0.08 };
            sample(name, rig, g.cycle, 40. / g.cycle, true, &[], &move |t, p| gait(t, p, &g))
        }
        "strafe_run_l" | "strafe_run_r" => {
            let s = if name == "strafe_run_l" { -1. } else { 1. };
            let g = Gait { cycle: 0.62, stride: 1.15 * rig.leg_len, duty: 0.36, lift: 0.09, bob: 0.028, lean: 8., arm: 14., elbow: 60., twist: 3., crouch: 0.06, side: s, back: false, knee_up: 0.06 };
            sample(name, rig, g.cycle, 32., true, &[], &move |t, p| { p.rot("hips", qy(-s * 20.)); gait(t, p, &g); p.rot("chest", qy(s * 12.)); p.rot("spine", qmul(qy(s * 8.), qz(-s * 4.))); })
        }
        "crouch_back" => { let g = Gait { back: true, cycle: 0.85, stride: 0.75 * rig.leg_len, duty: 0.56, lift: 0.05, bob: 0.01, lean: 14., arm: 10., elbow: 50., twist: 4., crouch: 0.28, side: 0., knee_up: 0. }; sample(name, rig, g.cycle, 24., true, &[], &move |t, p| { gait(t, p, &g); p.look(0., -6.); }) }
        "crouch_strafe_l" | "crouch_strafe_r" => {
            let s = if name == "crouch_strafe_l" { -1. } else { 1. };
            let g = Gait { cycle: 0.8, stride: 0.8 * rig.leg_len, duty: 0.5, lift: 0.05, bob: 0.01, lean: 14., arm: 10., elbow: 50., twist: 2., crouch: 0.28, side: s, back: false, knee_up: 0. };
            sample(name, rig, g.cycle, 24., true, &[], &move |t, p| { p.rot("hips", qy(-s * 12.)); gait(t, p, &g); p.rot("chest", qy(s * 12.)); p.look(0., -6.); })
        }
        "jump" => sample(name, rig, 0.5, 30., false, &[], &|t, p| {
            let dip = curve(t, &[(0., -0.07), (0.07, -0.09), (0.17, 0.04), (0.3, 0.05), (0.5, 0.02)]);
            let tuck = curve(t, &[(0., 0.), (0.1, 0.02), (0.25, 0.28), (0.36, 0.31), (0.5, 0.21)]);
            p.shift([0., dip * u, 0.]);
            let lean = curve(t, &[(0., 0.), (0.12, 14.), (0.24, -6.), (0.5, 4.)]);
            p.rot("spine", qx(-lean * 0.5)); p.rot("chest", qx(-lean * 0.5));
            p.look(0., curve(t, &[(0., 0.), (0.14, 10.), (0.3, -12.), (0.5, -6.)]));
            // Arms swing back on the dip, then drive up and out with bent elbows.
            // Symmetric: up and out in a V, elbows nearly straight so the
            // bend direction never flips on the raised arm.
            let arm = curve(t, &[(0., 5.), (0.12, -45.), (0.24, 25.), (0.36, 20.), (0.5, 15.)]);
            let out = curve(t, &[(0., 10.), (0.12, 20.), (0.24, 110.), (0.36, 145.), (0.5, 135.)]);
            for side in 0..2 { p.arm(side, arm, out, curve(t, &[(0., 15.), (0.14, 25.), (0.3, 20.), (0.5, 25.)])); p.fingers(side, 0.5, 0.4, 0.3); }
            for side in 0..2 {
                let x = super::body::sfx(side); let sg = side_sign(side);
                let a = rig.rest[j(&format!("foot_{x}")) as usize];
                let hips = p.pos("hips");
                let ground = [a[0], a[1], a[2]];
                let airborne = smooth01(0.07, 0.25, t);
                // In the air the feet hang under the hips, knees tucking up.
                let hang = [a[0] + sg * 0.01 * u, hips[1] - (rig.hips_y - a[1]) + tuck * rig.leg_len + 0.02 * u + if side == 0 { 0.06 * u * airborne } else { 0. }, a[2] - if side == 0 { 0.08 * u } else { -0.03 * u }];
                let target = lerp(ground, hang, airborne);
                let pitch = curve(t, &[(0., 0.), (0.16, 0.), (0.24, -40.), (0.34, -25.), (0.5, -15.)]);
                p.foot(side, target, pitch, curve(t, &[(0.16, 0.), (0.24, 30.), (0.4, 5.)]), sg * 6.);
            }
            p.brows(curve(t, &[(0., 0.), (0.25, 0.6), (0.5, 0.4)]), 0.);
            p.mouth(curve(t, &[(0., 0.), (0.24, 0.35), (0.5, 0.2)]), 0.2);
        }),
        "fall" => sample(name, rig, 1.2, 15., true, &[], &|t, p| {
            let w = (TAU * t / 1.2).psin(); let w2 = (TAU * 2. * t / 1.2).psin();
            p.shift([0., 0.018 * u, 0.]);
            p.rot("hips", qy(7. + 3. * w));
            p.rot("spine", qx(-9. + 3. * w)); p.rot("chest", qmul(qy(-7.), qz(5. * w2)));
            p.look(0., -4.);
            for side in 0..2 { let sg = side_sign(side); p.arm(side, 44. + sg * (18. + 12. * w), 65. + 10. * w2, 35. + 10. * w); p.fingers(side, 0.2, 0.1, 0.2); }
            for side in 0..2 {
                let x = super::body::sfx(side); let sg = side_sign(side);
                let a = rig.rest[j(&format!("foot_{x}")) as usize];
                let hips = p.pos("hips");
                let fwd = if side == 0 { -0.07 } else { 0.04 } * u + 0.02 * u * w * sg;
                let target = [a[0] + sg * 0.02 * u, hips[1] - (rig.hips_y - a[1]) + 0.135 * rig.leg_len + if side == 0 { 0.075 * u } else { 0. }, a[2] + fwd];
                p.foot(side, target, -20., 10., sg * 8.);
            }
            p.mouth(0.35, -0.1); p.brows(0.8, 0.);
        }),
        "land" => sample(name, rig, 0.5, 30., false, &[], &|t, p| {
            let dip = curve(t, &[(0., -0.03), (0.09, -0.255), (0.16, -0.19), (0.29, -0.065), (0.4, -0.035), (0.5, -0.052)]);
            p.shift([0., dip * rig.leg_len, -dip * 0.22 * u]);
            let lean = curve(t, &[(0., 4.), (0.09, 28.), (0.25, 8.), (0.5, 0.)]);
            p.rot("hips", qx(-lean * 0.3)); p.rot("spine", qx(-lean * 0.4)); p.rot("chest", qx(-lean * 0.3));
            p.look(0., curve(t, &[(0., -6.), (0.08, 12.), (0.3, 2.), (0.5, 0.)]));
            let arm = curve(t, &[(0., 90.), (0.07, 40.), (0.2, 25.), (0.5, 5.)]);
            for side in 0..2 { p.arm(side, arm, curve(t, &[(0., 40.), (0.1, 30.), (0.5, 9.)]), curve(t, &[(0., 35.), (0.1, 45.), (0.5, 15.)])); p.fingers(side, 0.3, 0.2, 0.2); }
            feet_planted(p, 0.02 * u, 1., 0.);
            p.blink(curve(t, &[(0.04, 0.), (0.08, 0.8), (0.16, 0.)]));
        }),
        "holding-right" | "aim_up" | "aim_down" => {
            let pitch = match name { "aim_up" => 1., "aim_down" => -1., _ => 0. };
            sample(name, rig, 0.1, 10., false, &HOLD_FORCE, &move |_, p| hold_pose(p, pitch, 0.))
        }
        "holding-right-shoot" => sample(name, rig, 0.24, 50., false, &HOLD_FORCE, &|t, p| {
            let k = curve(t, &[(0., 0.), (0.04, 1.), (0.1, 0.36), (0.16, -0.085), (0.24, 0.)]);
            hold_pose(p, 0., k);
            p.blink(curve(t, &[(0., 0.15), (0.04, 0.6), (0.12, 0.15)]));
        }),
        "reload" => sample(name, rig, 2.2, 20., false, &HOLD_FORCE, &|t, p| reload_pose(p, t)),
        "hit_front" | "hit_back" => {
            let s = if name == "hit_front" { 1. } else { -1. };
            sample(name, rig, 0.32, 38., false, &[], &move |t, p| {
                let k = curve(t, &[(0., 0.), (0.065, 1.), (0.13, 0.65), (0.24, -0.075), (0.32, 0.)]);
                p.shift([0., -0.03 * u * k, s * 0.03 * u * k]);
                p.rot("spine", qx(s * 11. * k));
                p.rot("chest", qmul(qy(-s * 16. * k), qmul(qx(s * 10. * k), qz(8. * k))));
                p.rot("shoulder_r", qz(9. * k));
                p.look(14. * s * k, s * 19. * curve(t, &[(0., 0.), (0.08, 1.), (0.19, -0.18), (0.32, 0.)]));
                for side in 0..2 { p.arm(side, 20. * k + 4., 9. + 22. * k, 14. + 50. * k); p.fingers(side, 0.3 + 0.5 * k, 0.3, 0.3); }
                feet_planted(p, 0.012 * u, 0., 0.);
                // Squint, frown and a wide grimace.
                p.blink(0.65 * k); p.brows(-0.4 * k, 1.0 * k); p.mouth(1.1 * k, -0.8 * k);
            })
        }
        "death" | "death_b" | "death_pack" => {
            let fall = match name { "death_b" => Fall::Forward, "death_pack" => Fall::Pack, _ => Fall::Back };
            sample(name, rig, 1.2, 30., false, &[], &move |t, p| death_pose(p, t / 1.2, fall))
        }
        "knocked_down" => sample(name, rig, 1.0, 24., false, &[], &|t, p| death_pose(p, t, Fall::Back)),
        "wave" => sample(name, rig, 2.0, 20., true, &[], &|t, p| {
            let w = (TAU * t / 0.5).psin();
            let up = smooth01(0., 0.4, t) * (1. - smooth01(1.55, 2., t));
            at_ease(p, PI * t, -0.74 - 0.21 * up, 0.);
            let low = [p.local[10], p.local[11], p.local[12]];
            let shoulder = p.pos("upper_arm_r");
            let wrist = add(shoulder, mul([0.207 + 0.042 * w, 0.184, -0.213], u));
            p.hand(1, wrist, [1., -0.89, 0.23], Some(([0.08 + 0.47 * w, 1., 0.02], [0., 0., -1.])));
            for (i, start) in low.into_iter().enumerate() {
                p.local[10 + i] = crate::transform::quat_slerp(start, p.local[10 + i], up);
            }
            p.dirty = true;
            p.fingers(1, 0.43 - 0.35 * up, 0.29 - 0.25 * up, 0.32 - 0.19 * up);
            p.look(3.2 * w * up, -2.7 * up);
            p.mouth(0.25 * up, 0.9 * up); p.brows(0.6 * up, 0.);
        }),
        "cheer" => sample(name, rig, 1.6, 20., true, &[], &|t, p| {
            let h = (TAU * t / 0.8).psin();
            let hop = (h * 0.5 + 0.5).powi(2);
            p.shift([0., 0.05 * u * hop - 0.03 * u, 0.]);
            p.rot("spine", qx(4. * hop)); p.look(0., -12.);
            for side in 0..2 { p.arm(side, 30. - 10. * h, 150. - 20. * h, 30. + 20. * h); p.fingers(side, 0.9, 0.9, 0.7); }
            feet_planted(p, 0.03 * u, 0.5, 0.);
            p.mouth(0.7, 1.); p.brows(1., 0.);
        }),
        "dance" => sample(name, rig, 2.0, 20., true, &[], &|t, p| {
            let b = (TAU * t / 0.5).psin(); let s = (TAU * t / 1.0).psin();
            p.shift([0.04 * u * s, -0.03 * u * (b * 0.5 + 0.5), 0.]);
            p.rot("hips", qmul(qz(8. * s), qy(12. * s)));
            p.rot("chest", qmul(qz(-12. * s), qy(-14. * s)));
            p.look(10. * s, -6. * b);
            p.arm(0, 60. + 30. * s, 40. + 20. * b, 80. + 20. * s);
            p.arm(1, 60. - 30. * s, 40. - 20. * b, 80. - 20. * s);
            for side in 0..2 { p.fingers(side, 0.6, 0.1, 0.2); }
            feet_planted(p, 0.05 * u, 1., 0.);
            p.mouth(0.2, 1.); p.brows(0.3, 0.);
        }),
        "taunt" => sample(name, rig, 2.0, 20., false, &[], &|t, p| {
            let k = smooth01(0., 0.35, t) * (1. - smooth01(1.6, 2., t));
            let pulse = 1. + 0.15 * (TAU * t / 0.4).psin() * k;
            p.shift([0., -0.03 * u * k, 0.]);
            p.rot("spine", qx(4. * k)); p.rot("chest", qx(6. * k * pulse));
            for side in 0..2 { p.arm(side, mix(4., 10., k), mix(9., 85., k), mix(14., 125. * pulse.min(1.05), k)); p.fingers(side, mix(0.3, 1., k), mix(0.2, 1., k), mix(0.2, 0.8, k)); }
            feet_planted(p, 0.05 * u * k + 0.012 * u, 0.8 * k, 0.);
            p.look(0., -10. * k); p.mouth(0.3 * k, 0.7 * k); p.brows(-0.3 * k, 0.9 * k);
        }),
        "salute" => sample(name, rig, 1.6, 20., false, &[], &|t, p| {
            relaxed(p, 0.); feet_planted(p, 0.01 * u, 0., 0.);
            let k = smooth01(0., 0.35, t) * (1. - smooth01(1.2, 1.6, t));
            let brow = add(p.pos("head"), [0.05 * u, 0.06 * u, -0.1 * u]);
            let rest = p.pos("hand_r");
            let target = lerp(rest, brow, k);
            p.hand(1, target, [1., -0.4, 0.3], if k > 0.01 { Some((norm([-0.8, 0.3, -0.1]), norm([0.1, -0.1, -1.]))) } else { None });
            p.fingers(1, 0., 0., 0.); p.look(0., -3. * k); p.mouth(0., 0.1);
        }),
        "fight_stance" | "block" => {
            let block = name == "block";
            sample(name, rig, 1.0, 20., true, &[], &move |t, p| fight_stance(p, t, if block { 1. } else { 0. }))
        }
        "punch" | "jab" => {
            let right = name == "punch";
            sample(name, rig, if right { 0.5 } else { 0.36 }, 30., false, &[], &move |t, p| punch_pose(p, t, right))
        }
        "kick" => sample(name, rig, 0.7, 30., false, &[], &|t, p| kick_pose(p, t)),
        "dash" => sample(name, rig, 0.4, 30., false, &[], &|t, p| {
            let k = curve(t, &[(0., 0.), (0.08, 1.), (0.3, 1.), (0.4, 0.6)]);
            let g = Gait { cycle: 0.8, stride: 1.4 * rig.leg_len, duty: 0.35, lift: 0.1, bob: 0.02, lean: 26. * k, arm: 0., elbow: 60., twist: 0., crouch: 0.1, side: 0., back: false, knee_up: 0.15 };
            gait(0.1 + t * 0.2, p, &g);
            for side in 0..2 { p.arm(side, -50. * k, 25., 20.); }
            p.look(0., 20. * k); p.mouth(0.2, 0.3); p.brows(0., 0.5);
        }),
        "hang" => sample(name, rig, 1.6, 15., true, &[], &|t, p| {
            let s = (TAU * t / 1.6).psin();
            p.shift([0., -0.02 * u, 0.02 * u]);
            let top = rig.sh + 0.55 * rig.leg_len * 0.62;
            for side in 0..2 {
                let sg = side_sign(side);
                p.hand(side, [sg * 0.18 * u, top, -0.12 * u], [sg, 0., 0.3], Some(([0., 1., -0.2], [0., 0., 1.])));
                p.fingers(side, 0.9, 0.9, 0.6);
            }
            p.look(0., -18.);
            for side in 0..2 {
                let x = super::body::sfx(side); let sg = side_sign(side);
                let a = rig.rest[j(&format!("foot_{x}")) as usize];
                let hips = p.pos("hips");
                p.foot(side, [a[0], hips[1] - (rig.hips_y - a[1]) + 0.06 * u + 0.02 * u * s * sg, a[2] - 0.04 * u + 0.03 * u * s * sg], -25., 5., sg * 5.);
            }
        }),
        "long_jump" => sample(name, rig, 0.6, 30., false, &[], &|t, p| {
            p.rot("hips", qx(-12.)); p.rot("spine", qx(-14.)); p.rot("chest", qx(-8.)); p.look(0., 22.);
            let k = smooth01(0., 0.25, t);
            for side in 0..2 { p.arm(side, mix(10., 150., k), 25., 15.); p.fingers(side, 0.1, 0.1, 0.1); }
            for side in 0..2 {
                let x = super::body::sfx(side); let sg = side_sign(side);
                let a = rig.rest[j(&format!("foot_{x}")) as usize];
                let hips = p.pos("hips");
                p.foot(side, [a[0], hips[1] - (rig.hips_y - a[1]) + 0.1 * u, a[2] + 0.18 * u * k + if side == 0 { 0.03 * u } else { 0. }], -40., 20., sg * 4.);
            }
            p.mouth(0.3, 0.6);
        }),
        "ground_pound" => sample(name, rig, 0.5, 30., false, &[], &|t, p| {
            let spin = curve(t, &[(0., 0.), (0.25, 360.), (0.5, 360.)]);
            p.rot("hips", qx(-spin * 0.0 - 10. * smooth01(0.2, 0.3, t)));
            p.shift([0., 0.06 * u, 0.]);
            p.rot("spine", qx(-16.)); p.rot("chest", qx(-10.)); p.look(0., 25.);
            for side in 0..2 { p.arm(side, 20., 40., 100.); p.fingers(side, 1., 1., 0.8); }
            for side in 0..2 {
                let x = super::body::sfx(side); let sg = side_sign(side);
                let a = rig.rest[j(&format!("foot_{x}")) as usize];
                let hips = p.pos("hips");
                p.foot(side, [a[0] + sg * 0.03 * u, hips[1] - 0.35 * rig.leg_len, a[2] - 0.1 * u], -30., 10., sg * 10.);
            }
            p.brows(-0.2, 1.); p.mouth(0.1, -0.5);
        }),
        "wall_slide" => sample(name, rig, 1.0, 15., true, &[], &|t, p| {
            let s = (TAU * t).psin();
            p.rot("spine", qz(8.)); p.look(-25., -5.);
            p.arm(0, 70. + 5. * s, 70., 30.); p.arm(1, 20., 50., 60.);
            for side in 0..2 { p.fingers(side, 0.2, 0.1, 0.2); }
            for side in 0..2 {
                let x = super::body::sfx(side); let sg = side_sign(side);
                let a = rig.rest[j(&format!("foot_{x}")) as usize];
                let hips = p.pos("hips");
                p.foot(side, [a[0] - 0.05 * u, hips[1] - (rig.hips_y - a[1]) + if side == 0 { 0.2 * u } else { 0.04 * u }, a[2]], -10., 5., sg * 5.);
            }
            p.brows(0.4, 0.3);
        }),
        "backflip" => sample(name, rig, 0.8, 30., false, &[], &|t, p| {
            let spin = curve(t, &[(0., 0.), (0.1, 5.), (0.6, 350.), (0.8, 360.)]);
            let tuck = smooth01(0.08, 0.25, t) * (1. - smooth01(0.55, 0.75, t));
            p.set("hips", qx(spin));
            p.shift([0., 0.12 * u * (PI * t / 0.8).psin(), 0.]);
            p.rot("spine", qx(-25. * tuck));
            for side in 0..2 { p.arm(side, 40. + 60. * tuck, 20., 90. * tuck + 15.); }
            for side in 0..2 {
                let x = super::body::sfx(side);
                let (ul, ll) = (format!("upper_leg_{x}"), format!("lower_leg_{x}"));
                p.set(&ul, qx(100. * tuck)); p.set(&ll, qx(-120. * tuck));
            }
            p.mouth(0.3, 0.8);
        }),
        "skid" => sample(name, rig, 0.4, 30., false, &[], &|t, p| {
            // A hard brake against the old travel (the body still faces
            // it): weight thrown back and down, the lead foot braced ahead
            // with the toe up, arms flung forward and out, a judder while
            // the sole scrubs, and the head turning toward the new way.
            let k = smooth01(0., 0.06, t);
            let judder = 0.006 * u * (TAU * t / 0.05).psin() * (1. - smooth01(0.22, 0.4, t));
            p.shift([0., -0.09 * u * k + judder, 0.05 * u * k]);
            p.rot("hips", qmul(qy(-12. * k), qx(10. * k)));
            p.rot("spine", qx(8. * k));
            p.rot("chest", qmul(qy(-10. * k), qx(6. * k)));
            p.look(-28. * smooth01(0.08, 0.35, t), -6. * k);
            p.arm(0, 55. * k + 5., 45. * k + 8., 25.);
            p.arm(1, 35. * k + 5., 60. * k + 8., 35.);
            for side in 0..2 { p.fingers(side, 0.2, 0.1, 0.2); }
            for side in 0..2 {
                let x = super::body::sfx(side); let sg = side_sign(side);
                let a = rig.rest[j(&format!("foot_{x}")) as usize];
                let (target, pitch) = if side == 1 {
                    ([a[0] + sg * 0.02 * u, a[1], a[2] - 0.28 * u * k], 24. * k)
                } else {
                    ([a[0] + sg * 0.03 * u, a[1], a[2] + 0.1 * u * k], -8. * k)
                };
                p.foot(side, target, pitch, 0., sg * 8.);
            }
            p.mouth(0.45 * k, -0.3 * k); p.brows(0.6 * k, 0.3 * k);
        }),
        "sideflip" => sample(name, rig, 0.7, 30., false, &[], &|t, p| {
            // The skid jump: the body leaves still facing the old way and
            // flips over sideways while it twists round to the new one (the
            // host turns the body to the new way at takeoff, so the clip
            // starts half a turn back and unwinds it), arms out, legs tucked.
            let twist = smooth01(0.0, 0.45, t);
            let roll = curve(t, &[(0., 0.), (0.06, 0.), (0.45, 330.), (0.6, 360.), (0.7, 360.)]);
            let tuck = smooth01(0.05, 0.2, t) * (1. - smooth01(0.45, 0.65, t));
            p.set("hips", qmul(qy(-180. * (1. - twist)), qz(roll)));
            p.shift([0., 0.1 * u * (PI * (t / 0.7).min(1.)).psin(), 0.]);
            p.rot("spine", qx(-12. * tuck));
            for side in 0..2 { p.arm(side, 10. + 30. * tuck, 80. - 20. * tuck, 15. + 40. * tuck); p.fingers(side, 0.1, 0.1, 0.1); }
            for side in 0..2 {
                let x = super::body::sfx(side);
                let (ul, ll) = (format!("upper_leg_{x}"), format!("lower_leg_{x}"));
                p.set(&ul, qx(70. * tuck + 8.)); p.set(&ll, qx(-100. * tuck - 10.));
            }
            p.mouth(0.4, 0.9); p.brows(0.8, 0.);
        }),
        "swing" | "swing_l" => {
            // Hanging from one raised hand, legs together swinging ±25°.
            let hand = if name == "swing" { 1 } else { 0 };
            sample(name, rig, 1.2, 20., true, &[], &move |t, p| {
                let sw = (TAU * t / 1.2).psin();
                let sg = side_sign(hand);
                p.shift([0., 0.02 * u, 0.]);
                p.rot("hips", qx(8. * sw));
                p.rot("chest", qmul(qz(-sg * 8.), qx(-4. * sw)));
                p.hand(hand, [sg * 0.1 * u, rig.sh + 0.55 * u, -0.08 * u], [sg, 0.2, 0.3], Some(([0., 1., 0.], [0., 0., -1.])));
                p.fingers(hand, 1., 1., 0.8);
                p.arm(1 - hand, 15. + 10. * sw, 75., 25.); p.fingers(1 - hand, 0.3, 0.2, 0.2);
                for side in 0..2 { let x = super::body::sfx(side); p.set(&format!("upper_leg_{x}"), qx(10. + 25. * sw)); p.set(&format!("lower_leg_{x}"), qx(-15. - 8. * sw.max(0.))); p.set(&format!("foot_{x}"), qx(-20.)); }
                p.look(0., -6. * sw); p.mouth(0.15, 0.2); p.brows(0.4, 0.2);
            })
        }
        "zip_pull" => sample(name, rig, 0.5, 10., true, &[], &|t, p| {
            let b = (TAU * t / 0.5).psin();
            p.rot("hips", qx(-20.)); p.rot("chest", qx(-6.));
            for side in 0..2 {
                let sg = side_sign(side);
                p.hand(side, [sg * 0.09 * u, rig.sh + 0.42 * u + 0.01 * u * b, -0.12 * u], [sg, 0., 0.3], Some(([0., 1., 0.], [0., 0., -1.])));
                p.fingers(side, 1., 1., 0.8);
                let x = super::body::sfx(side);
                p.set(&format!("upper_leg_{x}"), qx(62. + 4. * b)); p.set(&format!("lower_leg_{x}"), qx(-95.)); p.set(&format!("foot_{x}"), qx(-15.));
            }
            p.look(0., 14.); p.brows(-0.2, 0.7); p.mouth(0.1, -0.3);
        }),
        "crawl" | "crawl_hold" => {
            let moving = name == "crawl";
            sample(name, rig, 0.8, 24., true, &[], &move |t, p| {
                // Quadruped: chest low, diagonal pairs (left hand + right
                // foot) plant together, head up.
                let ph = if moving { t / 0.8 } else { 0. };
                let stride = if moving { 0.3 * u } else { 0. };
                let low = rig.hips_y * 0.52;
                p.shift([0., -(rig.hips_y - low), 0.08 * u]);
                p.rot("hips", qx(-62.)); p.rot("spine", qx(-8.)); p.rot("chest", qx(-4.));
                p.look(0., 62.);
                for side in 0..2 {
                    let sg = side_sign(side);
                    let hand_ph = (ph + side as f64 * 0.5).rem_euclid(1.);
                    let foot_ph = (ph + (1 - side) as f64 * 0.5).rem_euclid(1.);
                    let step = |q: f64| -> (f64, f64) { if q < 0.6 { (stride * (0.5 - q / 0.6), 0.) } else { let s = (q - 0.6) / 0.4; (stride * (-0.5 + ease(s)), 0.06 * u * (PI * s).psin()) } };
                    let (hz, hy) = step(hand_ph);
                    p.hand(side, [sg * 0.17 * u, 0.02 * u + hy, -0.62 * u + hz], [sg * 0.6, -0.2, 1.], Some(([0., 0., -1.], [0., -1., 0.])));
                    p.fingers(side, 0.15, 0.1, 0.1);
                    let (fz, fy) = step(foot_ph);
                    let x = super::body::sfx(side);
                    let a = rig.rest[j(&format!("foot_{x}")) as usize];
                    p.foot(side, [a[0] + sg * 0.03 * u, a[1] + fy + 0.01 * u, a[2] + 0.22 * u + fz], -45., 35., sg * 8.);
                }
                p.brows(-0.1, 0.5);
            })
        }
        "wall_run_l" | "wall_run_r" => {
            let s = if name == "wall_run_l" { 1. } else { -1. };
            let g = Gait { cycle: 0.6, stride: 1.4 * rig.leg_len, duty: 0.35, lift: 0.1, bob: 0.03, lean: 14., arm: 42., elbow: 85., twist: 10., crouch: 0.05, side: 0., back: false, knee_up: 0.18 };
            sample(name, rig, g.cycle, 32., true, &[], &move |t, p| { gait(t, p, &g); p.rot("hips", qz(s * 15.)); p.look(0., 0.); })
        }
        "perch" => sample(name, rig, 2.0, 10., true, &[], &|t, p| {
            let br = (TAU * t / 2.).psin();
            p.shift([0., -0.5 * rig.leg_len - 0.004 * u * br, 0.06 * u]);
            p.rot("hips", qx(-24.)); p.rot("spine", qx(-14.)); p.rot("chest", qx(-6.));
            p.look(0., 38.);
            for side in 0..2 {
                let x = super::body::sfx(side); let sg = side_sign(side);
                let a = rig.rest[j(&format!("foot_{x}")) as usize];
                p.foot(side, [a[0] + sg * 0.05 * u, a[1] + 0.05 * u, a[2] + 0.04 * u], -35., 40., sg * 14.);
            }
            p.hand(1, [0.04 * u, 0.03 * u, -0.2 * u], [1., 0., 0.5], Some(([0., -0.3, -1.], [0., -1., 0.])));
            p.fingers(1, 0.2, 0.1, 0.1);
            p.arm(0, 30., 25., 70.); p.fingers(0, 0.4, 0.3, 0.3);
            p.brows(0.1, 0.4);
        }),
        "glide" | "dive" => {
            let glide = name == "glide";
            sample(name, rig, 1.0, 10., true, &[], &move |t, p| {
                let w = (TAU * t).psin();
                p.rot("hips", qx(-85.));
                p.look(0., if glide { 70. } else { 40. });
                for side in 0..2 {
                    if glide { p.arm(side, -25. + 3. * w, 88., 6.); p.fingers(side, 0.05, 0.05, 0.1); } else { p.arm(side, -8., 4., 2.); p.fingers(side, 0.2, 0.1, 0.1); }
                    let x = super::body::sfx(side);
                    p.set(&format!("upper_leg_{x}"), qz(if side == 0 { 2. } else { -2. })); p.set(&format!("foot_{x}"), qx(-40.));
                }
                p.mouth(0.1, 0.3); p.brows(0.3, 0.);
            })
        }
        "launch" => sample(name, rig, 0.4, 30., false, &[], &|t, p| {
            let crouch = curve(t, &[(0., 0.18), (0.08, 0.28), (0.18, 0.02), (0.4, -0.05)]);
            p.shift([0., -crouch * rig.leg_len, 0.]);
            p.rot("spine", qx(-curve(t, &[(0., 20.), (0.08, 28.), (0.2, -6.), (0.4, 0.)])));
            let arm = curve(t, &[(0., -40.), (0.08, -50.), (0.2, 160.), (0.4, 170.)]);
            for side in 0..2 { p.arm(side, arm, 18., 10.); p.fingers(side, 0.2, 0.1, 0.1); }
            let air = smooth01(0.18, 0.3, t);
            for side in 0..2 {
                let x = super::body::sfx(side); let sg = side_sign(side);
                let a = rig.rest[j(&format!("foot_{x}")) as usize];
                let hips = p.pos("hips");
                let hang = [a[0], hips[1] - (rig.hips_y - a[1]) - 0.02 * u, a[2] + 0.04 * u];
                p.foot(side, lerp(a, hang, air), -30. * air, 20. * air, sg * 5.);
            }
            p.look(0., -20. * air); p.mouth(0.4 * air, 0.3); p.brows(0.6 * air, 0.);
        }),
        "vault" => sample(name, rig, 0.35, 30., false, &[], &|t, p| {
            let k = t / 0.35;
            let sweep = curve(k, &[(0., 0.), (0.4, 1.), (1., 0.2)]);
            // Lean over the planted left hand while the legs swing out to the right.
            p.shift([0.06 * u * sweep, 0.16 * u * (PI * k).psin(), 0.]);
            p.rot("hips", qmul(qz(24. * sweep), qy(-15. * sweep)));
            p.hand(0, [-0.22 * u, rig.hips_y - 0.12 * u, -0.25 * u], [-1., -0.5, 0.], Some(([0.2, 0., -1.], [0., -1., 0.])));
            p.arm(1, 60., 60., 20.);
            for side in 0..2 { let x = super::body::sfx(side); p.set(&format!("upper_leg_{x}"), qmul(qz(-75. * sweep), qx(15. * sweep))); p.set(&format!("lower_leg_{x}"), qx(-45. * sweep)); }
            p.look(-10. * sweep, 10.);
        }),
        "land_roll" => sample(name, rig, 0.5, 30., false, &[], &|t, p| {
            let k = t / 0.5;
            let spin = curve(k, &[(0., 0.), (0.15, 30.), (0.7, 330.), (1., 360.)]);
            let tuck = smooth01(0.05, 0.25, k) * (1. - smooth01(0.7, 0.95, k));
            p.set("hips", qmul(qz(10. * tuck), qx(-spin)));
            p.shift([0., -0.45 * rig.leg_len * tuck, -0.3 * u * k]);
            p.rot("spine", qx(-30. * tuck)); p.rot("chest", qx(-20. * tuck));
            for side in 0..2 { p.arm(side, 40. + 50. * tuck, 30., 60. * tuck + 20.); }
            for side in 0..2 { let x = super::body::sfx(side); p.set(&format!("upper_leg_{x}"), qx(110. * tuck)); p.set(&format!("lower_leg_{x}"), qx(-130. * tuck)); }
            p.look(0., 25. * tuck);
        }),
        "drive" | "sit" | "lean" => supported(name, rig, SupportFit::default()),
        // Swimming. The host floats the body (it sets the water line on
        // the skin); the clips pose it: `tread` upright, head up, hands
        // sculling and legs cycling slowly; `swim` a heads-up front crawl,
        // the body pitched near level about the hips, the arms pulling
        // under the body and recovering high over the water, rolling the
        // body to each pull, with a flutter kick behind. Same phase in both
        // (one stroke = one cycle), so a host blends them by speed.
        "tread" => sample(name, rig, 2.0, 15., true, &[], &|t, p| {
            let ph = t / 2.;
            let scull = (TAU * ph * 2.).psin();
            p.shift([0., 0.012 * u * (TAU * ph * 2. + 0.6).psin(), 0.]);
            p.rot("hips", qx(-6.));
            p.rot("spine", qx(-3.));
            p.rot("chest", qmul(qz(1.5 * (TAU * ph).psin()), qx(-2.)));
            p.look(10. * (TAU * ph).psin(), 10.);
            // Hands flat just under the surface, sweeping out and in.
            for side in 0..2 {
                p.arm(side, 48. + 6. * scull, 52. + 18. * scull, 62. - 10. * scull);
                p.fingers(side, 0.08, 0.05, 0.15);
            }
            // Eggbeater: each foot circles under the hips, knees forward.
            for side in 0..2 {
                let x = super::body::sfx(side); let sg = side_sign(side);
                let a = rig.rest[j(&format!("foot_{x}")) as usize];
                let hips = p.pos("hips");
                let c = TAU * (ph * 2. + side as f64 * 0.5);
                let foot = [a[0] + sg * (0.05 * u + 0.04 * u * c.pcos()), hips[1] - (rig.hips_y - a[1]) + 0.2 * rig.leg_len + 0.08 * rig.leg_len * c.psin(), a[2] - 0.12 * rig.leg_len + 0.1 * rig.leg_len * c.pcos()];
                p.foot(side, foot, -30. + 12. * c.psin(), 10., sg * 18.);
            }
            p.mouth(0.08, 0.1);
            p.blink(curve(t, &[(1.3, 0.), (1.38, 1.), (1.46, 0.)]));
        }),
        "swim" => sample(name, rig, 1.6, 24., true, &[], &|t, p| {
            let ph = t / 1.6;
            // Roll toward the pulling arm (left arm pulls first half).
            let roll = 16. * (TAU * ph).psin();
            p.shift([0., 0.012 * u * (TAU * ph * 2.).pcos(), 0.]);
            p.set("hips", qmul(qx(-74.), qy(roll)));
            p.rot("spine", qx(6.));
            p.rot("chest", qy(-roll * 0.3));
            // Head up, eyes forward over the water, steady against the roll.
            p.look(-roll * 0.8, 58.);
            for side in 0..2 {
                let a = (ph + side as f64 * 0.5).rem_euclid(1.);
                let (fwd, out, elbow) = if a < 0.58 {
                    // Pull: from the reach ahead, under the body to the hip;
                    // the elbow bends at the catch and straightens on the push.
                    let s = a / 0.58;
                    (mix(172., 4., ease(s)), 14. + 6. * (PI * s).psin(), curve(s, &[(0., 8.), (0.35, 70.), (0.7, 50.), (1., 10.)]))
                } else {
                    // Recovery: elbow high, out to the side and over the water.
                    let s = (a - 0.58) / 0.42;
                    (mix(4., -188., s), 16. + 30. * (PI * s).psin(), 12. + 90. * (PI * s).psin())
                };
                p.arm(side, fwd, out, elbow);
                p.fingers(side, 0.12, 0.08, 0.2);
            }
            // Flutter kick: two beats per leg per stroke, toes pointed.
            for side in 0..2 {
                let x = super::body::sfx(side);
                let k = (TAU * (ph * 2. + side as f64 * 0.5)).psin();
                p.set(&format!("upper_leg_{x}"), qmul(qx(10. + 14. * k), qz(if side == 0 { 3. } else { -3. })));
                p.set(&format!("lower_leg_{x}"), qx(-8. - 18. * (k + 0.3).max(0.)));
                p.set(&format!("foot_{x}"), qx(-45.));
            }
            p.mouth(0.12, 0.1);
        }),
        _ => return None,
    })
}
impl Clone for Gait { fn clone(&self) -> Self { *self } }
impl Copy for Gait {}

const HOLD_FORCE: [&str; 30] = ["chest", "neck", "head", "shoulder_l", "upper_arm_l", "lower_arm_l", "hand_l", "shoulder_r", "upper_arm_r", "lower_arm_r", "hand_r",
    "thumb_1_l", "thumb_2_l", "index_1_l", "index_2_l", "fingers_1_l", "fingers_2_l", "thumb_1_r", "thumb_2_r", "index_1_r", "index_2_r", "fingers_1_r", "fingers_2_r",
    "spine", "jaw", "lid_l", "lid_r", "brow_l", "brow_r", "mouth_l"];

/// Where the right hand holds a rifle grip in the neutral aim pose, and
/// the hand orientation (finger direction, palm normal) for it.
fn grip_target(rig: &RigInfo) -> ([f64; 3], [f64; 3], [f64; 3]) {
    let u = rig.u;
    // Close to the chest so the stock sits in the shoulder and both elbows bend.
    let pos = [0.11 * u, rig.sh - 0.11 * u, -0.2 * u];
    (pos, norm([0.05, -0.35, -1.]), [-1., 0., 0.])
}

/// Rifle held at the shoulder, aimed forward; `pitch` -1..1 aims down/up,
/// `kick` is recoil.
fn hold_pose(p: &mut Pose, pitch: f64, kick: f64) {
    let rig = p.rig;
    let u = rig.u;
    // Upper body squares up behind the gun; aim pitch bends spine and chest.
    p.rot("spine", qmul(qy(-12.), qx(pitch * 16. + kick * 3.)));
    p.rot("chest", qmul(qy(-10.), qx(pitch * 22. + kick * 6.)));
    p.rot("neck", qmul(qy(14.), qx(pitch * 6.)));
    p.rot("head", qmul(qy(8.), qmul(qz(-6.), qx(pitch * 4. - kick * 3.))));
    // Hand targets move with the chest.
    let chest = p.grot("chest");
    let chest_pos = p.pos("chest");
    let rest_chest = rig.rest[j("chest") as usize];
    let (g, d, n) = grip_target(rig);
    let rel = |v: [f64; 3]| add(chest_pos, qrot(chest, sub(v, rest_chest)));
    p.rot("shoulder_r", qy(-6. * kick));
    let kick_off = [0., 0.017 * u * kick, 0.045 * u * kick];
    let grip = rel(add(g, kick_off));
    let fwd = qrot(chest, norm([0., 0.11 * kick, -1.]));
    p.hand(1, grip, qrot(chest, [1., -1.2, 0.2]), Some((qrot(chest, d), qrot(chest, n))));
    p.fingers(1, 0.95, 0.55, 0.7);
    let fore = add(grip, add(mul(fwd, 0.27 * u), qrot(chest, [-0.03 * u, 0.025 * u, 0.])));
    p.hand(0, fore, qrot(chest, [-0.6, -1., 0.]), Some((qrot(chest, norm([0.75, 0.25, -0.6])), qrot(chest, norm([0.1, 1., 0.1])))));
    p.fingers(0, 0.75, 0.7, 0.5);
    p.brows(0., 0.35); p.mouth(0., -0.05);
    p.blink(0.15);
}

fn reload_pose(p: &mut Pose, t: f64) {
    let rig = p.rig;
    let u = rig.u;
    // Gun tilts, left hand drops the magazine, fetches a new one, seats it.
    let tilt = curve(t, &[(0., 0.), (0.25, 1.), (1.8, 1.), (2.2, 0.)]);
    p.rot("spine", qmul(qy(-12.), qx(-6. * tilt)));
    p.rot("chest", qmul(qy(-10. + 8. * tilt), qx(-8. * tilt)));
    p.rot("neck", qmul(qy(14. - 10. * tilt), qx(12. * tilt)));
    p.rot("head", qx(10. * tilt));
    let chest = p.grot("chest");
    let chest_pos = p.pos("chest");
    let rest_chest = rig.rest[j("chest") as usize];
    let (g, d, n) = grip_target(rig);
    let rel = |v: [f64; 3]| add(chest_pos, qrot(chest, sub(v, rest_chest)));
    let grip = rel(add(g, [-0.05 * u * tilt, -0.06 * u * tilt, 0.04 * u * tilt]));
    let roll = qaxis(qrot(chest, [0., 0., -1.]), -35. * tilt);
    p.hand(1, grip, qrot(chest, [1., -1.2, 0.2]), Some((qrot(roll, qrot(chest, d)), qrot(roll, qrot(chest, n)))));
    p.fingers(1, 0.95, 0.55, 0.7);
    let mag = add(grip, qrot(chest, [-0.01 * u, -0.06 * u, -0.1 * u]));
    let fore = add(grip, qrot(chest, [-0.03 * u, 0.025 * u, -0.27 * u]));
    let pouch = add(rel([-0.1 * u, rig.sh - 0.42 * u, -0.14 * u]), [0., 0., 0.]);
    let keys = |k: usize| -> [f64; 3] { [fore, mag, add(mag, [0., -0.12 * u, 0.02 * u]), pouch, pouch, mag, mag, fore][k] };
    let times = [0., 0.25, 0.5, 0.8, 1.05, 1.4, 1.6, 2.0];
    let i = (0..times.len() - 1).find(|&i| t < times[i + 1]).unwrap_or(times.len() - 2);
    let s = ease(((t - times[i]) / (times[i + 1] - times[i])).clamp(0., 1.));
    let target = lerp(keys(i), keys(i + 1), s);
    // Slap the magazine home.
    let slap = curve(t, &[(1.4, 0.), (1.5, 0.03), (1.6, 0.)]);
    let target = add(target, qrot(chest, [0., slap * u, 0.]));
    p.hand(0, target, qrot(chest, [-0.6, -1., 0.]), Some((qrot(chest, norm([0.6, 0.4, -0.6])), qrot(chest, norm([0.2, 1., 0.2])))));
    p.fingers(0, curve(t, &[(0., 0.75), (0.3, 0.5), (0.5, 0.9), (1.05, 0.9), (1.6, 0.6), (2.2, 0.75)]), 0.7, 0.5);
    p.look(0., 0.); p.brows(0.1, 0.2);
}

#[derive(Clone, Copy, PartialEq)]
enum Fall { Back, Forward, Pack }

// Phase runs from impact to rest. The heel supports a backward fall, while
// in a forward fall the knees become the pivot well before the chest lands.
fn death_pose(p: &mut Pose, t: f64, style: Fall) {
    let back = style != Fall::Forward;
    let r = p.rig;
    let u = r.u;
    let t = t.min(0.85);
    let s = if back { 1. } else { -1. };
    // A small sole allowance covers the chord between sampled ankle rotations.
    let sole = if back { 0.001 } else { 0.003 } * u;
    let hit = curve(t, &[(0., 0.), (0.09, 1.), (0.22, 0.6), (0.46, 0.)]);
    let fall = if back {
        curve(t, &[(0., 0.), (0.22, 0.12), (0.44, 0.46), (0.59, 1.), (0.66, 0.95), (0.76, 1.)])
    } else {
        curve(t, &[(0., 0.), (0.22, 0.18), (0.31, 0.22), (0.45, 0.52), (0.6, 1.), (0.67, 0.97), (0.77, 1.)])
    }.min(1.);
    // A bulky pack props up the rib cage while the pelvis and arms still land.
    let (hips, spine, chest) = match style {
        Fall::Back => (76., 5., 9.),
        Fall::Pack => (55., 3., 32.),
        Fall::Forward => (-81., 4., 5.),
    };
    p.set("hips", qx(hips * fall));
    p.rot("spine", qx(s * (10. * hit + spine * fall)));
    p.rot("chest", qmul(qy(s * 14. * hit), qx(s * (12. * hit + chest * fall))));
    let nod = curve(t, &[(0., 0.), (0.13, 22.), (0.38, -9.), (0.58, -13.),
        (0.64, if back { 14. } else { -2. }), (0.71, -4.), (0.82, 4.)]);
    p.look(if back { -23. * smooth01(0.59, 0.85, t) } else { 72. * smooth01(0.32, 0.61, t) }, s * nod + if style == Fall::Pack { 8. * fall } else { 0. });
    if back {
        let drop = 0.04 + 0.96 * (t / 0.58).min(1.).powi(2);
        let rebound = curve(t, &[(0.58, 0.), (0.64, 0.035), (0.72, 0.)]);
        let seat = r.ankle_y + 0.056 * u;
        p.shift([0., (seat - r.hips_y) * drop + (rebound - 0.045 * hit) * u, 0.52 * r.leg_len * t.min(0.58)]);
        for side in 0..2 {
            let x = super::body::sfx(side);
            let sg = side_sign(side);
            let hip = p.pos(&format!("upper_leg_{x}"));
            let trail = if side == 0 { 0. } else { smooth01(0.39, 0.59, t) * (1. - smooth01(0.61, 0.81, t)) };
            let reach = curve(t, &[(0., 0.), (0.24, 0.14), (0.44, 0.47), (0.58, 0.79), (0.84, 0.956 + sg * 0.024)]);
            let pitch = curve(t, &[(0., 0.), (0.32, 2.), (0.58, 48.), (0.7, 79.), (0.83, 66. + sg * 8.)]).max(0.);
            let spread = smooth01(0., 0.78, t);
            let (sin, cos) = pitch.to_radians().psin_cos();
            let heel = sole + (r.ankle_y * cos + 0.51 * r.foot_fwd * sin).max(r.ankle_y) + 0.18 * u * trail;
            let ankle = [hip[0] + sg * 0.13 * r.leg_len * spread, heel, hip[2] - reach * r.leg_len];
            // The knee pole stays off the hip-to-ankle axis as the legs go horizontal.
            p.solve_ik(&format!("upper_leg_{x}"), &format!("lower_leg_{x}"), &format!("foot_{x}"),
                ankle, [sg * 0.23, 1., -1.], Reach::Plant);
            p.set_global(&format!("foot_{x}"), qmul(qy(-sg * 12. * spread), qx(pitch)));
        }
    } else {
        let knee = r.rest[j("lower_leg_l") as usize];
        let shin = length(sub(r.rest[j("foot_l") as usize], knee));
        let impact = (t / 0.3).min(1.).powi(2);
        // The pad rolls from its leading edge onto its face as the shin flattens.
        let pad = curve(t, &[(0.3, 0.046), (0.345, 0.058), (0.4, 0.048), (0.58, 0.056), (0.8, 0.039)]);
        let knee_y = mix(knee[1], r.ankle_y + pad * u, impact);
        let thigh = curve(t, &[(0., 0.), (0.18, 19.), (0.3, 9.), (0.44, -32.), (0.59, -83.2), (0.66, -82.), (0.76, -84.)]);
        p.set_global("upper_leg_l", qx(thigh));
        p.set_global("upper_leg_r", qx(thigh));
        // Recover the root from the rotated hip and thigh, for any leg length.
        let dy = knee_y - p.pos("lower_leg_l")[1];
        p.shift([0., dy, -r.leg_len * (0.21 * impact + 0.46 * fall)]);
        for side in 0..2 {
            let x = super::body::sfx(side);
            let sg = side_sign(side);
            let pitch = curve(t, &[(0., 0.), (0.16, -24.), (0.3, -96.), (0.56, -116.), (0.83, -143. + sg * 5.)]);
            let (sin, cos) = pitch.to_radians().psin_cos();
            // Roll over the tip of the shoe, from sole to toe cap.
            let toe = sole - 1.43 * r.foot_fwd * sin + r.ankle_y * cos.max(-0.18 * cos);
            let lift = if side == 0 { 0. } else { 0.1 * u * smooth01(0.46, 0.62, t) * (1. - smooth01(0.62, 0.8, t)) };
            let rise = ((toe + lift - knee_y) / shin).clamp(-1., 1.);
            let spread = sg * 12. * smooth01(0.12, 0.65, t);
            p.aim(&format!("lower_leg_{x}"), &format!("foot_{x}"),
                qrot(qy(spread), [0., rise, (1. - rise * rise).sqrt()]));
            p.set_global(&format!("foot_{x}"), qmul(qy(spread), qx(pitch)));
        }
    }

    // Stagger the two slaps. Each segment reaches its own floor contact,
    // allowing the bent forearm to fold across the body on the forward fall.
    let chest = p.grot("chest");
    for side in 0..2 {
        let x = super::body::sfx(side);
        let sg = side_sign(side);
        let open = smooth01(0., 0.23, t);
        let down = smooth01(0.32, 0.64 + sg * 0.035, t);
        let (upper, lower) = match (back, side) {
            (true, 0) => (-53., -26.),
            (true, _) => (-11., 19.),
            (false, 0) => (-9., -141.),
            (false, _) => (-31., -72.),
        };
        let arm = format!("upper_arm_{x}");
        let elbow = format!("lower_arm_{x}");
        let wrist = format!("hand_{x}");
        // Keep the glove clear until the forearm has rolled flat.
        let clearance = if back { 0. } else { 0.05 * (1. - smooth01(0.56, 0.68, t)) };
        for (a, b, angle, reach, floor) in [
            (&arm, &elbow, upper, [sg * 0.76, 0.26, -0.65], 0.091),
            (&elbow, &wrist, lower, [sg * 0.18, 0.62, -0.82], 0.099 + clearance),
        ] {
            let len = length(sub(r.rest[j(b) as usize], r.rest[j(a) as usize]));
            let start = p.pos(a);
            let dir = qrot(chest, norm(lerp([sg * 0.27, -0.86, -0.46], reach, open)));
            let contact = (floor * u - start[1]) / len;
            let azimuth = mix(dir[2].patan2(sg * dir[0]), angle * PI / 180., down);
            let (dz, dx) = azimuth.psin_cos();
            let y = mix(dir[1], contact.max(-0.93), down).max(contact).clamp(-1., 1.);
            let flat = (1. - y * y).sqrt();
            p.aim(a, b, [sg * dx * flat, y, dz * flat]);
        }
        p.rot(&wrist, qx(-s * 9. * smooth01(0.57, 0.8, t)));
        p.fingers(side, 0.22 + 0.4 * hit, 0.18, 0.22);
    }
    p.blink(curve(t, &[(0., 0.), (0.1, 0.8), (0.4, 0.5), (0.77, 1.)]));
    p.mouth(0.5 * hit + 0.24 * fall, -0.3);
    p.brows(0.2, 0.7 * (1. - fall));
}

#[cfg(test)]
mod combat_tests {
    use super::*;

    #[test]
    fn strides_close_and_recoil_returns_to_the_grip() {
        let rig = RigInfo::new(&Body::new(&super::super::test_spec::armoured()));
        for name in ["idle", "walk", "run", "sprint", "walk_back", "strafe_l", "strafe_r"] {
            let c = clip(name, &rig).unwrap();
            for channel in &c.channels {
                assert!(channel.keys.iter().all(|k| k.value.iter().all(|v| v.is_finite())));
                assert_eq!(channel.keys.first().unwrap().value, channel.keys.last().unwrap().value, "{name}");
            }
            let root = c.channels.iter().find(|c| c.joint == 0 && c.path == AnimationPath::Translation).unwrap();
            let heights = root.keys.iter().map(|k| k.value[1]);
            assert!(heights.clone().fold(f64::MAX, f64::min) + 0.01 * rig.u < heights.fold(f64::MIN, f64::max));
        }

        let fire = clip("holding-right-shoot", &rig).unwrap();
        let mut wrist = Vec::new();
        for key in 0..fire.channels[0].keys.len() {
            let mut p = Pose::new(&rig);
            for channel in &fire.channels {
                if channel.path == AnimationPath::Rotation {
                    p.set(CHARACTER_JOINTS[channel.joint as usize].0, channel.keys[key].value);
                }
            }
            wrist.push(p.pos("hand_r"));
        }
        let mut ready = Pose::new(&rig);
        hold_pose(&mut ready, 0., 0.);
        let rest = ready.pos("hand_r");
        assert!(length(sub(wrist[0], rest)) < 1e-6);
        assert!(wrist[2][1] > rest[1] + 0.02 * rig.u && wrist[2][2] > rest[2] + 0.04 * rig.u);
        assert!(length(sub(*wrist.last().unwrap(), rest)) < 1e-6);
    }
}

fn fight_stance(p: &mut Pose, t: f64, block: f64) {
    let rig = p.rig;
    let u = rig.u;
    let bounce = (TAU * t).psin();
    p.shift([0., -0.07 * rig.leg_len - 0.012 * u * (bounce * 0.5 + 0.5), 0.]);
    p.rot("hips", qy(-28.));
    p.rot("spine", qmul(qy(12.), qx(-6.)));
    p.rot("chest", qmul(qy(8.), qx(-4. - 2. * block)));
    p.look(10., 10. + 6. * block);
    // Fists up guarding the chin.
    let chest = p.grot("chest");
    let cp = p.pos("chest"); let rc = rig.rest[j("chest") as usize];
    let rel = |v: [f64; 3]| add(cp, qrot(chest, sub(v, rc)));
    let chin = rig.sh + 0.02 * u;
    let lead = rel([-0.06 * u, mix(chin - 0.02 * u, chin + 0.07 * u, block), mix(-0.3, -0.2, block) * u]);
    let rear = rel([0.1 * u, mix(chin - 0.05 * u, chin + 0.06 * u, block), mix(-0.16, -0.17, block) * u]);
    p.hand(0, add(lead, [0., 0.005 * u * bounce, 0.]), qrot(chest, [-1., -1., 0.3]), Some((qrot(chest, norm([0.2, 0.9, -0.4])), qrot(chest, [0.9, 0., -0.3]))));
    p.hand(1, add(rear, [0., -0.005 * u * bounce, 0.]), qrot(chest, [1., -1., 0.3]), Some((qrot(chest, norm([-0.2, 0.9, -0.4])), qrot(chest, [-0.9, 0., -0.3]))));
    // Open guard: fingers loosely curled, not fists.
    for side in 0..2 { p.fingers(side, 0.35, 0.3, 0.3); }
    // Feet: lead foot forward, rear foot back, turned.
    for side in 0..2 {
        let x = super::body::sfx(side); let sg = side_sign(side);
        let a = rig.rest[j(&format!("foot_{x}")) as usize];
        let z = if side == 0 { -0.13 * u } else { 0.12 * u };
        p.foot(side, [a[0] + sg * 0.05 * u, a[1] + if side == 1 { 0.01 * u * (bounce * 0.5 + 0.5) } else { 0. }, a[2] + z], if side == 1 { -8. } else { 0. }, if side == 1 { 8. } else { 0. }, -24. + sg * 6.);
    }
    p.brows(-0.1, 0.8); p.mouth(0., -0.35);
}

fn punch_pose(p: &mut Pose, t: f64, right: bool) {
    let rig = p.rig;
    let u = rig.u;
    let d = if right { 0.5 } else { 0.36 };
    let k = t / d;
    fight_stance(p, 0., 0.);
    // Anticipation, snap, hold, recover.
    let ext = curve(k, &[(0., 0.), (0.2, -0.15), (0.42, 1.), (0.6, 1.), (1., 0.)]);
    let twist = if right { 1. } else { -0.4 };
    p.rot("hips", qy(-ext * 22. * twist));
    p.rot("chest", qy(-ext * 26. * twist));
    let side = if right { 1 } else { 0 };
    let chest = p.grot("chest");
    let sh = p.pos(if right { "upper_arm_r" } else { "upper_arm_l" });
    let fwd = qrot(chest, [0., 0., -1.]);
    let guard = p.pos(if right { "hand_r" } else { "hand_l" });
    let reach = 0.56 * u;
    let target = lerp(guard, add(add(sh, mul(fwd, reach)), [0., 0.02 * u, 0.]), ext.max(0.));
    let target = if ext < 0. { add(guard, mul(fwd, ext * 0.4 * reach)) } else { target };
    let sg = side_sign(side);
    p.hand(side, target, qrot(chest, [sg, -0.6, 0.]), Some((fwd, qrot(chest, [0., -1., 0.]))));
    p.fingers(side, 1., 1., 0.9);
    p.look(-10. * ext * twist, 8.);
    p.brows(-0.5, 1.4); p.mouth(1.3 * ext, -0.9);
}

fn kick_pose(p: &mut Pose, t: f64) {
    let rig = p.rig;
    let u = rig.u;
    fight_stance(p, 0., 0.);
    let k = t / 0.7;
    let chamber = curve(k, &[(0., 0.), (0.25, 1.), (0.45, 1.), (0.7, 0.8), (1., 0.)]);
    let ext = curve(k, &[(0., 0.), (0.3, 0.), (0.45, 1.), (0.62, 1.), (0.8, 0.), (1., 0.)]);
    p.rot("hips", qmul(qy(20. * ext), qz(12. * chamber)));
    p.rot("spine", qz(-10. * chamber));
    p.rot("chest", qx(8. * ext));
    let hip = p.pos("upper_leg_r");
    let knee_up = add(hip, [0.04 * u, -0.12 * u, -0.34 * u]);
    let ankle_chamber = add(hip, [0.08 * u, -0.34 * u, -0.1 * u]);
    let ankle_ext = add(hip, [0.06 * u, 0.02 * u, -0.8 * rig.leg_len]);
    let a = rig.rest[j("foot_r") as usize];
    let target = lerp(lerp(a, ankle_chamber, chamber), ankle_ext, ext);
    let _ = knee_up;
    p.ik("upper_leg_r", "lower_leg_r", "foot_r", target, [0.3, 0.5, -1.]);
    p.set_global("foot_r", qx(-50. * ext - 20. * chamber));
    p.brows(-0.2, 1.); p.mouth(0.3 * ext, -0.5);
}

fn grip_offset(rig: &RigInfo, side: usize) -> Vector3 {
    let [d, n, _] = rig.hand_frame[side];
    // Centre of a 32 mm handle against the palm, just below the knuckles.
    add(mul(d, rig.hand_len * 0.5 - 0.017), mul(n, 0.016 + rig.palm_w * 0.182))
}

/// Grip socket for a hand: position in the palm and a rotation (relative to
/// the hand joint's rest frame) whose +X is the barrel and +Y up in the
/// `holding-right` pose.
pub fn grip_socket(rig: &RigInfo, side: usize) -> ([f64; 3], [f64; 4]) {
    let x = super::body::sfx(side);
    let wrist = rig.rest[j(&format!("hand_{x}")) as usize];
    let pos = add(wrist, grip_offset(rig, side));
    let mut p = Pose::new(rig);
    hold_pose(&mut p, 0., 0.);
    let h = p.grot(&format!("hand_{x}"));
    // Socket global in the aim pose: +X forward (-Z), +Y up.
    let target = qy(90.);
    (pos, qmul(qinv(h), target))
}

#[cfg(test)]
mod death_tests {
    use super::*;

    #[test]
    fn deaths_fall_in_opposite_directions_and_hold_their_contacts() {
        let mut spec = super::super::CharacterSpec::defaults();
        spec.heads = 6.4;
        spec.stylize = 0.16;
        spec.legs = 1.045;
        for height in [1.2, 1.8] {
            spec.height = height;
            let rig = RigInfo::new(&Body::new(&spec));
            let u = rig.u;
            for (name, back) in [("death", true), ("death_b", false)] {
                let clip = clip(name, &rig).unwrap();
                for ch in &clip.channels {
                    let last = ch.keys.last().unwrap();
                    assert!((last.time - 1.2).abs() < 1e-6);
                    for k in &ch.keys {
                        assert!(k.value.iter().all(|v| v.is_finite()));
                        if k.time >= 1.02 { assert_eq!(k.value, last.value); }
                    }
                    if ch.path == AnimationPath::Rotation {
                        for w in ch.keys.windows(2) {
                            let d: f64 = w[0].value.iter().zip(w[1].value).map(|(x, y)| x * y).sum();
                            assert!(d > 0.71, "{name} joint {} flipped at {}", ch.joint, w[1].time);
                        }
                    }
                }
                let pose = |t| {
                    let mut p = Pose::new(&rig);
                    death_pose(&mut p, t, if back { Fall::Back } else { Fall::Forward });
                    p
                };
                let mut mid = pose(0.3);
                let mut rest = pose(1.);
                assert!(mid.root[1] < rig.hips_y && mid.root[1] > rest.root[1] + 0.3 * u);
                if !back { assert!((mid.pos("lower_leg_l")[1] / u - 0.126).abs() < 0.001); }
                assert!((0.12..0.18).contains(&(rest.root[1] / u)));
                assert!((0.16..0.23).contains(&(rest.pos("chest")[1] / u)));
                let head = rest.pos("head");
                assert!((head[2] - rest.root[2]) * if back { 1. } else { -1. } > 0.5 * u);
                for joint in ["lower_arm_l", "lower_arm_r", "hand_l", "hand_r"] {
                    assert!((0.08..0.1).contains(&(rest.pos(joint)[1] / u)), "{name} {joint}");
                }
                for k in 0..=36 {
                    let mut p = pose(k as f64 / 36.);
                    for joint in ["hips", "chest", "head", "lower_leg_l", "lower_leg_r", "foot_l", "foot_r", "toe_l", "toe_r", "hand_l", "hand_r"] {
                        assert!(p.pos(joint)[1] > 0., "{name} {joint} crossed floor at key {k}");
                    }
                }
            }
        }
    }
}
