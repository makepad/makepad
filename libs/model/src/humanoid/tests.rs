#![forbid(unsafe_code)]

use super::*;
use crate::transform::{cross, dot, length};
use crate::{build_program, program_bytes, ProgramOp};
use makepad_render::{asset_morph::AssetMorph, skin::SkinnedModel};

#[test]
fn nested_and_flat_parameters_share_ranges_and_canonical_keys() {
    let a = HumanoidSpec::from_humanoit_json(r##"{"project":{"body":{"values":{"height":245,"armLength":-113,"legLength":51}},"face":{"jawWidth":129},"hair":"bob","eyes":"hazel","pose":"reach"}}"##).unwrap();
    let b = HumanoidSpec::from_humanoit_json(r##"{"height":210,"arm_length":-100,"leg_length":51,"jaw_width":100,"hair":{"style":"bob"},"eyes":{"iris":"hazel"},"pose":"reach"}"##).unwrap();
    assert_eq!(a.body.height, 210.);
    assert_eq!(a.body.arm_length, -100.);
    assert_eq!(a.body.leg_length, 51.);
    assert_eq!(a.face.jaw_width, 100.);
    assert_eq!(a.pose, Pose::Reach);
    let key = |spec| program_bytes(&[ProgramOp::Humanoid(Box::new(spec))]).unwrap();
    assert_eq!(key(a), key(b.clone()));
    let mut b2 = b.clone();
    b2.face.jaw_width = -1.;
    assert_ne!(key(b), key(b2));
    assert!(HumanoidSpec::from_humanoit_json(r#"{"pose":"bad"}"#).is_err());
    assert!(HumanoidSpec::from_humanoit_json(r#"{"height":170,"height":167}"#).is_err());
}

fn compile(spec: &HumanoidSpec) -> crate::BuiltProgram {
    build_program(&[ProgramOp::Humanoid(Box::new(spec.clone()))], Limits::default(),
        &mut |_| Err("no imports".into()), None).unwrap_or_else(|e| panic!("{}: {e}", spec.hair.style))
}

#[test]
fn all_editor_and_extended_sliders_reset_and_clamp() {
    let mut body = BodySpec::default();
    for (index, key) in BodySpec::CONTROLS.into_iter().enumerate() {
        assert!(!BodySpec::CONTROLS[..index].contains(&key));
        let (min, reset, max) = if key == "height" { (145., 173., 210.) } else { (-100., 0., 100.) };
        assert_eq!(body.get(key), Some(reset));
        for (requested, expected) in [(1000., max), (-1000., min), (f64::NAN, reset)] {
            assert!(body.set(key, requested));
            assert_eq!(body.get(key), Some(expected));
        }
    }
    assert_eq!(body, BodySpec::default());
    assert!(!body.set("unknown", 1.));
    let mut face = FaceSpec::default();
    for (index, key) in FaceSpec::CONTROLS.into_iter().enumerate() {
        assert!(!FaceSpec::CONTROLS[..index].contains(&key));
        for (requested, expected) in [(101., 100.), (-101., -100.), (f64::INFINITY, 0.)] {
            assert!(face.set(key, requested));
            assert_eq!(face.get(key), Some(expected));
        }
    }
    assert_eq!(face, FaceSpec::default());
}

fn sculpt_controls(indices: std::ops::Range<usize>) {
    let spec = HumanoidSpec::default();
    let palette = skin::Palette::new(&spec, &mut Vec::new());
    let base = anatomy::build(&Form::new(&spec), &spec, &palette);
    for i in indices {
        let mut edited = spec.clone();
        let key = if i < BodySpec::CONTROLS.len() {
            let key = BodySpec::CONTROLS[i];
            assert!(edited.body.set(key, if key == "height" { 192. } else { 72. }));
            key
        } else {
            let key = FaceSpec::CONTROLS[i - BodySpec::CONTROLS.len()];
            assert!(edited.face.set(key, 72.));
            key
        };
        let part = anatomy::build(&Form::new(&edited), &edited, &palette);
        assert_eq!(base.positions.len(), part.positions.len(), "{key}");
        assert!(part.positions.iter().flatten().all(|v| v.is_finite()), "{key}");
        let moved = base.positions.iter().zip(&part.positions).filter(|(p, q)| length(sub(**p, **q)) > 1e-5).count();
        assert!(moved > 3, "no anatomical response to {key}");
    }
}

#[test]
fn torso_controls_sculpt_the_surface() { sculpt_controls(0..12); }
#[test]
fn leg_controls_sculpt_the_surface() { sculpt_controls(12..21); }
#[test]
fn arm_head_and_extended_controls_sculpt_the_surface() { sculpt_controls(21..34); }
#[test]
fn facial_controls_sculpt_the_surface() { sculpt_controls(34..50); }

#[test]
fn connected_body_is_an_oriented_closed_surface_with_normalized_weights() {
    verify_shell(HumanoidSpec::default());
}

#[test]
fn studio_shell_has_no_crossings_at_the_armholes_or_webs() {
    verify_shell(HumanoidSpec { lod: HumanoidLod::Studio, ..HumanoidSpec::default() });
}

#[test]
fn broad_athletic_shell_keeps_both_armholes_and_hips_clear() {
    let mut spec = HumanoidSpec { lod: HumanoidLod::High, ..HumanoidSpec::default() };
    spec.body = BodySpec {
        height: 187., frame: 66., muscle: 72., fullness: 59., chest: 57., neck_width: 36.,
        shoulders: 31., upper_arms: 42., forearms: 26., thighs: 33., hand_size: 38., ..BodySpec::default()
    };
    verify_shell(spec);
}

#[test]
fn narrow_petite_shell_keeps_each_digit_separate() {
    let mut spec = HumanoidSpec { lod: HumanoidLod::Medium, ..HumanoidSpec::default() };
    spec.body = BodySpec {
        height: 145., frame: -70., muscle: -41., fullness: -56., shoulders: -41.,
        hand_size: -86., neck_length: -67., foot_length: -89., foot_width: -40., ..BodySpec::default()
    };
    verify_shell(spec);
}

fn extreme_shell(value: f64) {
    let mut spec = HumanoidSpec::default();
    for key in BodySpec::CONTROLS { spec.body.set(key, value); }
    for key in FaceSpec::CONTROLS { spec.face.set(key, value); }
    verify_shell(spec);
}

#[test]
fn shortest_and_narrowest_shell_has_no_crossings() { extreme_shell(-100.); }

#[test]
fn tallest_and_broadest_shell_has_no_crossings() { extreme_shell(210.); }

#[test]
fn relaxed_arms_and_fingers_clear_the_torso() {
    verify_shell(HumanoidSpec { pose: Pose::Relaxed, ..Default::default() });
}

#[test]
fn hip_shift_keeps_the_hands_outside_the_thighs() {
    verify_shell(HumanoidSpec { pose: Pose::Contrapposto, ..Default::default() });
}

#[test]
fn reaching_keeps_the_armpit_open() {
    verify_shell(HumanoidSpec { pose: Pose::Reach, ..Default::default() });
}

#[test]
fn stride_preserves_an_oriented_skin() {
    verify_shell(HumanoidSpec { pose: Pose::Stride, ..Default::default() });
}

#[test]
fn squat_preserves_the_knee_and_hip_folds() {
    verify_shell(HumanoidSpec { pose: Pose::Squat, ..Default::default() });
}

#[test]
fn t_pose_keeps_shoulders_clear() {
    verify_shell(HumanoidSpec { pose: Pose::T, ..Default::default() });
}

#[test]
fn narrow_shoulders_still_clear_the_hips_in_relaxed_stance() {
    let body = BodySpec {
        height: 172., frame: -32., fullness: -14., shoulders: -16., bust: 34.,
        waist: -24., hips: 28., leg_length: 14., neck_length: 17., ..Default::default()
    };
    verify_shell(HumanoidSpec { body, pose: Pose::Relaxed, lod: HumanoidLod::Studio, ..Default::default() });
}

#[test]
fn broad_relaxed_arms_clear_the_chest() {
    let body = BodySpec {
        height: 183., frame: 67., muscle: 73., fullness: 55., chest: 29., neck_width: 32.,
        shoulders: 36., upper_arms: 29., forearms: 28., thighs: 19., hand_size: 23., ..Default::default()
    };
    verify_shell(HumanoidSpec { body, pose: Pose::Relaxed, ..Default::default() });
}

#[test]
fn walking_arm_swing_keeps_the_elbow_clear() {
    verify_motion(HumanoidSpec::default(), Some(("walk", 0.)));
}

#[test]
fn running_push_off_keeps_the_limbs_clear() {
    verify_motion(HumanoidSpec::default(), Some(("run", 0.31)));
}

#[test]
fn running_flight_preserves_folds_at_full_flexion() {
    verify_motion(HumanoidSpec::default(), Some(("run", 0.47)));
}

#[test]
fn wide_hips_clear_a_narrow_frame() {
    let body = BodySpec {
        height: 159., frame: -48., hips: 96., shoulders: -72., thighs: 57., fullness: 36.,
        hand_size: 12., arm_length: -8., ..Default::default()
    };
    verify_shell(HumanoidSpec { body, pose: Pose::Contrapposto, ..Default::default() });
}

#[test]
fn stocky_stride_preserves_armholes() {
    let body = BodySpec {
        height: 175., frame: 63., muscle: 69., fullness: 56., chest: 55., upper_arms: 39.,
        forearms: 28., neck_width: 36., hand_size: 20., ..Default::default()
    };
    verify_shell(HumanoidSpec { body, pose: Pose::Stride, ..Default::default() });
}

#[test]
fn muscular_sprint_keeps_arms_clear() {
    let body = BodySpec {
        height: 185., frame: 39., muscle: 76., fullness: 18., chest: 45., upper_arms: 48.,
        forearms: 29., leg_length: 15., shoulders: 34., ..Default::default()
    };
    verify_motion(HumanoidSpec { body, ..Default::default() }, Some(("sprint", 0.56)));
}

#[test]
fn narrow_sprint_keeps_arms_clear() {
    let body = BodySpec {
        height: 160., frame: -51., fullness: -18., hips: 26., shoulders: -39., ..Default::default()
    };
    verify_motion(HumanoidSpec { body, ..Default::default() }, Some(("sprint", 0.56)));
}

fn verify_shell(spec: HumanoidSpec) {
    verify_motion(spec, None);
}

pub(super) fn posed_surface(part: &Part, bind: &[V], world: &[crate::transform::Matrix4],
    include: impl Fn(V) -> bool) -> makepad_csg_mesh::bvh::Bvh {
    use crate::transform::transform_point;
    use makepad_csg_math::dvec3;
    use makepad_csg_mesh::{bvh::Bvh, TriMesh};
    let mut mesh = TriMesh::new();
    for (&p, w) in part.positions.iter().zip(&part.weights) {
        let mut v = [0.; 3];
        for weight in w {
            let j = weight.joint as usize;
            let point = transform_point(world[j], sub(p, bind[j]));
            v = add(v, mul(point, weight.weight));
        }
        mesh.add_vertex(dvec3(v[0], v[1], v[2]));
    }
    for poly in &part.polys {
        let ids = &poly.vertices;
        if !include(part.positions[ids[0] as usize]) { continue; }
        for edge in ids[1..].windows(2) { mesh.add_triangle(ids[0], edge[0], edge[1]); }
    }
    assert!(mesh.triangle_count() > 200);
    Bvh::build(&mesh)
}

fn check_groom_clearance(name: &str, lod: HumanoidLod, samples: usize) {
    use makepad_csg_mesh::mesh_min_distance;
    let mut spec = HumanoidSpec { lod, ..HumanoidSpec::default() };
    spec.body.frame = -32.;
    spec.body.neck_length = 17.;
    spec.body.bust = 34.;
    spec.body.shoulders = -22.;
    spec.hair.style = "layered_waves".into();
    spec.hair.length = 0.73;
    spec.hair.volume = 0.51;
    spec.hair.wave = 0.64;
    spec.hair.part = if lod == HumanoidLod::Studio { -0.65 } else { -0.49 };
    if lod == HumanoidLod::Studio { spec.hair.bangs = 0.34; }
    spec.outfit = vec![GarmentSpec::new("foldover_sweater")];
    spec.outfit[0].ease = 0.21;
    let form = Form::new(&spec);
    let skeleton = form.skeleton();
    let mut materials = Vec::new();
    let palette = skin::Palette::new(&spec, &mut materials);
    let mut body = anatomy::build(&form, &spec, &palette);
    let clothes = garments::build(&spec, &mut body, &form.joints, &mut materials, &Limits::default()).unwrap();
    let mut parts = vec![body];
    parts.extend(clothes);
    hair::build(&spec, &form.head, &mut parts, &mut materials);
    let groom = parts.last().unwrap();
    let rig = clips::rig(&form, &form.joints);
    let clip = clips::operations(&spec, &rig, &skeleton, clips::stances(&spec, &rig), &parts).unwrap()
        .into_iter().find_map(|op| match op {
            Operation::SetClip { clip } if clip.name == name => Some(clip), _ => None,
        }).unwrap();
    let mut hits = Vec::new();
    for frame in 0..samples {
        let time = frame as f64 / samples as f64 * clip.duration();
        let local = crate::RigState::default().sample_clip(&skeleton, &clip, time).unwrap();
        let (world, _) = crate::rig_control::globals(&skeleton, &local).unwrap();
        let sweater = posed_surface(&parts[1], &form.joints, &world, |_| true);
        let hair = posed_surface(groom, &form.joints, &world, |_| true);
        if let Some(hit) = mesh_min_distance(&hair, &sweater, 0.0002) {
            let rest_mm = |part: &Part, triangle: u32| {
                let mut index = triangle as usize;
                let poly = part.polys.iter().find(|p| {
                    if index < p.vertices.len() - 2 { return true; }
                    index -= p.vertices.len() - 2;
                    false
                }).unwrap();
                form.head.local(part.positions[poly.vertices[0] as usize]).map(|v| v.round() as i32)
            };
            hits.push((frame, rest_mm(groom, hit.tri_a), rest_mm(&parts[1], hit.tri_b)));
        }
    }
    assert!(hits.is_empty(), "hair in sweater on {name} {hits:?}");
}

#[test]
fn waves_clear_the_foldover_collar_at_rest() { check_groom_clearance("idle", HumanoidLod::Game, 8); }

#[test]
fn waves_clear_the_foldover_collar_at_speed() { check_groom_clearance("run", HumanoidLod::Game, 24); }

#[test]
fn outer_locks_clear_the_yoke_at_speed() { check_groom_clearance("run", HumanoidLod::Studio, 8); }

fn verify_motion(spec: HumanoidSpec, gait: Option<(&str, f64)>) {
    use makepad_csg_math::dvec3;
    use makepad_csg_mesh::{bvh::Bvh, TriMesh};
    let form = Form::new(&spec);
    let palette = skin::Palette::new(&spec, &mut Vec::new());
    let mut body = anatomy::build(&form, &spec, &palette);
    if gait.is_some() || Pose::STANCES.contains(&spec.pose) {
        let rig = clips::rig(&form, &form.joints);
        let mut pose = if let Some((name, _)) = gait {
            crate::character::clips::clip(name, &rig).unwrap()
        } else {
            let name = format!("stance_{}", spec.pose.name());
            clips::stances(&spec, &rig).into_iter().find(|p| p.name == name).unwrap()
        };
        let mut skeleton = form.skeleton();
        clips::fingertips(&mut pose, &skeleton);
        let time = gait.map_or(0., |(_, phase)| phase * pose.duration());
        clips::bake_stance(&mut skeleton, &pose, time, std::slice::from_mut(&mut body), None).unwrap();
    }
    let mut neighbours = vec![Vec::new(); body.positions.len()];
    let mut incidence = BTreeMap::<(u32, u32), (u32, i32)>::new();
    for poly in &body.polys {
        assert_eq!(poly.vertices.len(), poly.uvs.len());
        assert!(poly.uvs.iter().flatten().all(|v| v.is_finite()));
        for (i, &v) in poly.vertices.iter().enumerate() {
            let w = poly.vertices[(i + 1) % poly.vertices.len()];
            assert_ne!(v, w);
            neighbours[v as usize].push(w);
            neighbours[w as usize].push(v);
            let edge = incidence.entry((v.min(w), v.max(w))).or_default();
            edge.0 += 1;
            edge.1 += if v < w { 1 } else { -1 };
        }
    }
    // Trace the shell from the pelvis, excluding separate detail patches
    // such as fingernails, brows and nostril linings.
    let mut shell = vec![false; body.positions.len()];
    let mut queue = vec![0u32];
    while let Some(v) = queue.pop() {
        if std::mem::replace(&mut shell[v as usize], true) { continue; }
        queue.extend_from_slice(&neighbours[v as usize]);
    }
    let mut joints = vec![false; form.joints.len()];
    for (i, weights) in body.weights.iter().enumerate() {
        let mut sum = 0.;
        assert!((1..=4).contains(&weights.len()));
        for w in weights {
            assert!(w.weight > 0. && w.weight <= 1.);
            sum += w.weight;
            joints[w.joint as usize] |= shell[i];
        }
        assert!((sum - 1.).abs() < 1e-10);
    }
    for i in [0, 1, 2, 3, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 23, 26, 27, 44, 46, 51, 52, 54, 59] {
        assert!(joints[i], "joint {i} is detached");
    }
    for ((a, b), count) in incidence {
        if shell[a as usize] {
            assert_eq!(count, (2, 0), "edge {a}–{b} at {:?}", body.positions[a as usize]);
        }
    }
    for n in body.corner_normals() { assert!((length(n) - 1.).abs() < 1e-9); }
    let mut surface = TriMesh::new();
    for &[x, y, z] in &body.positions { surface.add_vertex(dvec3(x, y, z)); }
    for poly in &body.polys {
        let v = &poly.vertices;
        if !shell[v[0] as usize] { continue; }
        for edge in v[1..].windows(2) { surface.add_triangle(v[0], edge[0], edge[1]); }
    }
    if let Some(hit) = Bvh::build(&surface).self_intersections(1).first() {
        let triangle = |id: u32| surface.triangles[id as usize];
        panic!("self-crossing at {:?} between {:?} and {:?} in {:?} {:?} {gait:?}",
            hit.at, triangle(hit.tri_a), triangle(hit.tri_b), spec.pose, spec.lod);
    }
}

#[test]
fn saddle_edges_reflect_across_the_pelvis_at_all_resolutions() {
    let mut spec = HumanoidSpec::default();
    let form = Form::new(&spec);
    let palette = skin::Palette::new(&spec, &mut Vec::new());
    for lod in [HumanoidLod::Game, HumanoidLod::Medium, HumanoidLod::High, HumanoidLod::Studio] {
        spec.lod = lod;
        let body = anatomy::build(&form, &spec, &palette);
        let mut edges = std::collections::BTreeSet::new();
        let key = |p: V| p.map(|x| (x * 1.0e6).round() as i32);
        for poly in &body.polys {
            for (i, &v) in poly.vertices.iter().enumerate() {
                let a = body.positions[v as usize];
                let b = body.positions[poly.vertices[(i + 1) % poly.vertices.len()] as usize];
                if a[1] > form.hip || a[1] < form.hip - 0.16 || a[0].abs() > 0.25 { continue; }
                if b[1] > form.hip || b[1] < form.hip - 0.16 { continue; }
                edges.insert((key(a), key(b)));
            }
        }
        assert!(edges.len() > 200);
        let reflect = |[x, y, z]: [i32; 3]| [-x, y, z];
        for &(a, b) in &edges {
            assert!(edges.contains(&(reflect(b), reflect(a))), "{lod:?} {a:?} {b:?}");
        }
    }
}

fn check_frames(bytes: &[u8]) {
    let gltf = makepad_gltf::load_gltf_from_bytes(bytes, None).unwrap();
    let mut stationary = BTreeMap::new();
    for (i, mesh) in gltf.document.meshes_slice().iter().enumerate() {
        for (j, primitive) in mesh.primitives.iter().enumerate() {
            for key in ["JOINTS_0", "WEIGHTS_0"] { assert!(primitive.attributes.contains_key(key)); }
            let p = makepad_gltf::decode_mesh_primitive(&gltf, i, j).unwrap();
            let targets = primitive.targets.as_deref().unwrap();
            assert_eq!(targets.len(), Expressions::NAMES.len());
            for target in targets {
                for lane in ["POSITION", "NORMAL"] {
                    let id = target[lane];
                    let v = makepad_gltf::read_accessor_f32x3(&gltf, id).unwrap();
                    assert_eq!(v.len(), p.positions.len());
                    if v.iter().all(|d| *d == [0.; 3]) {
                        assert_eq!(*stationary.entry(v.len()).or_insert(id), id);
                    }
                }
            }
            assert!(p.positions.iter().flatten().all(|v| v.is_finite()));
            assert!(p.texcoords0.unwrap().iter().flatten().all(|v| v.is_finite()));
            for (n, t) in p.normals.unwrap().into_iter().zip(p.tangents.unwrap()) {
                let n = n.map(f64::from);
                let dir = [t[0], t[1], t[2]].map(f64::from);
                assert!((length(n) - 1.).abs() < 1e-4);
                assert!((length(dir) - 1.).abs() < 1e-4 && t[3].abs() == 1.);
                assert!(dot(n, dir).abs() < 1e-4 && length(cross(n, dir)) > 0.999);
            }
        }
    }
    assert!(!stationary.is_empty());
}

#[test]
fn strand_masks_survive_the_skinned_material_pipeline() {
    let built = compile(&HumanoidSpec::default());
    let glb = &built.compiled.glb;
    let model = SkinnedModel::parse_glb_validated(glb).unwrap();
    let parts = model.prepare_material_parts(glb, &model.rest_gpu_flat(), usize::MAX).unwrap();
    let strand = parts.iter().find(|p| p.surface.definition.alpha_mode == 1).unwrap();
    assert!(strand.surface.definition.double_sided && strand.base.cutout());
    let threshold = (strand.surface.definition.alpha_cutoff * 255.).round() as u32;
    let (mut width, mut height, mut base) = (strand.base.width, strand.base.height, 0);
    let mut coverage = None;
    while width >= 8 && height >= 8 {
        let next = base + width * height;
        let level = &strand.base.data[base..next];
        let visible = level.iter().filter(|&&c| c >> 24 >= threshold).count();
        let darkest = level.iter().map(|&c| c & 255).min().unwrap();
        assert!(darkest > 31, "strand pigment lost under cutouts at {width}, darkest {darkest}");
        let fraction = visible as f64 / (width * height) as f64;
        let reference = *coverage.get_or_insert(fraction);
        assert!(reference > 0.4 && reference < 0.97);
        assert!((fraction - reference).abs() < 0.09, "strand coverage at {width} {fraction} vs {reference}");
        width /= 2;
        height /= 2;
        base = next;
    }
}

#[test]
fn studio_waves_and_pleats_fit_a_concurrent_build() {
    let mut spec = HumanoidSpec { lod: HumanoidLod::Studio, ..HumanoidSpec::default() };
    spec.hair.style = "layered_waves".into();
    spec.hair.length = 0.73;
    spec.hair.wave = 0.64;
    spec.hair.part = -0.65;
    spec.hair.bangs = 0.34;
    spec.hair.volume = 0.51;
    spec.outfit = ["foldover_sweater", "pleated_skirt", "boots"].map(GarmentSpec::new).into();
    spec.outfit[1].pleats = Some(24);
    spec.outfit[1].hem = Some(0.31);
    let mut limits = Limits::default();
    limits.mesh.max_bytes = 256 * 1024 * 1024;
    let built = build_program(&[ProgramOp::Humanoid(Box::new(spec))], limits,
        &mut |_| Err("no imports".into()), None).unwrap();
    let model = SkinnedModel::parse_glb_validated(&built.compiled.glb).unwrap();
    let mut rest = model.rest_gpu_flat();
    let shapes = AssetMorph::for_skin(&built.compiled.glb, &mut rest).unwrap().unwrap();
    assert_eq!(shapes.targets, Expressions::NAMES.len());
    assert!(shapes.vertices < built.compiled.vertices / 2);
}

#[test]
fn default_humanoid_exports_skin_motion_and_indexed_morphs() {
    let spec = HumanoidSpec::default();
    let built = compile(&spec);
    let asset = makepad_gltf::parse_glb_bytes(&built.compiled.glb).unwrap().document.asset;
    assert_eq!(asset.copyright.as_deref(), Some(HumanoidSource::BuiltIn.credits()));
    let model = SkinnedModel::parse_glb_validated(&built.compiled.glb).unwrap();
    assert_eq!(model.joint_count(), 60);
    assert!(model.gait_clips().is_some());
    check_frames(&built.compiled.glb);
    for name in Pose::STANCES { assert!(model.clip_index_exact(&format!("stance_{}", name.name())).is_some()); }
    let shapes = AssetMorph::parse(&built.compiled.glb, true).unwrap().unwrap();
    assert_eq!(shapes.targets, 7);
    assert!(shapes.vertices < built.compiled.triangles * 2);
    assert!(shapes.extent > 0.008);
    let mut rest = model.rest_gpu_flat();
    let packed = AssetMorph::for_skin(&built.compiled.glb, &mut rest).unwrap().unwrap();
    assert_eq!(packed.extent, shapes.extent);
    assert_eq!(packed.targets, shapes.targets);
    assert!(packed.vertices < shapes.vertices / 2);
    let stride = makepad_render::skin::SKIN_GPU_VERTEX_FLOATS;
    for (i, row) in rest.vertices.chunks_exact(stride).enumerate() {
        let column = row[stride - 1];
        for target in 0..shapes.targets {
            let original = (target * shapes.vertices + i) * 8;
            let values = &shapes.pixels[original..original + 8];
            if column < 0. {
                assert_eq!(values, &[0.; 8]);
            } else {
                let offset = (target * packed.vertices + column as usize) * 8;
                assert_eq!(&packed.pixels[offset..offset + 8], values);
            }
        }
    }
    assert!(shapes.sample(Some("idle"), 1.21).iter().filter(|&&w| w > 0.9).count() >= 2);
    let target = |name| built.document.rig().morphs.keys().position(|k| k == name).unwrap();
    let wave = packed.sample(Some("wave"), 0.5);
    assert!((wave[target("smile")] - 0.9).abs() < 1e-5);
    assert!((wave[target("jaw_open")] - 0.25).abs() < 1e-5);
    assert_eq!(wave[target("frown")], 0.);
    // At 30 Hz the authored peak at 80 ms falls between keys. Check
    // both adjacent controller samples and the interpolation between them.
    let landing = packed.sample(Some("land"), 0.1);
    assert!(landing[target("blink_l")] > 0.68);
    assert_eq!(landing[target("blink_r")], landing[target("blink_l")]);
    let lid = built.document.clips()["land"].channels.iter().find(|c| c.joint == 24).unwrap();
    let amount = |k: usize| {
        let q = lid.keys[k].value;
        2. * q[0].atan2(q[3]).to_degrees() / crate::character::clips::LID_CLOSE
    };
    let expected = 0.6 * amount(2) + 0.4 * amount(3);
    assert!((packed.sample(Some("land"), 0.08)[target("blink_l")] as f64 - expected).abs() < 1e-5);
    for joint in [22, 23] {
        let gaze = built.document.clips()["idle"].channels.iter().find(|c| c.joint == joint).unwrap();
        assert!(gaze.keys.iter().any(|k| k.value[1].abs() > 0.015));
        assert_eq!(gaze.keys[0].value, gaze.keys.last().unwrap().value);
    }
    assert_eq!(built.compiled.glb, compile(&spec).compiled.glb);
}

#[test]
fn humanoid_attribution_survives_import_and_document_roundtrip() {
    let mut spec = HumanoidSpec { animated: false, ..Default::default() };
    spec.hair.style = "bald".into();
    let glb = compile(&spec).compiled.glb;
    let ops = [ProgramOp::ImportGlb { alias: "origin".into(), prefix: "actor".into(),
        material_base: 1, transform: None }];
    let built = build_program(&ops, Limits::default(), &mut |_| Ok(glb.clone()), None).unwrap();
    assert_eq!(HumanoidSource::from_product(&ops, &built.compiled.glb), Some(HumanoidSource::BuiltIn));
    let mut doc = built.document;
    let asset = makepad_gltf::parse_glb_bytes(&built.compiled.glb).unwrap().document.asset;
    assert_eq!(asset.copyright.as_deref(), Some(HumanoidSource::BuiltIn.credits()));
    let restored = |doc:&crate::Document| crate::Document::from_bytes(
        &doc.to_bytes(None).unwrap(), Limits::default(), None).unwrap().scene().humanoid_source;
    assert_eq!(restored(&doc), Some(HumanoidSource::BuiltIn));
    doc.checkpoint(doc.head()).unwrap();
    assert_eq!(restored(&doc), Some(HumanoidSource::BuiltIn));
}

macro_rules! outfit_test {
    ($name:ident, $hair:literal, $top:literal, $bottom:literal, $feet:literal) => {
        #[test]
        fn $name() {
            let mut spec = HumanoidSpec::default();
            spec.hair.style = $hair.into();
            spec.outfit = [$top, $bottom, $feet].map(GarmentSpec::new).into();
            let built = compile(&spec);
            let model = SkinnedModel::parse_glb_validated(&built.compiled.glb).unwrap();
            assert!(model.gait_clips().is_some());
            let morph = AssetMorph::parse(&built.compiled.glb, true).unwrap().unwrap();
            assert_eq!(morph.targets, 7);
        }
    };
}
outfit_test!(bob_and_pleats, "bob", "foldover_sweater", "pleated_skirt", "heels");
outfit_test!(waves_and_suiting, "layered_waves", "blazer", "trousers", "loafers");
outfit_test!(straight_and_cargo, "long_straight", "hoodie", "cargo", "sneakers");
outfit_test!(tail_and_leggings, "ponytail", "tank", "leggings", "sneakers");
outfit_test!(curls_and_knit, "curly", "sweater", "pencil_skirt", "boots");
outfit_test!(texture_and_tee, "short_textured", "tshirt", "shorts", "barefoot");
outfit_test!(undercut_and_denim, "undercut", "jacket", "jeans", "boots");
outfit_test!(buzz_and_vest, "buzz", "tactical_vest", "cargo", "boots");
outfit_test!(braids_and_shirt, "braids", "shirt", "trousers", "loafers");
outfit_test!(updo_and_bodysuit, "updo", "bodysuit", "leggings", "heels");
outfit_test!(bald_and_casual, "bald", "tshirt", "jeans", "sneakers");

#[test]
fn static_display_bakes_stance_and_expression_with_a_grounded_bind() {
    let mut spec = HumanoidSpec { pose: Pose::Squat, animated: false, ..Default::default() };
    spec.expressions.smile = 0.81;
    let built = compile(&spec);
    assert!(built.document.clips().is_empty());
    let hips = built.document.skeleton().unwrap().joints[0].translation;
    let form = Form::new(&spec);
    assert!(hips[1] < form.joints[0][1] - 0.16);
    let rig = clips::rig(&form, &form.joints);
    let neutral = grip_socket(&rig, 1).1;
    let grip = built.document.scene().sockets["hand.r"].transform.rotation;
    let similarity = grip.iter().zip(neutral).map(|(a, b)| a * b).sum::<f64>();
    assert!(similarity.abs() < 0.99, "grip stayed in the bind pose");
    assert!(built.compiled.bounds[0][1].abs() < 1e-5);
    let morph = AssetMorph::parse(&built.compiled.glb, true).unwrap().unwrap();
    assert!(morph.sample(None, 0.).iter().all(|&w| w == 0.));
}

#[test]
fn action_library_and_locomotion_preserve_dressed_skin() {
    let mut spec = HumanoidSpec { fighter: true, pose: Pose::Contrapposto, ..Default::default() };
    spec.hair.style = "layered_waves".into();
    spec.outfit = ["foldover_sweater", "pleated_skirt", "boots"].map(GarmentSpec::new).into();
    let built = compile(&spec);
    let model = SkinnedModel::parse_glb_validated(&built.compiled.glb).unwrap();
    let lookup = |name: &str| model.clip_index_exact(name).unwrap_or_else(|| panic!("missing {name}"));
    for &name in crate::character::clips::FIGHT_CLIP_NAMES.iter()
        .chain(crate::character::clips::CLIP_NAMES).chain(crate::character::clips::TRAVERSE_CLIP_NAMES)
        .chain(&["aim", "fire", "hit", "strafe"]) {
        assert!(model.clips[lookup(name)].duration > 0., "{name}");
    }
    let gait = ["idle", "walk", "run", "stance_stride"].map(lookup);
    let audit = model.audit_deformation(&gait, 6);
    assert_eq!(audit.triangles, built.compiled.triangles);
    assert!(audit.p99_stretch < 1.5, "{audit:?}");
    assert_eq!(audit.over_3x, 0, "{audit:?}");
}

#[test]
fn shortest_neck_on_a_long_torso_keeps_room_for_the_jaw() {
    let mut spec = HumanoidSpec::default();
    spec.body = BodySpec {
        height: 210., neck_length: -100., muscle: 100., frame: 100., torso_length: 100.,
        leg_length: -100., shoulders: -100., head_size: -100., fullness: 100., ..BodySpec::default()
    };
    spec.face.chin_length = 100.;
    let form = Form::new(&spec);
    let palette = skin::Palette::new(&spec, &mut Vec::new());
    let body = anatomy::build(&form, &spec, &palette);
    let neck = form.joints[3][1];
    let chin = form.head.chin;
    assert!(form.shoulder < neck && neck < chin);
    let gap = body.positions.iter().zip(&body.weights).filter(|(_, w)| {
        w.iter().any(|b| b.joint == 3) && !w.iter().any(|b| b.joint == 4)
    }).map(|(p, _)| chin - p[1]).fold(f64::INFINITY, f64::min);
    assert!(gap.is_finite() && gap > 0.009 * form.u, "jaw clearance {gap}");
    assert!(body.positions.iter().flatten().all(|v| v.is_finite()));
}

#[test]
fn each_blink_closes_only_its_own_sculpted_aperture() {
    let mut spec = HumanoidSpec::default();
    let palette = skin::Palette::new(&spec, &mut Vec::new());
    for sign in [-1., 0., 1.] {
        spec.body.frame = -100. * sign;
        spec.face.eye_size = 100. * sign;
        spec.face.eye_spacing = 100. * sign;
        spec.face.eye_tilt = -100. * sign;
        let form = Form::new(&spec);
        let head = &form.head;
        let body = anatomy::build(&form, &spec, &palette);
        let mut open = [[f64::INFINITY, f64::NEG_INFINITY]; 2];
        let mut closed = open;
        let extend = |bounds: &mut [f64; 2], value: f64| {
            bounds[0] = bounds[0].min(value);
            bounds[1] = bounds[1].max(value);
        };
        for poly in body.polys.iter().filter(|p| p.material == palette.eye) {
            for &v in &poly.vertices {
                let p = body.positions[v as usize];
                let [x, y, _] = head.local(p);
                let side = usize::from(x > 0.);
                let keys = head.deltas(p);
                assert_eq!(keys[4 - side], [0.; 3]);
                if (x.abs() - head.eye_center()).abs() < 1.65 {
                    extend(&mut open[side], y);
                    extend(&mut closed[side], head.local(add(p, keys[3 + side]))[1]);
                }
            }
        }
        for i in 0..2 {
            let aperture = open[i][1] - open[i][0];
            let shut = closed[i][1] - closed[i][0];
            assert!(aperture > 7. && aperture < 14., "open aperture {aperture} mm");
            assert!(shut > 0. && shut < 0.85, "blink gap {shut} mm at {sign}");
        }
    }
}

#[test]
fn editor_project_recovers_control_units_and_visible_pattern_regions() {
    let source = r##"{"project":{"character":{"version":1,"settings":{
        "body":{"parameters":{"height":169,"upperArms":12,"footWidth":-9},"pose":"stride"},
        "skin":{"values":{"skinWarmth":-36,"skinMelanin":50,"skinFreckles":28,"skinRoughness":61}},
        "wardrobe":{"items":[
            {"type":"jacket","visible":false},
            {"type":"sweater","regions":{"whole":{"fabric":"wool","fit":{"ease":18},"material":{"color":"#407669"}},
               "sleeves":{"fit":{"length":71}},"waistband":{"material":{"color":"#d98c56"}}}},
            {"type":"skirt"}
        ]}
    }}}}"##;
    let s = HumanoidSpec::from_humanoit_json(source).unwrap();
    assert!(s.warnings.is_empty(), "{:?}", s.warnings);
    assert_eq!((s.body.height, s.body.upper_arms, s.body.foot_width), (169., 12., -9.));
    assert_eq!(s.pose, Pose::Stride);
    assert!((s.skin.melanin - 0.66).abs() < 1e-8);
    assert!((s.skin.warmth + 0.36).abs() < 1e-8);
    assert!((s.skin.freckles - 0.28).abs() < 1e-8);
    assert_eq!(s.outfit.len(), 2);
    assert_eq!(s.outfit[0].kind, "foldover_sweater");
    assert_eq!(s.outfit[0].color, crate::character::hex("407669"));
    assert_eq!(s.outfit[0].accent_color, crate::character::hex("d98c56"));
    assert_eq!(s.outfit[0].material, "wool");
    assert_eq!(s.outfit[0].sleeve, Some(0.71));
    assert_eq!(s.outfit[1].kind, "pleated_skirt");
    assert!(!s.has_mhr());
}

#[test]
fn standing_poses_keep_the_soles_planted_at_measured_leg_length() {
    for size in [-100., 0., 100.] {
        let mut spec = HumanoidSpec::default();
        spec.body.leg_length = size;
        spec.body.thigh_length = -size;
        let form = Form::new(&spec);
        let skeleton = form.skeleton();
        let rig = clips::rig(&form, &form.joints);
        for pose in clips::stances(&spec, &rig) {
            if !matches!(pose.name.as_str(), "stance_t" | "stance_relaxed") { continue; }
            let local = crate::RigState::default().sample_clip(&skeleton, &pose, 0.).unwrap();
            let (joints, _) = crate::rig_control::globals(&skeleton, &local).unwrap();
            for side in [0, 4] {
                let position = |i: usize| crate::transform::transform_point(joints[i + side], [0.; 3]);
                assert!(length(sub(position(15), form.joints[15 + side])) < 0.00001);
                assert!(length(sub(position(14), form.joints[14 + side])) < 0.018 * form.u);
            }
        }
    }
}
