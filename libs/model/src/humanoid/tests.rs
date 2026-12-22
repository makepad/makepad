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
    let form = Form::new(&spec);
    let palette = skin::Palette::new(&spec, &form.head, &mut Vec::new());
    let base = anatomy::build(&form, &spec, &palette);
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
    posed_layers(std::slice::from_ref(part), bind, world, include)
}

pub(super) fn posed_layers(parts: &[Part], bind: &[V], world: &[crate::transform::Matrix4],
    include: impl Fn(V) -> bool) -> makepad_csg_mesh::bvh::Bvh {
    use makepad_csg_math::dvec3;
    use makepad_csg_mesh::{bvh::Bvh, TriMesh};
    let mut mesh = TriMesh::new();
    let mut base = 0;
    for part in parts {
        for i in 0..part.positions.len() {
            let v = part.posed(i, bind, world);
            mesh.add_vertex(dvec3(v[0], v[1], v[2]));
        }
        for poly in &part.polys {
            let ids = &poly.vertices;
            if !include(part.positions[ids[0] as usize]) { continue; }
            for edge in ids[1..].windows(2) { mesh.add_triangle(base + ids[0], base + edge[0], base + edge[1]); }
        }
        base += part.positions.len() as u32;
    }
    assert!(mesh.triangle_count() > 200);
    Bvh::build(&mesh)
}

#[test]
fn the_hairline_follows_the_nape_at_every_resolution() {
    use makepad_csg_math::dvec3;
    for lod in [HumanoidLod::Game, HumanoidLod::Medium, HumanoidLod::High, HumanoidLod::Studio] {
        let mut spec = HumanoidSpec { lod, ..Default::default() };
        spec.hair.style = "buzz".into();
        let form = Form::new(&spec);
        let mut materials = Vec::new();
        let palette = skin::Palette::new(&spec, &form.head, &mut materials);
        let mut parts = vec![anatomy::build(&form, &spec, &palette)];
        let world: Vec<_> = form.joints.iter().map(|&translation| {
            Transform { translation, ..Default::default() }.matrix().unwrap()
        }).collect();
        let skin = posed_surface(&parts[0], &form.joints, &world, |p| p[1] > form.head.chin);
        // The opaque scalp has a single boundary. The combed tips
        // above it have a separate strand material and free edges.
        let base = spec.material_base + materials.len() as u32;
        hair::build(&spec, &form.head, &mut parts, &mut materials);
        let cap = &parts[1];
        let mut edges = BTreeMap::new();
        for poly in cap.polys.iter().filter(|p| p.material == base) {
            let v = &poly.vertices;
            for (&a, &b) in v.iter().zip(v.iter().cycle().skip(1)) {
                *edges.entry((a.min(b), a.max(b))).or_insert(0) += 1;
            }
        }
        let mut rim = std::collections::BTreeSet::new();
        for ((a, b), n) in edges {
            if n == 1 { rim.extend([a, b]); }
        }
        let mut roots = 0;
        for id in rim {
            let p = cap.positions[id as usize];
            if form.head.local(p)[2] > -29. { continue; }
            let (distance, _, _) = skin.closest(dvec3(p[0], p[1], p[2])).unwrap();
            let gap = distance / form.head.k;
            assert!(gap < 3., "{lod:?} hairline {gap} mm from scalp at {:?}", form.head.local(p));
            roots += 1;
        }
        assert!(roots > 6);
    }
}

fn check_groom_clearance(style: &str, name: &str, lod: HumanoidLod, samples: usize) {
    use makepad_csg_mesh::mesh_min_distance;
    let mut spec = HumanoidSpec { lod, ..HumanoidSpec::default() };
    spec.body.frame = -32.;
    spec.body.neck_length = 17.;
    spec.body.bust = 34.;
    spec.body.shoulders = -22.;
    spec.hair.style = style.into();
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
    let palette = skin::Palette::new(&spec, &form.head, &mut materials);
    let mut body = anatomy::build(&form, &spec, &palette);
    let clothes = garments::build(&spec, &mut body, &form.joints, form.u, &mut materials, &Limits::default()).unwrap();
    let mut parts = vec![body];
    parts.extend(clothes);
    hair::build(&spec, &form.head, &mut parts, &mut materials);
    let groom = parts.last().unwrap();
    let rig = clips::rig(&form, &form.joints);
    let clip = clips::operations(&spec, &rig, &skeleton, clips::stances(&spec, &rig), &parts, None).unwrap()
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
fn waves_clear_the_foldover_collar_at_rest() { check_groom_clearance("layered_waves", "idle", HumanoidLod::Game, 8); }

#[test]
fn waves_clear_the_foldover_collar_at_speed() { check_groom_clearance("layered_waves", "run", HumanoidLod::Game, 24); }

#[test]
fn outer_locks_clear_the_yoke_at_speed() { check_groom_clearance("layered_waves", "run", HumanoidLod::Studio, 8); }

#[test]
fn the_bob_clears_the_sweater_as_the_shoulders_turn() { check_groom_clearance("bob", "run", HumanoidLod::Game, 16); }

#[test]
fn the_tail_clears_the_collar_in_a_sprint() { check_groom_clearance("ponytail", "sprint", HumanoidLod::Game, 16); }

fn verify_motion(spec: HumanoidSpec, gait: Option<(&str, f64)>) {
    let form = Form::new(&spec);
    let palette = skin::Palette::new(&spec, &form.head, &mut Vec::new());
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
    let joints = connected_shell(&body, &form, &spec, gait);
    for i in [0, 1, 2, 3, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 23, 26, 27, 44, 46, 51, 52, 54, 59] {
        assert!(joints[i], "joint {i} is detached");
    }
}

#[test]
fn the_pelvic_fold_stays_open_in_a_seat() {
    for name in ["sit", "drive"] {
        verify_motion(HumanoidSpec::default(), Some((name, 0.)));
    }
}

#[test]
fn seated_thighs_clear_the_abdomen_on_a_broad_frame() {
    let body = BodySpec {
        frame: 55., muscle: 65., thighs: 32., fullness: 33., depth: 19., hips: 23.,
        ..BodySpec::default()
    };
    for name in ["sit", "drive"] {
        verify_motion(HumanoidSpec { body, ..Default::default() }, Some((name, 0.)));
    }
}

#[test]
fn the_high_resolution_saddle_follows_the_hip_fold() {
    verify_motion(HumanoidSpec { lod: HumanoidLod::High, ..Default::default() }, Some(("drive", 0.)));
}

#[test]
fn the_mitten_has_a_mobile_thumb_and_a_joined_palm() {
    let mut request = crate::character::test_spec::spec(Vec::new());
    request.ears = "pointy".into();
    request.nose = "pointy".into();
    request.hand_style = "mitten".into();
    let spec = legacy::design(&request);
    let form = Form::fit(&spec, Some(&request));
    assert!(matches!(form.head.ears, face::Ears::Pointed));
    assert!(form.head.face.nose_bridge > 0. && form.head.face.nose_width < 0.);
    let palette = skin::Palette::new(&spec, &form.head, &mut Vec::new());
    let mut body = anatomy::build(&form, &spec, &palette);
    let mut skeleton = form.skeleton();
    assert_eq!(skeleton.joints.len(), 44);
    let pose = crate::character::clips::clip("drive", &clips::rig(&form, &form.joints)).unwrap();
    clips::bake_stance(&mut skeleton, &pose, 0., std::slice::from_mut(&mut body), None).unwrap();
    let joints = connected_shell(&body, &form, &spec, Some(("drive", 0.)));
    for i in [30, 36] {
        assert!(joints[i] && joints[i + 1] && joints[i + 4] && joints[i + 5]);
        assert!(!joints[i + 2] && !joints[i + 3]);
    }
}

fn connected_shell(body: &Part, form: &Form, spec: &HumanoidSpec, gait: Option<(&str, f64)>) -> Vec<bool> {
    use makepad_csg_math::dvec3;
    use makepad_csg_mesh::{bvh::Bvh, TriMesh};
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
    joints
}

#[test]
fn saddle_edges_reflect_across_the_pelvis_at_all_resolutions() {
    let mut spec = HumanoidSpec::default();
    let form = Form::new(&spec);
    let palette = skin::Palette::new(&spec, &form.head, &mut Vec::new());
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
fn game_swatches_keep_each_finish_and_leave_coated_lenses_separate() {
    use crate::SurfaceChannel::{BaseColor, MetallicRoughness};
    let mut part = Part::new("details");
    for p in [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.]] { part.vertex(p, Vec::new()); }
    let uv = vec![[0., 0.], [1., 0.], [0., 1.]];
    part.poly(vec![0, 1, 2], Vec::new(), 9);
    part.poly(vec![0, 1, 2], uv.clone(), 10);
    part.poly(vec![0, 1, 2], uv.clone(), 11);
    let mut lens = skin::solid([0.6; 3], 0.2);
    lens.optics.clearcoat_roughness = 0.1;
    let mut metal = skin::solid([1.; 3], 0.29);
    metal.metallic = 0.82;
    metal.double_sided = true;
    let nail = [0.74, 0.41, 0.31];
    let mut materials = vec![skin::solid(nail, 0.3), lens.clone(), metal];
    skin::pack_swatches(9, std::slice::from_mut(&mut part), &mut materials);
    assert_eq!(materials.len(), 2);
    assert_eq!(materials[0], lens);
    assert!(materials[1].double_sided);
    let channels = &materials[1].channels;
    assert_eq!(&channels[&BaseColor][0].image.pixels[..4], &skin::encode(nail, 1.));
    assert_eq!(channels[&MetallicRoughness][0].image.pixels, [255, 77, 0, 255, 255, 74, 209, 255]);
    assert_eq!(part.polys.iter().map(|p| p.material).collect::<Vec<_>>(), [10, 9, 10]);
    assert_eq!(part.polys[0].uvs, [[0.25, 0.5]; 3]);
    assert_eq!(part.polys[1].uvs, uv);
    assert_eq!(part.polys[2].uvs, [[0.75, 0.5]; 3]);
}

#[test]
fn default_humanoid_exports_skin_motion_and_indexed_morphs() {
    let spec = HumanoidSpec::default();
    let built = compile(&spec);
    assert!(built.compiled.triangles <= 12_000);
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
    let palette = skin::Palette::new(&spec, &form.head, &mut Vec::new());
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
fn groom_aliases_share_a_key_and_facial_hair_changes_it() {
    let a = HumanoidSpec::from_humanoit_json(r#"{"hair":"waves","facial_hair":"mustache"}"#).unwrap();
    let mut b = HumanoidSpec::from_humanoit_json(r#"{"hair":{"style":"layered_waves","facial_hair":"moustache"}}"#).unwrap();
    let key = |spec| program_bytes(&[ProgramOp::Humanoid(Box::new(spec))]).unwrap();
    let mustache = key(a);
    assert_eq!(mustache, key(b.clone()));
    b.hair.facial_hair = FacialHair::Beard;
    assert_ne!(mustache, key(b.clone()));
    let head = face::Head::new(&b, 0.229, 1.73);
    assert!(FacialHair::Beard.coverage(&head, 7., 13.) > 0.95);
    assert_eq!(FacialHair::Mustache.coverage(&head, 7., 13.), 0.);
    assert_eq!(FacialHair::Beard.coverage(&head, 0., 43.), 0.);
}

#[test]
fn sunglasses_frame_both_eyes_and_face_outward_at_extreme_widths() {
    let mut spec = HumanoidSpec::default();
    spec.outfit = vec![GarmentSpec::new("sunglasses")];
    for width in [-100., 100.] {
        spec.face.face_width = width;
        spec.face.eye_spacing = -width;
        let head = face::Head::new(&spec, 0.229, 1.73);
        let mut parts = Vec::new();
        accessories::build(&spec, &head, &mut parts, &mut Vec::new());
        let frame = &parts[0];
        let mut lens = [0; 2];
        for poly in &frame.polys {
            if poly.material != spec.material_base + 1 { continue; }
            let [a, b, c] = [0, 1, 2].map(|i| frame.positions[poly.vertices[i] as usize]);
            assert!(cross(sub(b, a), sub(c, a))[2] < 0.);
            let [x, y, d] = head.local(a);
            let side = usize::from(x > 0.);
            if (x.abs() - head.eye_center()).abs() < 1. && (y - 108.).abs() < 1. {
                assert!((90. ..105.).contains(&d));
            }
            lens[side] += 1;
        }
        assert!(lens[0] > 0 && lens[0] == lens[1]);
        assert!(frame.weights.iter().all(|w| w.len() == 1 && w[0].joint == 4));
    }
}

#[test]
fn opening_the_jaw_moves_the_lower_lip_in_head_units_only() {
    for h in [0.16, 0.229, 0.38] {
        let head = face::Head::new(&HumanoidSpec::default(), h, 1.73);
        let jaw = |x, y| head.deltas(head.point(x, y, 89.))[6][1] / head.k;
        assert!(jaw(0., 48.).abs() < 0.01);
        assert!((-17. ..-8.).contains(&jaw(0., 38.)));
        for y in 0..=159 {
            for x in 0..=71 {
                let opening = jaw(x as f64, y as f64);
                assert!((-17. ..=0.).contains(&opening), "jaw offset {opening} at {x},{y}");
            }
        }
    }
}

#[test]
fn the_bridge_descends_continuously_and_none_removes_the_nostrils() {
    for shape in ["normal", "pointy", "none"] {
        let mut request = crate::character::test_spec::spec(Vec::new());
        request.nose = shape.into();
        let spec = legacy::design(&request);
        let form = Form::fit(&spec, Some(&request));
        let head = &form.head;
        let palette = skin::Palette::new(&spec, head, &mut Vec::new());
        let body = anatomy::build(&form, &spec, &palette);
        let openings = body.polys.iter().filter(|p| p.material == palette.shadow).any(|p| {
            let [x, y, z] = head.local(body.positions[p.vertices[0] as usize]);
            x.abs() < 15. && (y - head.nose().0 + 6.).abs() < 4. && z > 65.
        });
        assert_eq!(openings, shape != "none");
        let mut bridge: Vec<_> = body.positions.iter().map(|&p| head.local(p)).filter(|&[x, y, z]| {
            x.abs() < 0.01 && y > head.nose().0 + 1. && y < 109. && z > 57.
        }).collect();
        bridge.sort_by(|a, b| a[1].total_cmp(&b[1]));
        assert!(bridge.len() >= 7);
        let fall = bridge[0][2] - bridge.last().unwrap()[2];
        if shape == "none" {
            assert!(fall.abs() < 7., "{bridge:?}");
        } else {
            assert!(fall > 11., "{shape} {bridge:?}");
            assert!(bridge.windows(2).all(|p| p[0][2] > p[1][2]), "{shape} {bridge:?}");
        }
    }
}

#[test]
fn the_beard_continues_under_the_chin_without_wrapping_the_atlas() {
    let mut spec = HumanoidSpec::default();
    spec.hair.facial_hair = FacialHair::Beard;
    let form = Form::new(&spec);
    let palette = skin::Palette::new(&spec, &form.head, &mut Vec::new());
    let body = anatomy::build(&form, &spec, &palette);
    let mut chin = false;
    let mut throat = false;
    for poly in body.polys.iter().filter(|p| p.material == palette.face) {
        for (&id, &uv) in poly.vertices.iter().zip(&poly.uvs) {
            let [x, y, z] = form.head.local(body.positions[id as usize]);
            if y < -0.5 && y > -19. && z > 22. && x.abs() < 34. {
                assert!(uv[1] > 0.90 && uv[1] < 0.99);
                let expected = skin::face_uv(x, y, z);
                assert!((uv[0] - expected[0]).abs() < 1e-12 && (uv[1] - expected[1]).abs() < 1e-12);
                chin = true;
            }
            if z < 5. && (-16. ..84.).contains(&y) && x.abs() > 20. {
                assert!((uv[0] - 0.5).abs() > 0.38);
                throat = true;
            }
        }
    }
    assert!(chin && throat);
}

#[test]
fn each_blink_closes_only_its_own_sculpted_aperture() {
    let mut spec = HumanoidSpec::default();
    let palette = skin::Palette::new(&spec, &Form::new(&spec).head, &mut Vec::new());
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

fn dressed_motion(outfit: &[&str], actions: &[&str]) -> (Form, Vec<Part>, Vec<crate::AnimationClip>) {
    dressed_body(BodySpec::default(), outfit, actions)
}

fn dressed_body(body: BodySpec, outfit: &[&str], actions: &[&str]) -> (Form, Vec<Part>, Vec<crate::AnimationClip>) {
    let spec = HumanoidSpec {
        body, outfit: outfit.iter().map(|k| GarmentSpec::new(k)).collect(), ..Default::default()
    };
    let form = Form::new(&spec);
    let mut materials = Vec::new();
    let palette = skin::Palette::new(&spec, &form.head, &mut materials);
    let mut body = anatomy::build(&form, &spec, &palette);
    let wear = garments::build(&spec, &mut body, &form.joints, form.u, &mut materials, &Limits::default()).unwrap();
    let mut parts = vec![body];
    parts.extend(wear);
    let mut rig = clips::rig(&form, &form.joints);
    clips::fit_soles(&mut rig, &parts);
    let mut request = crate::character::test_spec::spec(Vec::new());
    request.clips = Some(actions.iter().map(|s| s.to_string()).collect());
    let ops = clips::operations(&spec, &rig, &form.skeleton(), vec![], &parts, Some(&request)).unwrap();
    let clips: Vec<_> = ops.into_iter().filter_map(|op| match op {
        Operation::SetClip { clip } => Some(clip), _ => None,
    }).collect();
    assert_eq!(clips.len(), actions.len());
    (form, parts, clips)
}

#[test]
fn elbows_and_knees_retain_depth_through_the_bend() {
    use crate::character_mesh::norm;
    use crate::transform::{lerp, transform_point};
    let (form, parts, actions) = dressed_motion(&[], &["walk", "run", "sprint", "sit", "drive"]);
    let skeleton = form.skeleton();
    let body = &parts[0];
    // Measure the actual outline in a plane bisecting the two bones.
    // A flat or inverted inside fold gives a small sagittal section even
    // with an unchanged width across the epicondyles.
    for (joint, width, depth) in [(7, 0.057, 0.042), (14, 0.078, 0.046)] {
        let edges: Vec<_> = body.polys.iter().flat_map(|poly| {
            let v = &poly.vertices;
            (0..v.len()).map(move |i| (v[i] as usize, v[(i + 1) % v.len()] as usize))
        }).filter(|&(a, b)| a < b && [a, b].iter().all(|&i|
            length(sub(body.positions[i], form.joints[joint])) < 0.115 * form.u)).collect();
        for action in &actions {
            for frame in 0..16 {
                let t = frame as f64 * action.duration() / 16.;
                let local = crate::RigState::default().sample_clip(&skeleton, action, t).unwrap();
                let (world, _) = crate::rig_control::globals(&skeleton, &local).unwrap();
                let [a, centre, c] = [joint - 1, joint, joint + 1].map(|i| transform_point(world[i], [0.; 3]));
                let (upper, lower) = (norm(sub(centre, a)), norm(sub(c, centre)));
                if dot(upper, lower) > 0.95 { continue; }
                let normal = norm(add(upper, lower));
                let across = norm(cross(upper, lower));
                let along = cross(across, normal);
                let mut low = [f64::INFINITY; 2];
                let mut high = [f64::NEG_INFINITY; 2];
                for &(a, b) in &edges {
                    let [p, q] = [a, b].map(|i| sub(body.posed(i, &form.joints, &world), centre));
                    let (l, r) = (dot(p, normal), dot(q, normal));
                    if (l > 0.) == (r > 0.) { continue; }
                    let v = lerp(p, q, l / (l - r));
                    for (i, axis) in [across, along].into_iter().enumerate() {
                        low[i] = low[i].min(dot(v, axis));
                        high[i] = high[i].max(dot(v, axis));
                    }
                }
                let [w, d] = [0, 1].map(|i| (high[i] - low[i]) / form.u);
                assert!(w >= width && d >= depth, "{} frame {frame}, joint {joint}: {w} × {d}", action.name);
            }
        }
    }
}

#[test]
fn tight_loops_do_not_bias_smooth_normals_towards_the_larger_panel() {
    let mut corner = Part::new("fold");
    for p in [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.], [0., 0., 0.01]] {
        corner.vertex(p, Vec::new());
    }
    corner.poly(vec![0, 1, 2], Vec::new(), 0);
    corner.poly(vec![0, 3, 1], Vec::new(), 0);
    let normals = corner.corner_normals();
    assert_eq!(normals[0], normals[3]);
    assert!((normals[0][1] - std::f64::consts::FRAC_1_SQRT_2).abs() < 1e-10);
    let hard = corner.hard(60.).corner_normals();
    assert_eq!(hard[0], [0., 0., 1.]);
    assert_eq!(hard[3], [0., 1., 0.]);
}

#[test]
fn planted_soles_keep_contact_and_match_forward_travel() {
    use crate::transform::transform_point;
    let (form, parts, clips) = dressed_motion(&["sneakers"], &["idle", "walk", "walk_back", "run", "sprint"]);
    let rig = clips::rig(&form, &form.joints);
    let skeleton = form.skeleton();
    let shoe = parts.iter().find(|p| p.name == "sneakers").unwrap();
    let sole: Vec<_> = shoe.positions.iter().enumerate().filter(|(_, p)| p[1] < 0.02 * form.u && p[0] < 0.)
        .map(|(i, _)| i).collect();
    let sprint_duty = (0.33 * rig.leg_len / rig.u / 0.88).clamp(0.31, 0.33);
    for clip in clips {
        let (duty, travel) = match clip.name.as_str() {
            "idle" => (1., 0.), "walk" => (0.6, 0.62 / 0.6), "walk_back" => (0.6, -0.5 / 0.6),
            "run" => (9. / 32., 1.25 / 0.38), "sprint" => (0.2, 1.55 / sprint_duty), _ => unreachable!(),
        };
        let mut planted = None;
        for i in 0..=96 {
            let t = i as f64 / 96.;
            let phase = duty * t;
            let local = crate::RigState::default().sample_clip(&skeleton, &clip, phase * clip.duration()).unwrap();
            let (world, _) = crate::rig_control::globals(&skeleton, &local).unwrap();
            let y = sole.iter().map(|&v| shoe.posed(v, &form.joints, &world)[1]).fold(f64::INFINITY, f64::min);
            assert!(y.abs() < 0.0025 * form.u, "{} phase {phase} sole at {y}", clip.name);
            if travel == 0. || (0.21..=0.57).contains(&t) {
                let ankle = transform_point(world[15], [0.; 3]);
                let fixed = sub(ankle, [0., 0., travel * phase * rig.leg_len]);
                let drift = length(sub(fixed, *planted.get_or_insert(fixed)));
                assert!(drift < 0.002 * form.u, "{} phase {phase} ankle drift {drift}", clip.name);
            }
        }
    }
}

#[test]
fn seated_trousers_rest_on_the_cushion_and_both_hands_follow_the_wheel() {
    use crate::transform::transform_point;
    let (form, parts, clips) = dressed_motion(&["trousers", "boots"], &["sit", "drive"]);
    let skeleton = form.skeleton();
    let rig = clips::rig(&form, &form.joints);
    for clip in clips {
        let fit = clips::support_fit(&clip, &rig, &skeleton, &parts).unwrap();
        assert!(fit.rise.abs() < 0.002, "{} cushion gap {}", clip.name, fit.rise);
        if clip.name == "sit" {
            assert!(fit.wrist.iter().all(|d| d.abs() < 0.002), "lap gaps {:?}", fit.wrist);
            continue;
        }
        for i in 0..40 {
            let phase = i as f64 / 40.;
            let local = crate::RigState::default().sample_clip(&skeleton, &clip, phase * clip.duration()).unwrap();
            let (world, _) = crate::rig_control::globals(&skeleton, &local).unwrap();
            for side in 0..2 {
                let hand = 8 + side * 4;
                let grip = transform_point(world[hand], sub(grip_socket(&rig, side).0, form.joints[hand]));
                let steer = 4.2 * (phase * std::f64::consts::TAU).sin();
                let a = (if side == 0 { -69. } else { 69. } + steer).to_radians();
                let tilt = 25f64.to_radians();
                let rim = [0.18 * a.sin(), 0.85 + 0.18 * a.cos() * tilt.cos(), -0.52 - 0.18 * a.cos() * tilt.sin()];
                assert!(length(sub(grip, rim)) < 0.0005, "phase {phase} palm {grip:?}, rim {rim:?}");
            }
        }
    }
}

#[test]
fn a_conversational_gesture_keeps_the_elbow_clear() {
    for i in 0..4 { verify_motion(HumanoidSpec::default(), Some(("chat", i as f64 / 4.))); }
}

#[test]
fn a_raised_palm_opens_the_armpit() {
    for i in 0..8 { verify_motion(HumanoidSpec::default(), Some(("wave", i as f64 / 8.))); }
}

#[test]
fn leaning_keeps_the_hand_outside_the_hip() {
    verify_motion(HumanoidSpec::default(), Some(("lean", 0.5)));
}

#[test]
fn the_folded_hand_rests_on_the_opposite_cuff() {
    for (height, frame, shirt) in [(173., 0., "tshirt"), (160., -46., "sweater"), (186., 52., "shirt")] {
        let body = BodySpec { height, frame, ..Default::default() };
        let (form, parts, clips) = dressed_body(body, &[shirt, "jeans"], &["lean"]);
        let skeleton = form.skeleton();
        let bind = &form.joints;
        for i in 0..12 {
            let t = clips[0].duration() * i as f64 / 12.;
            let local = crate::RigState::default().sample_clip(&skeleton, &clips[0], t).unwrap();
            let (world, _) = crate::rig_control::globals(&skeleton, &local).unwrap();
            let cuff = posed_layers(&parts, bind, &world, |p| p[0] < bind[7][0]);
            let hand = posed_surface(&parts[0], bind, &world, |p| p[0] > bind[12][0] - 0.018 * form.u);
            let hit = makepad_csg_mesh::mesh_min_distance(&cuff, &hand, 0.08 * form.u).unwrap();
            assert!(!hit.intersecting && hit.distance < 0.006 * form.u, "{shirt} sample {i}: {hit:?}");
        }
    }
}

#[test]
fn the_drivers_thumbs_oppose_the_fingers_around_the_rim() {
    let (form, parts, clips) = dressed_motion(&[], &["drive"]);
    let skeleton = form.skeleton();
    let local = crate::RigState::default().sample_clip(&skeleton, &clips[0], 0.).unwrap();
    let (world, _) = crate::rig_control::globals(&skeleton, &local).unwrap();
    let mut clearance = [[f64::INFINITY; 4]; 2];
    let (s, c) = 25f64.to_radians().sin_cos();
    let body = &parts[0];
    for (i, weights) in body.weights.iter().enumerate() {
        let j = weights.iter().max_by(|a, b| a.weight.total_cmp(&b.weight)).unwrap().joint;
        let digit = match j {
            8 | 12 => 0, 30 | 31 | 36 | 37 => 1, 32 | 33 | 38 | 39 | 44 | 52 => 2,
            34 | 35 | 40 | 41 | 45..=51 | 53..=59 => 3, _ => continue,
        };
        let [x, y, z] = sub(body.posed(i, &form.joints, &world), [0., 0.85, -0.52]);
        let gap = ((x.hypot(y * c - z * s) - 0.18).hypot(y * s + z * c)) - 0.016;
        let side = usize::from(x > 0.);
        clearance[side][digit] = clearance[side][digit].min(gap);
    }
    for gap in clearance {
        assert!(gap.iter().all(|d| (-0.001..0.004).contains(d)), "palm, thumb, index, fingers {gap:?}");
    }
}

#[test]
fn seated_limb_folds_keep_an_oriented_skin() {
    for name in ["sit", "drive"] { verify_motion(HumanoidSpec::default(), Some((name, 0.25))); }
}
