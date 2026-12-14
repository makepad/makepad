#![cfg(not(target_arch = "wasm32"))]

use makepad_draw::*;
use makepad_raytrace::{
    gpu::{Capture, CaptureKind},
    Camera, Light, Material, RayTracer, RenderSettings, SceneInput, Sun,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

const WIDTH: usize = 64;
const HEIGHT: usize = 64;

struct State {
    _window: WindowHandle,
    pass: DrawPass,
    list: DrawList2d,
    tracer: RayTracer,
    draws: u32,
    captures_requested: bool,
}

#[test]
fn gpu_path_tracer_compiles_and_traces_analytical_area_light_with_shadows_and_aovs() {
    std::env::set_var("MAKEPAD_HAL_BACKEND", "offscreen");
    let mut state: Option<State> = None;
    let captured = Rc::new(RefCell::new(Vec::<Capture>::new()));
    let captured_in_event = captured.clone();
    let frames = Rc::new(Cell::new((0u32, 0u32)));
    let frames_in_draw = frames.clone();

    let cx = Rc::new(RefCell::new(Cx::new(Box::new(move |cx, event| {
        if matches!(event, Event::Startup) {
            let mut tracer = cx.with_vm(|vm| {
                makepad_platform::script::script_mod(vm);
                makepad_draw::script_mod(vm);
                makepad_raytrace::script_mod(vm);
                RayTracer::new(vm)
            });

            // Floor at z = 0 (mat 0), red hero box on floor (mat 1)
            let floor_mat = Material {
                albedo: [0.75, 0.75, 0.75],
                roughness: 0.85,
                ..Default::default()
            };
            let box_mat = Material {
                albedo: [0.85, 0.12, 0.08],
                roughness: 0.25,
                coat_weight: 0.4,
                coat_roughness: 0.08,
                ..Default::default()
            };
            let camera = Camera {
                pos: vec3f(0.0, -3.5, 2.2),
                target: vec3f(0.0, 0.0, 0.45),
                up: vec3f(0.0, 0.0, 1.0),
                fov_y: 42.0f32.to_radians(),
                f_stop: 0.0,
                ..Default::default()
            };
            let mut scene = SceneInput {
                materials: vec![floor_mat, box_mat],
                camera: camera.clone(),
                up: vec3f(0.0, 0.0, 1.0),
                sun: Sun {
                    sky_strength: 0.0,
                    sun_strength: 0.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            scene.push_quad(
                [[-6.0, -6.0, 0.0], [6.0, -6.0, 0.0], [6.0, 6.0, 0.0], [-6.0, 6.0, 0.0]],
                0,
            );
            // Box spanning [-0.55, 0.55] x [-0.55, 0.55] x [0.0, 1.0] with outward normals
            let (x0, x1, y0, y1, z0, z1) = (-0.55f32, 0.55f32, -0.55f32, 0.55f32, 0.0f32, 1.0f32);
            scene.push_quad([[x0, y0, z1], [x1, y0, z1], [x1, y1, z1], [x0, y1, z1]], 1); // +Z top
            scene.push_quad([[x0, y0, z0], [x1, y0, z0], [x1, y0, z1], [x0, y0, z1]], 1); // -Y front
            scene.push_quad([[x1, y1, z0], [x0, y1, z0], [x0, y1, z1], [x1, y1, z1]], 1); // +Y back
            scene.push_quad([[x0, y1, z0], [x0, y0, z0], [x0, y0, z1], [x0, y1, z1]], 1); // -X left
            scene.push_quad([[x1, y0, z0], [x1, y1, z0], [x1, y1, z1], [x1, y0, z1]], 1); // +X right
            scene.ensure_normals();

            let mut softbox = Light::rect_aimed(
                vec3f(-2.2, -1.5, 2.8),
                vec3f(0.0, 0.0, 0.5),
                vec3f(0.0, 0.0, 1.0),
                1.6,
                1.2,
                [1.0, 0.96, 0.90],
                28.0,
            );
            softbox.visible_to_camera = false;
            softbox.visible_to_glossy = true;

            tracer.set_settings(RenderSettings {
                target_spp: 8,
                max_bounces: 8,
                max_diffuse: 4,
                max_glossy: 8,
                max_transmission: 8,
                clamp_indirect: 10.0,
                denoise: true,
                progressive: false,
                untraced_transparent: false,
                ..Default::default()
            });
            tracer.set_scene(cx, &scene);
            tracer.set_sun(&scene.sun, scene.up);
            tracer.set_lights(cx, &[softbox]);
            tracer.set_camera(camera);
            tracer.set_size(WIDTH, HEIGHT);
            tracer.set_skip_trace(false);

            let mut window = WindowHandle::new(cx);
            window.configure_window(
                cx,
                dvec2(WIDTH as f64, HEIGHT as f64),
                dvec2(0.0, 0.0),
                false,
                "GPU trace verification".into(),
            );
            let pass = DrawPass::new(cx);
            window.set_pass(cx, &pass);
            pass.set_window_clear_color(cx, vec4(0.0, 0.0, 0.0, 1.0));
            tracer.set_parent_pass(Some(pass.draw_pass_id()));
            state = Some(State {
                _window: window,
                pass,
                list: DrawList2d::new(cx),
                tracer,
                draws: 0,
                captures_requested: false,
            });
            cx.redraw_all();
        }
        if let Some(s) = &mut state {
            s.tracer.poll_capture(cx);
            for cap in s.tracer.take_captures() {
                captured_in_event.borrow_mut().push(cap);
            }
        }
        if captured_in_event.borrow().len() >= 5 {
            return;
        }
        if matches!(event, Event::NextFrame(_)) {
            cx.redraw_all();
        }
        if let Event::Draw(event) = event {
            let s = state.as_mut().unwrap();
            if !s.captures_requested && s.tracer.stats.spp >= 4.0 && cx.pipelines_pending() == 0 {
                s.tracer.request_capture(CaptureKind::Accum);
                s.tracer.request_capture(CaptureKind::Denoised);
                s.tracer.request_capture(CaptureKind::AlbedoAov);
                s.tracer.request_capture(CaptureKind::NormalDepthAov);
                s.tracer.request_capture(CaptureKind::View);
                s.captures_requested = true;
            }
            let mut draw = CxDraw::new(cx, event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(&s.pass, None);
            s.list.begin_always(&mut cx);
            cx.begin_root_turtle(dvec2(WIDTH as f64, HEIGHT as f64), Layout::flow_overlay());
            s.tracer.draw(&mut cx);
            cx.end_pass_sized_turtle();
            s.list.end(&mut cx);
            cx.end_pass(&s.pass);
            s.draws += 1;
            frames_in_draw.set((frames_in_draw.get().0 + 1, s.tracer.stats.frames));
            let _ = cx.new_next_frame();
        }
    }))));

    cx.borrow_mut().init_cx_os();
    let captures = run_until_captured(&cx, &captured, &frames, 5);

    let find = |kind: CaptureKind| -> &Capture {
        captures
            .iter()
            .find(|c| c.kind == kind)
            .unwrap_or_else(|| panic!("missing capture {kind:?}"))
    };

    let accum = find(CaptureKind::Accum);
    let denoised = find(CaptureKind::Denoised);
    let albedo = find(CaptureKind::AlbedoAov);
    let nd = find(CaptureKind::NormalDepthAov);
    let view = find(CaptureKind::View);

    let accum_f = accum.as_f32();
    let den_f = denoised.as_f32();
    let alb_f = albedo.as_f32();
    let nd_f = nd.as_f32();

    let px_f4 = |buf: &[f32], x: usize, y: usize| -> [f32; 4] {
        let i = (y * WIDTH + x) * 4;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    };

    // 1. Center pixel hits the red hero box and MUST have traced samples (accum.w >= 4.0)
    //    If DrawTrace failed to compile, accum.w would be 0.0!
    let c_acc = px_f4(&accum_f, WIDTH / 2, HEIGHT / 2);
    assert!(
        c_acc[3] >= 4.0,
        "DrawTrace must compile and accumulate traced samples at center pixel; got accum={c_acc:?}"
    );
    let c_rad = [c_acc[0] / c_acc[3], c_acc[1] / c_acc[3], c_acc[2] / c_acc[3]];
    assert!(
        c_rad[0].is_finite() && c_rad[0] > 0.05 && c_rad[0] > c_rad[1] * 2.0,
        "center red box must receive warm analytical softbox radiance: {c_rad:?}"
    );

    // 2. Floor pixel on the lit left side vs. shadowed right-back side behind the box
    let lit_acc = px_f4(&accum_f, WIDTH / 5, HEIGHT * 3 / 4);
    let shadow_acc = px_f4(&accum_f, WIDTH * 3 / 4, HEIGHT / 2 - 4);
    assert!(lit_acc[3] >= 4.0 && shadow_acc[3] >= 4.0, "floor pixels must be traced");
    let lit_lum = (lit_acc[0] + lit_acc[1] + lit_acc[2]) / (3.0 * lit_acc[3]);
    let sh_lum = (shadow_acc[0] + shadow_acc[1] + shadow_acc[2]) / (3.0 * shadow_acc[3]);
    assert!(
        lit_lum > 0.05 && lit_lum > sh_lum * 1.5,
        "lit floor ({lit_lum:.4}) should be substantially brighter than shadowed floor ({sh_lum:.4})"
    );

    // 3. Denoised beauty buffer must be finite and non-zero at center
    let c_den = px_f4(&den_f, WIDTH / 2, HEIGHT / 2);
    assert!(
        c_den[0].is_finite() && c_den[0] > 0.05,
        "denoised buffer must carry finite lit radiance: {c_den:?}"
    );

    // 4. Albedo AOV carries red box albedo at center and neutral floor albedo on left
    let c_alb = px_f4(&alb_f, WIDTH / 2, HEIGHT / 2);
    assert!(
        c_alb[0] > 0.7 && c_alb[1] < 0.2 && c_alb[3] > 0.5,
        "center Albedo AOV should match red box: {c_alb:?}"
    );

    // 5. Normal+Depth AOV carries unit normal and positive depth at center
    let c_nd = px_f4(&nd_f, WIDTH / 2, HEIGHT / 2);
    let nlen = (c_nd[0] * c_nd[0] + c_nd[1] * c_nd[1] + c_nd[2] * c_nd[2]).sqrt();
    assert!(
        (nlen - 1.0).abs() < 0.05 && c_nd[3] > 0.5,
        "center NormalDepth AOV should carry unit normal and positive depth: {c_nd:?}"
    );

    // 6. Tonemapped view buffer is not the flat blue fallback background at center
    let ci = (HEIGHT / 2 * WIDTH + WIDTH / 2) * 4;
    let c_rgb = [view.bytes[ci + 2], view.bytes[ci + 1], view.bytes[ci]];
    assert!(
        c_rgb[0] > c_rgb[1].saturating_add(30) && c_rgb[0] > 40,
        "tonemapped view center should show lit red box: RGB={c_rgb:?}"
    );
}

fn run_until_captured(
    cx: &Rc<RefCell<Cx>>,
    captured: &RefCell<Vec<Capture>>,
    frames: &Cell<(u32, u32)>,
    target: usize,
) -> Vec<Capture> {
    use makepad_platform::makepad_hal::{self as hal_api, open_flags, Hal, OpenReq};

    let hal = Hal::global();
    let mut req = OpenReq::from_env(0, open_flags::OFFSCREEN_WINDOWS, 1.0);
    req.flags |= open_flags::OFFSCREEN_WINDOWS | open_flags::RETAIN_WINDOWS;
    let info = hal.open(&req);
    assert_ne!(info.backend, hal_api::backend_id::HEADLESS, "GPU trace test requires a GPU backend");
    cx.borrow_mut().hal_attach_session(info);
    let mut deadline = None;
    while captured.borrow().len() < target {
        let (drawn, recorded) = frames.get();
        if drawn > 0 {
            let at = *deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(45));
            assert!(
                Instant::now() < at,
                "GPU trace captures timed out: {} of {target}, {drawn} draws, {recorded} tracer frames, {} pipelines pending",
                captured.borrow().len(),
                cx.borrow().pipelines_pending(),
            );
        }
        assert!(cx.borrow_mut().hal_session_turn(1_000_000, true));
    }
    hal.close(info.session);
    captured.take()
}
