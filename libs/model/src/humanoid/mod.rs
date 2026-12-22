//! Worker-owned parametric humans. A fitted body expands to the same
//! editable mesh, PBR layers, shape keys and animation channels as any
//! other model program. All procedural artwork is generated locally.
//!
//! [`HumanoidSpec::from_humanoit_json`] accepts editor settings and supported
//! wardrobe items. Pass a spec to [`crate::ProgramOp::Humanoid`] to record it
//! in a model program. All body distances in the built document are metres,
//! Y up, with the face looking along negative Z. The height control uses cm.
//!
//! A host can provide one [`mhr::LocalArchive`] for a particular file revision.
//! The first model worker validates and decodes that installation. Standalone
//! programs can name an archive in `mhr_path` or call [`build`] directly with
//! a decoded [`mhr::Archive`]. No archive is bundled or fetched.
//!
//! The optional Momentum reader is based on Humanoit by Avetis Zakharyan
//! (MIT) and Momentum Human Rig v1.2.2 by Meta Platforms, Inc. (Apache-2.0).
//! See LICENSE-Humanoit.txt, mhr/NOTICE.txt and mhr/LICENSE.txt. The data
//! and the original editor are separate from this Rust implementation.
#![forbid(unsafe_code)]

mod accessories;
mod anatomy;
mod clips;
mod face;
mod garments;
mod hair;
mod legacy;
pub mod mhr;
pub mod params;
mod skin;

pub use params::*;
use anatomy::Form;
use crate::character::{clips::grip_socket, CharacterBuild, CharacterSpec};
use crate::character_mesh::Part;
use crate::transform::{add, mul, quat_mul, sub, transform_vector, Vector3 as V};
use crate::{Attachment, Error, Limits, Material, Operation, Result, RigOperation, SceneOperation,
    Skeleton, Socket, SurfaceOperation, Transform};
use std::collections::BTreeMap;

/// Part of the canonical program key, specific to the humanoid operation.
pub const HUMANOID_GENERATOR_VERSION: i64 = 27;

/// Origin of the geometry embedded in a document. Momentum takes precedence
/// when composing assets because it also uses the Humanoit controls.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum HumanoidSource { BuiltIn, Momentum }

impl HumanoidSource {
    pub fn license(self) -> &'static str {
        match self { Self::BuiltIn => "MIT OR Apache-2.0", Self::Momentum => "Apache-2.0" }
    }

    /// Portable credit from LICENSE-Humanoit.txt and mhr/NOTICE.txt.
    pub fn credits(self) -> &'static str {
        match self {
            Self::BuiltIn => "Makepad Humanoid. Controls adapted from Humanoit, Copyright (c) 2026 Avetis Zakharyan and Humanoit contributors (MIT).",
            Self::Momentum => concat!(
                "Makepad Humanoid. Controls adapted from Humanoit, Copyright (c) 2026 Avetis Zakharyan and Humanoit contributors (MIT). ",
                "Geometry and rig adapted from Momentum Human Rig (MHR), v1.2.2, Copyright (c) Meta Platforms, Inc. and affiliates."
            ),
        }
    }

    pub fn from_credits(notice: &str) -> Option<Self> {
        [Self::BuiltIn, Self::Momentum].into_iter().find(|source| notice == source.credits())
    }

    /// Direct programs have the source in hand. A composition containing
    /// imports inherits the exported notice, including on cache hits.
    pub fn from_product(program: &[crate::ProgramOp], glb: &[u8]) -> Option<Self> {
        use crate::ProgramOp;
        let mut source = None;
        let mut imports = false;
        for op in program {
            let credit = match op {
                ProgramOp::Character(spec) if spec.mesh => Self::BuiltIn,
                ProgramOp::Humanoid(spec) => if spec.has_mhr() { Self::Momentum } else { Self::BuiltIn },
                ProgramOp::Op(Operation::Scene(SceneOperation::CreditHumanoid(credit))) => *credit,
                ProgramOp::ImportGlb { .. } => { imports = true; continue; }
                _ => continue,
            };
            if credit == Self::Momentum { return Some(credit); }
            source = Some(credit);
        }
        if imports {
            let inherited = makepad_gltf::split_glb(glb).ok()
                .filter(|chunks| chunks.json.contains("copyright"))
                .and_then(|chunks| makepad_gltf::parse_gltf_json(chunks.json).ok())
                .and_then(|doc| doc.asset.copyright.as_deref().and_then(Self::from_credits));
            source = source.max(inherited);
        }
        source
    }
}

/// Bind landmarks for builder sockets. Evaluating a local archive happens
/// on the worker, where the model host has resolved its trusted input.
pub fn rest_skeleton(spec: &HumanoidSpec) -> Skeleton { Form::new(spec).skeleton() }
pub fn rest_joints(spec: &HumanoidSpec) -> Vec<(String, V)> {
    let form = Form::new(spec);
    form.skeleton().joints.into_iter().zip(form.joints).map(|(j, p)| (j.name, p)).collect()
}

pub fn build_from_spec(spec: &HumanoidSpec, limits: &Limits) -> Result<CharacterBuild> {
    if let Some(source) = &spec.mhr_archive {
        return build(spec, limits, Some(source.get()?));
    }
    let archive = spec.mhr_path.as_deref().map(mhr::Archive::read_file).transpose()?;
    build(spec, limits, archive.as_ref())
}

/// The archive may be shared across builds by an embedding worker.
pub fn build(spec: &HumanoidSpec, limits: &Limits, archive: Option<&mhr::Archive>) -> Result<CharacterBuild> {
    build_fitted(spec, limits, archive, None)
}

pub(crate) fn build_character(sp: &CharacterSpec, limits: &Limits) -> Result<CharacterBuild> {
    build_fitted(&legacy::design(sp), limits, None, Some(sp))
}

pub(crate) fn character_skeleton(sp: &CharacterSpec) -> Skeleton {
    Form::fit(&legacy::design(sp), Some(sp)).skeleton()
}

fn build_fitted(spec: &HumanoidSpec, limits: &Limits, archive: Option<&mhr::Archive>,
    character: Option<&CharacterSpec>) -> Result<CharacterBuild> {
    // The palette, distinct fabric swatches and two groom materials all
    // use consecutive document ordinals.
    let material_count = 8 + FABRICS.len() as u32 + 2 + 2 + 3;
    if spec.material_base.checked_add(material_count - 1).is_none() {
        return Err(Error::Invalid("humanoid material ordinal overflow"));
    }
    let form = Form::fit(spec, character);
    let mut materials = Vec::new();
    let palette = skin::Palette::new(spec, &form.head, &mut materials);
    let static_pose = if spec.pose == Pose::Neutral { Pose::Relaxed } else { spec.pose };
    let (mut skeleton, mut body, head, stances, corrections) = if let Some(archive) = archive {
        let mhr::Prepared { skeleton, mut part, stances, corrections } = archive.prepare(
            &spec.body, spec.lod, palette.skin, (!spec.animated).then_some(static_pose),
        )?;
        let head = archive.fitted_head(spec, &skeleton.global_translations()?, &part);
        archive.sculpt_face(spec, &head, &mut part);
        archive.shade_face(&head, &mut part, &palette);
        let first = part.positions.len();
        head.details(&mut part, &palette);
        archive.conform_details(&head, &mut part, first);
        (skeleton, part, head, Some(stances), corrections)
    } else {
        (form.skeleton(), anatomy::build(&form, spec, &palette), form.head, None, None)
    };

    let points = skeleton.global_translations()?;
    let mut rig = clips::rig(&form, &points);
    let wardrobe = garments::build(spec, &mut body, &points, form.u, &mut materials, limits)?;
    if archive.is_none() { spec.hair.cover_scalp(&head, &mut body, &palette); }
    let mut parts = vec![body];
    parts.extend(wardrobe);
    hair::build(spec, &head, &mut parts, &mut materials);
    accessories::build(spec, &head, &mut parts, &mut materials);
    if spec.lod == HumanoidLod::Game {
        skin::pack_swatches(spec.material_base, &mut parts, &mut materials);
    }
    let gear = if let Some(sp) = character {
        let base = spec.material_base.checked_add(materials.len() as u32)
            .ok_or(Error::Invalid("character material ordinal overflow"))?;
        Some(legacy::gear(sp, &form, &mut parts, base)?)
    } else { None };
    if spec.animated { clips::fit_soles(&mut rig, &parts); }
    let mut poses = stances.unwrap_or_else(|| {
        let mut poses = clips::stances(spec, &rig);
        for pose in &mut poses { clips::fingertips(pose, &skeleton); }
        poses
    });

    let weights = spec.expressions.weights();
    let mut features = Vec::new();
    for (i, p) in parts[0].positions.iter_mut().enumerate() {
        if i % 512 == 0 { crate::mesh::pace(); }
        let deltas = head.deltas(*p);
        if deltas.iter().all(|d| *d == [0.; 3]) { continue; }
        if !spec.animated {
            for (d, w) in deltas.iter().zip(weights) { *p = add(*p, mul(*d, w)); }
        }
        features.push((i, deltas));
    }
    // Static display stances deform the fitted outfit, hair, joints and
    // shape-key directions together. Animated models retain the A bind.
    let frames = if !spec.animated && !matches!(static_pose, Pose::A | Pose::Rest) {
        let name = format!("stance_{}", static_pose.name());
        let pose = poses.iter_mut().find(|p| p.name == name).ok_or(Error::Invalid("missing static stance"))?;
        clips::fit_hands(pose, &skeleton, &parts, rig.u)?;
        Some(clips::bake_stance(&mut skeleton, pose, 0., &mut parts, corrections.as_deref())?)
    } else { None };

    let source = if archive.is_some() { HumanoidSource::Momentum } else { HumanoidSource::BuiltIn };
    let mut early = vec![Operation::Scene(SceneOperation::CreditHumanoid(source))];
    for (i, m) in materials.into_iter().enumerate() {
        let material = spec.material_base + i as u32;
        let color = [m.base_color[0], m.base_color[1], m.base_color[2]];
        early.push(Operation::SetMaterial { material, value: Material { color, base_color_png: Vec::new() } });
        early.push(Operation::Surface(SurfaceOperation::Material { material, value: m }));
    }
    let mut ids = Vec::new();
    let object = if character.is_some() { "character" } else { "humanoid" };
    let (mesh, mut late) = Part::export_merged_indexed(object, &parts, limits, Some(&mut ids))?;
    if let Some(gear) = gear {
        early.extend(gear.mats.ops(limits)?);
        for (name, joint, p, rotation) in gear.sockets {
            let transform = Transform { translation: sub(p, points[joint as usize]), rotation, scale: [1.; 3] };
            late.push(Operation::Scene(SceneOperation::Socket(Socket { name, attachment: Attachment::Joint(joint), transform })));
        }
    }
    let mut operations = vec![Operation::SetSkeleton { skeleton: skeleton.clone() }, mesh];
    for (k, name) in Expressions::NAMES.into_iter().enumerate() {
        let mut deltas = BTreeMap::new();
        for &(i, ref d) in &features {
            let Some(id) = ids[i] else { continue; };
            if d[k] == [0.; 3] { continue; }
            let delta = if let Some((matrices, _)) = &frames {
                parts[0].weights[i].iter().fold([0.; 3], |a, w|
                    add(a, mul(transform_vector(matrices[w.joint as usize], d[k]), w.weight)))
            } else { d[k] };
            deltas.insert(id, delta);
        }
        late.push(Operation::Rig(RigOperation::Morph { name: name.into(), object: object.into(),
            deltas, weight: if spec.animated { weights[k] } else { 0. } }));
    }
    if spec.animated {
        for op in clips::operations(spec, &rig, &skeleton, poses, &parts, character)? {
            if character.is_some() && matches!(op, Operation::SetClip { .. }) { operations.push(op); }
            else { late.push(op); }
        }
    }
    for (side, joint, key) in [(0, 8, "hand.l"), (1, 12, "hand.r")] {
        let (grip, rotation) = grip_socket(&rig, side);
        let offset = sub(grip, points[joint]);
        // The baked skeleton has translation-only rest frames. Preserve
        // the grip orientation the animated hand would have in this pose.
        let (translation, rotation) = if let Some((matrices, rotations)) = &frames {
            (transform_vector(matrices[joint], offset), quat_mul(rotations[joint], rotation))
        } else { (offset, rotation) };
        let transform = Transform { translation, rotation, scale: [1.; 3] };
        late.push(Operation::Scene(SceneOperation::Socket(Socket { name: key.into(),
            attachment: Attachment::Joint(joint as u32), transform })));
    }
    let joints = skeleton.joints.iter().zip(skeleton.global_translations()?).map(|(j, p)| (j.name.clone(), p)).collect();
    Ok(CharacterBuild { early, operations, late, warnings: spec.warnings.clone(), joints })
}

#[cfg(test)]
mod tests;
