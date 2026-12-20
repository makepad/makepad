//! Compare the same two lights through five grades on a native GPU.
#![cfg(not(target_arch = "wasm32"))]

mod support;
use makepad_draw::*;
use makepad_draw::makepad_platform::makepad_script::script_eval;
use makepad_render::Renderer;
use makepad_render_graph::DrawSceneTexture;
use makepad_scene::ColorGrade;
use std::{cell::{Cell, RefCell}, rc::Rc};

const WIDTH: usize = 256;
const ROW: usize = 96;
// Full spectrum, hard threshold, soft threshold, film halation and bloom off.
const SETTINGS: [(f32, f32, f32, f32); 5] = [
    (4.0, 0.0, 0.5, 0.0),
    (4.0, 1.0, 0.0, 0.0),
    (4.0, 1.0, 0.75, 0.0),
    (4.0, 1.0, 0.0, 1.0),
    (0.0, 1.0, 0.0, 1.0),
];

struct View {
    _window: WindowHandle,
    pass: DrawPass,
    list: DrawList2d,
    scene: DrawPass,
    scene_list: DrawList2d,
    color: Texture,
    lamps: DrawQuad,
    composite: DrawSceneTexture,
    rows: Vec<Renderer>,
}

impl View {
    fn new(cx: &mut Cx) -> Self {
        let (lamps, composite) = cx.with_vm(|vm| {
            makepad_platform::script::script_mod(vm);
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw } });
            vm.heap_mut().new_module(id!(widgets));
            makepad_render_graph::script_mod(vm);
            let shader = vm.eval(script! {
                use mod.pod.*
                use mod.shader.*
                use mod.draw.*
                DrawQuad{
                    color_format: @Rgba16F
                    pixel: fn() {
                        let x = self.pos.x * 256.0
                        var v = 0.0
                        if x >= 32.0 && x < 64.0 { v = 1.0 }
                        if x >= 168.0 && x < 200.0 { v = 6.0 }
                        return vec4(v, v, v, 1.0)
                    }
                }
            });
            (DrawQuad::script_from_value(vm, shader), DrawSceneTexture::script_new_with_default(vm))
        });
        let mut window = WindowHandle::new(cx);
        window.configure_window(cx, dvec2(WIDTH as f64, (ROW * SETTINGS.len()) as f64), dvec2(0.0, 0.0), false, "HDR test".into());
        let pass = DrawPass::new(cx);
        window.set_pass(cx, &pass);
        let scene = DrawPass::new(cx);
        let color = Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true });
        scene.set_color_texture(cx, &color, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 1.0)));
        let rows = SETTINGS.iter().map(|&(bloom, bloom_threshold, bloom_knee, halation)| {
            let mut r = Renderer::default();
            r.set_hdr_output(true);
            r.set_output_dither(false);
            r.set_fxaa(false);
            r.set_grade(ColorGrade { auto: false, bloom, bloom_threshold, bloom_knee, halation, ..Default::default() });
            r
        }).collect();
        Self { _window: window, pass, list: DrawList2d::new(cx), scene, scene_list: DrawList2d::new(cx), color, lamps, composite, rows }
    }

    fn draw(&mut self, cx: &mut Cx2d) {
        cx.begin_pass(&self.pass, None);
        self.list.begin_always(cx);
        let size = dvec2(WIDTH as f64, ROW as f64) / cx.current_dpi_factor();
        self.scene.set_pass_parent(cx.cx, self.pass.draw_pass_id());
        cx.begin_pass(&self.scene, None);
        self.scene.set_size(cx, size);
        self.scene_list.begin_always(cx);
        cx.begin_root_turtle(size, Layout::flow_overlay());
        self.lamps.draw_abs(cx, Rect { pos: dvec2(0.0, 0.0), size });
        cx.end_pass_sized_turtle();
        self.scene_list.end(cx);
        cx.end_pass(&self.scene);
        cx.begin_root_turtle(size * dvec2(1.0, SETTINGS.len() as f64), Layout::flow_overlay());
        let mut parent = self.pass.draw_pass_id();
        for (i, renderer) in self.rows.iter_mut().enumerate() {
            parent = renderer.run_post(cx, size, &self.color, parent).unwrap();
            self.composite.draw_vars.set_texture(0, &self.color);
            renderer.bind_composite(cx, &mut self.composite, vec2(WIDTH as f32, ROW as f32));
            self.composite.draw_abs(cx, Rect { pos: dvec2(0.0, size.y * i as f64), size });
        }
        self.scene.set_pass_parent(cx.cx, parent);
        cx.end_pass_sized_turtle();
        self.list.end(cx);
        cx.end_pass(&self.pass);
    }
}

#[test]
fn selective_bloom_preserves_the_lamp_and_controls_the_fringe() {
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
            view.as_mut().unwrap().draw(&mut cx);
            let (n, ready) = frames_in_draw.get();
            let ready = if cx.pipelines_pending() == 0 { ready + 1 } else { 0 };
            frames_in_draw.set((n + 1, ready));
            done_in_draw.set(ready >= 3);
            if !done_in_draw.get() { let _ = cx.new_next_frame(); }
        }
    }))));
    cx.borrow_mut().init_cx_os();
    let (backend, width, rgba) = support::capture(&cx, &done, &frames);
    let at = |i: usize, x: usize| {
        let pixel = ((ROW * i + ROW / 2) * width + x) * 4;
        [rgba[pixel] as i32, rgba[pixel + 1] as i32, rgba[pixel + 2] as i32]
    };
    let dim = [at(0, 66), at(1, 66), at(2, 66)];
    let hot = [at(1, 202), at(3, 202)];
    println!("HDR backend {backend}, dim fringes {dim:?}, bright fringes {hot:?}");
    assert!(at(1, 48)[0] > 100 && at(1, 184)[0] > at(1, 48)[0], "both lamps stay visible");
    assert_eq!(dim[1], at(1, 120), "the dim lamp leaves the background untouched");
    assert_eq!(at(4, 202), at(4, 120), "bloom off removes the spill and its warm fringe");
    assert!(dim[0][0] > dim[2][0] && dim[2][0] > dim[1][0], "the knee softens the gate");
    assert!(hot[0][0] > dim[1][0], "only the brighter light spills with the hard threshold");
    assert!(hot[1][0] - hot[1][2] > hot[0][0] - hot[0][2], "halation warms the fringe");
}
