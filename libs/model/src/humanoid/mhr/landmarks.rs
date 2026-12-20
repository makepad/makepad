// Based on Humanoit by Avetis Zakharyan (MIT) and Momentum Human Rig v1.2.2 by Meta Platforms, Inc. (Apache-2.0).
//! Bind-space landmarks index welded positions in every evaluated sample.
#![forbid(unsafe_code)]

use crate::mesh;

#[derive(Clone, Debug)]
pub struct SideLandmarks {
    pub eye_inner: usize, pub eye_outer: usize, pub eye_upper: usize, pub eye_lower: usize,
    pub brow: usize, pub mouth: usize, pub shoulder: usize, pub elbow: usize, pub wrist: usize,
    pub knee: usize, pub ankle_inner: usize, pub ankle_outer: usize, pub heel: usize, pub arch: usize,
    /// Medial to lateral, starting with the big toe.
    pub toes: [usize; 5],
    /// Thumb, index, middle, ring and little finger.
    pub fingertips: [usize; 5],
}

#[derive(Clone, Debug)]
pub struct Landmarks {
    pub crown: usize, pub chin: usize, pub nose: usize, pub upper_lip: usize, pub lower_lip: usize,
    pub sternum: usize, pub navel: usize, pub left: SideLandmarks, pub right: SideLandmarks,
    pub(super) occiput: usize, pub(super) nape: usize,
}

impl Landmarks {
    pub(super) fn new(base: &[[f32; 3]]) -> Self {
        let choose = |x: f64, y: f64, z: f64| {
            mesh::pace();
            let mut distance = f64::INFINITY;
            let mut hit = 0;
            for (i, p) in base.iter().enumerate() {
                let dy = p[1] as f64 - y;
                if dy * dy >= distance { continue; }
                let dx = p[0] as f64 - x;
                let dz = p[2] as f64 - z;
                let d = dx * dx + dy * dy + dz * dz;
                if d < distance { distance = d; hit = i; }
            }
            hit
        };
        let side = |sign: f64| {
            let at = |x: f64, y, z| choose(sign * x, y, z);
            SideLandmarks {
                eye_inner: at(1.84, 162.17, 11.74), eye_outer: at(4.6, 162.25, 11.12),
                eye_upper: at(3.23, 162.74, 12.12), eye_lower: at(3.22, 161.88, 12.02),
                brow: at(3.36, 164.27, 12.8), mouth: at(2.45, 155.71, 12.95),
                shoulder: at(20., 146., -3.), elbow: at(36.5, 120.3, -6.), wrist: at(54., 110., 10.5),
                knee: at(13.2, 49.7, 2.35), ankle_inner: at(14.8, 7.7, -6.45), ankle_outer: at(21.6, 7.3, -6.53),
                heel: at(18., 1., -11.8), arch: at(15.39, 2.13, 1.9),
                toes: [at(17.69, 1.24, 12.9), at(19.73, 1., 12.57), at(21.14, 0.94, 11.89),
                    at(22.64, 0.84, 10.66), at(23.95, 0.87, 9.03)],
                fingertips: [at(52.3, 106.6, 25.39), at(63., 102.98, 24.48), at(65., 101.68, 22.82),
                    at(64.74, 100.63, 19.67), at(63.24, 100.78, 16.76)],
            }
        };
        Self {
            crown: choose(0., 173., 2.), chin: choose(0., 150.45, 12.9),
            nose: choose(0., 159.1, 15.7), upper_lip: choose(0., 155.9, 14.3),
            lower_lip: choose(0., 155.24, 14.2), sternum: choose(0., 132., 13.),
            navel: choose(0., 105., 17.), left: side(1.), right: side(-1.),
            occiput: choose(0., 160., -7.5), nape: choose(0., 149., -6.5),
        }
    }
}
