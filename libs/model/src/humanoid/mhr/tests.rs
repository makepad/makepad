// Based on Humanoit by Avetis Zakharyan (MIT) and Momentum Human Rig v1.2.2 by Meta Platforms, Inc. (Apache-2.0).
//! Entirely synthetic FMR1 inputs. No model data or external fixtures.
#![forbid(unsafe_code)]

use super::*;
use crate::character::CHARACTER_JOINTS;
use crate::character_mesh::Part;
use crate::humanoid::params::HumanoidLod;
use crate::humanoid::skin::Palette;
use crate::json::{self, Value};
use crate::transform::{matrix_mul, IDENTITY_MATRIX};
use crate::{AnimationPath, Document, Limits, Operation, SurfaceMaterial, SurfaceOperation, Transaction};
use makepad_fast_inflate::{gzip_compress, gzip_decompress_vec};
use makepad_render::skin::SkinnedModel;
use std::collections::BTreeMap;

const POINTS: [[f32; 3]; 6] = [
    [0., 173., 0.], [0., 0., 0.], [20., 85., 0.],
    [0., 85., 14.], [-20., 85., 0.], [0., 85., -12.],
];
const TRIANGLES: [[u32; 3]; 8] = [
    [0, 3, 2], [0, 4, 3], [0, 5, 4], [0, 6, 5],
    [1, 2, 3], [1, 3, 4], [1, 4, 5], [1, 5, 6],
];
const NATIVE_JOINTS: [u8; 60] = [
    1, 35, 37, 111, 113, 38, 39, 40, 42, 74, 75, 76, 78, 2, 3, 4, 5, 18, 19, 20, 21,
    114, 115, 116, 117, 118, 119, 120, 121, 122, 43, 44, 45, 46, 47, 48, 79, 80, 81, 82,
    83, 84, 123, 124, 49, 50, 51, 52, 53, 54, 55, 56, 85, 86, 87, 88, 89, 90, 91, 92,
];

struct Fixture {
    joints: Vec<Value>,
    arrays: BTreeMap<String, (&'static str, Vec<u8>)>,
}

impl Fixture {
    fn insert<T: Copy, const N: usize>(&mut self, name: &str, kind: &'static str, data: &[T], le: fn(T) -> [u8; N]) {
        let mut bytes = Vec::with_capacity(data.len() * N);
        for &v in data { bytes.extend_from_slice(&le(v)); }
        self.arrays.insert(name.into(), (kind, bytes));
    }

    fn basis(&mut self, name: &str, n: usize, active: &[(usize, f32, &[(u32, i16)])]) {
        let mut scales = vec![0.; n];
        let mut offsets = vec![0; n + 1];
        let mut ranges = Vec::new();
        let mut values = Vec::new();
        for &(row, factor, entries) in active {
            scales[row] = factor;
            for &(coord, delta) in entries {
                ranges.extend([coord, coord + 1]);
                values.push(delta);
            }
            offsets[row + 1..].fill(ranges.len() as u32);
        }
        self.insert(&format!("{name}Scales"), "f32", &scales, f32::to_le_bytes);
        self.insert(&format!("{name}Offsets"), "u32", &offsets, u32::to_le_bytes);
        self.insert(&format!("{name}Ranges"), "u32", &ranges, u32::to_le_bytes);
        self.insert(&format!("{name}Data"), "i16", &values, i16::to_le_bytes);
    }

    fn raw(&self) -> Vec<u8> {
        let mut data = Vec::new();
        let mut table = Vec::new();
        for (name, (kind, bytes)) in &self.arrays {
            while data.len() % 4 != 0 { data.push(0); }
            let width = match *kind { "u8" => 1, "u16" | "i16" => 2, _ => 4 };
            let entry = vec![json::s(*kind), Value::Int(data.len() as i64), Value::Int((bytes.len() / width) as i64)];
            table.push((name.clone(), Value::Arr(entry)));
            data.extend_from_slice(bytes);
        }
        let params = (0..PARAMETERS).map(|p| json::s(format!("control_{p}"))).collect();
        let mut header = json::obj(vec![
            ("format", Value::Int(1)), ("source", json::s("synthetic")),
            ("jointNames", Value::Arr(self.joints.clone())), ("parameterNames", Value::Arr(params)),
            ("arrays", Value::Obj(table)),
        ]).to_json().into_bytes();
        while header.len() % 4 != 0 { header.push(b' '); }
        let mut raw = b"FMR1".to_vec();
        raw.extend_from_slice(&(header.len() as u32).to_le_bytes());
        raw.extend(header);
        raw.extend(data);
        raw
    }

    fn gzip(&self) -> Vec<u8> { gzip_compress(&self.raw(), 1) }

    fn read(&self) -> Result<Archive> { Archive::read_gzip(&self.gzip(), POINTS.len(), TRIANGLES.len()) }

    /// Two poles and a subdivided square equator form a closed manifold of
    /// any requested size. Only the UV seam duplicates an equatorial vertex.
    fn bipyramid(&mut self, n: usize) {
        let mut points = Vec::with_capacity(n);
        points.extend_from_slice(&POINTS[..2]);
        let mut uv = vec![[0.5, 0.], [0.5, 1.]];
        let mut triangles = Vec::with_capacity(2 * (n - 2));
        for i in 0..n - 2 {
            let u = i as f32 / (n - 2) as f32;
            let t = (4. * u).fract();
            let (x, z) = match (4. * u) as u32 {
                0 => (1. - t, t), 1 => (-t, 1. - t), 2 => (t - 1., -t), _ => (t, t - 1.),
            };
            points.push([20. * x, 100., 14. * z]);
            uv.push([u, 0.5]);
            let v = i as u32 + 2;
            triangles.extend([[0, v + 1, v], [1, v, v + 1]]);
        }
        uv.push([1., 0.5]);
        let base_index = (0..n as u32).chain([2]).collect::<Vec<_>>();
        let weights = [1., 0., 0., 0., 0., 0., 0., 0.].repeat(n);
        self.insert("base", "f32", points.as_flattened(), f32::to_le_bytes);
        self.insert("weights", "f32", &weights, f32::to_le_bytes);
        self.arrays.insert("jointIds".into(), ("u8", vec![0; n * 8]));
        self.insert("baseIndex", "u32", &base_index, u32::to_le_bytes);
        self.insert("uv", "f32", uv.as_flattened(), f32::to_le_bytes);
        self.insert("indices", "u32", triangles.as_flattened(), u32::to_le_bytes);
    }
}

/// A six-vertex closed mesh with one split UV, the full hierarchy dimensions
/// and non-zero entries at both ends of all three quantized bases.
fn fixture() -> Fixture {
    let mut f = Fixture {
        joints: (0..JOINTS).map(|i| json::s(format!("bone_{i}"))).collect(),
        arrays: BTreeMap::new(),
    };
    let mut parents = [0i16; JOINTS];
    parents[0] = -1;
    let mut offsets = [[0f32; 3]; JOINTS];
    for (i, name, parent, offset) in [
        (1, "pelvis", 0, [0., 90., 0.]),
        (2, "thigh_l", 1, [10., 0., 0.]), (3, "calf_l", 2, [0., -40., 0.]),
        (4, "foot_l", 3, [0., -43., 0.]), (5, "ball_l", 4, [0., -4., 12.]),
        (18, "thigh_r", 1, [-10., 0., 0.]), (19, "calf_r", 18, [0., -40., 0.]),
        (20, "foot_r", 19, [0., -43., 0.]), (21, "ball_r", 20, [0., -4., 12.]),
        (34, "spine_01", 1, [0., 12., 0.]), (35, "spine_02", 34, [0., 7., 0.]),
        (36, "spine_03", 35, [0., 11., 0.]), (37, "spine_04", 36, [0., 10., 0.]),
        (38, "clavicle_l", 37, [4., 12., 0.]), (39, "upperarm_l", 38, [14., 0., 0.]),
        (40, "lowerarm_l", 39, [17., -20., 0.]), (41, "twist_l", 40, [9., -7., 0.]),
        (42, "hand_l", 41, [9., -7., 2.]), (43, "thumb_01_l", 42, [1., -2., 2.]),
        (44, "thumb_02_l", 43, [1., -1., 1.]), (74, "clavicle_r", 37, [-4., 12., 0.]),
        (75, "upperarm_r", 74, [-14., 0., 0.]), (76, "lowerarm_r", 75, [-17., -20., 0.]),
        (78, "hand_r", 76, [-18., -14., 2.]), (111, "neck_01", 37, [0., 17., 0.]),
        (113, "head", 111, [0., 8., 2.]), (114, "jaw", 113, [0., 1., 4.]),
        (115, "eye_l", 113, [3., 7., 8.]), (116, "eye_r", 113, [-3., 7., 8.]),
        (124, "base", 0, [2., 0., 0.]), (125, "tip", 124, [0., 3., 0.]),
        (126, "end", 125, [0., 0., 4.]),
    ] {
        f.joints[i] = json::s(name);
        parents[i] = parent;
        offsets[i] = offset;
    }
    let mut inv = [[0f32; 8]; JOINTS];
    let mut pre = [[0f32, 0., 0., 1.]; JOINTS];
    for i in 0..JOINTS {
        for d in 0..3 {
            inv[i][d] = if i == 0 { 0. } else { inv[parents[i] as usize][d] - offsets[i][d] };
        }
        inv[i][6] = 1.;
        inv[i][7] = 1.;
    }
    pre[8] = [1., 0., 0., 0.];
    inv[8] = [0., 0., 0., -1., 0., 0., 0., 1.];
    f.insert("parents", "i16", &parents, i16::to_le_bytes);
    f.insert("preRot", "f32", pre.as_flattened(), f32::to_le_bytes);
    f.insert("offset", "f32", offsets.as_flattened(), f32::to_le_bytes);
    f.insert("inverse", "f32", inv.as_flattened(), f32::to_le_bytes);
    f.insert("paramRow", "u16", &[0, 0, 124 * 7 + 5, 124 * 7 + 6, 125 * 7, 126 * 7 + 5,
        7 + 5, 7 * 7, 34 * 7 + 5, 39 * 7 + 4, 40 * 7 + 5, 41 * 7 + 3, 41 * 7 + 6], u16::to_le_bytes);
    f.insert("paramCol", "u8", &[0, 0, 1, 2, 3, 4, 5, 6, 7, 41, 44, 43, 41], u8::to_le_bytes);
    f.insert("paramData", "f32", &[0.5, 1.5, 1., 1., 1., 1., 1., 1., 1., 1., 1., 1., 0.1], f32::to_le_bytes);
    f.insert("nnRow", "u16", &[0, 0, 1, 2999], u16::to_le_bytes);
    f.insert("nnCol", "u16", &[745; 4], u16::to_le_bytes);
    f.insert("nnData", "f32", &[0.5, 1.5, -1., 1.], f32::to_le_bytes);
    f.basis("shapes", IDENTITY + EXPRESSION, &[
        (0, 0.25, &[(0, 4)]), (44, 0.5, &[(2, 6)]), (45, 0.75, &[(0, -2)]), (116, 1., &[(2, 3)]),
    ]);
    f.basis("pose", CORRECTIVES, &[
        (0, 0.25, &[(0, 6), (2, -8)]), (1, 1., &[(1, 55)]), (2999, 0.5, &[(0, -2)]),
    ]);
    let mut weights = [[0f32; 8]; POINTS.len()];
    let mut ids = [[0u8; 8]; POINTS.len()];
    for w in &mut weights { w[0] = 1.; }
    weights[2] = [0.125; 8];
    ids[2] = [0, 1, 2, 3, 4, 5, 6, 7];
    ids[0][0] = 113;
    f.insert("base", "f32", POINTS.as_flattened(), f32::to_le_bytes);
    f.insert("weights", "f32", weights.as_flattened(), f32::to_le_bytes);
    f.insert("jointIds", "u8", ids.as_flattened(), u8::to_le_bytes);
    f.insert("baseIndex", "u32", &[0, 1, 2, 3, 4, 5, 2], u32::to_le_bytes);
    f.insert("uv", "f32", &[0.5, 0., 0.5, 1., 0., 0.5, 0.25, 0.5, 0.5, 0.5, 0.75, 0.5, 1., 0.5], f32::to_le_bytes);
    f.insert("indices", "u32", TRIANGLES.as_flattened(), u32::to_le_bytes);
    f
}

fn close(a: f64, b: f64) { assert!((a - b).abs() < 1e-6, "got {a}, expected {b}"); }

fn fixture_palette() -> Palette {
    Palette { skin: 1, face: 2, eye: 3, lip: 4, lash: 5, brow: 6, nail: 7, shadow: 8 }
}

/// Repack the original procedural body as a native, centimetre-scale scan.
/// The control skeleton is scattered across the full native hierarchy. Each
/// authored polygon corner gets a UV wedge while positions remain welded.
fn anatomical_archive() -> Archive {
    use crate::humanoid::{anatomy, HumanoidLod, HumanoidSpec};
    // Keep a dense scan as input even when the destination uses game topology.
    let spec = HumanoidSpec { lod: HumanoidLod::Medium, ..Default::default() };
    let form = anatomy::Form::new(&spec);
    let palette = fixture_palette();
    let body = anatomy::build(&form, &spec, &palette);
    // The native build attaches its own brows and nostril linings.
    let count = *body.polys.iter().filter(|p| p.material == palette.brow)
        .flat_map(|p| &p.vertices).min().unwrap() as usize;
    let native = |[x, y, z]: [f64; 3]| [-100. * x, 100. * y, -100. * z].map(|v| v as f32);
    let source = NATIVE_JOINTS;
    let mut f = fixture();
    let mut parents = [0i16; JOINTS];
    parents[0] = -1;
    let mut offsets = [[0f32; 3]; JOINTS];
    let mut inverse = [[0f32, 0., 0., 0., 0., 0., 1., 1.]; JOINTS];
    for (i, joint) in form.skeleton().joints.into_iter().enumerate() {
        let bone = source[i] as usize;
        if i >= CHARACTER_JOINTS.len() {
            let (digit, side) = joint.name.rsplit_once('_').unwrap();
            let (finger, link) = digit.rsplit_once('_').unwrap();
            let finger = if finger == "little" { "pinky" } else { finger };
            f.joints[bone] = json::s(format!("{finger}_0{link}_{side}"));
        } else if i >= 22 { f.joints[bone] = json::s(joint.name); }
        parents[bone] = joint.parent.map_or(0, |p| source[p as usize] as i16);
        offsets[bone] = native(joint.translation);
        inverse[bone][..3].copy_from_slice(&native(form.joints[i]).map(|v| -v));
    }
    // A twist carrier between the forearm and wrist is absent from the
    // canonical animation skeleton but present in the scan's bind palette.
    parents[41] = 40;
    parents[42] = 41;
    offsets[42] = offsets[42].map(|v| v * 0.5);
    offsets[41] = offsets[42];
    for k in 0..3 { inverse[41][k] = (inverse[40][k] + inverse[42][k]) * 0.5; }
    let pre = [[0f32, 0., 0., 1.]; JOINTS];
    f.insert("parents", "i16", &parents, i16::to_le_bytes);
    f.insert("preRot", "f32", pre.as_flattened(), f32::to_le_bytes);
    f.insert("offset", "f32", offsets.as_flattened(), f32::to_le_bytes);
    f.insert("inverse", "f32", inverse.as_flattened(), f32::to_le_bytes);
    f.insert("paramRow", "u16", &[12, 35 * 7 + 4, 37 * 7 + 4, 113 * 7 + 4, 2 * 7 + 3, 18 * 7 + 3], u16::to_le_bytes);
    f.insert("paramCol", "u8", &[5, 7, 13, 27, 58, 58], u8::to_le_bytes);
    f.insert("paramData", "f32", &[1., 1., 1., 1., 1., -1.], f32::to_le_bytes);

    let points: Vec<_> = body.positions[..count].iter().copied().map(native).collect();
    let mut weights = vec![[0f32; 8]; count];
    let mut ids = vec![[0u8; 8]; count];
    for (i, skin) in body.weights[..count].iter().enumerate() {
        for (k, w) in skin.iter().enumerate() {
            let bone = source[w.joint as usize];
            ids[i][k] = if bone == 40 && points[i][0] > 48. { 41 } else { bone };
            weights[i][k] = w.weight as f32;
        }
    }
    let (mut base, mut uv, mut triangles) = (Vec::new(), Vec::new(), Vec::new());
    for p in &body.polys {
        if p.vertices[0] as usize >= count { continue; }
        let start = base.len() as u32;
        base.extend_from_slice(&p.vertices);
        uv.extend(p.uvs.iter().map(|v| v.map(|c| c as f32)));
        for k in 1..p.vertices.len() as u32 - 1 { triangles.push([start, start + k, start + k + 1]); }
    }
    f.insert("base", "f32", points.as_flattened(), f32::to_le_bytes);
    f.insert("weights", "f32", weights.as_flattened(), f32::to_le_bytes);
    f.insert("jointIds", "u8", ids.as_flattened(), u8::to_le_bytes);
    f.insert("baseIndex", "u32", &base, u32::to_le_bytes);
    f.insert("uv", "f32", uv.as_flattened(), f32::to_le_bytes);
    f.insert("indices", "u32", triangles.as_flattened(), u32::to_le_bytes);
    Archive::read_gzip(&f.gzip(), count, triangles.len()).unwrap()
}

#[test]
fn anatomical_archive_exports_dressed_native_motion_and_seven_live_morphs() {
    use crate::humanoid::{self, Expressions, GarmentSpec, HumanoidSpec};
    use makepad_render::asset_morph::AssetMorph;
    let archive = anatomical_archive();
    assert!(archive.base.len() > 5_000 && archive.triangles.len() > 10_000,
        "{} vertices, {} triangles", archive.base.len(), archive.triangles.len());
    let mut spec = HumanoidSpec { pose: Pose::Stride, ..Default::default() };
    spec.body.height = 178.;
    spec.face.eye_spacing = 28.;
    spec.face.lip_fullness = 32.;
    spec.expressions.smile = 0.34;
    spec.hair.style = "bald".into();
    spec.outfit = ["tank", "leggings"].map(GarmentSpec::new).into();
    let limits = Limits::default();
    let built = humanoid::build(&spec, &limits, Some(&archive)).unwrap();
    let operations = built.early.into_iter().chain(built.operations).chain(built.late).collect();
    let mut doc = Document::new(limits).unwrap();
    doc.apply(Transaction { request_id: "native".into(), expected: doc.head(), operations }, None).unwrap();
    let compiled = doc.compile(None).unwrap();
    let asset = makepad_gltf::parse_glb_bytes(&compiled.glb).unwrap().document.asset;
    assert_eq!(asset.copyright.as_deref(), Some(humanoid::HumanoidSource::Momentum.credits()));
    let cloth: Vec<_> = compiled.primitives.iter().filter(|p| {
        doc.surface().materials[&p.material].channels.values().flatten().any(|layer| layer.id == "grain")
    }).collect();
    assert_eq!(cloth.len(), 2);
    assert!(cloth.iter().all(|p| p.faces.len() > 100));
    assert!(cloth.iter().any(|p| p.positions.iter().any(|v| v[1] > 1.3)));
    assert!(cloth.iter().any(|p| p.positions.iter().any(|v| v[1] < 0.4)));

    let model = SkinnedModel::parse_glb_validated(&compiled.glb).unwrap();
    assert_eq!(model.joint_count(), JOINTS);
    let twist = model.joint_node("mhr_twist_l").unwrap();
    assert_eq!(model.node_parent(twist), model.joint_node("lower_arm_l"));
    let carrier = built.joints.iter().position(|(name, _)| name == "mhr_twist_l").unwrap();
    assert!(doc.object("humanoid").unwrap().vertices().iter().any(|v| v.weights.iter().any(|w| w.joint as usize == carrier)));
    let foot = model.joint_node("foot_l").unwrap();
    let mut pose = model.rest_pose();
    let start = model.node_mesh_transform(&pose, foot).unwrap();
    let stride = model.clip_index_exact("stance_stride").unwrap();
    model.sample_clip(stride, 0., &mut pose);
    let finish = model.node_mesh_transform(&pose, foot).unwrap();
    assert!((finish.v[14] - start.v[14]).abs() > 0.25);
    let expected = archive.evaluate(&spec.body, Pose::Stride).unwrap().joints[4].translation;
    for k in 0..3 { close(finish.v[12 + k] as f64, expected[k]); }
    let (idle, walk) = model.gait_clips().unwrap();
    let run = model.clip_index_exact("run").unwrap();
    let audit = model.audit_deformation(&[idle, walk, run, stride], 3);
    assert_eq!(audit.triangles, compiled.triangles);
    assert!(audit.p99_stretch < 1.5, "{audit:?}");

    let morphs = AssetMorph::parse(&compiled.glb, true).unwrap().unwrap();
    assert_eq!(morphs.targets, Expressions::NAMES.len());
    for name in Expressions::NAMES { assert!(!doc.rig().morphs[name].deltas.is_empty(), "{name}"); }
    // Each GPU vertex stores a position texel followed by a normal texel.
    for k in 0..morphs.targets {
        let start = k * morphs.vertices * 8;
        let data = &morphs.pixels[start..start + morphs.vertices * 8];
        assert!(data.chunks_exact(8).any(|p| p[..3].iter().any(|v| v.abs() > 1e-4)), "empty target {k}");
    }
    assert!(morphs.defaults.contains(&(spec.expressions.smile as f32)));
    assert_eq!(morphs.sample(Some("idle"), 1.21).iter().filter(|&&w| w > 0.9).count(), 2);
}

#[test]
fn full_lod0_archive_passes_the_public_decoder() {
    let mut f = fixture();
    f.bipyramid(73_639);
    let archive = Archive::from_gzip(&gzip_compress(&f.raw(), 0)).unwrap();
    assert_eq!(archive.base.len(), 73_639);
    assert_eq!(archive.triangles.len(), 147_274);
    assert_eq!(archive.uv.len(), 73_640);
    assert_eq!(archive.triangles.last(), Some(&[1, 73_638, 2]));
    assert_eq!(archive.landmarks().crown, 0);
    assert_eq!(archive.regions().len(), archive.base.len());
}

#[test]
fn qem_levels_keep_the_weld_and_both_uv_sides() {
    let mut f = fixture();
    f.bipyramid(34);
    let archive = Archive::read_gzip(&f.gzip(), 34, 64).unwrap();
    let mut previous = 64;
    for lod in [HumanoidLod::High, HumanoidLod::Medium, HumanoidLod::Game] {
        let Prepared { part, stances, corrections, .. } = archive.prepare(
            &BodySpec::default(), lod, 0, Some(Pose::A),
        ).unwrap();
        assert!(stances.is_empty() && corrections.is_none());
        assert!(part.polys.len() < previous, "failed to reduce {lod:?}");
        previous = part.polys.len();
        let mut seam = [None; 2];
        for p in &part.polys {
            for (&v, &uv) in p.vertices.iter().zip(&p.uvs) {
                if uv == [0., 0.5] { seam[0] = Some(v); }
                if uv == [1., 0.5] { seam[1] = Some(v); }
            }
        }
        assert!(seam[0].is_some() && seam[0] == seam[1]);
        assert!(part.weights.iter().all(|w| w.len() == 1 && w[0].weight == 1.));
        assert_eq!(part.polys.len(), 2 * part.positions.len() - 4);
    }
}

#[test]
fn gzip_arrays_and_sparse_kinematics() {
    fn shared<T: Send + Sync>() {}
    shared::<Archive>();
    let data = fixture();
    let bytes = data.gzip();
    assert_eq!(gzip_decompress_vec(&bytes).unwrap(), data.raw());
    let archive = data.read().unwrap();
    assert_eq!(archive.base, POINTS);
    assert_eq!(archive.wedges, TRIANGLES);
    assert_eq!(archive.triangles[3], [0, 2, 5]);
    assert_eq!(archive.joint_names().len(), JOINTS);
    assert_eq!(archive.parameter_names().len(), PARAMETERS);
    let mut p = [0.; PARAMETERS];
    p[..4].copy_from_slice(&[2., std::f32::consts::FRAC_PI_2, 1., 0.5]);
    p[6] = 8.;
    let out = archive.evaluate_raw(&[0.; IDENTITY], &p, None, false).unwrap();
    assert_eq!(out.joints.len(), JOINTS);
    close(out.joints[0].translation[0], -0.04);
    close(out.joints[124].translation[0], -0.06);
    for (v, expected) in out.joints[126].translation.into_iter().zip([0., 0.01, -0.08]) { close(v, expected); }
    close(out.joints[126].scale[0], 2.);
    close(out.joints[8].rotation[0], -1.);
    // Root translation + the eighth joint's 8 cm displacement at 1/8 weight.
    close(out.positions[2][0], -0.25);
}

#[test]
fn joint_id_padding_is_ignored_only_on_unused_influences() {
    let mut f = fixture();
    let mut ids: Vec<_> = f.arrays["jointIds"].1.iter().map(|&id| id as i16).collect();
    ids[1] = -1;
    for kind in ["i16", "u16"] {
        f.insert("jointIds", kind, &ids, i16::to_le_bytes);
        let archive = f.read().unwrap();
        assert_eq!(archive.bindings[0].joints, [113, 0, 0, 0, 0, 0, 0, 0]);
        f.arrays.get_mut("jointIds").unwrap().1[..2].fill(0xff);
        assert!(f.read().is_err());
    }
}

#[test]
fn region_masks_and_skinning_use_their_own_weight_terminators() {
    let mut f = fixture();
    let first = |a: &Archive| a.evaluate_raw(&[0.; IDENTITY], &[0.; PARAMETERS], None, false).unwrap().positions[0];
    let reference = first(&f.read().unwrap());
    f.arrays.get_mut("jointIds").unwrap().1[2] = 4;
    for (separator, legs) in [(0f32, 0.), (1e-6, 0.25)] {
        let w = &mut f.arrays.get_mut("weights").unwrap().1;
        w[0..4].copy_from_slice(&0.75f32.to_le_bytes());
        w[4..8].copy_from_slice(&separator.to_le_bytes());
        w[8..12].copy_from_slice(&0.25f32.to_le_bytes());
        let archive = f.read().unwrap();
        assert_eq!(archive.regions()[0].legs, legs);
        for (got, original) in first(&archive).into_iter().zip(reference) { close(got, 0.75 * original); }
    }
    f.arrays.get_mut("weights").unwrap().1[..4].fill(0);
    assert!(f.read().is_err());
}

#[test]
fn identity_expression_and_relu_correctives_remain_independent() {
    let archive = fixture().read().unwrap();
    let mut id = [0.; IDENTITY];
    let mut p = [0.; PARAMETERS];
    let mut face = [0.; EXPRESSION];
    id[0] = 2.;
    id[44] = 1.;
    let identity = archive.evaluate_raw(&id, &p, None, true).unwrap();
    close(identity.positions[0][0], -0.02);
    close(identity.positions[0][2], -0.03);
    face[0] = 2.;
    face[71] = -1.;
    let expressed = archive.evaluate_raw(&id, &p, Some(&face), true).unwrap();
    close(expressed.positions[0][0], 0.01);
    close(expressed.positions[0][2], 0.);
    p[4] = std::f32::consts::FRAC_PI_2;
    let posed = archive.evaluate_raw(&id, &p, Some(&face), true).unwrap();
    close(posed.positions[0][0], -0.01);
    close(posed.positions[0][1], 1.73); // negative neural row was suppressed
    close(posed.positions[0][2], 0.04);
    let disabled = archive.evaluate_raw(&id, &p, Some(&face), false).unwrap();
    assert_eq!(disabled.positions, expressed.positions);
    assert_eq!(archive.evaluate_raw(&id, &[0.; PARAMETERS], None, true).unwrap().positions, identity.positions);
    p[0] = f32::NAN;
    assert!(archive.evaluate_raw(&id, &p, None, true).is_err());
}

#[test]
fn bad_headers_indices_and_runs_fail_before_evaluation() {
    let mut f = fixture();
    let mut bad_crc = f.gzip();
    let crc = bad_crc.len() - 8;
    bad_crc[crc] ^= 1;
    assert!(matches!(Archive::from_gzip(&bad_crc), Err(Error::Corrupt("invalid MHR gzip stream"))));
    assert!(matches!(Archive::from_gzip(&f.gzip()), Err(Error::Corrupt("unexpected MHR v1.2.2 topology"))));
    for raw in [b"FM".as_slice(), b"FMR1", b"FMR1\x03\0\0\0abc!", b"FMR1\xfc\xff\xff\xff"] {
        assert!(Archive::from_gzip(&gzip_compress(raw, 1)).is_err());
    }
    for (key, offset, byte) in [
        ("nnCol", 1, 255), ("paramCol", 0, 204), ("poseRanges", 0, 4),
        ("shapesOffsets", 4, 1), ("parents", 2, 1), ("baseIndex", 0, 6),
        ("jointIds", 0, 127), ("indices", 0, 7),
    ] {
        let old = std::mem::replace(&mut f.arrays.get_mut(key).unwrap().1[offset], byte);
        assert!(f.read().is_err(), "accepted invalid {key}");
        f.arrays.get_mut(key).unwrap().1[offset] = old;
    }
    f.arrays.get_mut("base").unwrap().1[..4].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(f.read().is_err());
}

#[test]
fn configure_matches_body_coefficients_and_all_stance_branches() {
    let body = BodySpec {
        height: 200., frame: 40., fullness: 50., muscle: 20., shoulders: -60., chest: 30., bust: 40.,
        waist: 10., hips: -20., seat: 30., depth: -40., torso_length: 50., leg_length: 60.,
        thigh_length: -20., thighs: 30., knees: 10., calves: 20., ankles: 30., foot_length: -40.,
        foot_width: 20., arch: 30., arm_length: 70., upper_arms: 50., forearms: 60., wrists: -20.,
        hand_size: 80., neck_length: -50., neck_width: 30., head_size: -10.,
        ribcage: 30., pelvis: 40., deltoids: 30., forefoot: 20., head_length: 15.,
    };
    let a = configure(&body, Pose::A);
    let mut expected = [0.; IDENTITY];
    expected[..13].copy_from_slice(&[
        0.795, -0.828, -0.176, -0.202, 0.124, 0.21, -0.382, -0.037, 0.123, 0.148, 0.123, 0.072, 0.063,
    ]);
    expected[20..25].copy_from_slice(&[0.477, -0.17, -0.084, 0.12, 0.155]);
    expected[40] = 0.8;
    for (got, want) in a.identity.into_iter().zip(expected) { close(got as f64, want); }
    for (index, want) in [
        (34, 0.088352), (51, 0.00125), (56, -0.00317), (139, 0.322), (140, -0.1191),
        (141, -0.04798), (142, 0.2844), (143, 0.2556), (144, 0.1528), (145, 0.1528), (146, -0.0444),
        (149, 0.2486), (150, 0.4266), (152, 0.0253428), (153, 0.0588),
    ] { close(a.parameters[index] as f64, want); }
    assert_eq!(a, configure(&body, Pose::Neutral));
    assert_eq!(a, configure(&body, Pose::Rest));
    for (stance, i, value) in [
        (Pose::T, 34, 0.74389), (Pose::Relaxed, 44, 0.09096), (Pose::Relaxed, 115, 0.155),
        (Pose::Contrapposto, 5, -0.025), (Pose::Contrapposto, 62, 0.36136),
        (Pose::Stride, 55, -0.25672), (Pose::Stride, 58, -0.48),
        (Pose::Squat, 55, -0.24294), (Pose::Squat, 51, -0.20876),
        (Pose::Reach, 44, 1.19065), (Pose::Reach, 59, 0.27906),
    ] { close(configure(&body, stance).parameters[i] as f64, value); }
    let lean = BodySpec { fullness: -120., muscle: f64::INFINITY, ..BodySpec::default() };
    close(configure(&lean, Pose::A).identity[0] as f64, -2.58);
}

fn rigid(joint: u8) -> Binding {
    let mut binding = Binding { joints: [joint; 8], weights: [0.; 8] };
    binding.weights[0] = 1.;
    binding
}

#[test]
fn every_authoring_control_moves_the_native_rig_or_surface() {
    let points = [
        ([11., 129., 13.], 1), ([13., 112., 7.], 1), ([10., 90., -11.], 1),
        ([19., 69., -4.], 2), ([18., 49., 0.], 3), ([20., 32., -6.], 3), ([21., 11., -7.], 4),
        ([23., 3., 9.], 4), ([15., 1., 1.], 4), ([22., 142., -5.], 39),
        ([30., 134., 1.], 39), ([45., 120., 1.], 40), ([53., 109., 8.], 42),
        ([6., 147., -2.], 111), ([4., 169., 4.], 113),
    ];
    let base = points.map(|(p, _)| p);
    let bindings = points.map(|(_, joint)| rigid(joint));
    let anatomy = shape::Anatomy::new(&base, &bindings, &[]);
    let sculpt = |body: &BodySpec| {
        let mut points = base.as_flattened().to_vec();
        anatomy.sculpt(&base, &body.normalized(), &mut points);
        points
    };
    let body = BodySpec::default();
    let neutral = configure(&body, Pose::A);
    let shape = sculpt(&body);
    let archive = fixture().read().unwrap();
    let sample = archive.evaluate(&body, Pose::A).unwrap();
    for control in BodySpec::CONTROLS {
        let mut edited = body;
        assert!(edited.set(control, if control == "height" { 206. } else { 75. }));
        let surface = sculpt(&edited);
        assert!(surface.iter().all(|v| v.is_finite()));
        assert!(configure(&edited, Pose::A) != neutral || surface != shape
            || archive.evaluate(&edited, Pose::A).unwrap().positions != sample.positions, "{control} had no effect");
    }
}

#[test]
fn flex_activates_knee_fairing_and_lip_alignment_follows_jaw_weight() {
    let base = [
        [13.8, 51.2, -10.25], [35., 51., -10.], [8., 69., -10.], [0., 40., -10.],
        [1., 155.68, 13.], [1., 155.68, 13.],
    ];
    let bindings = [rigid(3), rigid(3), rigid(3), rigid(3), rigid(113), rigid(114)];
    let anatomy = shape::Anatomy::new(&base, &bindings, &[[0, 1, 2], [0, 2, 3], [0, 3, 1]]);
    let mut p = [0.; PARAMETERS];
    let mut points = base;
    points[0][2] = -20.;
    anatomy.fair(&mut points, &p);
    assert_eq!(points[0][2], -20.);
    p[62] = 1.2;
    anatomy.fair(&mut points, &p);
    close(points[0][2] as f64, -10. - 10. * 0.43_f64.powi(18));
    assert_eq!(&points[1..], &base[1..]);
    let mut shape = base.as_flattened().to_vec();
    anatomy.sculpt(&base, &BodySpec::default().normalized(), &mut shape);
    assert!((shape[13] - shape[16] - 0.172).abs() < 0.00002);
}

#[test]
fn forefoot_uses_mirrored_grooves_pads_and_nail_masks() {
    let base = [[18.86, 1.8, 12.79], [-18.86, 1.8, 12.79], [17.66, 1.85, 12.04], [18., 1., -8.]];
    let bindings = [rigid(4), rigid(20), rigid(4), rigid(4)];
    let anatomy = shape::Anatomy::new(&base, &bindings, &[]);
    let mut shape = base.as_flattened().to_vec();
    anatomy.sculpt(&base, &BodySpec::default().normalized(), &mut shape);
    assert!(anatomy.regions[0].toe_grooves > 0.99);
    assert!(anatomy.regions[2].toenails > 0.99);
    let groove = anatomy.regions[0].skin_tint();
    assert!(groove[0] < 0.8 && groove[1] < groove[0]);
    assert_eq!(groove, anatomy.regions[1].skin_tint());
    assert!(shape[2] < 12. && shape[1] < 1.5);
    assert_eq!(&shape[3..6], &[-shape[0], shape[1], shape[2]]);
    assert_eq!(&shape[9..], &base[3]);
}

fn unfamiliar_body_names() -> Archive {
    let mut f = fixture();
    // Both spinal helpers have names the mapper would otherwise recognise.
    for i in NATIVE_JOINTS[..21].iter().copied().chain([34, 36]) {
        f.joints[i as usize] = json::s(format!("landmark_{i}"));
    }
    f.read().unwrap()
}

#[test]
fn unfamiliar_mhr_names_keep_the_same_bind_skin_and_all_stance_channels() {
    let body = BodySpec::default();
    let named = fixture().read().unwrap().prepare(&body, HumanoidLod::Studio, 0, None).unwrap();
    let inferred = unfamiliar_body_names().prepare(&body, HumanoidLod::Studio, 0, None).unwrap();
    let n = CHARACTER_JOINTS.len();
    assert_eq!(inferred.skeleton.joints[..n], named.skeleton.joints[..n]);
    assert_eq!(inferred.part.weights, named.part.weights);
    assert_eq!(inferred.stances, named.stances);
}

#[test]
fn mhr_inference_rejects_ambiguous_toes_and_disconnected_arms() {
    let mut archive = unfamiliar_body_names();
    let body = BodySpec::default();
    archive.joints[6].parent = Some(4);
    archive.joints[6].offset = [0., -3., 9.];
    assert!(matches!(archive.stance_clips(&body), Err(Error::Corrupt("missing MHR body joint"))));
    archive.joints[5].name = "toe_l".into();
    assert_eq!(archive.stance_clips(&body).unwrap().len(), 7);
    // The wrist still lies on the left but no longer descends from the upper arm.
    archive.joints[41].parent = Some(38);
    assert!(matches!(archive.stance_clips(&body), Err(Error::Corrupt("missing MHR body joint"))));
}

#[test]
fn retarget_preserves_world_pose_and_compiles_a_seamed_skinned_glb() {
    let archive = fixture().read().unwrap();
    let body = BodySpec { height: 182., ..BodySpec::default() };
    let Prepared { skeleton, part, stances: clips, corrections } = archive.prepare(
        &body, HumanoidLod::Studio, 0, None,
    ).unwrap();
    assert!(corrections.is_none());
    assert_eq!(clips, archive.stance_clips(&body).unwrap());
    let limits = Limits::default();
    let mut ctx = mesh::Context::default();
    skeleton.validate(&limits, &mut ctx).unwrap();
    let count = skeleton.joints.len();
    // This fixture supplies the body, jaw, eyes and left thumb. All other
    // native joints must appear exactly once as named auxiliary bones.
    let mut targets = [None; JOINTS];
    for slot in (0..24).chain([30, 31]) { targets[NATIVE_JOINTS[slot] as usize] = Some(slot); }
    for (slot, joint) in skeleton.joints.iter().enumerate().skip(CHARACTER_JOINTS.len()) {
        let name = joint.name.strip_prefix("mhr_").unwrap();
        let source = archive.joint_names().position(|v| v == name).unwrap();
        assert!(targets[source].replace(slot).is_none());
    }
    assert_eq!(count, JOINTS + CHARACTER_JOINTS.len() - 26);
    for ((name, parent), joint) in CHARACTER_JOINTS.iter().zip(&skeleton.joints) {
        assert_eq!(*name, joint.name);
        assert_eq!(parent.map(|p| p as u32), joint.parent);
    }
    assert_eq!(part.positions.len(), 6);
    assert_eq!(part.polys.len(), 8);
    assert_eq!(part.weights.iter().map(Vec::len).max(), Some(4));
    for weights in &part.weights {
        close(weights.iter().map(|w| w.weight).sum(), 1.);
        assert!(weights.iter().all(|w| w.joint < count as u32 && w.weight > 0.));
    }
    assert_eq!(clips.len(), 7);
    let rest = archive.evaluate(&body, Pose::A).unwrap();
    for (clip, stance) in clips.iter().zip(Pose::STANCES) {
        clip.validate(&skeleton, &limits, &mut ctx).unwrap();
        assert_eq!(clip.name, format!("stance_{}", stance.name()));
        let mut local = skeleton.joints.iter()
            .map(|j| Transform { translation: j.translation, ..Transform::default() }).collect::<Vec<_>>();
        for channel in &clip.channels {
            let frame = &mut local[channel.joint as usize];
            let v = channel.keys[0].value;
            match channel.path {
                AnimationPath::Rotation => frame.rotation = v,
                AnimationPath::Translation => frame.translation = [v[0], v[1], v[2]],
                AnimationPath::Scale => frame.scale = [v[0], v[1], v[2]],
            }
        }
        let mut world = vec![IDENTITY_MATRIX; count];
        for (i, j) in skeleton.joints.iter().enumerate() {
            let parent = j.parent.map_or(IDENTITY_MATRIX, |p| world[p as usize]);
            world[i] = matrix_mul(parent, local[i].matrix().unwrap());
        }
        let sample = archive.evaluate(&body, stance).unwrap();
        // The GLB bind carries translation only. Restore each native bind
        // basis before comparing all world-space TRS components.
        for (source, &target) in targets.iter().enumerate() {
            let mut basis = rest.joints[source];
            basis.translation = [0.; 3];
            let actual = matrix_mul(world[target.unwrap()], basis.matrix().unwrap());
            let expected = sample.joints[source].matrix().unwrap();
            for (&a, &b) in actual.iter().flatten().zip(expected.iter().flatten()) { close(a, b); }
        }
    }
    let spec = crate::humanoid::HumanoidSpec { body, ..Default::default() };
    let form = crate::humanoid::anatomy::Form::new(&spec);
    let rig = crate::humanoid::clips::rig(&form, &skeleton.global_translations().unwrap());
    let gaits = ["idle", "walk", "run"].map(|name| {
        let clip = crate::character::clips::clip(name, &rig).unwrap();
        clip.validate(&skeleton, &limits, &mut ctx).unwrap();
        clip
    });
    let (import, paint) = Part::export_merged_indexed("humanoid", &[part], &limits, None).unwrap();
    let mut operations = vec![
        Operation::SetSkeleton { skeleton },
        Operation::Surface(SurfaceOperation::Material { material: 0, value: SurfaceMaterial::default() }),
        import,
    ];
    operations.extend(paint);
    operations.extend(clips.into_iter().chain(gaits).map(|clip| Operation::SetClip { clip }));
    let mut doc = Document::new(limits).unwrap();
    doc.apply(Transaction { request_id: "body".into(), expected: doc.head(), operations }, None).unwrap();
    let compiled = doc.compile(None).unwrap();
    assert_eq!(compiled.glb, doc.compile(None).unwrap().glb);
    assert_eq!(compiled.vertices, 7);
    assert_eq!(compiled.triangles, 8);
    close(compiled.bounds[1][1] as f64, 1.82);
    let model = SkinnedModel::parse_glb_validated(&compiled.glb).unwrap();
    assert_eq!(model.joint_count(), count);
    assert!(model.joint_node("hand_l").is_some());
    assert!(model.gait_clips().is_some());
    assert!(model.clip_index_exact("stance_reach").is_some());
    let parsed = makepad_gltf::load_gltf_from_bytes(&compiled.glb, None).unwrap();
    let primitive = &parsed.document.meshes_slice()[0].primitives[0];
    for key in ["NORMAL", "TANGENT", "TEXCOORD_0", "JOINTS_0", "WEIGHTS_0"] {
        assert!(primitive.attributes.contains_key(key), "{key} missing");
    }
    let data = makepad_gltf::decode_mesh_primitive(&parsed, 0, 0).unwrap();
    let uv = data.texcoords0.unwrap();
    let n = data.normals.unwrap();
    let t = data.tangents.unwrap();
    let seam = [0., 1.].map(|u| uv.iter().position(|&v| v == [u, 0.5]).unwrap());
    assert_eq!(data.positions[seam[0]], data.positions[seam[1]]);
    assert_eq!(n[seam[0]], n[seam[1]]);
    for (normal, [x, y, z, sign]) in n.into_iter().zip(t) {
        let n = normal.map(f64::from);
        let t = [x, y, z].map(f64::from);
        close(crate::transform::dot(n, n), 1.);
        close(crate::transform::dot(t, t), 1.);
        close(crate::transform::dot(n, t), 0.);
        assert_eq!(sign.abs(), 1.);
    }
}

#[test]
fn static_display_bakes_full_correctives_without_overwriting_authored_details() {
    use crate::humanoid::clips::bake_stance;
    use crate::transform::transform_vector;
    let mut f = fixture();
    // Let left-arm abduction drive the sample's final rotation feature.
    f.arrays.get_mut("paramCol").unwrap().1[5] = 44;
    let archive = f.read().unwrap();
    let body = BodySpec::default();
    let Prepared { mut skeleton, mut part, stances, corrections } = archive.prepare(
        &body, HumanoidLod::Studio, 0, Some(Pose::T),
    ).unwrap();
    assert_eq!(stances.len(), 1);
    assert_eq!(stances[0].name, "stance_t");
    let offsets = corrections.unwrap();
    assert!(offsets[0][1].abs() > 0.05);
    let expected = archive.evaluate(&body, Pose::T).unwrap();
    let detail = part.positions[0];
    let shift = [0.002, 0., -0.003];
    part.positions[0] = add(detail, shift);
    part.vertex(detail, crate::character_mesh::w1(4));
    let mut parts = [part];
    let (matrices, _) = bake_stance(&mut skeleton, &stances[0], 0., &mut parts, Some(&offsets)).unwrap();
    for (i, source) in [0, 3, 2, 4, 5, 1].into_iter().enumerate() {
        let mut target = expected.positions[source];
        if i == 0 { target = add(target, transform_vector(matrices[4], shift)); }
        for axis in 0..3 { close(parts[0].positions[i][axis], target[axis]); }
    }
    let moved = transform_point(matrices[4], detail);
    for axis in 0..3 { close(parts[0].positions[6][axis], moved[axis]); }
}

#[test]
fn native_head_fit_and_symmetric_sculpts_leave_the_rest_of_the_body_alone() {
    use crate::character_mesh::w1;
    use crate::humanoid::params::{FaceSpec, HumanoidSpec};
    let archive = fixture().read().unwrap();
    let mut joints = [[0.; 3]; CHARACTER_JOINTS.len()];
    joints[22] = [-0.0317, 1.608, -0.108];
    joints[23] = [0.0317, 1.608, -0.108];
    let mut spec = HumanoidSpec::default();
    let mut part = Part::new("face");
    part.vertex([0., 1.5, -0.12], w1(21));
    part.vertex([0., 1.729, -0.04], w1(4));
    let head = archive.fitted_head(&spec, &joints, &part);
    close(head.k, 0.001);
    close(head.width, 1.);
    close(head.chin, 1.5);
    close(head.z, -0.04);
    for [x, y, d] in [
        [5., 5., 81.], [51., 29., 39.], [40., 91., 81.], [6., 73., 101.],
        [44., 109., 77.], [31.7, 128., 83.], [15., 47., 88.], [77., 97., 7.],
    ] {
        part.vertex(head.point(-x, y, d), w1(4));
        part.vertex(head.point(x, y, d), w1(4));
    }
    part.vertex([0.05, 0.85, -0.01], w1(0));
    let original = part.positions.clone();
    archive.sculpt_face(&spec, &head, &mut part);
    assert_eq!(original, part.positions);
    for control in FaceSpec::CONTROLS {
        for amount in [-100., 100.] {
            part.positions.clone_from(&original);
            spec.face = FaceSpec::default();
            assert!(spec.face.set(control, amount));
            let head = archive.fitted_head(&spec, &joints, &part);
            archive.sculpt_face(&spec, &head, &mut part);
            assert_ne!(original, part.positions, "inactive native control {control}");
            assert_eq!(original.last(), part.positions.last());
            for pair in part.positions[2..].chunks_exact(2) {
                close(pair[0][0], -pair[1][0]);
                close(pair[0][1], pair[1][1]);
                close(pair[0][2], pair[1][2]);
            }
        }
    }
}

#[test]
fn native_pbr_regions_use_independent_uvs_and_details_follow_the_outer_skin() {
    use crate::character_mesh::w1;
    use crate::humanoid::{face::Head, params::HumanoidSpec};
    let archive = fixture().read().unwrap();
    let head = Head::new(&HumanoidSpec::default(), 0.229, 1.73);
    let palette = fixture_palette();
    let mut part = Part::new("face");
    let eye = head.eye_center();
    let line = head.lip_line(5.);
    for [x, y, d] in [
        [-eye + 0.52, 108.71, 80.], [eye - 0.52, 108.71, 81.], [eye, 114.3, 78.],
        [5., line, 90.], [5., line - 4., 90.], [48., 88., 64.], [48., 88., -65.],
        [eye, 128., 80.], [eye, 128., 84.], [7., 66., 102.],
    ] {
        let v = [[x - 0.3, y - 0.1], [x + 0.3, y - 0.1], [x, y + 0.2]]
            .map(|[a, b]| part.vertex(head.point(a, b, d), w1(4)));
        part.poly(v.to_vec(), vec![[0.; 2]; 3], palette.skin);
    }
    archive.shade_face(&head, &mut part, &palette);
    assert_eq!(part.polys.iter().map(|p| p.material).collect::<Vec<_>>(), [3, 3, 5, 8, 4, 2, 1, 2, 2, 2]);
    for poly in &part.polys[..2] {
        for d in 0..2 { close(poly.uvs.iter().map(|uv| uv[d]).sum::<f64>() / 3., 0.5); }
    }
    let first = part.positions.len();
    part.vertex(head.point(eye, 128., 60.), w1(27));
    part.vertex(head.point(7., 66., 156.), w1(4));
    archive.conform_details(&head, &mut part, first);
    close(head.local(part.positions[first])[2], 84.88);
    close(head.local(part.positions[first + 1])[2], 102.647);
}
