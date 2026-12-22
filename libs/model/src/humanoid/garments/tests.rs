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
    let fit = Measures::new(&form.joints, form.u, HumanoidLod::Game);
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
    let fit = Measures::new(&form.joints, form.u, HumanoidLod::Game);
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
    let fit = Measures::new(&form.joints, form.u, HumanoidLod::Game);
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
    let fit = Measures::new(&form.joints, form.u, HumanoidLod::Game);
    let mut body = Part::new("waist");
    for (x, y) in [(-0.04, 0.065), (0.04, 0.065), (0.04, -0.027), (-0.04, -0.027)] {
        body.vertex([x, fit.waistband + y, -0.08], w1(1));
    }
    body.poly(vec![0, 1, 2, 3], Vec::new(), 0);
    let garments = build(&spec, &mut body, &form.joints, form.u, &mut Vec::new(), &Limits::default()).unwrap();
    assert_eq!(garments.len(), 2);
    assert_eq!(body.polys.len(), 1);
}

#[test]
fn open_front_reveals_the_inner_panel_at_the_chest_and_waist() {
    let mut spec = HumanoidSpec::from_humanoit_json(r#"{"outfit":[
        {"kind":"tshirt","material":"linen"},{"kind":"jacket","open":true}
    ]}"#).unwrap();
    assert!(spec.outfit[1].open);
    let key = |spec| crate::program_bytes(&[crate::ProgramOp::Humanoid(Box::new(spec))]).unwrap();
    let open = key(spec.clone());
    spec.outfit[1].open = false;
    assert_ne!(open, key(spec.clone()));
    spec.outfit[1].open = true;
    let form = Form::new(&spec);
    let mut materials = Vec::new();
    let palette = Palette::new(&spec, &form.head, &mut materials);
    let mut body = anatomy::build(&form, &spec, &palette);
    let parts = build(&spec, &mut body, &form.joints, form.u, &mut materials, &Limits::default()).unwrap();
    let find = |name| parts.iter().find(|p| p.name == name).unwrap();
    let (tee, coat) = (find("tshirt"), find("jacket"));
    let inner = detail::Front::new(tee);
    let outer = detail::Front::new(coat);
    for i in 0..10 {
        let y = mix(form.waist, form.shoulder - 0.073 * form.u, i as f64 / 9.);
        assert!(inner.trace(tee, 0., y, -1.).is_some(), "uncovered chest at {y}");
        assert!(outer.trace(coat, 0., y, -1.).is_none(), "front sewn shut at {y}");
        for side in [-1., 1.] {
            assert!(outer.trace(coat, side * 0.089 * form.u, y, -1.).is_some(), "missing facing at {y}");
        }
    }
}

#[test]
fn the_undershirt_keeps_one_continuous_neckline_behind_each_lapel() {
    for over in ["shirt", "jacket"] {
        let mut spec = HumanoidSpec::default();
        spec.outfit = ["tshirt", over].map(GarmentSpec::new).into();
        spec.outfit[1].open = true;
        let form = Form::new(&spec);
        let mut materials = Vec::new();
        let palette = Palette::new(&spec, &form.head, &mut materials);
        let mut body = anatomy::build(&form, &spec, &palette);
        let parts = build(&spec, &mut body, &form.joints, form.u, &mut materials, &Limits::default()).unwrap();
        let tee = parts.iter().find(|p| p.name == "tshirt").unwrap();
        let inner = detail::Front::new(tee);
        for col in -25..=25 {
            let x = col as f64 * 0.002 * form.u;
            let mut covered = false;
            for row in -30..=55 {
                let y = form.shoulder - row as f64 * 0.001 * form.u;
                let cloth = inner.trace(tee, x, y, -1.).is_some();
                assert!(cloth || !covered, "broken neckline under {over} at {x}, {y}");
                covered |= cloth;
            }
            assert!(covered, "missing front under {over} at {x}");
        }
    }
}

#[test]
fn the_belt_and_bib_wrap_the_dressed_waist_and_shoulders() {
    for outfit in [vec!["shirt", "overalls", "boots"], vec!["gi"], vec!["mockneck", "trousers", "armor", "belt"]] {
        let bib = outfit.contains(&"overalls");
        let spec = HumanoidSpec { outfit: outfit.into_iter().map(GarmentSpec::new).collect(), ..Default::default() };
        let form = Form::new(&spec);
        let mut materials = Vec::new();
        let palette = Palette::new(&spec, &form.head, &mut materials);
        let mut body = anatomy::build(&form, &spec, &palette);
        let first = spec.material_base + materials.len() as u32;
        let mut parts = build(&spec, &mut body, &form.joints, form.u, &mut materials, &Limits::default()).unwrap();
        let last = parts.pop().unwrap();
        verify(&last, form.joints.len(), first, spec.material_base + materials.len() as u32);
        assert_eq!(last.name, if bib { "bib" } else { "belt" });
        let u = form.u;
        let waist = Measures::new(&form.joints, u, spec.lod).waistband;
        let y = waist + if bib { 0.061 } else if spec.outfit[0].kind == "gi" { -0.012 } else { -0.038 } * u;
        let front = detail::Front::new(&last);
        let base = parts.iter().map(|p| (p, detail::Front::new(p))).collect::<Vec<_>>();
        for sign in [-1., 1.] {
            for at in -5..=5 {
                let x = at as f64 * 0.014 * u;
                let pin = front.trace(&last, x, y, sign).unwrap_or_else(|| panic!("missing {} at {x}, {y}, {sign}", last.name));
                for (p, layer) in &base {
                    if let Some(q) = layer.trace(p, x, y, sign) {
                        assert!(sign * (pin.p[2] - q.p[2]) > 0., "{} through {} at {x}", p.name, last.name);
                    }
                }
            }
            if bib {
                assert!(last.positions.iter().any(|p| p[0] * sign > 0.071 * u && p[1] > form.shoulder));
            }
        }
    }
}

#[test]
fn straps_and_limb_guards_follow_the_clothed_surface() {
    use crate::humanoid::tests::posed_layers;
    use makepad_csg_math::dvec3;
    let spec = HumanoidSpec { outfit: ["shirt", "trousers"].map(GarmentSpec::new).into(), ..Default::default() };
    let form = Form::new(&spec);
    let mut materials = Vec::new();
    let palette = Palette::new(&spec, &form.head, &mut materials);
    let mut body = anatomy::build(&form, &spec, &palette);
    let clothes = build(&spec, &mut body, &form.joints, form.u, &mut materials, &Limits::default()).unwrap();
    let mut layers = vec![body];
    layers.extend(clothes);
    let guards = [
        Band::UpperArm.wrap("band", &layers, &form, 0, [0.28, 0.48], 0.005),
        Band::Forearm.wrap("cuff", &layers, &form, 0, [0.87, 1.02], 0.004),
        Band::Shin.wrap("greave", &layers, &form, 0, [0.10, 0.82], 0.01),
        backpack(&layers, &form, 0, 1).0,
    ];
    let rig = clips::rig(&form, &form.joints);
    let skeleton = form.skeleton();
    for guard in &guards { verify(guard, form.joints.len(), 0, 2); }
    for (name, phase) in [("idle", 0.), ("run", 0.29), ("drive", 0.)] {
        let clip = crate::character::clips::clip(name, &rig).unwrap();
        let local = crate::RigState::default().sample_clip(&skeleton, &clip, phase * clip.duration()).unwrap();
        let (world, _) = crate::rig_control::globals(&skeleton, &local).unwrap();
        let skin = posed_layers(&layers, &form.joints, &world, |_| true);
        for guard in &guards {
            let webbing = guard.name == "backpack";
            let mut count = 0;
            for (i, p) in guard.positions.iter().enumerate() {
                if webbing && (p[1] < form.shoulder || p[2].abs() > 0.063) { continue; }
                let [x, y, z] = guard.posed(i, &form.joints, &world);
                let gap = skin.closest(dvec3(x, y, z)).unwrap().0 / form.u;
                let limit = if guard.name == "greave" { 0.013 } else { 0.009 };
                assert!(gap < limit, "{name} {} gap {gap} at {p:?}", guard.name);
                count += 1;
            }
            assert!(count >= 16, "missing {}", guard.name);
        }
    }
}

#[test]
fn the_fly_and_pocket_welts_stay_below_the_untucked_hem() {
    for (top, bottom) in [("tank", "shorts"), ("tshirt", "jeans"), ("sweater", "trousers")] {
        let outfit = [top, bottom].map(GarmentSpec::new).into();
        let spec = HumanoidSpec { outfit, ..Default::default() };
        let form = Form::new(&spec);
        let mut materials = Vec::new();
        let palette = Palette::new(&spec, &form.head, &mut materials);
        let mut body = anatomy::build(&form, &spec, &palette);
        let parts = build(&spec, &mut body, &form.joints, form.u, &mut materials, &Limits::default()).unwrap();
        let [shirt, pants] = &parts[..] else { panic!("missing layer"); };
        let upper = detail::Front::new(shirt);
        let lower = detail::Front::new(pants);
        let fit = Measures::new(&form.joints, form.u, spec.lod);
        let hem = panels::Pattern::draft(&spec.outfit[0], &fit).unwrap().hem;
        for i in -35..=35 {
            let x = i as f64 * 0.0035 * form.u;
            for step in 1..=16 {
                let y = hem + step as f64 * 0.002 * form.u;
                let Some(inner) = lower.trace(pants, x, y, -1.) else { continue; };
                let outer = upper.trace(shirt, x, y, -1.).unwrap();
                assert!(inner.p[2] > outer.p[2], "{bottom} through {top} at {x}, {y}");
            }
        }
    }
}

#[test]
fn shirt_opens_at_the_throat_and_closes_at_the_placket() {
    for lod in [HumanoidLod::Game, HumanoidLod::Studio] {
        let spec = HumanoidSpec { lod, outfit: vec![GarmentSpec::new("shirt")], ..HumanoidSpec::default() };
        let form = Form::new(&spec);
        let mut materials = Vec::new();
        let palette = Palette::new(&spec, &form.head, &mut materials);
        let mut body = anatomy::build(&form, &spec, &palette);
        let parts = build(&spec, &mut body, &form.joints, form.u, &mut materials, &Limits::default()).unwrap();
        let shirt = &parts[0];
        let front = detail::Front::new(shirt);
        for i in 1..=16 {
            let y = form.shoulder - i as f64 * 0.005 * form.u;
            assert!(front.trace(shirt, 0., y, -1.).is_none(), "{lod:?} closed across throat at {y}");
            for x in [-0.08, 0.08] {
                assert!(front.trace(shirt, x * form.u, y, -1.).is_some(), "{lod:?} missing facing at {y}");
            }
        }
        assert!(front.trace(shirt, 0., form.shoulder - 0.124 * form.u, -1.).is_some());
    }
}

#[test]
fn trousers_have_front_and_back_depth_across_both_hip_joins() {
    let mut spec = HumanoidSpec::default();
    spec.outfit = ["tank", "leggings"].map(GarmentSpec::new).into();
    spec.body.bust = 48.;
    spec.body.waist = -42.;
    let form = Form::new(&spec);
    let mut materials = Vec::new();
    let palette = Palette::new(&spec, &form.head, &mut materials);
    let mut body = anatomy::build(&form, &spec, &palette);
    let parts = build(&spec, &mut body, &form.joints, form.u, &mut materials, &Limits::default()).unwrap();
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
    let palette = Palette::new(&spec, &form.head, &mut materials);
    let mut body = anatomy::build(&form, &spec, &palette);
    let first = spec.material_base + materials.len() as u32;
    let before = body.polys.len();
    let mut garments = build(&spec, &mut body, &form.joints, form.u, &mut materials, &Limits::default()).unwrap();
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
    let palette = Palette::new(spec, &form.head, &mut materials);
    let mut body = anatomy::build(&form, spec, &palette);
    let mut parts = build(spec, &mut body, &form.joints, form.u, &mut materials, &Limits::default()).unwrap();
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

fn check_panel_clearance(kind: &str) {
    let mut g = GarmentSpec::new(kind);
    g.open = kind == "jacket";
    let spec = HumanoidSpec { outfit: vec![g], ..HumanoidSpec::default() };
    let form = Form::new(&spec);
    let mut materials = Vec::new();
    let palette = Palette::new(&spec, &form.head, &mut materials);
    let mut body = anatomy::build(&form, &spec, &palette);
    let cloth = build(&spec, &mut body, &form.joints, form.u, &mut materials, &Limits::default()).unwrap().pop().unwrap();
    let fit = Measures::new(&form.joints, form.u, spec.lod);
    let panel = panels::Pattern::draft(&spec.outfit[0], &fit).unwrap();
    // At the cut line, the turned-in binding deliberately meets the
    // body. Faces fully outside the cut must clear the entire garment.
    body.polys.retain(|p| p.vertices.iter().all(|&id| panel.inside(body.positions[id as usize]) < 0.));
    assert!(!body.polys.is_empty());
    let skeleton = form.skeleton();
    let rig = clips::rig(&form, &form.joints);
    let mut hits = Vec::new();
    for (name, count) in [("idle", 4), ("walk", 8), ("run", 8), ("sit", 1), ("drive", 2),
        ("sprint", 16), ("walk_back", 8), ("wave", 4), ("lean", 2), ("chat", 4)] {
        let clip = crate::character::clips::clip(name, &rig).unwrap();
        for i in 0..count {
            let t = clip.duration() * i as f64 / count as f64;
            let local = crate::RigState::default().sample_clip(&skeleton, &clip, t).unwrap();
            let (world, _) = crate::rig_control::globals(&skeleton, &local).unwrap();
            let skin = posed_surface(&body, &form.joints, &world, |_| true);
            let panel = posed_surface(&cloth, &form.joints, &world, |_| true);
            if let Some(hit) = mesh_min_distance(&skin, &panel, 0.00005) {
                hits.push((name, i, hit.tri_a, hit.tri_b, hit.point_a));
            }
        }
    }
    assert!(hits.is_empty(), "visible skin in {kind} {hits:?}");
}

#[test]
fn open_jacket_clears_exposed_skin() { check_panel_clearance("jacket"); }

#[test]
fn tank_clears_exposed_skin() { check_panel_clearance("tank"); }

#[test]
fn shorts_clear_exposed_skin() { check_panel_clearance("shorts"); }

#[test]
fn sweater_clears_exposed_skin() { check_panel_clearance("sweater"); }

#[test]
fn tee_clears_exposed_skin() { check_panel_clearance("tshirt"); }

#[test]
fn mockneck_clears_exposed_skin() { check_panel_clearance("mockneck"); }

#[test]
fn shirt_clears_exposed_skin() { check_panel_clearance("shirt"); }

#[test]
fn jeans_clear_exposed_skin() { check_panel_clearance("jeans"); }

#[test]
fn cargo_pants_clear_exposed_skin() { check_panel_clearance("cargo"); }

#[test]
fn trousers_clear_exposed_skin() { check_panel_clearance("trousers"); }

#[test]
fn hoodie_clears_exposed_skin() { check_panel_clearance("hoodie"); }

#[test]
fn blazer_clears_exposed_skin() { check_panel_clearance("blazer"); }

#[test]
fn leggings_clear_exposed_skin() { check_panel_clearance("leggings"); }

#[test]
fn foldover_clears_exposed_skin() { check_panel_clearance("foldover_sweater"); }

#[test]
fn both_tank_straps_join_the_front_and_back() {
    let mut spec = HumanoidSpec::default();
    spec.outfit = vec![GarmentSpec::new("tank")];
    for (frame, shoulders) in [(-52., -36.), (0., 0.), (36., 34.), (-85., -90.), (56., -74.)] {
        spec.body.frame = frame;
        spec.body.shoulders = shoulders;
        let form = Form::new(&spec);
        let mut materials = Vec::new();
        let palette = Palette::new(&spec, &form.head, &mut materials);
        let mut body = anatomy::build(&form, &spec, &palette);
        let cloth = build(&spec, &mut body, &form.joints, form.u, &mut materials, &Limits::default()).unwrap().pop().unwrap();
        let mut edges = vec![std::collections::BTreeSet::new(); cloth.positions.len()];
        for face in &cloth.polys {
            for (i, &v) in face.vertices.iter().enumerate() {
                let next = face.vertices[(i + 1) % face.vertices.len()] as usize;
                edges[v as usize].insert(next);
                edges[next].insert(v as usize);
            }
        }
        // Ignore the ornamental topstitching islands. The sewn body is a
        // single surface with four openings (neck, waist and both arms).
        let mut seen = vec![false; edges.len()];
        let mut stack = vec![0];
        let (mut vertices, mut half_edges) = (0i32, 0i32);
        while let Some(v) = stack.pop() {
            if seen[v] { continue; }
            seen[v] = true;
            vertices += 1;
            half_edges += edges[v].len() as i32;
            stack.extend(edges[v].iter().copied());
        }
        let faces = cloth.polys.iter().filter(|p| seen[p.vertices[0] as usize]).count() as i32;
        assert_eq!(vertices - half_edges / 2 + faces, -2, "frame {frame}, shoulders {shoulders}");
    }
}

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
    let motion = clips::operations(&spec, &rig, &skeleton, poses, &parts, None).unwrap();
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
    let palette = Palette::new(&spec, &form.head, &mut materials);
    let mut body = anatomy::build(&form, &spec, &palette);
    let original = body.polys.clone();
    let mut fit = |sleeve, hem| {
        body.polys.clone_from(&original);
        spec.outfit[0].sleeve = Some(sleeve);
        spec.outfit[0].hem = Some(hem);
        let first = spec.material_base + materials.len() as u32;
        let parts = build(&spec, &mut body, &form.joints, form.u, &mut materials, &Limits::default()).unwrap();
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
