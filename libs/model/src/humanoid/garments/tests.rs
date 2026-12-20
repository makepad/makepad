#![forbid(unsafe_code)]

use super::*;
use super::super::{anatomy::{self, Form}, clips, skin::Palette};
use crate::character_mesh::w1;
use crate::humanoid::tests::posed_surface;
use makepad_csg_mesh::mesh_min_distance;

fn verify(part: &Part, joints: usize, first: u32, end: u32) {
    assert!(!part.polys.is_empty(), "{}", part.name);
    assert_eq!(part.positions.len(), part.weights.len());
    assert_eq!(part.positions.len(), part.colors.len());
    for (p, weights) in part.positions.iter().zip(&part.weights) {
        assert!(p.iter().all(|v| v.is_finite()));
        assert!((1..=4).contains(&weights.len()));
        assert!(weights.iter().all(|w| (w.joint as usize) < joints && w.weight > 0.));
        assert!((weights.iter().map(|w| w.weight).sum::<f64>() - 1.).abs() < 1e-9);
    }
    for poly in &part.polys {
        assert!((first..end).contains(&poly.material));
        assert_eq!(poly.vertices.len(), poly.uvs.len());
        assert!(poly.uvs.iter().flatten().all(|u| u.is_finite()));
        assert!(poly.vertices.iter().all(|&v| (v as usize) < part.positions.len()));
    }
}

#[test]
fn clipped_pattern_keeps_barycentric_binding_and_clearance() {
    let spec = HumanoidSpec::default();
    let form = Form::new(&spec);
    let fit = Measures::new(&form.joints, form.u);
    let make = |ease| {
        let mut g = GarmentSpec::new("tshirt");
        g.ease = ease;
        let draft = panels::Pattern::draft(&g, &fit).unwrap();
        let mut body = Part::new("bind");
        for (x, y) in [(-0.04, 0.04), (0.04, 0.04), (0.04, -0.02), (-0.04, -0.02)] {
            body.vertex([x, draft.hem + y, -0.08], w1(u32::from(y > 0.)));
        }
        body.poly(vec![0, 1, 2, 3], Vec::new(), 0);
        let mut part = Part::new("panel");
        let mut cut = [0.; 4];
        draft.cut(&mut part, &body, &panels::body_normals(&body), 3, &[f64::NEG_INFINITY; 4], &mut cut);
        verify(&part, 2, 3, 4);
        assert!(cut[0] > 0. && cut[3] < 0.);
        let mut outside = 0f64;
        for (p, w) in part.positions.iter().zip(&part.weights) {
            if (p[1] - draft.hem).abs() > 1e-8 || p[2] >= -0.08 { continue; }
            assert_eq!(w.len(), 2);
            assert!((w[0].weight - 2. / 3.).abs() < 1e-8);
            assert!((w[1].weight - 1. / 3.).abs() < 1e-8);
            outside = outside.max(-0.08 - p[2]);
        }
        outside
    };
    let fitted = make(-1.);
    assert!(fitted > 0.002 && make(0.9) > fitted + 0.015);
}

#[test]
fn adjacent_folds_share_the_binding_on_their_diagonal() {
    let form = Form::new(&HumanoidSpec::default());
    let fit = Measures::new(&form.joints, form.u);
    let g = GarmentSpec::new("tshirt");
    let draft = panels::Pattern::draft(&g, &fit).unwrap();
    let mut body = Part::new("front");
    let corners = [(-0.04, 0.145), (0.04, 0.145), (0.04, 0.078), (-0.04, 0.078)];
    for (i, (x, y)) in corners.into_iter().enumerate() {
        body.vertex([x, draft.hem + y, -0.09], w1(i as u32));
    }
    body.poly(vec![0, 1, 2, 3], Vec::new(), 0);
    let mut cloth = Part::new("shirt");
    draft.cut(&mut cloth, &body, &panels::body_normals(&body), 3, &[f64::NEG_INFINITY; 4], &mut [0.; 4]);
    verify(&cloth, 4, 3, 4);
    let diagonal: Vec<_> = cloth.weights.iter().enumerate().filter(|(_, w)|
        w.len() == 2 && w[0].joint == 0 && w[1].joint == 2).collect();
    assert_eq!(diagonal.len(), 1);
    let (middle, w) = diagonal[0];
    assert_eq!(w[0].weight, 0.5);
    for end in [0, 2] {
        let half = [middle as u32, end];
        for pair in [half, [end, middle as u32]] {
            let faces = cloth.polys.iter().filter(|face| {
                let v = &face.vertices;
                (0..3).any(|i| [v[i], v[(i + 1) % 3]] == pair)
            });
            assert_eq!(faces.count(), 1, "unsewn or doubled edge {pair:?}");
        }
    }
}

#[test]
fn wide_trousers_tuck_inside_a_boot() {
    let form = Form::new(&HumanoidSpec::default());
    let fit = Measures::new(&form.joints, form.u);
    let mut g = GarmentSpec::new("trousers");
    g.ease = 1.;
    let pattern = panels::Pattern::draft(&g, &fit).unwrap();
    let mut body = Part::new("calf");
    let shaft = fit.legs[1][2][1] + 0.20;
    for (x, y) in [(0.06, 0.060), (0.13, 0.060), (0.13, -0.035), (0.06, -0.035)] {
        body.vertex([x, shaft + y, -0.08], w1(18));
    }
    body.poly(vec![0, 1, 2, 3], Vec::new(), 0);
    let mut cloth = Part::new("trousers");
    let outer: Vec<_> = body.positions.iter().map(|p| shaft - p[1]).collect();
    pattern.cut(&mut cloth, &body, &panels::body_normals(&body), 3, &outer, &mut [0.; 4]);
    verify(&cloth, form.joints.len(), 3, 4);
    assert!(cloth.positions.iter().any(|p| p[1] > shaft && p[2] < -0.105));
    assert!(cloth.positions.iter().any(|p| p[1] < shaft));
    assert!(cloth.positions.iter().all(|p| p[1] > shaft || (-0.081..-0.08).contains(&p[2])));

    // At the same station, a gathered cargo cuff already fits the
    // 24 mm boot allowance before the trouser enters the shaft.
    let mut cargo = GarmentSpec::new("cargo");
    cargo.ease = 0.19;
    let draft = panels::Pattern::draft(&cargo, &fit).unwrap();
    let mut cloth = Part::new("cargo");
    draft.cut(&mut cloth, &body, &panels::body_normals(&body), 3, &outer, &mut [0.; 4]);
    verify(&cloth, form.joints.len(), 3, 4);
    let room = cloth.positions.iter().filter(|p| p[1] > shaft + 0.05)
        .map(|p| -0.08 - p[2]).fold(0., f64::max);
    assert!((0.008..0.024).contains(&room), "cargo flare above boot {room}");
}

#[test]
fn two_patterns_cannot_remove_the_skin_in_a_gap() {
    let mut spec = HumanoidSpec::default();
    spec.outfit = ["tshirt", "shorts"].map(GarmentSpec::new).into();
    spec.outfit[0].hem = Some(0.1);
    let form = Form::new(&spec);
    let fit = Measures::new(&form.joints, form.u);
    let mut body = Part::new("waist");
    for (x, y) in [(-0.04, 0.065), (0.04, 0.065), (0.04, -0.027), (-0.04, -0.027)] {
        body.vertex([x, fit.waist + y, -0.08], w1(1));
    }
    body.poly(vec![0, 1, 2, 3], Vec::new(), 0);
    let garments = build(&spec, &mut body, &form.joints, &mut Vec::new(), &Limits::default()).unwrap();
    assert_eq!(garments.len(), 2);
    assert_eq!(body.polys.len(), 1);
}

#[test]
fn trousers_have_front_and_back_depth_across_both_hip_joins() {
    let mut spec = HumanoidSpec::default();
    spec.outfit = ["tank", "leggings"].map(GarmentSpec::new).into();
    spec.body.bust = 48.;
    spec.body.waist = -42.;
    let form = Form::new(&spec);
    let mut materials = Vec::new();
    let palette = Palette::new(&spec, &mut materials);
    let mut body = anatomy::build(&form, &spec, &palette);
    let parts = build(&spec, &mut body, &form.joints, &mut materials, &Limits::default()).unwrap();
    let cloth = parts.iter().find(|p| p.name == "leggings").unwrap();
    let surface = detail::Front::new(cloth);
    for j in [13, 17] {
        let leg = form.joints[j];
        for i in 0..15 {
            let y = leg[1] - (0.023 + i as f64 * 0.008) * form.u;
            for dx in [-0.027, 0., 0.027] {
                let x = leg[0] + dx * form.u;
                let front = surface.trace(cloth, x, y, -1.).expect("missing front");
                let back = surface.trace(cloth, x, y, 1.).expect("missing back");
                let depth = back.p[2] - front.p[2];
                assert!(depth > 0.11 * form.u, "collapsed leg at {x}, {y} has depth {depth}");
            }
        }
    }
}

#[test]
fn pressed_skirt_bridges_both_thighs_and_shoes_follow_the_last() {
    let mut spec = HumanoidSpec::default();
    spec.body.hips = 100.;
    spec.body.seat = 100.;
    spec.body.foot_length = 100.;
    spec.body.shoulders = -100.;
    spec.body.fullness = 75.;
    spec.outfit = ["foldover_sweater", "pleated_skirt", "boots"].map(GarmentSpec::new).into();
    spec.outfit[1].pleats = Some(20);
    spec.outfit[1].hem = Some(0.61);
    let form = Form::new(&spec);
    let mut materials = Vec::new();
    let palette = Palette::new(&spec, &mut materials);
    let mut body = anatomy::build(&form, &spec, &palette);
    let first = spec.material_base + materials.len() as u32;
    let before = body.polys.len();
    let mut garments = build(&spec, &mut body, &form.joints, &mut materials, &Limits::default()).unwrap();
    assert_eq!(garments.len(), 3);
    for part in &garments {
        verify(part, form.joints.len(), first, spec.material_base + materials.len() as u32);
    }
    assert!(body.polys.len() < before);
    assert!(body.polys.iter().all(|p| p.vertices.iter().any(|&v| body.positions[v as usize][1] > 0.08 * form.u)));
    let skirt = garments.iter().find(|p| p.name == "pleated_skirt").unwrap();
    assert!(skirt.weights.iter().any(|w| w.iter().any(|v| (13..=16).contains(&v.joint)) &&
        w.iter().any(|v| (17..=20).contains(&v.joint))));
    let hem = &skirt.positions[skirt.positions.len() - 100..];
    let weights = &skirt.weights[skirt.weights.len() - 100..];
    for (p, w) in hem.iter().zip(weights) {
        assert!(p[1] < form.joints[14][1], "the test needs a hem below the knee");
        let shin: f64 = w.iter().filter(|v| matches!(v.joint, 14 | 18)).map(|v| v.weight).sum();
        let thigh: f64 = w.iter().filter(|v| matches!(v.joint, 13 | 17)).map(|v| v.weight).sum();
        assert!(shin < 0.15 && thigh > 0.55, "pleat pinned to a moving calf");
    }
    let radius = |v: V| v[0].phypot(v[2]);
    assert!(hem.chunks_exact(5).filter(|fold| radius(fold[3]) > radius(fold[4]) + 0.005).count() >= 14);
    let boots = garments.iter().find(|p| p.name == "boots").unwrap();
    assert!(boots.positions.iter().any(|p| p[1] == 0.));
    assert!(boots.positions.iter().all(|p| p[1] >= 0.));
    assert!(boots.positions.iter().any(|p| p[2] < -form.foot_length * 0.70));
    let rest = boots.positions.clone();
    let rig = clips::rig(&form, &form.joints);
    let stride = clips::stances(&spec, &rig).into_iter().find(|c| c.name == "stance_stride").unwrap();
    clips::bake_stance(&mut form.skeleton(), &stride, 0., &mut garments, None).unwrap();
    let boots = garments.iter().find(|p| p.name == "boots").unwrap();
    for (p, posed) in rest.iter().zip(&boots.positions) {
        if p[1] != 0. { continue; }
        let travel = (posed[2] - p[2]) * p[0].signum();
        assert!(travel > 0.10 * form.u, "sole on the wrong leg or collapsed in stride");
    }
}

fn fitted_skirt(spec: &mut HumanoidSpec, hem: f64) -> (Form, Part, Part) {
    let mut g = GarmentSpec::new("pleated_skirt");
    g.hem = Some(hem);
    g.pleats = Some(24);
    spec.outfit = vec![g];
    let form = Form::new(spec);
    let mut materials = Vec::new();
    let palette = Palette::new(spec, &mut materials);
    let mut body = anatomy::build(&form, spec, &palette);
    let mut parts = build(spec, &mut body, &form.joints, &mut materials, &Limits::default()).unwrap();
    (form, body, parts.pop().unwrap())
}

fn running_clearance(hem: f64) {
    let mut spec = HumanoidSpec::default();
    spec.body.height = 172.;
    spec.body.frame = -32.;
    spec.body.fullness = -14.;
    spec.body.hips = 28.;
    spec.body.leg_length = 14.;
    spec.body.neck_length = 17.;
    let (form, body, skirt) = fitted_skirt(&mut spec, hem);
    let skeleton = form.skeleton();
    let rig = clips::rig(&form, &form.joints);
    let clip = crate::character::clips::clip("run", &rig).unwrap();
    let mut crossings = Vec::new();
    for frame in 0..24 {
        let time = frame as f64 / 24. * clip.duration();
        let local = crate::RigState::default().sample_clip(&skeleton, &clip, time).unwrap();
        let (world, _) = crate::rig_control::globals(&skeleton, &local).unwrap();
        let legs = posed_surface(&body, &form.joints, &world, |p| p[1] <= form.hip && p[0].abs() <= 0.30 * form.u);
        let skirt = posed_surface(&skirt, &form.joints, &world, |_| true);
        if let Some(hit) = mesh_min_distance(&skirt, &legs, 0.0002) {
            crossings.push((frame, hit.tri_a, hit.point_a));
        }
    }
    assert!(crossings.is_empty(), "hem {hem} touches leg at {crossings:?}");
}

#[test]
fn pleated_hem_clears_the_running_legs() { running_clearance(0.31); }

#[test]
fn below_knee_pleats_clear_the_running_legs() { running_clearance(0.61); }

fn hand_clearance(samples: &[(&str, usize)]) {
    let mut spec = HumanoidSpec::default();
    spec.body = crate::humanoid::BodySpec {
        height: 172., frame: -37., fullness: -16., shoulders: -39., chest: -14., deltoids: -22.,
        upper_arms: -23., forearms: -12., hand_size: -8., bust: 38., waist: -23., hips: 26.,
        leg_length: 14., neck_width: -38., neck_length: 17., ..Default::default()
    };
    let (form, body, skirt) = fitted_skirt(&mut spec, 0.31);
    let skeleton = form.skeleton();
    let rig = clips::rig(&form, &form.joints);
    let mut poses = clips::stances(&spec, &rig);
    for pose in &mut poses { clips::fingertips(pose, &skeleton); }
    let parts = [body, skirt];
    let motion = clips::operations(&spec, &rig, &skeleton, poses, &parts).unwrap();
    let [body, skirt] = &parts;
    let wrist = form.at("hand_r")[0] - 0.038 * form.u;
    let mut crossings = Vec::new();
    for &(name, count) in samples {
        let clip = motion.iter().find_map(|op| match op {
            crate::Operation::SetClip { clip } if clip.name == name => Some(clip), _ => None,
        }).unwrap();
        for frame in 0..count {
            let time = frame as f64 / count as f64 * clip.duration();
            let local = crate::RigState::default().sample_clip(&skeleton, clip, time).unwrap();
            let (world, _) = crate::rig_control::globals(&skeleton, &local).unwrap();
            let surface = posed_surface(skirt, &form.joints, &world, |_| true);
            if name == "idle" && frame == 0 {
                for sign in [-1., 1.] {
                    let hand = posed_surface(body, &form.joints, &world, |p| p[0] * sign > wrist);
                    assert!(mesh_min_distance(&surface, &hand, 0.5 * form.palm_width).is_some(),
                        "resting hand {sign} hangs too far away from the pleats");
                }
            }
            let hands = posed_surface(body, &form.joints, &world, |p| p[0].abs() > wrist);
            if let Some(hit) = mesh_min_distance(&surface, &hands, 0.0002) {
                let id = skirt.polys[hit.tri_a as usize].vertices[0] as usize;
                let mm = skirt.positions[id].map(|v| (v * 1000.).round() as i32);
                crossings.push((name, frame, mm, hit.point_a));
            }
        }
    }
    assert!(crossings.is_empty(), "hand in pleats at {crossings:?}");
}

#[test]
fn hands_clear_the_pleats_at_rest() {
    hand_clearance(&[("idle", 8), ("stance_relaxed", 1), ("stance_contrapposto", 1), ("stance_stride", 1)]);
}

#[test]
fn hands_clear_the_pleats_in_motion() { hand_clearance(&[("walk", 12), ("walk_back", 12), ("run", 12)]); }

#[test]
fn sleeve_and_hem_controls_change_the_exposed_skin() {
    let mut spec = HumanoidSpec::default();
    spec.body.arm_length = 100.;
    spec.body.upper_arms = 100.;
    spec.body.waist = -100.;
    spec.body.frame = -100.;
    spec.outfit = vec![GarmentSpec::new("hoodie")];
    let form = Form::new(&spec);
    let mut materials = Vec::new();
    let palette = Palette::new(&spec, &mut materials);
    let mut body = anatomy::build(&form, &spec, &palette);
    let original = body.polys.clone();
    let mut fit = |sleeve, hem| {
        body.polys.clone_from(&original);
        spec.outfit[0].sleeve = Some(sleeve);
        spec.outfit[0].hem = Some(hem);
        let first = spec.material_base + materials.len() as u32;
        let parts = build(&spec, &mut body, &form.joints, &mut materials, &Limits::default()).unwrap();
        let part = &parts[0];
        verify(part, form.joints.len(), first, spec.material_base + materials.len() as u32);
        if hem == 1. {
            let mut bridge = false;
            for (p, w) in part.positions.iter().zip(&part.weights) {
                if p[1] > form.hip - 0.145 * form.u { continue; }
                assert!(p[0].phypot(p[2]) > 0.040 * form.u, "hem follows inseam");
                bridge |= w.iter().any(|a| a.joint == 13) && w.iter().any(|a| a.joint == 17);
            }
            assert!(bridge, "long hem must hang across both legs");
        }
        let span = part.positions.iter().map(|p| p[0].abs()).fold(0., f64::max);
        (body.polys.len(), span)
    };
    let cropped = fit(0.30, 0.25);
    let long = fit(1., 1.);
    assert!(cropped.0 > long.0 && long.1 > cropped.1 + 0.15 * form.u);
}
