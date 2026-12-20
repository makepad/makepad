//! The exact trace shader against the CPU twin on the material and medium paths: coverage
//! masks, normal and metallic-roughness maps, leaf sheets, rough solids and the volume.
//! Metal only: some other drivers take minutes to build each trace pipeline.
#![cfg(target_os = "macos")]

use makepad_draw::*;
use makepad_raytrace::{
    cpu_ref::{cpu_tracer, CpuTracer},
    gpu::{Capture, CaptureKind},
    pack::PackedScene,
    scene::Image,
    Camera, Material, RayTracer, RenderSettings, SceneInput, Sun, VolumeMedium,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

const SIDE: usize = 24;
const SPP: u32 = 4;

fn image(side: usize, texel: impl Fn(usize, usize) -> [u8; 4]) -> Image {
    let data = (0..side * side)
        .map(|i| {
            let [r, g, b, a] = texel(i % side, i / side);
            u32::from_le_bytes([b, g, r, a])
        })
        .collect();
    Image { width: side, height: side, data }
}

fn card(scene: &mut SceneInput, corners: [[f32; 3]; 4], material: u32) {
    scene.push_mesh(&corners, None, Some(&[[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]]), &[0, 1, 2, 0, 2, 3], material);
}

/// A floor, a ceiling emitter and a camera facing the z = 0 plane, with `materials` 2.. free.
fn stage(materials: Vec<Material>) -> SceneInput {
    let mut scene = SceneInput { up: vec3f(0.0, 1.0, 0.0), ..Default::default() };
    scene.materials = vec![Material::diffuse([0.7, 0.7, 0.7]), Material::emissive([1.0, 0.9, 0.7], 6.0)];
    scene.materials.extend(materials);
    card(&mut scene, [[-2.0, -1.0, 2.0], [2.0, -1.0, 2.0], [2.0, -1.0, -2.0], [-2.0, -1.0, -2.0]], 0);
    card(&mut scene, [[-0.6, 1.4, -0.6], [0.6, 1.4, -0.6], [0.6, 1.4, 0.4], [-0.6, 1.4, 0.4]], 1);
    scene.camera = Camera {
        pos: vec3f(0.2, 0.3, 3.0),
        target: vec3f(0.0, 0.0, 0.0),
        fov_y: 40.0f32.to_radians(),
        f_stop: 0.0,
        ..Default::default()
    };
    scene.sun = Sun { sun_strength: 0.0, sky_strength: 0.3, ..Default::default() };
    scene
}

const PANE: [[f32; 3]; 4] = [[-0.8, -0.8, 0.0], [0.8, -0.8, 0.0], [0.8, 0.8, 0.0], [-0.8, 0.8, 0.0]];
const BEHIND: [[f32; 3]; 4] = [[-1.2, -0.9, -0.8], [1.2, -0.9, -0.8], [1.2, 0.9, -0.8], [-1.2, 0.9, -0.8]];

fn scenes() -> Vec<(&'static str, SceneInput)> {
    let mut out = Vec::new();

    let mut masked = stage(vec![
        Material { alpha_cutoff: Some(0.5), texture: Some(0), two_sided: true, ..Material::diffuse([0.9, 0.3, 0.2]) },
        Material::emissive([0.2, 0.8, 0.4], 1.0),
    ]);
    masked.images = vec![image(4, |x, y| [255, 255, 255, if (x + y) % 2 == 0 { 255 } else { 0 }])];
    card(&mut masked, PANE, 2);
    card(&mut masked, BEHIND, 3);
    out.push(("mask", masked));

    let mut maps = stage(vec![Material {
        roughness: 1.0, metal: 1.0, normal_texture: Some(0), metal_rough_texture: Some(1), ..Material::diffuse([0.8, 0.7, 0.3])
    }]);
    maps.images = vec![
        image(4, |x, y| [if x % 2 == 0 { 90 } else { 166 }, if y % 2 == 0 { 90 } else { 166 }, 230, 255]),
        image(4, |x, y| [255, if x < 2 { 80 } else { 220 }, if y < 2 { 0 } else { 255 }, 255]),
    ];
    card(&mut maps, PANE, 2);
    out.push(("maps", maps));

    let mut leaf = stage(vec![
        Material { subsurface: 0.6, subsurface_color: [0.3, 0.9, 0.2], two_sided: true, ..Material::diffuse([0.2, 0.5, 0.1]) },
        Material { transmission: 0.5, subsurface: 0.5, roughness: 0.4, two_sided: true, ..Default::default() },
        Material::emissive([1.0, 1.0, 1.0], 3.0),
    ]);
    card(&mut leaf, [[-0.9, -0.8, 0.0], [0.0, -0.8, 0.0], [0.0, 0.8, 0.0], [-0.9, 0.8, 0.0]], 2);
    card(&mut leaf, [[0.0, -0.8, 0.0], [0.9, -0.8, 0.0], [0.9, 0.8, 0.0], [0.0, 0.8, 0.0]], 3);
    card(&mut leaf, BEHIND, 4);
    out.push(("leaf", leaf));

    let mut solid = stage(vec![
        Material { solid: true, roughness: 0.3, absorption: [0.3, 0.8, 0.9], ..Material::glass([1.0; 3]) },
        Material { metal: 0.5, roughness: 0.2, ..Material::glass([0.9; 3]) },
    ]);
    makepad_raytrace::scene::push_box(&mut solid, vec3f(-0.5, -0.6, 0.0), vec3f(0.8, 0.9, 0.5), 0.3, 2);
    card(&mut solid, [[0.1, -0.8, 0.0], [0.9, -0.8, 0.0], [0.9, 0.8, 0.0], [0.1, 0.8, 0.0]], 3);
    card(&mut solid, BEHIND, 0);
    solid.ensure_normals();
    out.push(("rough solid", solid));

    let mut fog = stage(vec![Material { alpha_cutoff: Some(0.5), texture: Some(0), two_sided: true, ..Default::default() }]);
    fog.images = vec![image(4, |x, _| [255, 255, 255, if x % 2 == 0 { 255 } else { 0 }])];
    card(&mut fog, PANE, 2);
    fog.sun.sun_strength = 2.0;
    fog.volume = Some(VolumeMedium {
        bounds: Some((vec3f(-1.5, -1.0, -1.0), vec3f(1.5, 1.2, 1.0))),
        density: 0.5,
        albedo: [0.9, 0.8, 0.7],
        anisotropy: 0.5,
    });
    out.push(("volume", fog));
    out
}

struct Case {
    name: &'static str,
    scene: SceneInput,
    bounces: u32,
    /// Primary hits from the masked raster instead of the camera rays.
    hybrid: bool,
}

struct State {
    _window: WindowHandle,
    pass: DrawPass,
    list: DrawList2d,
    tracer: RayTracer,
    case: usize,
    switched_at: u32,
    draws: u32,
    capture_requested: bool,
}

fn settings(case: &Case) -> RenderSettings {
    RenderSettings {
        target_spp: SPP,
        max_bounces: case.bounces,
        exact: true,
        hybrid_primary: case.hybrid,
        ..Default::default()
    }
}

/// A masked emitter over another one: at one bounce every pixel clear of an edge is the
/// constant emission of whichever surface its primary ray reaches.
fn lit_mask() -> SceneInput {
    let mut scene = stage(vec![
        Material { alpha_cutoff: Some(0.5), texture: Some(0), two_sided: true, ..Material::emissive([0.9, 0.1, 0.1], 1.0) },
        Material::emissive([0.1, 0.8, 0.2], 1.0),
    ]);
    scene.images = vec![image(4, |x, y| [255, 255, 255, if (x + y) % 2 == 0 { 255 } else { 0 }])];
    card(&mut scene, PANE, 2);
    card(&mut scene, BEHIND, 3);
    scene
}

fn cases() -> Vec<Case> {
    // One bounce first: a mismatch there is in the primary hit or its direct light.
    let mut out: Vec<Case> = scenes()
        .into_iter()
        .flat_map(|(name, scene)| [1, 8].map(|bounces| Case { name, scene: scene.clone(), bounces, hybrid: false }))
        .collect();
    out.push(Case { name: "hybrid mask", scene: lit_mask(), bounces: 1, hybrid: true });
    out
}

fn start(cx: &mut Cx, tracer: &mut RayTracer, case: &Case) {
    tracer.set_settings(settings(case));
    tracer.set_scene(cx, &case.scene);
}

#[test]
fn exact_trace_matches_the_cpu_twin_on_materials_and_medium() {
    std::env::set_var("MAKEPAD_HAL_BACKEND", "offscreen");
    let mut state: Option<State> = None;
    // The capture and the seed it was traced with.
    let captured = Rc::new(RefCell::new(Vec::<(Capture, u32)>::new()));
    let captured_in_event = captured.clone();
    let frames = Rc::new(Cell::new(0u32));
    let frames_in_draw = frames.clone();
    let list = cases();
    let count = list.len();
    let cx = Rc::new(RefCell::new(Cx::new(Box::new(move |cx, event| {
        if matches!(event, Event::Startup) {
            let mut tracer = cx.with_vm(|vm| {
                makepad_platform::script::script_mod(vm);
                makepad_draw::script_mod(vm);
                makepad_raytrace::script_mod(vm);
                RayTracer::new(vm)
            });
            tracer.set_size(SIDE, SIDE);
            assert!(tracer.linear_texture().is_none(), "no linear image before the first draw");
            start(cx, &mut tracer, &list[0]);
            let mut window = WindowHandle::new(cx);
            window.configure_window(cx, dvec2(SIDE as f64, SIDE as f64), dvec2(0.0, 0.0), false, "Material parity".into());
            let pass = DrawPass::new(cx);
            window.set_pass(cx, &pass);
            pass.set_window_clear_color(cx, vec4(0.0, 0.0, 0.0, 1.0));
            tracer.set_parent_pass(Some(pass.draw_pass_id()));
            state = Some(State {
                _window: window,
                pass,
                list: DrawList2d::new(cx),
                tracer,
                case: 0,
                switched_at: 0,
                draws: 0,
                capture_requested: false,
            });
            cx.redraw_all();
        }
        if let Some(s) = &mut state {
            s.tracer.poll_capture(cx);
            for capture in s.tracer.take_captures() {
                if capture.kind == CaptureKind::Accum && s.case < count {
                    assert!(s.tracer.linear_texture().is_some());
                    captured_in_event.borrow_mut().push((capture, s.tracer.seed()));
                    s.case += 1;
                    if s.case < count {
                        start(cx, &mut s.tracer, &list[s.case]);
                        s.switched_at = s.draws;
                        s.capture_requested = false;
                    }
                }
            }
        }
        if captured_in_event.borrow().len() == count {
            return;
        }
        if matches!(event, Event::NextFrame(_)) {
            cx.redraw_all();
        }
        if let Event::Draw(event) = event {
            let s = state.as_mut().unwrap();
            if !s.capture_requested && s.draws - s.switched_at >= 3 && s.tracer.stats.done && cx.pipelines_pending() == 0 {
                s.tracer.request_capture(CaptureKind::Accum);
                s.capture_requested = true;
            }
            let mut draw = CxDraw::new(cx, event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(&s.pass, None);
            s.list.begin_always(&mut cx);
            cx.begin_root_turtle(dvec2(SIDE as f64, SIDE as f64), Layout::flow_overlay());
            s.tracer.draw(&mut cx);
            cx.end_pass_sized_turtle();
            s.list.end(&mut cx);
            cx.end_pass(&s.pass);
            s.draws += 1;
            frames_in_draw.set(frames_in_draw.get() + 1);
            let _ = cx.new_next_frame();
        }
    }))));
    cx.borrow_mut().init_cx_os();
    let captures = run(&cx, &captured, &frames, count);

    let mut failures = Vec::new();
    for (case, (capture, seed)) in cases().iter().zip(&captures) {
        let packed = PackedScene::pack(&case.scene);
        let mut twin = cpu_tracer(&case.scene, &packed);
        twin.max_bounces = case.bounces;
        let values = capture.as_f32();
        let (mut off, mut lit, mut gpu_sum, mut cpu_sum) = (0usize, 0usize, 0.0f64, 0.0f64);
        let mut worst = (0.0f32, 0, 0);
        for y in 0..SIDE {
            for x in 0..SIDE {
                let texel = &values[(y * SIDE + x) * 4..(y * SIDE + x) * 4 + 4];
                let samples = texel[3] as u32;
                assert!(samples > 0, "{}: pixel {x},{y} took no sample", case.name);
                let mut sum = [0.0f32; 3];
                for s in 0..samples {
                    let l = twin.radiance(x as u32, y as u32, SIDE as u32, SIDE as u32, *seed, s);
                    sum = [sum[0] + l.x, sum[1] + l.y, sum[2] + l.z];
                }
                let mut error = 0.0f32;
                for c in 0..3 {
                    error = error.max((texel[c] - sum[c]).abs() / (samples as f32 + sum[c].abs()));
                    gpu_sum += (texel[c] / samples as f32) as f64;
                    cpu_sum += (sum[c] / samples as f32) as f64;
                }
                lit += usize::from(sum[0] + sum[1] + sum[2] > 0.0);
                off += usize::from(error > 1.0e-3);
                if error > worst.0 {
                    worst = (error, x, y);
                }
            }
        }
        let pixels = SIDE * SIDE;
        if case.hybrid {
            assert_interiors_match(values.as_ref(), &twin, *seed);
            continue;
        }
        eprintln!(
            "{} at {} bounces: {off} of {pixels} pixels differ, worst {:.2e} at {},{}, mean gpu {:.6} cpu {:.6}, {} invalid",
            case.name, case.bounces, worst.0, worst.1, worst.2, gpu_sum / (pixels * 3) as f64, cpu_sum / (pixels * 3) as f64,
            twin.invalid_samples.get(),
        );
        assert!(lit > pixels / 2, "{}: the scene is lit", case.name);
        // Transcendentals round differently between a device and the CPU, so a rare path may
        // take another branch; the images must still agree.
        if off * 50 > pixels || (gpu_sum - cpu_sum).abs() > 0.01 * cpu_sum {
            failures.push(format!("{} at {} bounces: {off} pixels, mean {gpu_sum} vs {cpu_sum}", case.name, case.bounces));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// The raster takes one primary sample per restart, so only pixels whose 3x3 neighbourhood
/// the CPU twin sees as one surface compare: the card's texels and holes.
fn assert_interiors_match(values: &[f32], twin: &CpuTracer, seed: u32) {
    // The red card or the green board behind it; neither on the floor and in the sky.
    let surface = |[r, g, _]: [f32; 3]| match () {
        _ if r > 0.7 && g < 0.4 => Some(true),
        _ if g > 0.7 && r < 0.4 => Some(false),
        _ => None,
    };
    let side = SIDE as u32;
    let seen: Vec<Option<bool>> = (0..side * side)
        .map(|i| {
            let l = twin.radiance(i % side, i / side, side, side, seed, 0);
            surface([l.x, l.y, l.z])
        })
        .collect();
    let (mut card, mut behind) = (0, 0);
    for y in 1..SIDE - 1 {
        for x in 1..SIDE - 1 {
            let at = y * SIDE + x;
            let want = seen[at];
            if want.is_none() || !(0..9).all(|i| seen[at + i / 3 * SIDE + i % 3 - SIDE - 1] == want) {
                continue;
            }
            let texel = &values[at * 4..at * 4 + 4];
            let got = [texel[0] / texel[3], texel[1] / texel[3], texel[2] / texel[3]];
            assert_eq!(surface(got), want, "hybrid pixel {x},{y}: gpu {got:?}");
            card += usize::from(want == Some(true));
            behind += usize::from(want == Some(false));
        }
    }
    eprintln!("hybrid mask: {card} texel and {behind} background interiors match");
    assert!(card > 8 && behind > 8, "{card} texel and {behind} background interiors");
}

fn run(cx: &Rc<RefCell<Cx>>, captured: &RefCell<Vec<(Capture, u32)>>, frames: &Cell<u32>, count: usize) -> Vec<(Capture, u32)> {
    use makepad_platform::makepad_hal::{self as hal_api, open_flags, Hal, OpenReq};

    let hal = Hal::global();
    let mut req = OpenReq::from_env(0, open_flags::OFFSCREEN_WINDOWS, 1.0);
    req.flags |= open_flags::OFFSCREEN_WINDOWS | open_flags::RETAIN_WINDOWS;
    let info = hal.open(&req);
    assert_ne!(info.backend, hal_api::backend_id::HEADLESS, "shader parity requires a GPU");
    cx.borrow_mut().hal_attach_session(info);
    let mut deadline = None;
    while captured.borrow().len() < count {
        if frames.get() > 0 {
            let at = *deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(60));
            assert!(
                Instant::now() < at,
                "captures did not finish: {} of {count}, {} draws, {} pipelines pending",
                captured.borrow().len(),
                frames.get(),
                cx.borrow().pipelines_pending(),
            );
        }
        assert!(cx.borrow_mut().hal_session_turn(1_000_000, true));
    }
    hal.close(info.session);
    captured.take()
}
