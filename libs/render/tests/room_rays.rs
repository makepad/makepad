//! Rays into furnished rooms, through a proxy city and up to its clouds: the shaders read the uploaded atlases and
//! answer as the CPU does, on the native GPU. Each pixel is one ray; the three lie below one another.
#![cfg(not(target_arch = "wasm32"))]

mod support;
use makepad_draw::*;
use makepad_draw::makepad_platform::makepad_script::script_eval;
use makepad_ray_bvh::realtime::OrientedBox;
use makepad_render::{cloud_dome::*, portals::*, proxy_city::*, CloudLayer};
use std::{cell::{Cell, RefCell}, rc::Rc};

const WIDTH: usize = 64;
const HEIGHT: usize = 48;
const SIDE: f32 = 5.0;
const STOREY: f32 = 3.0;

fn kit(x: f32, albedo: [f32; 3]) -> RoomKit {
    let (lo, hi) = (vec3f(x, 0.0, 1.5), vec3f(x + 1.6, 0.8, 2.6));
    let mut furniture = Vec::new();
    // A table's top and sides.
    for (a, b, c, normal) in [
        (vec3f(lo.x, hi.y, lo.z), vec3f(hi.x, hi.y, lo.z), vec3f(hi.x, hi.y, hi.z), vec3f(0.0, 1.0, 0.0)),
        (vec3f(lo.x, lo.y, lo.z), vec3f(hi.x, lo.y, lo.z), vec3f(hi.x, hi.y, lo.z), vec3f(0.0, 0.0, -1.0)),
        (vec3f(lo.x, lo.y, hi.z), vec3f(hi.x, lo.y, hi.z), vec3f(hi.x, hi.y, hi.z), vec3f(0.0, 0.0, 1.0)),
        (vec3f(lo.x, lo.y, lo.z), vec3f(lo.x, lo.y, hi.z), vec3f(lo.x, hi.y, hi.z), vec3f(-1.0, 0.0, 0.0)),
        (vec3f(hi.x, lo.y, lo.z), vec3f(hi.x, lo.y, hi.z), vec3f(hi.x, hi.y, hi.z), vec3f(1.0, 0.0, 0.0)),
    ] {
        for corners in [[a, b, c], [a, c, a + c - b]] { furniture.push(RoomTri { corners, normal, material: 0, wall: None }); }
    }
    RoomKit {
        walls: [0.6, 0.5, 0.4], floor: [0.3, 0.2, 0.1], ceiling: [0.8; 3], curtains: Some([0.5, 0.2, 0.2]),
        materials: vec![RoomMaterial { albedo, glow: 0.7 }], furniture, lamps: vec![RoomLamp { at: vec3f(2.5, 2.2, 2.5), power: 1.0 }],
    }
}

/// Three texels a ray: origin and room, direction, then the light the CPU finds under a red
/// day and green and blue lamps, and its distance.
fn rays(set: &RoomSet) -> Vec<f32> {
    let mut texels = Vec::new();
    for i in 0..WIDTH * HEIGHT {
        let r = |k: usize| ((i * 7 + k) as f32 * 0.618_034 + (i / 5) as f32 * 0.381_1).fract();
        let room = i % set.rooms.len();
        let (across, up, slope, tilt) = (0.01 + r(1) * (SIDE - 0.02), 0.01 + r(2) * (STOREY - 0.02), r(3) * 3.0 - 1.5, r(4) * 1.6 - 0.8);
        let point = |inward: f32, across: f32, up: f32| match room % ROOM_SIDES {
            0 => vec3f(SIDE - inward, up, across),
            1 => vec3f(across, up, SIDE - inward),
            2 => vec3f(inward, up, across),
            _ => vec3f(across, up, inward),
        };
        let ro = point(0.0, across, up);
        // Every other ray ends where two rows of the far wall's cells meet.
        let to = if i % 2 == 0 { point(1.0, across + slope, up + tilt) } else {
            point(SIDE, r(3) * SIDE, STOREY * 0.25 * (1 + i / 2 % 3) as f32 + (r(5) - 0.5) * 1e-5)
        };
        let rd = (to - ro).normalize();
        let hit = set.trace(room, ro, rd);
        texels.extend([ro.x, ro.y, ro.z, room as f32, rd.x, rd.y, rd.z, 0.0]);
        texels.extend([hit.albedo[0] * hit.daylight, hit.albedo[1] * hit.lamps, hit.albedo[2] * hit.lamps, hit.t]);
    }
    texels
}

const LIGHT: CityLight = CityLight { toward: vec3f(0.36, 0.8, 0.48), sun: vec3f(0.9, 0.8, 0.7), sky: vec3f(0.3, 0.4, 0.6), ground: vec3f(0.2, 0.15, 0.1) };
const REACH: f32 = 220.0;
const CONE: f32 = 0.004;

/// Blocks with windows, some turned, and trees between them.
fn town() -> ProxyCity {
    let boxes: Vec<ProxyBox> = (0..300).map(|i| {
        let r = |k: usize| ((i * 11 + k) as f32 * 0.618_034 + (i / 7) as f32 * 0.271).fract();
        let tree = i % 3 == 0;
        let half = if tree { vec3f(2.0, 4.0 + 3.0 * r(1), 2.0) } else { vec3f(4.0 + 4.0 * r(1), 4.0 + 26.0 * r(2), 4.0 + 4.0 * r(3)) };
        let turn = if i % 4 == 0 { r(4) * 3.0 } else { 0.0 };
        let at = vec3f((i % 18) as f32 * 15.0, half.y, (i / 18) as f32 * 15.0);
        let windows = Windows { bay: 1.5 + 3.0 * r(5), storey: 4.0, pane: [0.8, 0.6], middle: 0.55, reflectance: 0.06, lit: 0.6, seed: i as f32 };
        ProxyBox {
            shape: OrientedBox::new(at, half, vec3f(turn.cos(), 0.0, turn.sin()), vec3f(0.0, 1.0, 0.0)),
            side: vec3f(0.2 + 0.6 * r(6), 0.4, 0.2 + 0.6 * r(7)), top: vec3f(0.3, 0.3, 0.3), glow: vec3f(0.0, 0.0, 0.05 * r(8)),
            windows: (!tree && i % 5 != 0).then_some((windows, 0.9)), crown: tree.then_some(r(9)),
        }
    }).collect();
    ProxyCity::build(&boxes, LIGHT.toward).unwrap()
}

/// As [`rays`], through the streets: origin, direction, then the light and cover the CPU finds.
fn street_rays(city: &ProxyCity) -> Vec<f32> {
    let (mut texels, mut met) = (Vec::new(), 0);
    for i in 0..WIDTH * HEIGHT {
        let r = |k: usize| ((i * 7 + k) as f32 * 0.618_034 + (i / 5) as f32 * 0.381_1).fract();
        let ro = vec3f(r(1) * 255.0, 1.0 + 30.0 * r(2) * r(2), r(3) * 240.0);
        let (turn, tilt) = (r(4) * 6.283, r(5) * 0.9 - 0.35);
        let rd = vec3f(turn.cos(), tilt, turn.sin()).normalize();
        let seen = city.seen(ro, rd, REACH, CONE, &LIGHT);
        met += usize::from(seen[3] > 0.0);
        texels.extend([ro.x, ro.y, ro.z, 0.0, rd.x, rd.y, rd.z, 0.0]);
        texels.extend(seen);
    }
    assert!(met > 1000 && met < WIDTH * HEIGHT - 300, "{met} rays meet the city");
    texels
}

fn clouds() -> CloudSky {
    let light = CloudLight { toward: LIGHT.toward, sun: LIGHT.sun, sky: LIGHT.sky, ground: LIGHT.ground };
    CloudSky::new(CloudLayer { coverage: 0.6, ..Default::default() }, light, vec3f(40.0, 2.0, -70.0), 30.0)
}

/// As [`rays`], over the dome: direction, nothing, then what the CPU finds.
fn cloud_rays(sky: &CloudSky) -> Vec<f32> {
    (0..WIDTH * HEIGHT).flat_map(|i| {
        let d = dome_dir([((i % WIDTH) as f32 + 0.5) / WIDTH as f32, ((i / WIDTH) as f32 + 0.5) / HEIGHT as f32]);
        let seen = sky.seen(d);
        [[d.x, d.y, d.z, 0.0], [0.0; 4], seen].into_iter().flatten()
    }).collect()
}

struct View {
    _window: WindowHandle,
    pass: DrawPass,
    list: DrawList2d,
    probes: Vec<DrawQuad>,
    ready: u32,
}

#[test]
fn shader_rays_find_what_the_cpu_finds() {
    std::env::set_var("MAKEPAD_HAL_BACKEND", "offscreen");
    let mut view: Option<View> = None;
    let (done, frames) = (Rc::new(Cell::new(false)), Rc::new(Cell::new((0, 0))));
    let (done_in_draw, frames_in_draw) = (done.clone(), frames.clone());
    let cx = Rc::new(RefCell::new(Cx::new(Box::new(move |cx, event| {
        if matches!(event, Event::Startup) {
            let (mut probe, mut streets, mut dome) = cx.with_vm(|vm| {
                makepad_platform::script::script_mod(vm);
                makepad_draw::script_mod(vm);
                vm.heap_mut().new_module(id!(prelude));
                script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw } });
                vm.heap_mut().new_module(id!(widgets));
                makepad_render::script_mod(vm);
                let probe = vm.eval(script! {
                    use mod.pod.*
                    use mod.math.*
                    use mod.shader.*
                    use mod.draw.*
                    DrawQuad{
                        ..mod.draw.Glazing,
                        ..mod.draw.RoomAtlas
                        rays: texture_2d(float)
                        ray: fn(i: u32) -> vec4 {
                            return self.rays.sample_nearest(vec2((f32(i % 192u) + 0.5) / 192.0, (f32(i / 192u) + 0.5) / 48.0), 0.0)
                        }
                        // Green: the light and the distance agree. Red: another surface.
                        pixel: fn() {
                            let at = (u32(floor(self.pos.y * 48.0)) * 64u + u32(floor(self.pos.x * 64.0))) * 3u
                            let from = self.ray(at)
                            let want = self.ray(at + 2u)
                            let room = self.room_texel(u32(from.w))
                            let hit = self.trace_room(room, from.xyz, self.ray(at + 1u).xyz)
                            if abs(hit.x - want.w) > 0.0001 { return vec4(1.0, 0.0, 0.0, 1.0) }
                            let light = self.room_surface(from.w, room, hit, vec3(1.0, 0.0, 0.0), vec3(0.0, 1.0, 1.0))
                            if length(light - want.xyz) > 0.0001 { return vec4(0.0, 0.0, 1.0, 1.0) }
                            // A wall halfway between two lines of the 6 m grid shows one room, whatever the rounding.
                            let wall = self.glaze_on_grid(vec3(9.0 + (self.pos.x - 0.5) * 0.0001, 1.0, 2.0), 0.0)
                            if abs(wall.x - 12.0) > 0.001 { return vec4(1.0, 1.0, 0.0, 1.0) }
                            return vec4(0.0, 1.0, 0.0, 1.0)
                        }
                    }
                });
                let streets = vm.eval(script! {
                    use mod.pod.*
                    use mod.math.*
                    use mod.shader.*
                    use mod.draw.*
                    DrawQuad{
                        rays: texture_2d(float),
                        ..mod.draw.ProxyCity
                        ray: fn(i: u32) -> vec4 {
                            return self.rays.sample_nearest(vec2((f32(i % 192u) + 0.5) / 192.0, (f32(i / 192u) + 0.5) / 48.0), 0.0)
                        }
                        // Green: light and cover agree. Red: another cover. Blue: other light.
                        pixel: fn() {
                            let at = (u32(floor(self.pos.y * 48.0)) * 64u + u32(floor(self.pos.x * 64.0))) * 3u
                            let want = self.ray(at + 2u)
                            let seen = self.city_seen(self.ray(at).xyz, self.ray(at + 1u).xyz)
                            if abs(seen.w - want.w) > 0.001 { return vec4(1.0, 0.0, 0.0, 1.0) }
                            if length(seen.xyz - want.xyz) > 0.01 { return vec4(0.0, 0.0, 1.0, 1.0) }
                            return vec4(0.0, 1.0, 0.0, 1.0)
                        }
                    }
                });
                let dome = vm.eval(script! {
                    use mod.pod.*
                    use mod.math.*
                    use mod.shader.*
                    use mod.draw.*
                    DrawQuad{
                        rays: texture_2d(float),
                        ..mod.draw.CloudMarch,
                        ..mod.draw.SsrFarMerge
                        ray: fn(i: u32) -> vec4 {
                            return self.rays.sample_nearest(vec2((f32(i % 192u) + 0.5) / 192.0, (f32(i / 192u) + 0.5) / 48.0), 0.0)
                        }
                        // Green: the clouds agree. Red: another cover. Blue: other light, or
                        // reflections merged out of order.
                        pixel: fn() {
                            let at = (u32(floor(self.pos.y * 48.0)) * 64u + u32(floor(self.pos.x * 64.0))) * 3u
                            let want = self.ray(at + 2u)
                            let seen = self.cloud_march(self.ray(at).xyz)
                            if abs(seen.w - want.w) > 0.02 { return vec4(1.0, 0.0, 0.0, 1.0) }
                            if length(seen.xyz - want.xyz) > 0.03 { return vec4(0.0, 0.0, 1.0, 1.0) }
                            let none = vec4(0.0, 0.0, 0.0, 0.0)
                            let near = vec4(self.pos.x, 0.0, 0.0, self.pos.x)
                            let city = vec4(0.0, self.pos.y, 0.0, self.pos.y)
                            let sky = vec4(0.0, 0.0, 1.0, 1.0)
                            let empty = length(self.far_merge(near, none, none) - near)
                            let front = length(self.far_merge(vec4(1.0, 0.0, 0.0, 1.0), city, sky) - vec4(1.0, 0.0, 0.0, 1.0))
                            let all = self.far_merge(near, city, sky)
                            let open = 1.0 - self.pos.x
                            let order = length(all - vec4(self.pos.x, self.pos.y * open, open * (1.0 - self.pos.y), 1.0))
                            if empty + front + order > 0.0001 { return vec4(0.0, 0.0, 1.0, 1.0) }
                            return vec4(0.0, 1.0, 0.0, 1.0)
                        }
                    }
                });
                let errors = vm.take_errors();
                assert!(errors.is_empty(), "script errors: {errors:#?}");
                (DrawQuad::script_from_value(vm, probe), DrawQuad::script_from_value(vm, streets), DrawQuad::script_from_value(vm, dome))
            });
            let set = RoomSet::build(&RoomSpec { side: SIDE, storey: STOREY, kits: vec![kit(0.5, [0.2, 0.5, 0.7]), kit(2.4, [0.7, 0.3, 0.1])] }).unwrap();
            let rays = Texture::new_with_format(cx, TextureFormat::VecRGBAf32 { width: WIDTH * 3, height: HEIGHT, data: Some(rays(&set)), updated: TextureUpdated::Full });
            set.atlas().upload(cx).bind(cx, &mut probe.draw_vars, 0);
            probe.draw_vars.set_texture(1, &rays);
            let city = town();
            let rays = Texture::new_with_format(cx, TextureFormat::VecRGBAf32 { width: WIDTH * 3, height: HEIGHT, data: Some(street_rays(&city)), updated: TextureUpdated::Full });
            streets.draw_vars.set_texture(0, &rays);
            city.atlas().upload(cx).bind(cx, &mut streets.draw_vars, 1, REACH, CONE, &LIGHT);
            let sky = clouds();
            let rays = Texture::new_with_format(cx, TextureFormat::VecRGBAf32 { width: WIDTH * 3, height: HEIGHT, data: Some(cloud_rays(&sky)), updated: TextureUpdated::Full });
            dome.draw_vars.set_texture(0, &rays);
            sky.bind(cx, &mut dome.draw_vars);
            let mut window = WindowHandle::new(cx);
            window.configure_window(cx, dvec2(WIDTH as f64, 3.0 * HEIGHT as f64), dvec2(0.0, 0.0), false, "room rays".into());
            let pass = DrawPass::new(cx);
            window.set_pass(cx, &pass);
            view = Some(View { _window: window, pass, list: DrawList2d::new(cx), probes: vec![probe, streets, dome], ready: 0 });
            cx.redraw_all();
        }
        if matches!(event, Event::NextFrame(_)) { cx.redraw_all(); }
        if let Event::Draw(event) = event {
            let v = view.as_mut().unwrap();
            let ready = v.probes.iter_mut().fold(true, |ready, probe| {
                probe.draw_vars.ensure_compiled(cx);
                ready & probe.draw_vars.draw_shader_id.is_some_and(|id| cx.draw_shader_ready(id, true))
            });
            let mut draw = CxDraw::new(cx, event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(&v.pass, None);
            v.list.begin_always(&mut cx);
            let dpi = cx.current_dpi_factor();
            let size = dvec2(WIDTH as f64 / dpi, HEIGHT as f64 / dpi);
            cx.begin_root_turtle(dvec2(size.x, size.y * 3.0), Layout::flow_overlay());
            for (k, probe) in v.probes.iter_mut().enumerate() {
                probe.new_draw_call(&mut cx);
                probe.draw_abs(&mut cx, Rect { pos: dvec2(0.0, size.y * k as f64), size });
            }
            cx.end_pass_sized_turtle();
            v.list.end(&mut cx);
            cx.end_pass(&v.pass);
            v.ready = if ready { v.ready + 1 } else { 0 };
            done_in_draw.set(v.ready >= 3);
            frames_in_draw.set((frames_in_draw.get().0 + 1, v.ready));
            if v.ready < 3 { let _ = cx.new_next_frame(); }
        }
    }))));
    cx.borrow_mut().init_cx_os();
    let (_, width, rgba) = support::capture(&cx, &done, &frames);
    for (k, name) in ["rooms", "city", "clouds"].into_iter().enumerate() {
        let mut tally = [0; 3];
        for y in k * HEIGHT..(k + 1) * HEIGHT {
            for x in 0..WIDTH {
                let at = (y * width + x) * 4;
                tally[match rgba[at..at + 3] { [0, 255, 0] => 0, [255, 0, 0] => 1, _ => 2 }] += 1;
            }
        }
        // Where a ray grazes an edge, a window's rim or a cloud's, the two may round apart.
        let graze = if k == 0 { 0 } else { WIDTH * HEIGHT / 200 };
        assert!(tally[1] + tally[2] <= graze, "{name}: rays that agree, that meet another surface, that read other light (or a wavering wall): {tally:?}");
    }
}
