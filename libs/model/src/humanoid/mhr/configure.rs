// Based on Humanoit by Avetis Zakharyan (MIT) and Momentum Human Rig v1.2.2 by Meta Platforms, Inc. (Apache-2.0).
//! Humanoit authoring controls to MHR shape coefficients and rig coordinates.
#![forbid(unsafe_code)]

use super::{BodySpec, Pose, IDENTITY, PARAMETERS};

#[derive(Clone, Debug, PartialEq)]
pub struct Coefficients {
    pub identity: [f32; IDENTITY],
    pub parameters: [f32; PARAMETERS],
}

/// Clamp authoring controls and evaluate Humanoit's native parameter mapping.
/// Cross-section controls are applied separately to the reconstructed surface.
pub fn configure(body: &BodySpec, pose: Pose) -> Coefficients {
    normalized(&body.normalized(), pose)
}

// MHR direction-matched angles, radians. Each arm or leg occupies nine
// contiguous parameters. Both sides use the same local handedness.
const A: [f32; 9] = [0.01865, 0.06211, 0.03168, -0.23446, -0.21462, -0.38643, 0.00649, 0.00769, -0.01522];
const T: [f32; 9] = [0.13135, 0.14582, 0.18932, 0.74389, 0.11519, -0.5, -0.1265, 0.02764, -0.14363];
const RELAXED: [f32; 9] = [0.01915, 0.19687, 0.43126, -0.43834, -0.41212, -0.2785, -0.45786, 0.02934, 0.02574];
const REACH: [f32; 9] = [0.42698, 0.13205, 0.48095, 1.19065, 1.85525, -0.35805, 1., 0.10359, 0.15046];
const FORWARD: [f32; 9] = [0.16774, 0.01126, -0.21785, -0.73834, 0.55359, 0.58084, 1., -0.03775, -0.03546];
const BACKWARD: [f32; 9] = [0., 0.19313, 0.55689, -0.10699, -0.94713, 0.17557, -0.36405, 0.06477, -0.14122];
const SQUAT: [f32; 9] = [0.13092, 0.09787, -0.49729, -0.36854, 1.10288, 0.13321, 0.98195, -0.00036, 0.11071];

const NARROW: [f32; 9] = [0.06701, 0.09557, -0.07595, 0.0252, 0.00926, 0.04848, -0.09749, 0., 0.00032];
const SIDE: [f32; 9] = [0.27906, -0.00364, -0.11525, 0., -0.32976, 0.12108, 0.01001, 0., 0.00045];
const LOW: [f32; 9] = [-0.19892, -0.14646, -0.96961, 1.2278, 0.21874, -0.22694, -0.1387, 0., 0.00023];
const AHEAD: [f32; 9] = [0.0628, 0.11229, -0.57685, 0.17501, -0.04909, 0.39674, -0.08401, 0., 0.00106];
const BEHIND: [f32; 9] = [0.01562, 0.04031, 0.20012, 0.53074, -0.06408, -0.72672, 0.00425, 0., 0.00004];
const SOFT: [f32; 9] = [0.40619, 0.08675, -0.27656, 0.36136, -0.60483, -0.01882, 0.09587, 0., 0.00017];

pub(super) fn normalized(u: &BodySpec, pose: Pose) -> Coefficients {
    let (frame, fullness, muscle) = (u.frame, u.fullness, u.muscle);
    let mut id = [0.; IDENTITY];
    let mut p = [0.; PARAMETERS];
    id[0] = (fullness * if fullness < 0. { 2.48 } else { 1.87 } - 0.2 * muscle - 0.1) as f32;
    id[1] = (-1.74 * frame - 0.39 * muscle + 0.27 * u.hips) as f32;
    id[2] = (-0.64 * muscle + 0.39 * u.depth + 0.27 * u.bust) as f32;
    id[3] = (-0.46 * u.seat - 0.32 * muscle) as f32;
    id[4] = (0.68 * frame - 0.46 * u.bust + 0.36 * u.waist) as f32;
    id[5] = (0.49 * muscle - 0.28 * u.depth) as f32;
    id[6] = (-0.71 * muscle - 0.48 * u.upper_arms) as f32;
    id[7] = (0.29 * u.calves - 0.19 * fullness) as f32;
    id[8] = (0.39 * u.knees + 0.28 * u.thighs) as f32;
    id[9] = (0.55 * u.calves + 0.19 * muscle) as f32;
    id[10] = (0.41 * u.thighs) as f32;
    id[11] = (0.36 * muscle) as f32;
    id[12] = (0.21 * u.seat) as f32;
    id[20] = (0.8 * frame + 0.25 * fullness + 0.16 * muscle) as f32;
    id[21] = (-0.25 * frame - 0.14 * fullness) as f32;
    id[22] = (-0.21 * frame) as f32;
    id[23] = (0.3 * frame) as f32;
    id[24] = (0.31 * fullness) as f32;
    id[40] = u.hand_size as f32;

    p[139] = (0.74 * u.torso_length - 0.12 * u.leg_length + 0.06 * frame) as f32;
    p[140] = (0.225 * u.neck_length - 0.033 * muscle) as f32;
    let ribs = (fullness + 0.24 + 0.54 * u.chest + 0.25 * muscle + 0.21 * u.upper_arms).clamp(0., 1.);
    p[141] = (0.275 * u.shoulders + 0.151 * frame + 0.032 * muscle
        + 0.162 * ribs * (-u.shoulders - 0.29).max(0.)) as f32;
    p[142] = (0.392 * u.arm_length + 0.025 * frame) as f32;
    p[143] = (0.356 * u.arm_length + 0.016 * frame) as f32;
    p[144] = (0.18 * u.hand_size + 0.022 * frame) as f32;
    p[145] = p[144];
    p[146] = (0.14 * u.hips - 0.041 * frame) as f32;
    p[149] = (0.52 * u.leg_length + 0.317 * u.thigh_length) as f32;
    p[150] = (0.588 * u.leg_length - 0.369 * u.thigh_length) as f32;
    p[153] = (-0.147 * u.foot_length) as f32;
    p[152] = (0.931 * p[153] as f64 - 0.049 * u.leg_length) as f32;

    // Abduction is an articulation, so a change of stance keeps bone lengths.
    let narrow = (-0.2 - u.shoulders).max(0.) * (2.7 * (fullness + 0.53 + 0.14 * muscle)).clamp(0., 1.);
    let cushion = (0.176 + 0.24 * (muscle - 0.25).max(0.)) * narrow
        + 0.074 * u.waist.max(0.) + 0.071 * (0.32 + fullness).max(0.) * (-u.chest).max(0.);
    let room = (0.157 + 0.235 * fullness + 0.096 * muscle + 0.09 * u.upper_arms + 0.082 * u.chest
        + 0.178 * (u.chest - 0.1).max(0.) - 0.103 * u.shoulders - 0.023 * frame
        + (muscle - 0.7).max(0.) * 0.22 + cushion).clamp(0.068, 0.625);
    let a = (A, (0.84 * (room - 0.145)).max(0.));
    let relaxed = (RELAXED, room);
    let squat = (SQUAT, ((room - 0.148) * 1.37).max(0.));
    let (right, left, right_leg, left_leg) = match pose {
        Pose::T => ((T, 0.), (T, 0.), NARROW, NARROW),
        Pose::Relaxed => (relaxed, relaxed, NARROW, NARROW),
        Pose::Contrapposto => {
            p[5] = -0.025;
            p[9] = 0.042;
            p[7] = 0.053;
            p[27] = -0.09;
            (relaxed, a, NARROW, SOFT)
        }
        Pose::Stride => {
            p[7] = -0.15;
            p[13] = -0.06;
            p[27] = 0.18;
            ((FORWARD, room + 0.058), (BACKWARD, room + 0.006), BEHIND, AHEAD)
        }
        Pose::Squat => {
            p[11] = 0.27;
            p[17] = 0.14;
            p[26] = -0.26;
            p[29] = -0.12;
            (squat, squat, LOW, LOW)
        }
        Pose::Reach => {
            p[7] = 0.16;
            p[9] = -0.08;
            p[29] = -0.24;
            (a, (REACH, 0.), NARROW, SIDE)
        }
        Pose::A | Pose::Neutral | Pose::Rest => (a, a, NARROW, NARROW),
    };
    for (start, (angles, opening)) in [(31, right), (41, left)] {
        p[start..start + 9].copy_from_slice(&angles);
        p[start + 3] = (p[start + 3] as f64 + opening) as f32;
    }
    p[50..59].copy_from_slice(&right_leg);
    p[59..68].copy_from_slice(&left_leg);
    if matches!(pose, Pose::Stride) {
        p[55] = (p[55] as f64 + 0.47) as f32;
        p[58] = -0.48;
    }
    let spread = if matches!(pose, Pose::Squat) {
        p[55] = (p[55] as f64 - 0.016) as f32;
        p[64] = (p[64] as f64 - 0.016) as f32;
        ((fullness + 0.1) * 0.045 + 0.083 * u.thighs - 0.052 * u.hips).max(0.)
    } else {
        let inner = (-u.hips - 0.28).max(0.) * (fullness + 0.15).max(0.) * (0.285 + 0.055 * u.thighs);
        (0.01 + (fullness + 0.38) * 0.064 + u.thighs * 0.082 + muscle * 0.025 + u.hips * 0.008 + inner).max(-0.03)
    };
    for hip in [51, 60] {
        p[hip] = (p[hip] as f64 - spread) as f32;
        p[hip + 5] = (p[hip + 5] as f64 + spread) as f32;
    }
    if matches!(pose, Pose::Relaxed | Pose::Contrapposto | Pose::Stride) {
        for base in [79, 106] {
            for digit in 0..4 {
                let i = base + digit * 3;
                p[i] = (0.08 + digit as f64 * 0.025) as f32;
                p[i + 1] = (0.14 + digit as f64 * 0.03) as f32;
                p[i + 2] = 0.075;
            }
        }
    }
    Coefficients { identity: id, parameters: p }
}
