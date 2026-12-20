// Based on Humanoit by Avetis Zakharyan (MIT) and Momentum Human Rig v1.2.2 by Meta Platforms, Inc. (Apache-2.0).
//! Native bones are rebound in the document's world-aligned rest frames.
//! The canonical joints keep their exact indices and parents. Twist, finger
//! and other auxiliary bones follow them, with their original skin weights.
#![forbid(unsafe_code)]

use super::{Archive, Binding, BodySpec, Evaluation, Fitted, Pose, JOINTS};
use crate::character::CHARACTER_JOINTS;
use crate::character_mesh::{prune, Part, W};
use crate::humanoid::anatomy::tint;
use crate::humanoid::params::HumanoidLod;
use crate::transform::{add, dot, lerp, mul, quat_inverse, quat_mul, quat_normalize, quat_rotate, sub, Transform, Vector3 as V};
use crate::{mesh, AnimationChannel, AnimationClip, AnimationPath, Error, Joint, Keyframe, Result, Skeleton};
use makepad_remesh::simplify::{simplify_levels, SimplifyInput, SimplifyLevel};

struct Mapping {
    skeleton: Skeleton,
    source: Vec<Option<usize>>,
    target: [u32; JOINTS],
}

pub(in crate::humanoid) struct Prepared {
    pub skeleton: Skeleton,
    pub part: Part,
    pub stances: Vec<AnimationClip>,
    /// Posed-space offsets from the four-weight rendered skin to the full
    /// eight-weight solve with pose correctives and crease smoothing.
    pub corrections: Option<Vec<V>>,
}

impl Archive {
    fn semantic_joints(&self) -> Result<[Option<usize>; CHARACTER_JOINTS.len()]> {
        let find = |name: &str| self.joints.iter().position(|j| j.name.eq_ignore_ascii_case(name));
        let mut sources = CHARACTER_JOINTS.map(|(name, _)| find(name));
        for (i, names) in [
            (0, &["pelvis"][..]), (1, &["spine_02", "spine_01"]),
            (2, &["spine_04", "spine_05", "spine_03"]), (3, &["neck_01", "neck_02"]),
        ] {
            sources[i] = sources[i].or_else(|| names.iter().find_map(|name| find(name)));
        }
        // The native jaw is joint 114, also used to separate the two lips.
        sources[21] = sources[21].or(Some(114));
        for (side, suffix) in ["l", "r"].into_iter().enumerate() {
            for (offset, names) in [
                (5 + side * 4, &["clavicle", "upperarm", "lowerarm", "hand"][..]),
                (13 + side * 4, &["thigh", "calf", "foot", "ball"]),
                (30 + side * 6, &["thumb_01", "thumb_02", "index_01", "index_02", "middle_01", "middle_02"]),
            ] {
                for (d, name) in names.iter().enumerate() {
                    let source = &mut sources[offset + d];
                    *source = source.or_else(|| find(&format!("{name}_{suffix}")));
                }
            }
            let long = if side == 0 { "left" } else { "right" };
            sources[22 + side] = sources[22 + side].or_else(|| {
                [format!("eyeball_{suffix}"), format!("{suffix}_eye"),
                    format!("eye_{long}"), format!("{long}_eye")].iter().find_map(|name| find(name))
            });
        }
        if sources[..21].iter().any(Option::is_none) {
            // Resolve once in native centimetres, independently of the user's shape and stance.
            let bind = self.state(&[0.; super::PARAMETERS], 1., None)?;
            self.infer_body(&mut sources[..21], &bind).ok_or(Error::Corrupt("missing MHR body joint"))?;
        }
        Ok(sources)
    }

    /// Humanoit's region masks identify the upper arms, wrists and foot ranges.
    /// The ankle balance solver fixes their laterality and head scaling fixes
    /// joint 113. Only complete a named rig when those chains agree.
    fn infer_body(&self, body: &mut [Option<usize>], bind: &[Transform]) -> Option<()> {
        let parent = |i: usize| self.joints[i].parent;
        let p = |i: usize| bind[i].translation;
        // A twist carrier can intervene on a limb. Require a unique closest
        // pivot on the actual ancestor path, excluding both endpoints.
        let middle = |start, end| {
            let target = lerp(p(start), p(end), 0.5);
            let mut nearest = None;
            let mut distance = f64::INFINITY;
            let mut node = parent(end)?;
            while node != start {
                let delta = sub(p(node), target);
                let d = dot(delta, delta);
                if d < distance { nearest = Some(node); distance = d; }
                else if d == distance { nearest = None; }
                node = parent(node)?;
            }
            nearest
        };
        let infer_chest = body[2].is_none();
        let infer_pelvis = body[0].is_none();
        let mut arms = [(39, 42), (75, 78)];
        if p(42)[0] < p(78)[0] { arms.swap(0, 1); }
        for (side, (arm, wrist)) in arms.into_iter().enumerate() {
            let a = 5 + side * 4;
            let l = 13 + side * 4;
            let upper = *body[a + 1].get_or_insert(arm);
            let hand = *body[a + 3].get_or_insert(wrist);
            let shoulder = *body[a].get_or_insert(parent(upper)?);
            body[a + 2] = body[a + 2].or_else(|| middle(upper, hand));
            let chest = *body[2].get_or_insert(parent(shoulder)?);
            let foot_start = 4 + 16 * side;
            let ankle = *body[l + 2].get_or_insert(foot_start);
            let knee = *body[l + 1].get_or_insert(parent(ankle)?);
            let hip = *body[l].get_or_insert(parent(knee)?);
            let pelvis = *body[0].get_or_insert(parent(hip)?);
            let sign = if side == 0 { 1. } else { -1. };
            if (infer_chest && parent(shoulder) != Some(chest)) || (infer_pelvis && parent(hip) != Some(pelvis))
                || sign * (p(hand)[0] - p(upper)[0]) <= 0. || sign * (p(upper)[0] - p(chest)[0]) <= 0.
                || sign * (p(ankle)[0] - p(pelvis)[0]) <= 0.
                || p(hip)[1] <= p(knee)[1] || p(knee)[1] <= p(ankle)[1] { return None; }
            if body[l + 3].is_none() {
                let mut toes = (foot_start + 1..=foot_start + 4).filter(|&i| parent(i) == Some(ankle)
                    && p(i)[2] > p(ankle)[2] && p(i)[1] < p(ankle)[1]);
                body[l + 3] = Some(toes.next()?);
                if toes.next().is_some() { return None; }
            }
        }
        let (pelvis, chest, head) = (body[0]?, body[2]?, *body[4].get_or_insert(113));
        body[1] = body[1].or_else(|| middle(pelvis, chest));
        body[3] = body[3].or_else(|| middle(chest, head));
        for (slot, &joint) in body.iter().enumerate().skip(1) {
            let joint = joint?;
            let ancestor = body[CHARACTER_JOINTS[slot].1?]?;
            let mut node = parent(joint)?;
            while node != ancestor { node = parent(node)?; }
            if slot <= 4 && p(joint)[1] <= p(ancestor)[1] { return None; }
        }
        Some(())
    }

    /// Missing face and hair pivots follow fitted surface landmarks.
    fn anchor(&self, sample: &Evaluation, slot: usize) -> [f64; 3] {
        let marks = &self.landmarks;
        let pos = &sample.positions;
        let side = if slot % 2 == 0 { &marks.left } else { &marks.right };
        match slot {
            22..=25 => {
                let mut eye = lerp(pos[side.eye_lower], pos[side.eye_upper], 0.5);
                eye[2] += 0.43 * (pos[side.eye_inner][0] - pos[side.eye_outer][0]).abs();
                eye
            }
            26..=27 => pos[side.brow],
            28..=29 => pos[side.mouth],
            42 => pos[marks.occiput],
            43 => pos[marks.nape],
            _ => {
                let hand = if slot < 36 { &marks.left } else { &marks.right };
                let tip = hand.fingertips[((slot - 30) % 6) / 2];
                lerp(pos[hand.wrist], pos[tip], if slot % 2 == 0 { 0.54 } else { 0.78 })
            }
        }
    }

    fn mapping(&self, sample: &Evaluation) -> Result<Mapping> {
        let mut source = self.semantic_joints()?.to_vec();
        let mut target = [u32::MAX; JOINTS];
        let mut points = Vec::<V>::with_capacity(JOINTS + source.len());
        let mut joints = Vec::with_capacity(points.capacity());
        for (i, &(name, parent)) in CHARACTER_JOINTS.iter().enumerate() {
            let point = if let Some(native) = source[i] {
                if target[native] != u32::MAX { return Err(Error::Corrupt("ambiguous MHR joint")); }
                target[native] = i as u32;
                sample.joints[native].translation
            } else if matches!(i, 24 | 25) { points[i - 2] }
            else { self.anchor(sample, i) };
            let translation = parent.map_or(point, |p| sub(point, points[p]));
            points.push(point);
            joints.push(Joint { name: name.into(), parent: parent.map(|p| p as u32), translation });
        }
        for (i, def) in self.joints.iter().enumerate() {
            if target[i] != u32::MAX { continue; }
            let parent = def.parent.map_or(0, |p| target[p]);
            target[i] = joints.len() as u32;
            let point = sample.joints[i].translation;
            let translation = sub(point, points[parent as usize]);
            points.push(point);
            source.push(Some(i));
            joints.push(Joint { name: format!("mhr_{}", def.name), parent: Some(parent), translation });
        }
        Ok(Mapping { skeleton: Skeleton { joints }, source, target })
    }

    /// The QEM simplifier keeps both the source position and source wedge
    /// indices. A collapse therefore never reconstructs weights across an
    /// unrelated surface or averages across a UV seam.
    fn corners(&self, points: &[[f64; 3]], lod: HumanoidLod, height: f64) -> Result<Vec<[(u32, u32); 3]>> {
        let (divisor, tolerance) = match lod {
            HumanoidLod::Game => (8, 0.003),
            HumanoidLod::Medium => (4, 0.0015),
            HumanoidLod::High => (2, 0.00075),
            HumanoidLod::Studio => (1, 0.),
        };
        let target_faces = self.triangles.len() / divisor;
        if divisor == 1 || target_faces < 4 {
            return Ok(self.triangles.iter().zip(&self.wedges)
                .map(|(v, w)| std::array::from_fn(|i| (v[i], w[i]))).collect());
        }
        // The narrow lid and lip margins carry the expression fields and
        // material contours. A one-face group protects each such triangle
        // from collapse while the continuous skin remains one chart group.
        let mut textured = vec![true];
        let groups: Vec<u32> = self.triangles.iter().map(|t| {
            if t.iter().any(|&v| {
                let area = self.anatomy.regions[v as usize];
                area.eyes > 0. || area.mouth > 0.
            }) {
                let group = textured.len() as u32;
                textured.push(true);
                group
            } else { 0 }
        }).collect();
        let input = SimplifyInput {
            positions: points, triangles: &self.triangles, wedges: &self.wedges, wedge_uv: &self.uv,
            groups: &groups, uv_bound: &textured,
        };
        let level = SimplifyLevel { max_error: tolerance * height, target_faces };
        let mut work = 0usize;
        let output = simplify_levels(&input, &[level], &mut |_| {
            if work % 1024 == 0 { mesh::pace(); }
            work += 1;
            true
        }).map_err(|_| Error::Invalid("invalid MHR LOD input"))?;
        let level = output.and_then(|mut levels| levels.pop()).ok_or(Error::Invalid("missing MHR LOD"))?;
        Ok(level.triangles)
    }

    /// Per-corner UVs split at GLB packing time, after Part's area-weighted
    /// smooth normals. The document exporter computes tangent handedness on
    /// the resulting texture wedges.
    pub(in crate::humanoid) fn prepare(
        &self, body: &BodySpec, lod: HumanoidLod, material: u32, display: Option<Pose>,
    ) -> Result<Prepared> {
        let fit = self.fit(body)?;
        let sample = &fit.rest;
        let map = self.mapping(sample)?;
        let corners = self.corners(&sample.positions, lod, fit.body.height * 0.01)?;
        let mut part = Part::new("body");
        let mut used = vec![u32::MAX; sample.positions.len()];
        for (i, tri) in corners.into_iter().enumerate() {
            if i % 1024 == 0 { mesh::pace(); }
            let vertices = tri.map(|(v, _)| {
                let index = v as usize;
                if used[index] == u32::MAX {
                    let color = self.anatomy.regions[index].skin_tint();
                    used[index] = tint(&mut part, sample.positions[index], map.weights(&self.bindings[index]), color);
                }
                used[index]
            });
            part.poly(vertices.to_vec(), tri.map(|(_, w)| self.uv[w as usize]).to_vec(), material);
        }
        if part.is_empty() { return Err(Error::Invalid("empty MHR surface")); }
        let (stances, corrections) = match display {
            None => (map.clips(&fit)?, None),
            Some(Pose::A | Pose::Rest) => (Vec::new(), None),
            Some(stance) => {
                let stance = if stance == Pose::Neutral { Pose::Relaxed } else { stance };
                let posed = fit.sample(stance)?;
                let world = map.frames(sample, &posed)?;
                let clip = map.clip(stance, &world)?;
                let offsets = map.corrections(sample, &posed, &world, &part, &used)?;
                (vec![clip], Some(offsets))
            }
        };
        Ok(Prepared { skeleton: map.skeleton, part, stances, corrections })
    }

    /// Sample the fitted native rig, baking each stance into channels relative
    /// to the same translation-only A-pose bind used for the document skin.
    pub fn stance_clips(&self, body: &BodySpec) -> Result<Vec<AnimationClip>> {
        let fit = self.fit(body)?;
        self.mapping(&fit.rest)?.clips(&fit)
    }
}

impl Mapping {
    fn weights(&self, binding: &Binding) -> W {
        let mut weights = W::with_capacity(8);
        for (j, w) in binding.influences(1e-5) {
            let joint = self.target[j as usize];
            if let Some(existing) = weights.iter_mut().find(|v| v.joint == joint) {
                existing.weight += w as f64;
            } else {
                weights.push(mesh::JointWeight { joint, weight: w as f64 });
            }
        }
        prune(weights)
    }

    fn frames(&self, rest: &Evaluation, posed: &Evaluation) -> Result<Vec<Transform>> {
        let mut world = Vec::<Transform>::with_capacity(self.source.len());
        for (i, &source) in self.source.iter().enumerate() {
            let Some(native) = source else {
                let pivot = &self.skeleton.joints[i];
                let parent = pivot.parent.map_or(Transform::default(), |p| world[p as usize]);
                let local = mul(quat_rotate(parent.rotation, pivot.translation), parent.scale[0]);
                world.push(Transform { translation: add(parent.translation, local), ..parent });
                continue;
            };
            let base = rest.joints[native];
            let pose = posed.joints[native];
            let rotation = quat_normalize(quat_mul(pose.rotation, quat_inverse(base.rotation)))?;
            let scale = pose.scale[0] / base.scale[0];
            world.push(Transform { translation: pose.translation, rotation, scale: [scale; 3] });
        }
        Ok(world)
    }

    fn corrections(
        &self, rest: &Evaluation, posed: &Evaluation, world: &[Transform], part: &Part, used: &[u32],
    ) -> Result<Vec<V>> {
        // Evaluate the same rest point with both solvers. Applying just this
        // difference after skinning retains independently authored face shapes,
        // expressions and any appended surface details.
        let mut offsets = vec![[0.; 3]; part.positions.len()];
        for (src, &v) in used.iter().enumerate() {
            if src % 1024 == 0 { mesh::pace(); }
            if v == u32::MAX { continue; }
            let mut point = [0.; 3];
            for weight in &part.weights[v as usize] {
                let target = weight.joint as usize;
                let bone = self.source[target].ok_or(Error::Corrupt("missing MHR skin source"))?;
                let frame = world[target];
                let rel = sub(rest.positions[src], rest.joints[bone].translation);
                let scaled = mul(quat_rotate(frame.rotation, rel), frame.scale[0]);
                point = add(point, mul(add(frame.translation, scaled), weight.weight));
            }
            offsets[v as usize] = sub(posed.positions[src], point);
        }
        Ok(offsets)
    }

    fn clips(&self, fit: &Fitted<'_>) -> Result<Vec<AnimationClip>> {
        let mut clips = Vec::with_capacity(Pose::STANCES.len());
        for pose in Pose::STANCES {
            let posed = fit.sample(pose)?;
            clips.push(self.clip(pose, &self.frames(&fit.rest, &posed)?)?);
        }
        Ok(clips)
    }

    fn clip(&self, stance: Pose, world: &[Transform]) -> Result<AnimationClip> {
        let mut channels = Vec::new();
        for (i, &source) in self.source.iter().enumerate() {
            if source.is_none() { continue; }
            let joint = &self.skeleton.joints[i];
            let frame = world[i];
            // Parent-localizing the world deltas also compensates for
            // native helpers interposed between canonical joints.
            let parent = joint.parent.map_or(Transform::default(), |p| world[p as usize]);
            let inverse = quat_inverse(parent.rotation);
            let t = mul(quat_rotate(inverse, sub(frame.translation, parent.translation)), 1. / parent.scale[0]);
            let mut r = quat_normalize(quat_mul(inverse, frame.rotation))?;
            if r[3] < 0. { r = r.map(|v| -v); }
            let s = frame.scale[0] / parent.scale[0];
            let mut emit = |path, value| channels.push(AnimationChannel {
                joint: i as u32, path, keys: vec![Keyframe { time: 0., value }, Keyframe { time: 2., value }],
            });
            if i == 0 || (0..3).any(|axis| (t[axis] - joint.translation[axis]).abs() > 1e-10) {
                emit(AnimationPath::Translation, [t[0], t[1], t[2], 0.]);
            }
            if r[..3].iter().any(|a| a.abs() > 1e-10) { emit(AnimationPath::Rotation, r); }
            if (s - 1.).abs() > 1e-10 { emit(AnimationPath::Scale, [s, s, s, 0.]); }
        }
        Ok(AnimationClip { name: format!("stance_{}", stance.name()), channels })
    }
}
