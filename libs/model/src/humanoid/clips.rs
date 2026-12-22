//! Reuse the character motion library in the first 44 bind frames. Extra
//! fingers, secondary hair motion and stance clips remain glTF channels.
#![forbid(unsafe_code)]

use super::anatomy::{hand_frame, Form};
use super::params::{HumanoidSpec, Pose};
use crate::character::{clips::{self as motion, qx, qy, qz, RigInfo}, CHARACTER_JOINTS};
use crate::character_mesh::Part;
use crate::transform::{add, length, matrix_mul, mul, quat_inverse, quat_mul, quat_rotate, quat_slerp,
    sub, transform_point, Matrix4, Quaternion, Vector3 as V};
use crate::{AnimationChannel, AnimationClip, AnimationPath, ClipOptions, Error, Keyframe, MorphKey,
    Operation, Result, RigOperation, RigState, Skeleton, Transform};
use makepad_csg_math::portable::PortableFloat;
use std::f64::consts::TAU;

pub(super) fn rig(form: &Form, points: &[V]) -> RigInfo {
    let (a, b, c) = (points[13], points[14], points[15]);
    RigInfo {
        rest: points[..CHARACTER_JOINTS.len()].to_vec(),
        parent: CHARACTER_JOINTS.iter().map(|j| j.1).collect(),
        u: form.u,
        hand_frame: [hand_frame(points[7], points[8], -1.), hand_frame(points[11], points[12], 1.)],
        hand_len: form.hand_len, palm_w: form.palm_width,
        leg_len: length(sub(c, b)) + length(sub(b, a)), hips_y: points[0][1],
        ankle_y: c[1], foot_fwd: c[2] - points[16][2], sh: points[6][1] + 0.045 * form.u,
        hh: form.head.k * 229., soles: Default::default(),
    }
}

/// Fit support to the visible outsole. Cut-away skin vertices underneath
/// a boot or a heel have no bearing on where the foot meets the ground.
pub(super) fn fit_soles(rig: &mut RigInfo, parts: &[Part]) {
    for part in parts {
        if !part.positions.iter().any(|p| p[1] < rig.ankle_y) { continue; }
        let mut used = vec![false; part.positions.len()];
        for &id in part.polys.iter().flat_map(|poly| &poly.vertices) {
            let i = id as usize;
            if std::mem::replace(&mut used[i], true) { continue; }
            let p = part.positions[i];
            if p[1] >= rig.ankle_y { continue; }
            let side = usize::from(p[0] > 0.);
            let j = 15 + side * 4;
            let weights = &part.weights[i];
            if weights.iter().any(|w| ![j, j + 1].contains(&(w.joint as usize))) { continue; }
            let flex = weights.iter().find(|w| w.joint as usize == j + 1).map_or(0., |w| w.weight);
            rig.soles[side].include(p, rig.rest[j], rig.rest[j + 1], flex);
        }
    }
}

pub(super) fn stances(spec: &HumanoidSpec, rig: &RigInfo) -> Vec<AnimationClip> {
    let b = spec.body.normalized();
    let space = (9.5 + 9. * b.fullness + 5. * b.muscle + 5. * b.upper_arms + 5. * b.chest - 5. * b.shoulders).clamp(8., 28.);
    Pose::STANCES.into_iter().map(|stance| {
        let name = format!("stance_{}", stance.name());
        motion::sample(&name, rig, 2., 0.5, true, &[], &|_, p| {
            let u = rig.u;
            match stance {
                Pose::A | Pose::Neutral | Pose::Rest => return,
                Pose::T => {
                    for side in 0..2 { p.arm(side, 0., 90., 0.); }
                }
                Pose::Relaxed => {
                    p.rot("hips", qy(2.4));
                    p.rot("spine", quat_mul(qz(-1.2), qx(-2.2)));
                    p.rot("chest", quat_mul(qy(-5.1), qz(-1.3)));
                    p.rot("shoulder_l", qz(2.));
                    p.rot("shoulder_r", qz(-3.7));
                    p.arm(0, -4., space + 0.7, 23.);
                    p.arm(1, -8., space + 4.5, 18.);
                    p.look(4., 1.1);
                }
                Pose::Contrapposto => {
                    p.shift([0.048 * u, -0.014 * u, 0.]);
                    p.rot("hips", quat_mul(qz(6.), qy(8.)));
                    p.rot("spine", quat_mul(qz(-7.8), qy(-10.)));
                    p.rot("chest", qz(-2.));
                    p.arm(0, -6.5, space + 2.4, 17.);
                    p.arm(1, 2., space + 1.5, 18.);
                    p.look(-7., -1.7);
                }
                Pose::Stride => {
                    p.shift([0., -0.058 * u, 0.]);
                    p.rot("hips", qy(-7.));
                    p.rot("spine", quat_mul(qy(13.), qx(-4.)));
                    p.arm(0, -24., space, 20.);
                    p.arm(1, 18., space, 29.);
                }
                Pose::Squat => {
                    p.shift([0., -0.319 * u, 0.136 * u]);
                    p.rot("hips", qx(-17.));
                    p.rot("spine", qx(-11.));
                    p.look(0., 25.);
                    for side in 0..2 { p.arm(side, 66., space + 5., 22.); }
                }
                Pose::Reach => {
                    p.rot("hips", qz(-4.));
                    p.rot("spine", qz(-8.));
                    p.rot("chest", qy(-13.));
                    p.arm(0, 159., 18., 9.);
                    p.arm(1, -6., space + 15., 11.);
                    p.look(17., 21.);
                }
            }
            for side in 0..2 {
                let s = if side == 0 { -1. } else { 1. };
                if matches!(stance, Pose::Relaxed | Pose::Contrapposto | Pose::Stride) || (stance == Pose::Reach && side == 1) {
                    let inward = 4.3 + 0.52 * space;
                    p.rot(if side == 0 { "lower_arm_l" } else { "lower_arm_r" }, qz(-s * inward));
                }
                let base = rig.rest[15 + side * 4];
                let (out, forward, lift, angle) = match stance {
                    Pose::Contrapposto if side == 0 => (0.057, 0.118, 0., 0.),
                    Pose::Stride if side == 0 => (0., 0.22, 0.009, 4.),
                    Pose::Stride => (0., -0.247, 0.044, -17.),
                    Pose::Squat => (0.089, 0.041, 0., 0.),
                    Pose::Reach => (0.053, s * 0.041, 0., 0.),
                    _ => (0., 0., 0., 0.),
                };
                p.plant_foot(side, add(base, mul([s * out, lift, -forward], u)), angle, -angle.min(0.), -s * 5.);
                if matches!(stance, Pose::Relaxed | Pose::Contrapposto) {
                    p.fingers(side, 0.397 - s * 0.047, 0.24, 0.32);
                } else if stance != Pose::T {
                    p.fingers(side, 0.235, 0.163, 0.29);
                }
            }
        })
    }).collect()
}

pub(super) fn fingertips(clip: &mut AnimationClip, skeleton: &Skeleton) {
    for (id, joint) in skeleton.joints.iter().enumerate().skip(CHARACTER_JOINTS.len()) {
        let Some((finger, side)) = joint.name.rsplit_once('_') else { continue; };
        let (source, strength) = match finger {
            "index_3" | "mhr_index_03" => ("index_2", 0.55),
            "middle_3" | "ring_3" | "little_3" | "mhr_middle_03" | "mhr_ring_03" | "mhr_pinky_03" => ("fingers_2", 0.56),
            "ring_1" | "little_1" | "mhr_ring_01" | "mhr_pinky_01" => ("fingers_1", 1.),
            "ring_2" | "little_2" | "mhr_ring_02" | "mhr_pinky_02" => ("fingers_2", 1.),
            _ => continue,
        };
        if !matches!(side, "l" | "r") || clip.channels.iter().any(|c| c.joint == id as u32 && c.path == AnimationPath::Rotation) {
            continue;
        }
        // The outer knuckles fall back from the middle finger. Give
        // them more reach on a cylindrical grip and soften the tips.
        let strength = if clip.name == "drive" {
            match finger {
                "ring_1" | "mhr_ring_01" => 0.91,
                "little_1" | "mhr_pinky_01" => 0.58,
                "little_2" | "mhr_pinky_02" => 0.86,
                _ if strength < 1. => 0.10,
                _ => strength,
            }
        } else { strength };
        let src = crate::character::j(&format!("{source}_{side}"));
        let Some(ch) = clip.channels.iter().find(|c| c.joint == src && c.path == AnimationPath::Rotation) else { continue; };
        let mut copy = ch.clone();
        copy.joint = id as u32;
        for key in &mut copy.keys {
            key.value = quat_slerp([0., 0., 0., 1.], key.value, strength);
        }
        clip.channels.push(copy);
    }
}

fn hair_motion(clip: &mut AnimationClip) {
    let (swing, beats) = match clip.name.as_str() {
        "idle" => (0.82, 2.), "walk" | "walk_back" => (3.4, 1.),
        "run" | "run_back" | "sprint" => (6., 1.),
        "jump" | "fall" | "land" | "swim" | "tread" | "wave" => (4.6, 1.),
        _ => return,
    };
    let duration = clip.duration();
    for joint in 42..=43 {
        let lag = (joint - 42) as f64;
        let keys = (0..=16).map(|i| {
            let t = i as f64 / 16.;
            let phase = TAU * t * beats - 0.65 * lag;
            let value = quat_mul(qx(-swing * (1. + 0.83 * (phase * 2.).psin())), qz(swing * phase.pcos()));
            Keyframe { time: t * duration, value }
        }).collect();
        clip.channels.push(AnimationChannel { joint, path: AnimationPath::Rotation, keys });
    }
}

/// Sample the existing face controllers in their authoring units. A
/// positive smile fades an authored frown, a negative one does the inverse.
/// The bones remain in the clip for sockets and native joint bindings.
fn face_tracks(spec: &HumanoidSpec, rig: &RigInfo, clip: &AnimationClip) -> ClipOptions {
    let [smile, frown, _, left, right, _, jaw] = spec.expressions.weights();
    let mut tracks = ClipOptions::default();
    let engage = |rest: f64, value: f64| {
        let value = value.clamp(-1., 1.);
        rest * (1. - value.abs()) + value.max(0.)
    };
    if clip.name == "idle" {
        let cycle = [(0., 0.), (1.13, 0.), (1.204, 1.), (1.239, 1.), (1.351, 0.),
            (3.26, 0.), (3.34, 1.), (3.381, 1.), (3.485, 0.), (4., 0.)];
        for (name, rest) in [("blink_l", left), ("blink_r", right)] {
            let keys = cycle.map(|(time, w)| MorphKey { time, weight: engage(rest, w) });
            tracks.morph_keys.insert(name.into(), keys.into());
        }
        return tracks;
    }
    let channel = |name, path| {
        let joint = crate::character::j(name);
        clip.channels.iter().find(|c| c.joint == joint && c.path == path)
    };
    for (joint, name, full, rest) in [
        ("lid_l", "blink_l", motion::LID_CLOSE, left), ("lid_r", "blink_r", motion::LID_CLOSE, right),
        ("jaw", "jaw_open", motion::JAW_OPEN, jaw),
    ] {
        let Some(ch) = channel(joint, AnimationPath::Rotation) else { continue; };
        let keys = ch.keys.iter().map(|k| {
            let degrees = 2. * k.value[0].patan2(k.value[3]).to_degrees();
            MorphKey { time: k.time, weight: engage(rest, degrees / full) }
        }).collect();
        tracks.morph_keys.insert(name.into(), keys);
    }
    if let Some(ch) = channel("mouth_l", AnimationPath::Translation) {
        let i = ch.joint as usize;
        let y = rig.rest[i][1] - rig.rest[rig.parent[i].unwrap_or(0)][1];
        for (name, sign, rest) in [("smile", 1., smile), ("frown", -1., frown)] {
            let keys = ch.keys.iter().map(|k| {
                let rise = sign * (k.value[1] - y) / (motion::SMILE_RISE * rig.hh);
                MorphKey { time: k.time, weight: engage(rest, rise) }
            }).collect();
            tracks.morph_keys.insert(name.into(), keys);
        }
    }
    tracks
}

/// Find the smallest outward shoulder rotation that puts the whole hand
/// beyond a support plane of the moving folds. The points are in shoulder
/// space, mirrored so that +X is outward on both sides.
fn carrying_angle(skirt: &[V], hand: &[V], margin: f64) -> f64 {
    let mut best = f64::INFINITY;
    for rise in [0., 0.22, 0.43, 0.68] {
        for depth in [0., -0.3, 0.3, -0.67, 0.67, -1.32, 1.32] {
            let plane = skirt.iter().map(|p| p[0] + rise * p[1] + depth * p[2])
                .fold(f64::NEG_INFINITY, f64::max) + margin * length([1., rise, depth]);
            let mut turn = 0f64;
            for &[x, y, z] in hand {
                // A cos(angle) + B sin(angle) >= C. Use the smaller
                // half-angle root, avoiding cancellation for a light touch.
                let a = x + rise * y;
                let c = plane - depth * z;
                if a >= c { continue; }
                let b = rise * x - y;
                let disc = b * b + (a - c) * (a + c);
                if b <= 0. || disc < 0. { turn = f64::INFINITY; break; }
                turn = turn.max((c - a) / (b + disc.sqrt()));
                if turn >= best { break; }
            }
            if turn == 0. { return 0.; }
            best = best.min(turn);
        }
    }
    if best.is_finite() { 2. * best.patan2(1.).to_degrees() } else { 0. }
}

/// Fit the carrying angle once per side and clip. Keeping it constant
/// through a walk cycle preserves the authored swing and loop closure.
pub(super) fn fit_hands(clip: &mut AnimationClip, skeleton: &Skeleton, parts: &[Part], u: f64) -> Result<()> {
    if !matches!(clip.name.as_str(), "stance_relaxed" | "stance_contrapposto" | "stance_stride"
        | "idle" | "chat" | "lean" | "wave" | "walk" | "walk_back" | "walk_fwd" | "backdash") { return Ok(()); }
    let Some(skirt) = parts.iter().find(|p| p.name == "pleated_skirt" || p.name == "pencil_skirt")
        else { return Ok(()) };
    let body = &parts[0];
    let bind = skeleton.global_translations()?;
    let hands = [8usize, 12].map(|wrist| {
        let sign = bind[wrist][0].signum();
        let edge = bind[wrist][0].abs() - 0.038 * u;
        body.positions.iter().enumerate().filter_map(|(i, p)| (sign * p[0] > edge).then_some(i)).collect::<Vec<_>>()
    });
    let arms = [6usize, 10];
    let arm = |channel: &AnimationChannel, joint: usize|
        channel.joint as usize == joint && channel.path == AnimationPath::Rotation;
    let Some(keys) = clip.channels.iter().find(|c| arms.iter().any(|&j| arm(c, j))).map(|c| &c.keys)
        else { return Ok(()) };
    let stance = clip.name.starts_with("stance_");
    // Breathing about a held stance also turns the chest slightly.
    let margin = if stance { 0.008 } else { 0.004 } * u;
    let count = if stance { 1 } else { keys.len().saturating_sub(1) };
    let mut angles = [0f64; 2];
    let mut folds = Vec::with_capacity(skirt.positions.len());
    let mut cloth = Vec::with_capacity(skirt.positions.len());
    let mut hand = Vec::with_capacity(hands[0].len().max(hands[1].len()));
    for key in keys.iter().take(count) {
        crate::mesh::pace();
        let local = RigState::default().sample_clip(skeleton, clip, key.time)?;
        let (world, rotations) = crate::rig_control::globals(skeleton, &local)?;
        folds.clear();
        folds.extend((0..skirt.positions.len()).map(|i| skirt.posed(i, &bind, &world)));
        for (side, joint) in arms.into_iter().enumerate() {
            let Some(parent) = skeleton.joints[joint].parent else { continue };
            let origin = transform_point(world[joint], [0.; 3]);
            let inverse = quat_inverse(rotations[parent as usize]);
            let shoulder = |p| {
                let [x, y, z] = quat_rotate(inverse, sub(p, origin));
                [if side == 0 { -x } else { x }, y, z]
            };
            cloth.clear();
            cloth.extend(folds.iter().copied().map(shoulder));
            hand.clear();
            hand.extend(hands[side].iter().map(|&i| shoulder(body.posed(i, &bind, &world))));
            angles[side] = angles[side].max(carrying_angle(&cloth, &hand, margin));
        }
    }
    for (side, joint) in arms.into_iter().enumerate() {
        if angles[side] == 0. { continue; }
        let Some(channel) = clip.channels.iter_mut().find(|c| arm(c, joint)) else { continue };
        let delta = qz(if side == 0 { -angles[side] } else { angles[side] });
        for key in &mut channel.keys { key.value = quat_mul(delta, key.value); }
    }
    Ok(())
}

/// Fit to the dressed contact surface once at clip construction. The
/// steering wheel and heels stay fixed when the seat takes the load.
pub(super) fn support_fit(clip: &AnimationClip, rig: &RigInfo, skeleton: &Skeleton, parts: &[Part]) -> Result<motion::SupportFit> {
    use makepad_csg_math::dvec3;
    use makepad_csg_mesh::{bvh::Bvh, TriMesh};

    let local = RigState::default().sample_clip(skeleton, clip, 0.)?;
    let (world, _) = crate::rig_control::globals(skeleton, &local)?;
    let bind = skeleton.global_translations()?;
    let u = rig.u;
    let mut bottom = f64::INFINITY;
    let mut support = TriMesh::new();
    let sit = clip.name == "sit";
    let folded = clip.name == "lean";
    for part in parts {
        // A folded hand rests on the opposite cuff. For a seated pose
        // include the gluteal fold and the panels covering the thighs.
        let mut ids = Vec::with_capacity(part.positions.len());
        for (i, p) in part.positions.iter().enumerate() {
            let include = if folded { p[0] < bind[7][0] }
                else { p[1] >= bind[14][1] - 0.06 * u && p[1] <= bind[0][1] + 0.16 * u
                    && part.weights[i].iter().any(|w| matches!(w.joint, 0 | 13 | 14 | 17 | 18)) };
            if !include { ids.push(None); continue; }
            let [x, y, z] = part.posed(i, &bind, &world);
            if !folded && x.abs() < 0.20 * u && z > -0.17 * u && z < 0.20 * u { bottom = bottom.min(y); }
            ids.push((folded || sit && z < -0.04 * u).then(|| support.add_vertex(dvec3(x, y, z))));
        }
        if !sit && !folded { continue; }
        for poly in &part.polys {
            let v = &poly.vertices;
            let Some(a) = ids[v[0] as usize] else { continue; };
            for e in v[1..].windows(2) {
                if let (Some(b), Some(c)) = (ids[e[0] as usize], ids[e[1] as usize]) { support.add_triangle(a, b, c); }
            }
        }
    }
    let mut fit = motion::SupportFit::default();
    if bottom.is_finite() { fit.rise = motion::seat_height(rig) - bottom; }
    if support.triangle_count() == 0 { return Ok(fit); }
    let surface = Bvh::build(&support);
    let body = &parts[0];
    let start = 0.09 * u;
    let normal = if folded { motion::WRIST_NORMAL } else { [0., 1., 0.] };
    let ray = dvec3(-normal[0], -normal[1], -normal[2]);
    let mut gap = [f64::INFINITY; 2];
    for (i, p) in body.positions.iter().enumerate() {
        let side = usize::from(p[0] > 0.);
        if p[0].abs() < bind[8 + side * 4][0].abs() - 0.018 * u { continue; }
        if folded && side == 0 { continue; }
        let [x, y, z] = add(body.posed(i, &bind, &world), mul(normal, start));
        if let Some((dist, _)) = surface.ray(dvec3(x, y, z), ray, 0.26 * u, None) {
            gap[side] = gap[side].min(dist - start);
        }
    }
    fit.wrist = gap.map(|d| if d.is_finite() { 0.003 * u - d } else { 0. });
    Ok(fit)
}

pub(super) fn operations(spec: &HumanoidSpec, rig: &RigInfo, skeleton: &Skeleton,
    mut poses: Vec<AnimationClip>, parts: &[Part], character: Option<&crate::character::CharacterSpec>) -> Result<Vec<Operation>> {
    for pose in &mut poses { fit_hands(pose, skeleton, parts, rig.u)?; }
    let mut out = Vec::new();
    let fighter = if spec.fighter { motion::FIGHT_CLIP_NAMES } else { &[] };
    let actions = ["strafe", "aim", "fire", "hit"];
    let names = match character {
        Some(sp) => sp.clip_names(),
        None => motion::CLIP_NAMES.iter().chain(motion::TRAVERSE_CLIP_NAMES).chain(&actions).chain(fighter).copied().collect(),
    };
    for name in names {
        crate::mesh::pace();
        let mut clip = motion::clip(name, rig).ok_or(Error::Invalid(
            if character.is_some() { "unknown character clip" } else { "unknown humanoid clip" }))?;
        if name == "idle" && spec.pose != Pose::Neutral {
            let pose = if spec.pose == Pose::Rest { Pose::A } else { spec.pose };
            let name = format!("stance_{}", pose.name());
            let baseline = poses.iter().find(|p| p.name == name).ok_or(Error::Invalid("missing humanoid stance"))?;
            // Breathe about the authored stance. Counterbalance the chest
            // with the neck and let the gaze drift, keeping feet planted.
            clip.channels = baseline.channels.clone();
            for c in &mut clip.channels { for k in &mut c.keys { k.time *= 2.; } }
            for joint in [2, 3, 4, 22, 23] {
                let base = clip.channels.iter().find(|c| c.joint == joint && c.path == AnimationPath::Rotation)
                    .map_or([0., 0., 0., 1.], |c| c.keys[0].value);
                clip.channels.retain(|c| c.joint != joint || c.path != AnimationPath::Rotation);
                let keys = (0..=32).map(|k| {
                    let time = k as f64 / 8.;
                    let phase = time * TAU / 4.;
                    let turn = match joint {
                        2 => quat_mul(qx(0.91 * phase.psin()), qz(0.37 * phase.pcos())),
                        3 => quat_mul(qx(-0.47 * phase.psin()), qy(0.83 * phase.pcos())),
                        4 => quat_mul(qx(-0.32 * (phase * 2.).psin()), qy(1.34 * (phase + 0.45).pcos())),
                        _ => motion::eye_turn(time),
                    };
                    Keyframe { time, value: quat_mul(base, turn) }
                }).collect();
                clip.channels.push(AnimationChannel { joint, path: AnimationPath::Rotation, keys });
            }
        } else {
            fingertips(&mut clip, skeleton);
            if matches!(name, "sit" | "drive" | "lean") {
                let mut fit = support_fit(&clip, rig, skeleton, parts)?;
                // With heels constrained, a change in hip height also
                // rotates the loaded thigh. Measure its vertical response.
                if fit.rise.abs() > 0.001 * rig.u {
                    let trial = motion::supported(name, rig, fit);
                    let residual = support_fit(&trial, rig, skeleton, parts)?.rise;
                    let response = 1. - residual / fit.rise;
                    if response > 0.25 { fit.rise /= response; }
                }
                clip = motion::supported(name, rig, fit);
                fingertips(&mut clip, skeleton);
            }
            fit_hands(&mut clip, skeleton, parts, rig.u)?;
        }
        if spec.hair.style != "bald" { hair_motion(&mut clip); }
        let options = face_tracks(spec, rig, &clip);
        out.push(Operation::SetClip { clip });
        if !options.morph_keys.is_empty() {
            out.push(Operation::Rig(RigOperation::ClipOptions { name: name.to_string(), options }));
        }
    }
    if character.is_none() { out.extend(poses.into_iter().map(|clip| Operation::SetClip { clip })); }
    Ok(out)
}

pub(super) fn bake_stance(
    skeleton: &mut Skeleton, clip: &AnimationClip, time: f64, parts: &mut [Part], corrections: Option<&[V]>,
) -> Result<(Vec<Matrix4>, Vec<Quaternion>)> {
    let local = RigState::default().sample_clip(skeleton, clip, time)?;
    let (mut world, rotations) = crate::rig_control::globals(skeleton, &local)?;
    let bind = skeleton.global_translations()?;
    let mut matrices = Vec::new();
    for (frame, origin) in world.iter().zip(bind) {
        let inv = Transform { translation: mul(origin, -1.), ..Default::default() }.matrix()?;
        matrices.push(matrix_mul(*frame, inv));
    }
    let mut floor = f64::INFINITY;
    for (index, part) in parts.iter_mut().enumerate() {
        for (p, weights) in part.positions.iter_mut().zip(&part.weights) {
            *p = weights.iter().fold([0.; 3], |q, w| add(q, mul(transform_point(matrices[w.joint as usize], *p), w.weight)));
        }
        if index == 0 {
            if let Some(offsets) = corrections {
                for (p, &d) in part.positions.iter_mut().zip(offsets) { *p = add(*p, d); }
            }
        }
        for poly in &part.polys {
            for &id in &poly.vertices { floor = floor.min(part.positions[id as usize][1]); }
        }
    }
    for frame in &mut world { frame[1][3] -= floor; }
    for (i, joint) in skeleton.joints.iter_mut().enumerate() {
        let p = |i: usize| transform_point(world[i], [0.; 3]);
        joint.translation = joint.parent.map_or_else(|| p(i), |parent| sub(p(i), p(parent as usize)));
    }
    for part in parts { for p in &mut part.positions { p[1] -= floor; } }
    Ok((matrices, rotations))
}
