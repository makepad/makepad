// Based on Humanoit by Avetis Zakharyan (MIT) and Momentum Human Rig v1.2.2 by Meta Platforms, Inc. (Apache-2.0).
//! FMR1 body evaluation. The archive is immutable and shareable between workers.
//! All deformation operates on welded vertices in native centimetres. The public
//! result is in Makepad metres, Y up, facing -Z. UV seams belong to corners.
#![forbid(unsafe_code)]

mod archive;
mod configure;
mod face;
mod landmarks;
mod retarget;
mod shape;

use super::params::{BodySpec, Pose};
use crate::transform::{add, mul, quat_mul, quat_normalize, quat_rotate, transform_point, Transform};
use crate::{mesh, Error, Result};
use makepad_csg_math::portable::PortableFloat;
use std::borrow::Cow;

pub use configure::{configure, Coefficients};
pub use landmarks::{Landmarks, SideLandmarks};
pub(super) use retarget::Prepared;
pub use shape::Regions;

const JOINTS: usize = 127;
const PARAMETERS: usize = 204;
const IDENTITY: usize = 45;
const EXPRESSION: usize = 72;
const FEATURES: usize = (JOINTS - 2) * 6;
const CORRECTIVES: usize = 3000;

struct JointDef {
    name: String,
    parent: Option<usize>,
    offset: [f64; 3],
    pre_rotation: [f64; 4],
    inverse: Transform,
}

struct Binding {
    joints: [u8; 8],
    weights: [f32; 8],
}

impl Binding {
    /// Ordered influences. A zero terminates a region mask, whereas
    /// the native deformation ignores the tail starting at 1e-5.
    fn influences(&self, cutoff: f32) -> impl Iterator<Item = (u8, f32)> + '_ {
        self.joints.iter().copied().zip(self.weights.iter().copied()).take_while(move |&(_, w)| w > cutoff)
    }
}

/// A sparse map from model controls to local coordinates, or from the
/// six rotation features per non-root bone to pose corrective activations.
struct Sparse(Vec<(u16, u16, f32)>);

impl Sparse {
    fn apply(&self, input: &[f64], output: &mut [f64]) {
        for &(row, col, factor) in &self.0 {
            output[row as usize] += input[col as usize] * factor as f64;
        }
    }
}

struct Basis {
    scales: Vec<f32>,
    offsets: Vec<u32>,
    ranges: Vec<u32>,
    starts: Vec<usize>,
    values: Vec<i16>,
}

impl Basis {
    /// Runs index individual XYZ components. A row can span several disjoint
    /// runs, with one continuous stream of signed coefficients for all rows.
    fn apply(&self, start: usize, coefficients: impl Iterator<Item = f64>, positions: &mut [f32]) {
        for (row, c) in (start..).zip(coefficients) {
            if c == 0. { continue; }
            if row % 32 == 0 { mesh::pace(); }
            let scale = c * self.scales[row] as f64;
            let mut cursor = self.starts[row];
            let runs = &self.ranges[self.offsets[row] as usize..self.offsets[row + 1] as usize];
            for range in runs.chunks_exact(2) {
                for p in &mut positions[range[0] as usize..range[1] as usize] {
                    *p = (*p as f64 + self.values[cursor] as f64 * scale) as f32;
                    cursor += 1;
                }
            }
        }
    }
}

/// Host-owned installation shared across programs. Each revision decodes on
/// first worker use. The VM only clones the handle or reads its revision.
#[derive(Clone, Debug)]
pub struct LocalArchive(std::sync::Arc<LocalSource>);

#[derive(Debug)]
struct LocalSource {
    path: String,
    revision: (u64, u64),
    decoded: std::sync::OnceLock<Result<Archive>>,
}

impl LocalArchive {
    pub fn new(path: String, revision: (u64, u64)) -> Self {
        Self(std::sync::Arc::new(LocalSource {
            path, revision, decoded: std::sync::OnceLock::new(),
        }))
    }
    pub fn revision(&self) -> (u64, u64) { self.0.revision }
    pub(super) fn get(&self) -> Result<&Archive> {
        self.0.decoded.get_or_init(|| Archive::read_file(&self.0.path)).as_ref().map_err(Clone::clone)
    }
}

impl Archive {
    pub(super) fn read_file(path: &str) -> Result<Self> {
        let bytes = std::fs::read(path).map_err(|_| Error::Invalid("cannot read the local Momentum archive"))?;
        Self::from_gzip(&bytes)
    }
}

/// Validated MHR v1.2.2 source. No mutable scratch or editor state is cached
/// here. Samples, expressions and pose coefficients belong to the caller.
pub struct Archive {
    joints: Vec<JointDef>,
    parameter_names: Vec<String>,
    parameters: Sparse,
    network: Sparse,
    shapes: Basis,
    pose: Basis,
    base: Vec<[f32; 3]>,
    bindings: Vec<Binding>,
    triangles: Vec<[u32; 3]>,
    wedges: Vec<[u32; 3]>,
    uv: Vec<[f64; 2]>,
    anatomy: shape::Anatomy,
    landmarks: Landmarks,
}

impl std::fmt::Debug for Archive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Archive")
            .field("joints", &self.joints.len()).field("vertices", &self.base.len())
            .field("triangles", &self.triangles.len()).finish_non_exhaustive()
    }
}

/// Global transforms retain the native joint order and scale. The surface
/// contains one point per welded vertex, with all eight influences evaluated.
#[derive(Clone, Debug)]
pub struct Evaluation {
    pub positions: Vec<[f64; 3]>,
    pub joints: Vec<Transform>,
}

struct Frame {
    positions: Vec<[f32; 3]>,
    joints: Vec<Transform>,
}

impl Frame {
    fn floor(&self) -> f64 {
        self.positions.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min) as f64
    }

    fn finish(mut self, scale: f64, floor: f64) -> Evaluation {
        // The native left side is +X and forward is +Z. This half-turn
        // preserves handedness and therefore the archive's triangle winding.
        let point = |[x, y, z]: [f64; 3]| [-x * scale, (y - floor) * scale, -z * scale];
        for joint in &mut self.joints {
            joint.translation = point(joint.translation);
            let [x, y, z, w] = joint.rotation;
            joint.rotation = [-x, y, -z, w];
        }
        let positions = self.positions.into_iter().map(|p| point(p.map(f64::from))).collect();
        Evaluation { positions, joints: self.joints }
    }
}

impl Archive {
    pub fn joint_names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.joints.iter().map(|j| j.name.as_str())
    }

    pub fn parameter_names(&self) -> &[String] { &self.parameter_names }

    /// The masks correspond to welded vertices, in the same order as `Evaluation::positions`.
    pub fn regions(&self) -> &[Regions] { &self.anatomy.regions }

    pub fn landmarks(&self) -> &Landmarks { &self.landmarks }

    /// Native control evaluation without the fitted-body layer. Coefficients 0..45
    /// of the shape basis are identity, 45..117 are expression. Raw samples keep
    /// the authored height and root translation.
    pub fn evaluate_raw(
        &self, identity: &[f32; IDENTITY], parameters: &[f32; PARAMETERS],
        expressions: Option<&[f32; EXPRESSION]>, correctives: bool,
    ) -> Result<Evaluation> {
        if identity.iter().chain(parameters).chain(expressions.into_iter().flatten()).any(|x| !x.is_finite()) {
            return Err(Error::Invalid("non-finite MHR coefficient"));
        }
        let shape = self.blend(identity, expressions);
        let frame = self.frame(&shape, parameters, 1., correctives)?;
        Ok(frame.finish(0.01, 0.))
    }

    /// A fitted sample, including the native pose correctives, crease fairing
    /// and ground contact. The A-pose determines the scale for every stance.
    pub fn evaluate(&self, body: &BodySpec, pose: Pose) -> Result<Evaluation> {
        let fit = self.fit(body)?;
        if matches!(pose, Pose::A | Pose::Neutral | Pose::Rest) { return Ok(fit.rest); }
        Ok(fit.sample(pose)?.into_owned())
    }

    fn blend(&self, identity: &[f32; IDENTITY], expressions: Option<&[f32; EXPRESSION]>) -> Vec<f32> {
        let mut shape = self.base.iter().flatten().copied().collect::<Vec<_>>();
        self.shapes.apply(0, identity.iter().copied().map(f64::from), &mut shape);
        if let Some(face) = expressions {
            self.shapes.apply(IDENTITY, face.iter().copied().map(f64::from), &mut shape);
        }
        shape
    }

    fn state(&self, params: &[f32; PARAMETERS], head_scale: f64, mut features: Option<&mut [f64]>) -> Result<Vec<Transform>> {
        let mut local = [0.; JOINTS * 7];
        self.parameters.apply(&params.map(f64::from), &mut local);
        let mut world = Vec::<Transform>::with_capacity(JOINTS);
        for (i, def) in self.joints.iter().enumerate() {
            let v = &local[i * 7..][..7];
            let mut translation = add(def.offset, [v[0], v[1], v[2]]);
            let (sx, cx) = (0.5 * v[3]).psin_cos();
            let (sy, cy) = (0.5 * v[4]).psin_cos();
            let (sz, cz) = (0.5 * v[5]).psin_cos();
            let euler = [
                sx * cy * cz - cx * sy * sz, cx * sy * cz + sx * cy * sz,
                cx * cy * sz - sx * sy * cz, cx * cy * cz + sx * sy * sz,
            ];
            let mut rotation = quat_normalize(quat_mul(def.pre_rotation, euler))?;
            let mut scale = 2.0_f64.ppowf(v[6]);
            if i == 113 { scale *= head_scale; }
            if let Some(parent) = def.parent {
                let p = world[parent];
                translation = add(p.translation, mul(quat_rotate(p.rotation, translation), p.scale[0]));
                rotation = quat_normalize(quat_mul(p.rotation, rotation))?;
                scale *= p.scale[0];
            }
            let joint = Transform { translation, rotation, scale: [scale; 3] };
            joint.validate()?;
            world.push(joint);

            if i < 2 { continue; }
            if let Some(f) = features.as_deref_mut() {
                // First two columns of Rz Ry Rx, relative to the identity.
                let (sx, cx) = v[3].psin_cos();
                let (sy, cy) = v[4].psin_cos();
                let (sz, cz) = v[5].psin_cos();
                let start = (i - 2) * 6;
                f[start..start + 6].copy_from_slice(&[
                    cy * cz - 1., cy * sz, -sy,
                    sx * sy * cz - cx * sz, cx * cz + sx * sy * sz - 1., sx * cy,
                ]);
            }
        }
        Ok(world)
    }

    fn frame(&self, shape: &[f32], params: &[f32; PARAMETERS], head_scale: f64, correctives: bool) -> Result<Frame> {
        let mut features = [0.; FEATURES];
        let joints = self.state(params, head_scale, correctives.then_some(&mut features[..]))?;
        let corrected;
        let points = if correctives {
            let mut activation = vec![0.; CORRECTIVES];
            self.network.apply(&features, &mut activation);
            let mut input = shape.to_vec();
            self.pose.apply(0, activation.into_iter().map(|x| x.max(0.)), &mut input);
            corrected = input;
            &corrected[..]
        } else { shape };

        let mut palette = Vec::with_capacity(JOINTS);
        for (def, bone) in self.joints.iter().zip(&joints) {
            let inv = def.inverse;
            let bind = Transform {
                rotation: quat_normalize(quat_mul(bone.rotation, inv.rotation))?,
                translation: add(bone.translation, mul(quat_rotate(bone.rotation, inv.translation), bone.scale[0])),
                scale: [bone.scale[0] * inv.scale[0]; 3],
            };
            palette.push(bind.matrix()?);
        }
        let mut positions = Vec::with_capacity(self.base.len());
        for (i, (p, skin)) in points.chunks_exact(3).zip(&self.bindings).enumerate() {
            if i % 1024 == 0 { mesh::pace(); }
            let point = [p[0] as f64, p[1] as f64, p[2] as f64];
            let mut out = [0.; 3];
            for (joint, w) in skin.influences(1e-5) {
                out = add(out, mul(transform_point(palette[joint as usize], point), w as f64));
            }
            let out = out.map(|x| x as f32);
            if out.iter().any(|v| !v.is_finite()) { return Err(Error::Invalid("MHR vertex exceeds render precision")); }
            positions.push(out);
        }
        Ok(Frame { positions, joints })
    }

    fn fit<'a>(&'a self, body: &BodySpec) -> Result<Fitted<'a>> {
        let u = body.normalized();
        let head_scale = 1. + 0.123 * u.head_size;
        let Coefficients { identity, parameters } = configure::normalized(&u, Pose::A);
        let mut shape = self.blend(&identity, None);
        self.anatomy.sculpt(&self.base, &u, &mut shape);
        let mut frame = self.frame(&shape, &parameters, head_scale, true)?;
        self.anatomy.fair(&mut frame.positions, &parameters);
        let floor = frame.floor();
        let top = frame.positions.iter().zip(&self.base)
            .filter(|(_, b)| b[1] > 155.).map(|(p, _)| p[1]).fold(f32::NEG_INFINITY, f32::max) as f64;
        if top <= floor { return Err(Error::Invalid("MHR crown and sole bounds")); }
        let scale = 0.01 * u.height / (top - floor);
        let rest = frame.finish(scale, floor);
        Ok(Fitted { archive: self, body: u, head_scale, shape, scale, rest })
    }
}

/// Identity and sculpting remain constant across all seven stance samples.
struct Fitted<'a> {
    archive: &'a Archive,
    body: BodySpec,
    head_scale: f64,
    shape: Vec<f32>,
    scale: f64,
    rest: Evaluation,
}

impl Fitted<'_> {
    fn sample(&self, pose: Pose) -> Result<Cow<'_, Evaluation>> {
        if matches!(pose, Pose::A | Pose::Rest | Pose::Neutral) { return Ok(Cow::Borrowed(&self.rest)); }
        let mut p = configure::normalized(&self.body, pose).parameters;
        let data = self.archive;
        if matches!(pose, Pose::Contrapposto | Pose::Reach) {
            // Equalize ankle heights first. Then solve the residual against
            // the lowest point on each shaped sole, preserving ankle angles.
            let joints = data.state(&p, self.head_scale, None)?;
            let left = joints[4].translation;
            let right = joints[20].translation;
            let roll = (right[1] - left[1]).patan2(left[0] - right[0]) as f32;
            p[5] += roll;
            p[56] -= roll;
            p[65] += roll;
            if matches!(pose, Pose::Contrapposto) { p[64] -= 0.016; }
            let frame = data.frame(&self.shape, &p, self.head_scale, true)?;
            let mut contacts = [None::<[f32; 3]>; 2];
            for (&base, &point) in data.base.iter().zip(&frame.positions) {
                if base[1] >= 2. { continue; }
                let contact = &mut contacts[usize::from(base[0] > 0.)];
                if contact.is_none_or(|old| point[1] < old[1]) { *contact = Some(point); }
            }
            if let [Some(right), Some(left)] = contacts {
                let roll = (right[1] as f64 - left[1] as f64).patan2(left[0] as f64 - right[0] as f64);
                if roll.abs() > 0.00015 { p[5] += roll as f32; }
            }
        }
        let mut frame = data.frame(&self.shape, &p, self.head_scale, true)?;
        data.anatomy.fair(&mut frame.positions, &p);
        let floor = frame.floor();
        Ok(Cow::Owned(frame.finish(self.scale, floor)))
    }
}

#[cfg(test)]
mod tests;
