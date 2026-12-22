//! The shader walks and their CPU twins agree on fixed rays, bit for bit, on the native GPU. Each
//! pixel walks one ray and compares it with the CPU's hit; the window shows which rays agree.
#![cfg(not(target_arch = "wasm32"))]

mod fixtures;

use fixtures::{city, city_rays, room, room_rays};
use makepad_draw::{makepad_platform::makepad_script::script_eval, *};
use makepad_ray_bvh::{
    node_texels,
    realtime::{BoxBvh, TriBvh},
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

const WIDTH: usize = 64;
const HEIGHT: usize = 32;
const RAYS: usize = WIDTH * HEIGHT;
/// Where each mesh starts in its textures, so that the walks are seen to honour it.
const FIRST_NODE: usize = 5;
const FIRST_PRIM: usize = 3;
const MISS: f32 = 1000.0;

/// Every data texture's size, as the probe shader reads it.
const DATA_WIDTH: usize = 2048;
const DATA_HEIGHT: usize = 16;

/// A data texture with `texels` starting `skip` texels in.
fn data_texture(cx: &mut Cx, skip: usize, texels: Vec<f32>) -> Texture {
    let mut data = vec![7.0; skip * 4];
    data.extend(texels);
    assert!(data.len() <= DATA_WIDTH * DATA_HEIGHT * 4);
    data.resize(DATA_WIDTH * DATA_HEIGHT * 4, 0.0);
    Texture::new_with_format(cx, TextureFormat::VecRGBAf32 { width: DATA_WIDTH, height: DATA_HEIGHT, data: Some(data), updated: TextureUpdated::Full })
}

/// A walk's nodes, primitives, rays, and what the CPU answers: 4 texels a ray, namely the origin,
/// the direction, the hit, and the light or the entry point there.
struct Scene {
    nodes: Texture,
    prims: Texture,
    rays: Texture,
    node_count: usize,
    hits: usize,
}

fn room_scene(cx: &mut Cx) -> Scene {
    let bvh = TriBvh::build(&room(2000));
    let (mut texels, mut hits) = (Vec::new(), 0);
    for (ro, rd) in room_rays(&bvh, RAYS) {
        texels.extend([ro.x, ro.y, ro.z, 0.0, rd.x, rd.y, rd.z, 0.0]);
        if let Some(h) = bvh.trace(ro, rd, MISS) {
            hits += 1;
            let tri = &bvh.tris[h.tri as usize];
            let (daylight, lamps) = tri.light(h.u, h.v);
            texels.extend([h.t, h.tri as f32, h.u, h.v, daylight, lamps, tri.material as f32, 0.0]);
        } else {
            texels.extend([MISS, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        }
    }
    Scene {
        nodes: data_texture(cx, FIRST_NODE * 2, node_texels(&bvh.nodes)),
        prims: data_texture(cx, FIRST_PRIM * 4, bvh.tri_texels()),
        rays: data_texture(cx, 0, texels),
        node_count: bvh.nodes.len(),
        hits,
    }
}

fn city_scene(cx: &mut Cx) -> Scene {
    let bvh = BoxBvh::build(&city(4096));
    let (mut texels, mut hits) = (Vec::new(), 0);
    for (ro, rd) in city_rays(RAYS) {
        texels.extend([ro.x, ro.y, ro.z, 0.0, rd.x, rd.y, rd.z, 0.0]);
        if let Some(h) = bvh.trace(ro, rd, MISS) {
            hits += 1;
            let p = bvh.boxes[h.index as usize].local_point(ro + rd * h.t);
            texels.extend([h.t, h.index as f32, h.face as f32, 0.0, p.x, p.y, p.z, 0.0]);
        } else {
            texels.extend([MISS, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        }
    }
    Scene {
        nodes: data_texture(cx, FIRST_NODE * 2, node_texels(&bvh.nodes)),
        prims: data_texture(cx, FIRST_PRIM * 3, bvh.box_texels()),
        rays: data_texture(cx, 0, texels),
        node_count: bvh.nodes.len(),
        hits,
    }
}

struct State {
    _window: WindowHandle,
    pass: DrawPass,
    list: DrawList2d,
    walks: [(DrawQuad, Scene); 2],
    ready_frames: u32,
}

#[test]
fn shader_walks_answer_as_their_cpu_twins() {
    std::env::set_var("MAKEPAD_HAL_BACKEND", "offscreen");
    let mut state: Option<State> = None;
    let done = Rc::new(Cell::new(false));
    let done_in_draw = done.clone();
    let drawn = Rc::new(Cell::new(false));
    let drawn_in_draw = drawn.clone();
    let cx = Rc::new(RefCell::new(Cx::new(Box::new(move |cx, event| {
        if matches!(event, Event::Startup) {
            let shaders = cx.with_vm(|vm| {
                makepad_platform::script::script_mod(vm);
                makepad_draw::script_mod(vm);
                makepad_ray_bvh::register(vm);
                script_eval!(vm, {
                    use mod.pod.*
                    use mod.math.*
                    use mod.shader.*
                    mod.draw.WalkProbe = mod.draw.DrawQuad{
                        precise_math: true
                        nodes: texture_2d(float)
                        prims: texture_2d(float)
                        rays: texture_2d(float)
                        node_count: uniform(0.0)
                        texel: fn(i: u32) -> vec2 {
                            return vec2((f32(i & 2047u) + 0.5) / 2048.0, (f32(i >> 11u) + 0.5) / 16.0)
                        }
                        fetch_bvh: fn(i: u32) -> vec4 { return self.nodes.sample_nearest(self.texel(i)) }
                        fetch_ray: fn(i: u32) -> vec4 { return self.rays.sample_nearest(self.texel(i)) }
                        ray_index: fn() -> u32 {
                            return u32(floor(self.pos.y * 32.0)) * 64u + u32(floor(self.pos.x * 64.0))
                        }
                        // Green: the ray agrees in full. Red: another primitive.
                        verdict: fn(hit: vec4, more: vec3, at: u32) -> vec4 {
                            let want = self.fetch_ray(at + 2u)
                            let want_more = self.fetch_ray(at + 3u).xyz
                            if hit.y != want.y { return vec4(1.0, 0.0, 0.0, 1.0) }
                            if hit.x != want.x || hit.z != want.z || hit.w != want.w { return vec4(0.0, 0.0, 1.0, 1.0) }
                            if more.x != want_more.x || more.y != want_more.y || more.z != want_more.z { return vec4(0.0, 0.0, 0.5, 1.0) }
                            return vec4(0.0, 1.0, 0.0, 1.0)
                        }
                    }
                });
                [
                    vm.eval(script! {
                        use mod.pod.*
                        use mod.math.*
                        use mod.shader.*
                        mod.draw.WalkProbe{
                            ..mod.draw.RayBvhTriangles
                            fetch_tri: fn(i: u32) -> vec4 { return self.prims.sample_nearest(self.texel(i)) }
                            pixel: fn() {
                                let at = self.ray_index() * 4u
                                let hit = self.trace_triangles(self.fetch_ray(at).xyz, self.fetch_ray(at + 1u).xyz, 1000.0, 5u, u32(self.node_count), 3u)
                                var light = vec3(0.0, 0.0, 0.0)
                                if hit.y >= 0.0 { light = self.triangle_light(hit, 3u) }
                                return self.verdict(hit, light, at)
                            }
                        }
                    }),
                    vm.eval(script! {
                        use mod.pod.*
                        use mod.math.*
                        use mod.shader.*
                        mod.draw.WalkProbe{
                            ..mod.draw.RayBvhBoxes
                            fetch_box: fn(i: u32) -> vec4 { return self.prims.sample_nearest(self.texel(i)) }
                            pixel: fn() {
                                let at = self.ray_index() * 4u
                                let ro = self.fetch_ray(at).xyz
                                let rd = self.fetch_ray(at + 1u).xyz
                                let hit = self.trace_boxes(ro, rd, 1000.0, 5u, u32(self.node_count), 3u)
                                var point = vec3(0.0, 0.0, 0.0)
                                if hit.y >= 0.0 { point = self.box_point(ro + rd * hit.x, hit, 3u) }
                                return self.verdict(hit, point, at)
                            }
                        }
                    }),
                ]
            });
            let scenes = [room_scene(cx), city_scene(cx)];
            let mut walks = shaders.into_iter().zip(scenes).map(|(shader, scene)| {
                assert!(scene.hits > RAYS / 4 && scene.hits < RAYS, "{} of {RAYS} rays hit", scene.hits);
                let mut quad = cx.with_vm(|vm| DrawQuad::script_from_value(vm, shader));
                for (slot, texture) in [&scene.nodes, &scene.prims, &scene.rays].into_iter().enumerate() {
                    quad.draw_vars.set_texture(slot, texture);
                }
                (quad, scene)
            });
            let walks = [walks.next().unwrap(), walks.next().unwrap()];
            let mut window = WindowHandle::new(cx);
            window.configure_window(cx, dvec2(WIDTH as f64, 2.0 * HEIGHT as f64), dvec2(0.0, 0.0), false, "Ray BVH twins".into());
            let pass = DrawPass::new(cx);
            window.set_pass(cx, &pass);
            pass.set_window_clear_color(cx, vec4(1.0, 1.0, 1.0, 1.0));
            state = Some(State { _window: window, pass, list: DrawList2d::new(cx), walks, ready_frames: 0 });
            cx.redraw_all();
        }
        if matches!(event, Event::NextFrame(_)) {
            cx.redraw_all();
        }
        if let Event::Draw(event) = event {
            let s = state.as_mut().unwrap();
            let ready = s.walks.iter_mut().all(|(quad, _)| {
                quad.draw_vars.ensure_compiled(cx);
                quad.draw_vars.draw_shader_id.is_some_and(|id| cx.draw_shader_ready(id, true))
            });
            let mut draw = CxDraw::new(cx, event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(&s.pass, None);
            s.list.begin_always(&mut cx);
            cx.begin_root_turtle(dvec2(WIDTH as f64, 2.0 * HEIGHT as f64), Layout::flow_overlay());
            let dpi = cx.current_dpi_factor();
            for (k, (quad, scene)) in s.walks.iter_mut().enumerate() {
                quad.draw_vars.set_uniform(&cx, id!(node_count), &[scene.node_count as f32]);
                quad.new_draw_call(&mut cx);
                let size = dvec2(WIDTH as f64 / dpi, HEIGHT as f64 / dpi);
                quad.draw_abs(&mut cx, Rect { pos: dvec2(0.0, k as f64 * size.y), size });
            }
            cx.end_pass_sized_turtle();
            s.list.end(&mut cx);
            cx.end_pass(&s.pass);
            s.ready_frames = if ready { s.ready_frames + 1 } else { 0 };
            done_in_draw.set(s.ready_frames >= 3);
            drawn_in_draw.set(true);
            if !done_in_draw.get() {
                let _ = cx.new_next_frame();
            }
        }
    }))));
    cx.borrow_mut().init_cx_os();
    let (width, rgba) = capture(&cx, &done, &drawn);
    for (k, name) in ["room triangles", "city boxes"].into_iter().enumerate() {
        let mut tally = [0; 4];
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let at = ((k * HEIGHT + y) * width + x) * 4;
                tally[match &rgba[at..at + 3] {
                    [0, 255, 0] => 0,
                    [255, 0, 0] => 1,
                    [0, 0, 255] => 2,
                    _ => 3,
                }] += 1;
            }
        }
        assert_eq!(tally, [RAYS, 0, 0, 0], "{name}: rays that agree, meet another primitive, meet it elsewhere, read other data there");
    }
}

/// The window's width and RGBA rows, top first, once `done` holds and its frame has finished.
fn capture(cx: &Rc<RefCell<Cx>>, done: &Cell<bool>, drawn: &Cell<bool>) -> (usize, Vec<u8>) {
    use makepad_platform::makepad_hal::{backend_id, open_flags, Hal, OpenReq};
    let hal = Hal::global();
    let mut req = OpenReq::from_env(0, open_flags::OFFSCREEN_WINDOWS, 1.0);
    req.flags |= open_flags::OFFSCREEN_WINDOWS | open_flags::RETAIN_WINDOWS;
    let info = hal.open(&req);
    assert_ne!(info.backend, backend_id::HEADLESS, "the shader walks need a GPU");
    cx.borrow_mut().hal_attach_session(info);
    let mut deadline = None;
    let pixels = loop {
        if drawn.get() {
            let at = *deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(30));
            assert!(Instant::now() < at, "the walks never painted: {} pipelines pending", cx.borrow().pipelines_pending());
        }
        let mut cx = cx.borrow_mut();
        assert!(cx.hal_session_turn(1_000_000, true));
        let submitted = cx.frame_submission_serial();
        if done.get() && submitted != 0 && cx.frame_completion_serial() == submitted && cx.pipelines_pending() == 0 {
            if let Some(pixels) = hal.window_pixels(info.session, None) {
                break pixels;
            }
        }
    };
    hal.close(info.session);
    (pixels.w as usize, pixels.rgba)
}
