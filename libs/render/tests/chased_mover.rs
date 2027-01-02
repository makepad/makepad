//! Screen occlusion and reflections of what moves by itself, on a native offscreen GPU: a
//! box that a chase camera follows at speed, and one that crosses a still view, show what
//! the same scene shows at rest, on their own faces and on the ground they leave behind.
#![cfg(not(target_arch = "wasm32"))]

mod support;
use makepad_draw::*;
use makepad_draw::makepad_platform::makepad_script::script_eval;
use makepad_render::{cortao::{CortaoResolution, CortaoTier}, *};
use makepad_scene::{BodyKind, Entity, World};
use std::{cell::{Cell, RefCell}, rc::Rc};

const SIZE: (usize, usize) = (480, 300);
/// Frames until every history is full.
const FRAMES: u32 = 40;
/// Metres a frame: 40 m/s at 60 Hz.
const SPEED: f32 = 0.67;

const RESTS: usize = 0;
const CHASED: usize = 1;
const CROSSES: usize = 2;

struct View3 {
    renderer: Renderer,
    world: World,
    pass: DrawPass,
    scene_list: DrawList,
    color: Texture,
    depth: Texture,
    cube: DrawSceneCube,
    alpha: DrawSceneAlpha,
    paint: DrawQuad,
    paint_pass: DrawPass,
    paint_list: DrawList2d,
    shows: [DrawQuad; 2],
}

struct Host {
    _window: WindowHandle,
    pass: DrawPass,
    list: DrawList2d,
    sky: DrawSceneSky,
    views: Vec<View3>,
    ready: u32,
}

impl Host {
    fn new(cx: &mut Cx) -> Self {
        let (show, paint, sky) = cx.with_vm(|vm| {
            makepad_platform::script::script_mod(vm);
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw } });
            vm.heap_mut().new_module(id!(widgets));
            makepad_render::script_mod(vm);
            let show = vm.eval(script! {
                use mod.pod.*
                use mod.math.*
                use mod.shader.*
                use mod.draw.*
                DrawQuad{
                    image: texture_2d(float)
                    hdr: uniform(0.0)
                    pixel: fn() {
                        let light = self.image.sample_nearest(self.pos).x
                        let v = mix(light, light / (1.0 + light), self.hdr)
                        return vec4(v, v, v, 1.0)
                    }
                }
            });
            // No primitive writes the reflections' input: the dark vehicle is a mirror all
            // over that faces along +z, and the light road is none.
            let paint = vm.eval(script! {
                use mod.pod.*
                use mod.shader.*
                use mod.draw.*
                DrawQuad{
                    image: texture_2d(float)
                    depth: texture_2d(float)
                    pixel: fn() {
                        if self.depth.sample_nearest(self.pos).x >= 1.0 || self.image.sample_nearest(self.pos).x > 0.3 { return vec4(0.0, 0.0, 0.0, 0.0) }
                        return vec4(0.5, 0.5, 1.0, 1.0)
                    }
                }
            });
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "script errors: {errors:#?}");
            (show, paint, DrawSceneSky::script_new_with_default(vm))
        });
        let mut window = WindowHandle::new(cx);
        window.configure_window(cx, dvec2(SIZE.0 as f64, SIZE.1 as f64 * 6.0), dvec2(0.0, 0.0), false, "chase occlusion".into());
        let pass = DrawPass::new(cx);
        window.set_pass(cx, &pass);
        let views = (0..3).map(|_| {
            let scene = DrawPass::new(cx);
            let color = Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true });
            let depth = Texture::new_with_format(cx, TextureFormat::DepthD32Sampled { size: TextureSize::Auto, initial: true });
            scene.set_keep_camera_matrix(cx, true);
            scene.set_color_texture(cx, &color, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 1.0)));
            let surface = Texture::new_with_format(cx, TextureFormat::RenderBGRAu8 { size: TextureSize::Auto, initial: true });
            let envspec = Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true });
            scene.add_color_texture(cx, &surface, DrawPassClearColor::ClearWith(Vec4f::default()));
            scene.add_color_texture(cx, &envspec, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 1.0)));
            let paint_pass = DrawPass::new(cx);
            paint_pass.set_color_texture(cx, &surface, DrawPassClearColor::ClearWith(Vec4f::default()));
            let mut paint = cx.with_vm(|vm| DrawQuad::script_from_value(vm, paint));
            paint.draw_vars.set_texture(0, &color);
            paint.draw_vars.set_texture(1, &depth);
            scene.set_depth_texture(cx, &depth, DrawPassClearDepth::ClearWith(1.0));
            let mut renderer = Renderer::default();
            // The plain pack: visibility without the bounce of the light near it.
            renderer.set_graphics_tier(quality_tier::GraphicsTier::Medium);
            renderer.set_hdr_output(true);
            // A reflection fades with the height it falls from.
            renderer.set_ssr(SsrSettings { strength: 1.0, max_distance: 3.0 });
            renderer.set_bloom(0.0);
            renderer.set_auto_exposure(false);
            renderer.set_clustered_lighting(false);
            renderer.set_gpu_lightmap_mode(GpuLightmapMode::Off);
            renderer.set_taa(TaaSettings { mode: TaaMode::On, ..Default::default() });
            let mut world = World::default();
            let body = |id, kind, pos, half, light| Entity { id, kind, pos, half, scale: Vec3f::all(1.0), color: vec4(light, light, light, 1.0), ..Default::default() };
            // The road never ends, and the vehicle rides a hand above it.
            world.push_entity(body(1, BodyKind::Static, vec3f(0.0, -0.5, 0.0), vec3f(400.0, 0.5, 400.0), 0.8)).unwrap();
            world.push_entity(body(2, BodyKind::Mover, vec3f(0.0, 0.85, 0.0), vec3f(0.95, 0.65, 2.2), 0.1)).unwrap();
            View3 {
                renderer, world, pass: scene, scene_list: DrawList::new(cx), color, depth,
                cube: cx.with_vm(DrawSceneCube::script_new_with_default),
                alpha: cx.with_vm(DrawSceneAlpha::script_new_with_default),
                paint, paint_pass, paint_list: DrawList2d::new(cx),
                shows: std::array::from_fn(|_| cx.with_vm(|vm| DrawQuad::script_from_value(vm, show))),
            }
        }).collect();
        Self { _window: window, pass, list: DrawList2d::new(cx), sky, views, ready: 0 }
    }

    fn draw(&mut self, cx: &mut Cx2d) {
        cx.begin_pass(&self.pass, None);
        self.list.begin_always(cx);
        let host = self.pass.draw_pass_id();
        let size = dvec2(SIZE.0 as f64, SIZE.1 as f64);
        let left = FRAMES.saturating_sub(self.ready) as f32 * SPEED;
        let mut pictures = 0;
        for (i, view) in self.views.iter_mut().enumerate() {
            // Every run ends on the same picture.
            let (camera_z, car_z) = match i { CHASED => (left, left), CROSSES => (0.0, left), _ => (0.0, 0.0) };
            view.world.entities[1].pos.z = car_z;
            let eye = vec3f(2.5, 2.8, camera_z + 8.0);
            let camera = SceneState3D {
                view: Mat4f::look_at(eye, vec3f(0.0, 0.6, camera_z), vec3f(0.0, 1.0, 0.0)),
                projection: Mat4f::perspective(55.0, SIZE.0 as f32 / SIZE.1 as f32, 0.1, 200.0),
                camera_pos: eye,
                ..Default::default()
            };
            view.pass.set_pass_parent(cx.cx, host);
            view.renderer.run_screen_ao(cx, &view.pass, &view.depth, size, ScreenAoParams {
                strength: 0.7, radius: 0.6, tier: CortaoTier::Medium, resolution: CortaoResolution::Half,
                history: true, frame: self.ready as u64, reset: false,
            });
            view.renderer.run_ssr(cx, &view.pass, &view.depth, size);
            cx.begin_pass(&view.pass, Some(1.0));
            view.pass.set_size(cx, size);
            view.renderer.set_pass_camera(cx.cx, &view.pass, &camera);
            let mut draws = SceneDraws {
                sky: &mut self.sky, sky_analytic: None, cube: Some(&mut view.cube), alpha: Some(&mut view.alpha), terrain: None, shadow: None, firework: None,
                flare: None, shadow_sdf: None, water: None, screen: None, screen_instances: &[], view_model: None,
            };
            view.renderer.draw_scene(&mut Cx3d::new(cx.cx), &mut view.scene_list, &mut draws, &view.world, camera);
            cx.end_pass(&view.pass);
            let first = view.renderer.run_post(cx, size, &view.color, host).unwrap_or(host);
            view.pass.set_pass_parent(cx.cx, view.paint_pass.draw_pass_id());
            view.paint_pass.set_pass_parent(cx.cx, first);
            cx.begin_pass(&view.paint_pass, Some(1.0));
            view.paint_pass.set_size(cx, size);
            view.paint_list.begin_always(cx);
            cx.begin_root_turtle(size, Layout::flow_overlay());
            view.paint.draw_abs(cx, Rect { pos: dvec2(0.0, 0.0), size });
            cx.end_pass_sized_turtle();
            view.paint_list.end(cx);
            cx.end_pass(&view.paint_pass);
            view.shows[1].draw_vars.set_uniform(cx.cx, id!(hdr), &[1.0]);
            for (show, picture) in view.shows.iter_mut().zip([view.renderer.screen_ao(), view.renderer.reflected()]) {
                let Some(picture) = picture else { continue };
                show.draw_vars.set_texture(0, picture);
                pictures += 1;
            }
        }
        let size = size / cx.current_dpi_factor();
        cx.begin_root_turtle(size * dvec2(1.0, 6.0), Layout::flow_overlay());
        for (i, view) in self.views.iter_mut().enumerate() {
            for (k, show) in view.shows.iter_mut().enumerate() {
                show.draw_abs(cx, Rect { pos: dvec2(0.0, size.y * (i + 3 * k) as f64), size });
            }
        }
        cx.end_pass_sized_turtle();
        self.list.end(cx);
        cx.end_pass(&self.pass);
        let whole = pictures == 6 && self.views.iter().all(|v| v.renderer.taa_active()) && cx.pipelines_pending() == 0;
        self.ready = if whole { self.ready + 1 } else { 0 };
    }
}

#[test]
fn a_mover_carries_its_occlusion_and_reflections_and_leaves_none_behind() {
    std::env::set_var("MAKEPAD_HAL_BACKEND", "offscreen");
    let mut host = None;
    let done = Rc::new(Cell::new(false));
    let done_in_draw = done.clone();
    let frames = Rc::new(Cell::new((0u32, 0u32)));
    let frames_in_draw = frames.clone();
    let cx = Rc::new(RefCell::new(Cx::new(Box::new(move |cx, event| {
        if matches!(event, Event::Startup) {
            host = Some(Host::new(cx));
            cx.redraw_all();
        }
        if matches!(event, Event::NextFrame(_)) { cx.redraw_all(); }
        if let Event::Draw(event) = event {
            let mut draw = CxDraw::new(cx, event);
            let mut cx = Cx2d::new(&mut draw);
            let host = host.as_mut().unwrap();
            host.draw(&mut cx);
            frames_in_draw.set((frames_in_draw.get().0 + 1, host.ready));
            done_in_draw.set(host.ready > FRAMES);
            if !done_in_draw.get() { let _ = cx.new_next_frame(); }
        }
    }))));
    cx.borrow_mut().init_cx_os();
    let (_, width, rgba) = support::capture(&cx, &done, &frames);
    let pixel = |view: usize, x: usize, y: usize| f32::from(rgba[((SIZE.1 * view + y) * width + x) * 4]) / 255.0;
    // Smooth over the grain, which every frame draws anew.
    let smooth = |view: usize, x: usize, y: usize| {
        (0..25).map(|i| pixel(view, x + i % 5 - 2, y + i / 5 - 2)).sum::<f32>() / 25.0
    };
    let inside = || (4..SIZE.1 - 4).flat_map(|y| (4..SIZE.0 - 4).map(move |x| (x, y)));
    assert!(smooth(RESTS, SIZE.0 / 8, SIZE.1 * 7 / 8) > 0.95, "the road lies open beside the vehicle");
    let darkest = inside().map(|(x, y)| smooth(RESTS, x, y)).fold(1.0, f32::min);
    assert!(darkest < 0.75, "the vehicle occludes the road under it: {darkest}");
    let mirrored = inside().filter(|&(x, y)| (0.1..0.5).contains(&smooth(RESTS + 3, x, y))).count();
    assert!(mirrored > 1000, "the vehicle reflects the road: {mirrored} pixels");
    // One that crosses shows new sides of itself every frame, and those are noisier.
    for (view, name, noise, darkest) in [(CHASED, "chased", 0.06, 0.1), (CROSSES, "crossing", 0.1, 0.2)] {
        let (mut darker, mut lighter, mut smeared, mut wrong) = (0f32, 0f32, 0, 0);
        for (x, y) in inside() {
            let (now, rests) = (smooth(view, x, y), smooth(RESTS, x, y));
            lighter = lighter.max(now - rests);
            // The road that lies open at rest.
            if rests > 0.9 {
                darker = darker.max(rests - now);
                if rests - now > noise { smeared += 1; }
            }
            if (smooth(view + 3, x, y) - smooth(RESTS + 3, x, y)).abs() > 0.05 { wrong += 1; }
        }
        println!("{name}: {smeared} pixels of road smeared, {darker:.3} darker at most; the vehicle {lighter:.3} lighter at most; {wrong} pixels reflect something else");
        assert!(smeared < 20 && darker < darkest, "{name}: the road is occluded where nothing stands: {smeared} pixels, up to {darker:.3} darker");
        assert!(lighter < 0.25, "{name}: the vehicle keeps the occlusion it casts and wears: {lighter:.3} lost");
        assert!(wrong < 80, "{name}: the vehicle reflects what it does at rest: {wrong} pixels do not");
    }
}
