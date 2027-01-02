//! The temporal resolve on a native offscreen GPU: a scene drawn at 2/3 of the
//! output converges to the supersampled picture, also on a body that trembles
//! in place, a mover leaves no trail, and
//! an output no larger than the scene changes nothing.
#![cfg(not(target_arch = "wasm32"))]

mod support;
use makepad_draw::*;
use makepad_draw::makepad_platform::makepad_script::script_eval;
use makepad_render::*;
use makepad_render_graph::DrawSceneTexture;
use makepad_scene::{BodyKind, Entity, World};
use std::{cell::{Cell, RefCell}, rc::Rc};

const OUT: (usize, usize) = (240, 150);
const SMALL: (usize, usize) = (160, 100);
/// Still frames past the 72-frame cycle of a 2/3 scene, then the mover's run.
const STILL: u32 = 160;
const MOVING: u32 = 10;
const STEP: f32 = 0.44;
const MOVER: f32 = 0.9;

struct Setup {
    scene: (usize, usize),
    output: Option<(usize, usize)>,
    mover: bool,
    /// A wall that fills the view and moves a hair every third frame.
    trembles: bool,
}

const UPSCALED: usize = 0;
const NATIVE: usize = 1;
const NATIVE_ASKED: usize = 2;
const MOVED: usize = 3;
const TREMBLED: usize = 4;
const SETUPS: [Setup; 5] = [
    Setup { scene: SMALL, output: Some(OUT), mover: false, trembles: false },
    Setup { scene: OUT, output: None, mover: false, trembles: false },
    Setup { scene: OUT, output: Some(OUT), mover: false, trembles: false },
    Setup { scene: SMALL, output: Some(OUT), mover: true, trembles: false },
    Setup { scene: SMALL, output: Some(OUT), mover: false, trembles: true },
];

/// The fixed backdrop at output pixel (x, y): lines one pixel wide, finer than
/// the small scene's texels, or a smooth wave behind the mover.
fn backdrop(mover: bool, x: f32, y: f32) -> f32 {
    if mover { return 0.5 + 0.45 * (x * std::f32::consts::TAU / 12.0).sin(); }
    if ((x + 0.3 * y) / 5.3).rem_euclid(1.0) < 0.2 { 1.0 } else { 0.05 }
}

struct Cell3 {
    renderer: Renderer,
    world: World,
    pass: DrawPass,
    scene_list: DrawList,
    list: DrawList2d,
    color: Texture,
    paint: DrawQuad,
    composite: DrawSceneTexture,
    show: DrawQuad,
}

struct View {
    _window: WindowHandle,
    pass: DrawPass,
    list: DrawList2d,
    sky: DrawSceneSky,
    cells: Vec<Cell3>,
    ready: u32,
    drawn: u32,
}

impl View {
    fn new(cx: &mut Cx) -> Self {
        let (paint, show, sky) = cx.with_vm(|vm| {
            makepad_platform::script::script_mod(vm);
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw } });
            vm.heap_mut().new_module(id!(widgets));
            makepad_render::script_mod(vm);
            let paint = vm.eval(script! {
                use mod.pod.*
                use mod.math.*
                use mod.shader.*
                use mod.draw.*
                DrawQuad{
                    color_format: @Rgba16F
                    alpha_blend: false
                    // xy = clip centre, zw = clip half size; the backdrop fills the view.
                    u_rect: uniform(vec4(0.0, 0.0, 1.0, 1.0))
                    // xy = the jitter in uv, z = depth, w = 0 lines, 1 wave, 2 the mover.
                    u_ctl: uniform(vec4(0.0, 0.0, 0.9, 0.0))
                    vertex: fn() {
                        self.pos = self.geom.pos
                        self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
                        self.vertex_pos = vec4(self.u_rect.x + (self.geom.pos.x * 2.0 - 1.0) * self.u_rect.z,
                            self.u_rect.y + (1.0 - self.geom.pos.y * 2.0) * self.u_rect.w, self.u_ctl.z, 1.0)
                    }
                    pixel: fn() {
                        let p = (self.pos - self.u_ctl.xy) * vec2(240.0, 150.0)
                        var v = 0.05
                        if self.u_ctl.w > 1.5 { v = 0.9 }
                        else if self.u_ctl.w > 0.5 { v = 0.5 + 0.45 * sin(p.x * 6.2831853 / 12.0) }
                        else if fract((p.x + 0.3 * p.y) / 5.3 + 8.0) < 0.2 { v = 1.0 }
                        return vec4(v, v, v, 1.0)
                    }
                }
            });
            let show = vm.eval(script! {
                use mod.pod.*
                use mod.shader.*
                use mod.draw.*
                DrawQuad{
                    image: texture_2d(float)
                    pixel: fn() {
                        let c = self.image.sample_nearest(self.pos)
                        return vec4(c.x, c.y, c.z, 1.0)
                    }
                }
            });
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "script errors: {errors:#?}");
            (paint, show, DrawSceneSky::script_new_with_default(vm))
        });
        let mut window = WindowHandle::new(cx);
        window.configure_window(cx, dvec2(OUT.0 as f64, (OUT.1 * SETUPS.len()) as f64), dvec2(0.0, 0.0), false, "temporal upscale".into());
        let pass = DrawPass::new(cx);
        window.set_pass(cx, &pass);
        let cells = SETUPS.iter().map(|setup| {
            let scene = DrawPass::new(cx);
            let color = Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true });
            let depth = Texture::new_with_format(cx, TextureFormat::DepthD32Sampled { size: TextureSize::Auto, initial: true });
            scene.set_color_texture(cx, &color, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 1.0)));
            scene.set_depth_texture(cx, &depth, DrawPassClearDepth::ClearWith(1.0));
            let mut renderer = Renderer::default();
            renderer.set_hdr_output(true);
            renderer.set_bloom(0.0);
            renderer.set_auto_exposure(false);
            renderer.set_clustered_lighting(false);
            renderer.set_gpu_lightmap_mode(GpuLightmapMode::Off);
            renderer.set_taa(TaaSettings { mode: TaaMode::On, ..Default::default() });
            renderer.set_output_pixels(setup.output);
            let mut world = World::default();
            if setup.mover || setup.trembles {
                let half = if setup.trembles { vec3f(20.0, 20.0, 1.0) } else { Vec3f::all(1.0) };
                world.push_entity(Entity { id: 1, kind: BodyKind::Mover, half, scale: Vec3f::all(1.0), color: vec4(1.0, 1.0, 1.0, 1.0), ..Default::default() }).unwrap();
            }
            Cell3 {
                renderer, world, pass: scene, scene_list: DrawList::new(cx), list: DrawList2d::new(cx), color,
                paint: cx.with_vm(|vm| DrawQuad::script_from_value(vm, paint)),
                composite: cx.with_vm(|vm| DrawSceneTexture::script_new_with_default(vm)),
                show: cx.with_vm(|vm| DrawQuad::script_from_value(vm, show)),
            }
        }).collect();
        Self { _window: window, pass, list: DrawList2d::new(cx), sky, cells, ready: 0, drawn: 0 }
    }

    fn draw(&mut self, cx: &mut Cx2d) {
        cx.begin_pass(&self.pass, None);
        self.list.begin_always(cx);
        let host = self.pass.draw_pass_id();
        let eye = vec3f(0.0, 0.0, 10.0);
        let camera = SceneState3D {
            view: Mat4f::look_at(eye, Vec3f::default(), vec3f(0.0, 1.0, 0.0)),
            projection: Mat4f::perspective(60.0, OUT.0 as f32 / OUT.1 as f32, 0.1, 200.0),
            camera_pos: eye,
            ..Default::default()
        };
        let at = mover_x(self.ready);
        self.drawn += 1;
        for (cell, setup) in self.cells.iter_mut().zip(&SETUPS) {
            let size = dvec2(setup.scene.0 as f64, setup.scene.1 as f64);
            cell.pass.set_pass_parent(cx.cx, host);
            cx.begin_pass(&cell.pass, Some(1.0));
            cell.pass.set_size(cx, size);
            cell.renderer.set_pass_camera(cx.cx, &cell.pass, &camera);
            cell.list.begin_always(cx);
            if setup.mover || setup.trembles {
                cell.world.entities[0].pos.x = if setup.mover { at } else if self.drawn % 3 == 0 { 0.0001 } else { 0.0 };
                let mut draws = SceneDraws {
                    sky: &mut self.sky, sky_analytic: None, cube: None, alpha: None, terrain: None, shadow: None, firework: None,
                    flare: None, shadow_sdf: None, water: None, screen: None, screen_instances: &[], view_model: None,
                };
                cell.renderer.draw_scene(&mut Cx3d::new(cx.cx), &mut cell.scene_list, &mut draws, &cell.world, camera);
            }
            cx.begin_root_turtle(size, Layout::flow_overlay());
            let jitter = cell.renderer.taa_jitter();
            let shift = [jitter.0 / setup.scene.0 as f32, jitter.1 / setup.scene.1 as f32];
            let kind = if setup.mover { 1.0 } else { 0.0 };
            let rect = Rect { pos: dvec2(0.0, 0.0), size };
            let mut paint = |cx: &mut Cx2d, rect_clip: [f32; 4], depth: f32, kind: f32| {
                let dv = &mut cell.paint.draw_vars;
                dv.options.depth_write = true;
                dv.set_uniform(cx.cx, id!(u_rect), &rect_clip);
                dv.set_uniform(cx.cx, id!(u_ctl), &[shift[0], shift[1], depth, kind]);
                cell.paint.draw_abs(cx, rect);
            };
            // A body's front face, square on to the camera.
            let clip = Mat4f::mul(&cx.cx.passes[cell.pass.draw_pass_id()].pass_uniforms.camera_projection, &camera.view);
            let corner = |x: f32, y: f32| { let p = clip.transform_vec4(vec4(x, y, 1.0, 1.0)); vec3f(p.x / p.w, p.y / p.w, p.z / p.w) };
            paint(cx, [0.0, 0.0, 1.0, 1.0], if setup.trembles { corner(0.0, 0.0).z } else { 0.9995 }, kind);
            if setup.mover {
                let (lo, hi) = (corner(at - 1.0, -1.0), corner(at + 1.0, 1.0));
                paint(cx, [(lo.x + hi.x) * 0.5, (lo.y + hi.y) * 0.5, (hi.x - lo.x) * 0.5, (hi.y - lo.y) * 0.5], lo.z, 2.0);
            }
            cx.end_pass_sized_turtle();
            cell.list.end(cx);
            cx.end_pass(&cell.pass);
            if let Some(first) = cell.renderer.run_post(cx, size, &cell.color, host) { cell.pass.set_pass_parent(cx.cx, first); }
            cell.composite.draw_vars.set_texture(0, &cell.color);
            cell.renderer.bind_composite(cx, &mut cell.composite, vec2(size.x as f32, size.y as f32));
        }
        let size = dvec2(OUT.0 as f64, OUT.1 as f64) / cx.current_dpi_factor();
        cx.begin_root_turtle(size * dvec2(1.0, SETUPS.len() as f64), Layout::flow_overlay());
        for (i, cell) in self.cells.iter_mut().enumerate() {
            // What the composite shows: the resolve once it runs.
            let picture = cell.composite.draw_vars.texture_slots[0].clone().unwrap();
            cell.show.draw_vars.set_texture(0, &picture);
            cell.show.draw_abs(cx, Rect { pos: dvec2(0.0, size.y * i as f64), size });
        }
        cx.end_pass_sized_turtle();
        self.list.end(cx);
        cx.end_pass(&self.pass);
        let resolving = self.cells.iter().all(|c| c.renderer.taa_active());
        self.ready = if resolving && cx.pipelines_pending() == 0 { self.ready + 1 } else { 0 };
    }
}

/// Where the mover stands on the `ready`th resolved frame.
fn mover_x(ready: u32) -> f32 {
    -2.0 + STEP * ready.saturating_sub(STILL) as f32
}

#[test]
fn a_small_scene_converges_and_a_mover_leaves_no_trail() {
    std::env::set_var("MAKEPAD_HAL_BACKEND", "offscreen");
    let mut view = None;
    let done = Rc::new(Cell::new(false));
    let done_in_draw = done.clone();
    let frames = Rc::new(Cell::new((0u32, 0u32)));
    let frames_in_draw = frames.clone();
    let cx = Rc::new(RefCell::new(Cx::new(Box::new(move |cx, event| {
        if matches!(event, Event::Startup) {
            view = Some(View::new(cx));
            cx.redraw_all();
        }
        if matches!(event, Event::NextFrame(_)) { cx.redraw_all(); }
        if let Event::Draw(event) = event {
            let mut draw = CxDraw::new(cx, event);
            let mut cx = Cx2d::new(&mut draw);
            let view = view.as_mut().unwrap();
            view.draw(&mut cx);
            frames_in_draw.set((frames_in_draw.get().0 + 1, view.ready));
            done_in_draw.set(view.ready > STILL + MOVING);
            if !done_in_draw.get() { let _ = cx.new_next_frame(); }
        }
    }))));
    cx.borrow_mut().init_cx_os();
    let (_, width, rgba) = support::capture(&cx, &done, &frames);
    let pixel = |cell: usize, x: usize, y: usize| rgba[((OUT.1 * cell + y) * width + x) * 4] as f32 / 255.0;

    // The resolve averages tone-compressed light over a pixel-wide Gaussian.
    let reference = |mover: bool, x: usize, y: usize| {
        let (mut sum, mut weight) = (0.0, 0.0);
        for j in 0..24 { for i in 0..24 {
            let (dx, dy) = ((i as f32 + 0.5) / 8.0 - 1.5, (j as f32 + 0.5) / 8.0 - 1.5);
            let v = backdrop(mover, x as f32 + 0.5 + dx, y as f32 + 0.5 + dy);
            let w = (-2.29 * (dx * dx + dy * dy)).exp();
            sum += v / (1.0 + v) * w;
            weight += w;
        } }
        let c = sum / weight;
        c / (1.0 - c)
    };
    let inside = || (8..OUT.1 - 8).flat_map(|y| (8..OUT.0 - 8).map(move |x| (x, y)));
    let count = inside().count() as f32;
    let error_of = |cell: usize| inside().map(|(x, y)| (pixel(cell, x, y) - reference(false, x, y)).abs()).sum::<f32>() / count;
    let (error, trembling) = (error_of(UPSCALED), error_of(TREMBLED));
    // The same small scene stretched, one sample a texel.
    let stretched = inside().map(|(x, y)| {
        let scene = |v: usize, out: usize, n: usize| (((v as f32 + 0.5) * n as f32 / out as f32).floor() + 0.5) * out as f32 / n as f32;
        (backdrop(false, scene(x, OUT.0, SMALL.0), scene(y, OUT.1, SMALL.1)) - reference(false, x, y)).abs()
    }).sum::<f32>() / count;
    println!("still 2/3 view: mean error {error:.4}, trembling {trembling:.4}, stretched {stretched:.4}");
    assert!(error < 0.05 && error * 4.0 < stretched, "the still view converges to the supersampled one: {error} (stretched {stretched})");
    assert!(trembling < error + 0.02, "a body that trembles in place keeps its history: {trembling} (still {error})");
    assert!(inside().all(|(x, y)| pixel(NATIVE, x, y) == pixel(NATIVE_ASKED, x, y)), "an output of the scene's own size changes nothing");

    // The mover's front face now, and what it uncovered three frames ago and
    // earlier.
    let scale = OUT.1 as f32 * 0.5 / (30.0f32.to_radians().tan() * 9.0);
    let now = mover_x(STILL + MOVING);
    let (left, right) = (OUT.0 as f32 * 0.5 + (now - 1.0) * scale, OUT.0 as f32 * 0.5 + (now + 1.0) * scale);
    let step = STEP * scale;
    let rows = OUT.1 / 2 - 8..OUT.1 / 2 + 8;
    let mean = |from: f32, to: f32, wanted: &dyn Fn(usize, usize) -> f32| {
        let (from, to) = (from.ceil() as usize, to.floor() as usize);
        let errors: Vec<f32> = rows.clone().flat_map(|y| (from..to).map(move |x| (x, y))).map(|(x, y)| (pixel(MOVED, x, y) - wanted(x, y)).abs()).collect();
        errors.iter().sum::<f32>() / errors.len() as f32
    };
    let trail = mean(left - step * (MOVING - 1) as f32, left - step * 2.0 - 1.0, &|x, y| reference(true, x, y));
    let body = mean(left + 3.0, right - 3.0, &|_, _| MOVER);
    let ahead = mean(right + 4.0, right + 40.0, &|x, y| reference(true, x, y));
    println!("mover: trail error {trail:.4}, body {body:.4}, ahead {ahead:.4}");
    assert!(body < 0.03, "the mover keeps its colour: {body}");
    assert!(trail < 0.05 && trail < ahead + 0.04, "no trail two frames behind the mover: {trail} (ahead {ahead})");
}
