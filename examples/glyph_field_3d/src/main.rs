//! glyph_field_3d: monospace terminal grid + proportionally shaped prose
//! rendered side by side in 3D space with `DrawGlyphField` (20 bytes/glyph).

pub use makepad_widgets;

use makepad_widgets::{
    makepad_draw::{
        DrawGlyphField, GlyphColorSpan, GlyphFieldGroup, GlyphFieldItem, MonospaceCell,
        ProseRunOptions, RetainedGlyphRun, GLYPH_FLAG_DIM, GLYPH_FLAG_STRIKE,
        GLYPH_FLAG_UNDERLINE,
    },
    *,
};

app_main!(App);

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*
    use mod.math.*
    use mod.shader.*
    use mod.draw
    use mod.text

    mod.widgets.GlyphFieldViewport = set_type_default() do #(GlyphFieldViewport::register_widget(vm)){
        width: Fill
        height: Fill
        mono_style: theme.font_code{
            font_size: 14.0
        }
        prose_style: theme.font_regular{
            font_size: 14.0
        }
        draw_image +: {
            scene_texture: texture_2d(float)
            pixel: fn() {
                return self.scene_texture.sample(self.pos)
            }
        }
    }

    startup() do #(App::script_component(vm)){
        ui: Root{
            main_window := Window{
                window.inner_size: vec2(1120, 680)
                body +: {
                    flow: Down
                    Label{
                        margin: 10
                        text: "DrawGlyphField 3D — Left: Monospace Grid | Right: Shaped Prose  (drag: orbit, wheel: zoom)"
                    }
                    viewport := mod.widgets.GlyphFieldViewport{}
                }
            }
        }
    }
}

struct OrbitCamera {
    yaw: f32,
    pitch: f32,
    distance: f32,
}

impl Default for OrbitCamera {
    fn default() -> Self {
        Self {
            yaw: 0.0,
            pitch: 0.06,
            distance: 26.0,
        }
    }
}

impl OrbitCamera {
    fn position(&self) -> Vec3f {
        vec3(
            self.distance * self.pitch.cos() * self.yaw.sin(),
            self.distance * self.pitch.sin(),
            self.distance * self.pitch.cos() * self.yaw.cos(),
        )
    }

    fn view(&self) -> Mat4f {
        Mat4f::look_at(self.position(), vec3(0.0, 0.0, 0.0), vec3(0.0, 1.0, 0.0))
    }

    fn projection(&self, aspect: f32) -> Mat4f {
        Mat4f::perspective(42.0, aspect, 0.1, 200.0)
    }
}

fn quat_from_axis_angle(axis: Vec3f, radians: f32) -> Vec4f {
    let half = radians * 0.5;
    let s = half.sin();
    let c = half.cos();
    vec4(axis.x * s, axis.y * s, axis.z * s, c)
}

#[derive(Script, Widget)]
pub struct GlyphFieldViewport {
    #[uid]
    uid: WidgetUid,
    #[walk]
    walk: Walk,
    #[redraw]
    #[rust]
    area: Area,
    #[live]
    mono_style: TextStyle,
    #[live]
    prose_style: TextStyle,
    #[live]
    draw_field: DrawGlyphField,
    #[live]
    draw_image: DrawQuad,
    #[new]
    pass: DrawPass,
    #[new]
    draw_list: DrawList,
    #[new]
    color_texture: Texture,
    #[new]
    depth_texture: Texture,
    #[rust]
    camera: OrbitCamera,
    #[rust]
    mono_run: Option<RetainedGlyphRun>,
    #[rust]
    prose_run: Option<RetainedGlyphRun>,
    #[rust]
    last_drag_pos: Vec2d,
}

impl ScriptHook for GlyphFieldViewport {
    fn on_after_new(&mut self, vm: &mut ScriptVm) {
        vm.with_cx_mut(|cx| {
            self.color_texture = Texture::new_with_format(
                cx,
                TextureFormat::RenderBGRAu8 {
                    size: TextureSize::Auto,
                    initial: true,
                },
            );
            self.depth_texture = Texture::new_with_format(
                cx,
                TextureFormat::DepthD32 {
                    size: TextureSize::Auto,
                    initial: true,
                },
            );
            let background = vec4(0.06, 0.07, 0.09, 1.0);
            self.pass
                .set_color_texture(cx, &self.color_texture, DrawPassClearColor::ClearWith(background));
            self.pass
                .set_depth_texture(cx, &self.depth_texture, DrawPassClearDepth::ClearWith(1.0));
            self.pass.set_keep_camera_matrix(cx, true);
        });
    }
}

impl GlyphFieldViewport {
    fn ensure_runs(&mut self, cx: &mut Cx2d) {
        if self.mono_run.is_some() && self.prose_run.is_some() {
            return;
        }

        // Configure scale palette: 0 = body (1.0), 1 = heading (1.35), 2 = superscript (0.72, +0.32 em).
        self.draw_field.set_scale_entry(0, 1.0, 0.0);
        self.draw_field.set_scale_entry(1, 1.35, 0.0);
        self.draw_field.set_scale_entry(2, 0.72, 0.32);

        // Group 0: Left monospace terminal panel, tilted +10 deg around +Y.
        self.draw_field.set_group(
            0,
            GlyphFieldGroup {
                offset: vec3(-12.5, 4.8, 0.0),
                quat: quat_from_axis_angle(vec3(0.0, 1.0, 0.0), 0.17),
                color: vec4(1.0, 1.0, 1.0, 1.0),
                scale: vec3(1.0, 1.0, 1.0),
                ..Default::default()
            },
        );

        // Group 1: Right proportionally shaped prose panel, tilted -10 deg around +Y.
        self.draw_field.set_group(
            1,
            GlyphFieldGroup {
                offset: vec3(1.5, 4.8, 0.0),
                quat: quat_from_axis_angle(vec3(0.0, 1.0, 0.0), -0.17),
                color: vec4(1.0, 1.0, 1.0, 1.0),
                scale: vec3(1.0, 1.0, 1.0),
                ..Default::default()
            },
        );

        // Build monospace terminal grid (item 0).
        let lines = [
            "$ cargo test -p makepad-draw --lib",
            "running 6 tests",
            "test slot_is_exactly_20_bytes ... ok",
            "test y_off_12bit_precision    ... ok",
            "test eviction_patch_in_place  ... ok",
            "test five_backends_compile    ... ok",
            "// dim comment + underline + strike",
            "status: 20 B/glyph retained 3D field",
        ];
        let cols = 40usize;
        let rows = lines.len();
        let (row_bits, wrap_bits) = GlyphFieldItem::choose_bit_split(rows as u32, 1);
        self.draw_field.set_item(
            0,
            GlyphFieldItem {
                line_height_em: 1.35,
                world_per_em: 0.48,
                row_bits,
                wrap_bits,
                group_index: 0,
                cell_advance_em: 0.62,
                ..Default::default()
            },
        );

        let mut cells = vec![MonospaceCell::default(); cols * rows];
        for (r, line) in lines.iter().enumerate() {
            let (rgb, flags) = match r {
                0 => ([120, 220, 140], 0),
                2..=5 => ([160, 215, 255], 0),
                6 => ([150, 160, 180], GLYPH_FLAG_DIM | GLYPH_FLAG_UNDERLINE),
                7 => ([255, 200, 110], GLYPH_FLAG_STRIKE),
                _ => ([225, 230, 240], 0),
            };
            for (c, ch) in line.chars().take(cols).enumerate() {
                cells[r * cols + c] = MonospaceCell {
                    ch,
                    rgb,
                    face_idx: 0,
                    scale_idx: 0,
                    flags,
                    group_override: 0,
                };
            }
        }
        let mono_fam = self.mono_style.font_family.ensure_font_family_id(cx.cx);
        self.mono_run = Some(self.draw_field.build_monospace_grid(
            cx,
            0,
            cols,
            rows,
            0.62,
            &[mono_fam],
            &cells,
        ));

        // Build proportionally shaped prose (item 1).
        let prose_text = concat!(
            "DrawGlyphField 3D\n",
            "\n",
            "Proportionally shaped text rendered with Makepad's banded Slug curves, ",
            "eviction-safe 20-bit slot indirection, and uniform em-space Greeking.\n",
            "\n",
            "Both monospace terminal grids and shaped prose share a single 20-byte ",
            "GPU instance format across Metal, Vulkan, D3D11, GLES 3.0, and WebGL2."
        );
        let spans = [
            GlyphColorSpan {
                byte_start: 0,
                byte_end: 14,
                rgb: [255, 215, 120],
                scale_idx: 1,
                flags: 0,
                group_override: 0,
            },
            GlyphColorSpan {
                byte_start: 15,
                byte_end: 17,
                rgb: [130, 210, 255],
                scale_idx: 2,
                flags: 0,
                group_override: 0,
            },
        ];
        self.draw_field.set_item(
            1,
            GlyphFieldItem {
                line_height_em: 1.4,
                world_per_em: 0.48,
                row_bits: 20,
                wrap_bits: 8,
                group_index: 1,
                ..Default::default()
            },
        );
        let prose_fam = self.prose_style.font_family.ensure_font_family_id(cx.cx);
        let prose_opts = ProseRunOptions {
            item_id: 1,
            max_width_em: Some(24.0),
            default_rgb: [232, 236, 244],
            ..Default::default()
        };
        self.prose_run = Some(self.draw_field.build_shaped_prose(
            cx,
            prose_fam,
            prose_text,
            &spans,
            &prose_opts,
        ));
    }
}

impl Widget for GlyphFieldViewport {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let rect = cx.walk_turtle(walk);
        if rect.size.x < 1.0 || rect.size.y < 1.0 {
            return DrawStep::done();
        }
        self.ensure_runs(cx);

        let aspect = (rect.size.x / rect.size.y) as f32;
        let view = self.camera.view();
        let proj = self.camera.projection(aspect);
        let view_proj = Mat4f::mul(&proj, &view);

        self.pass.set_camera(cx, view, proj);
        self.draw_field.set_view_proj(cx.cx, view_proj);
        self.draw_field.set_viewport_px(
            cx.cx,
            (rect.size.x * cx.current_dpi_factor()) as f32,
            (rect.size.y * cx.current_dpi_factor()) as f32,
        );
        self.draw_field.set_greeking(cx.cx, 10.0, 4.5);

        cx.make_child_pass(&self.pass);
        cx.begin_pass(&self.pass, None);
        self.draw_list.begin_always(cx);
        if let Some(run) = self.mono_run.clone() {
            self.draw_field.draw_run(cx, &run, None);
        }
        if let Some(run) = self.prose_run.clone() {
            self.draw_field.draw_run(cx, &run, None);
        }
        self.draw_list.end(cx);
        cx.end_pass(&self.pass);

        self.draw_image.draw_vars.set_texture(0, &self.color_texture);
        self.draw_image.draw_abs(cx, rect);
        self.area = self.draw_image.area();
        cx.set_pass_area(&self.pass, self.area);
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        match event.hits(cx, self.area) {
            Hit::FingerHoverIn(_) => cx.set_cursor(MouseCursor::Grab),
            Hit::FingerDown(fe) => {
                self.last_drag_pos = fe.abs;
                cx.set_cursor(MouseCursor::Grabbing);
            }
            Hit::FingerMove(fe) => {
                let delta = fe.abs - self.last_drag_pos;
                self.last_drag_pos = fe.abs;
                self.camera.yaw -= delta.x as f32 * 0.008;
                self.camera.pitch = (self.camera.pitch + delta.y as f32 * 0.008).clamp(-1.4, 1.4);
                self.area.redraw(cx);
            }
            Hit::FingerUp(_) => cx.set_cursor(MouseCursor::Grab),
            Hit::FingerScroll(fe) if fe.scroll.y != 0.0 => {
                let step = if fe.scroll.y > 0.0 { 1.1 } else { 1.0 / 1.1 };
                self.camera.distance = (self.camera.distance * step).clamp(6.0, 120.0);
                self.area.redraw(cx);
            }
            _ => {}
        }
    }
}

#[derive(Script, ScriptHook)]
pub struct App {
    #[live]
    ui: WidgetRef,
}

impl AppMain for App {
    fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        crate::makepad_widgets::script_mod(vm);
        self::script_mod(vm)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        self.ui.handle_event(cx, event, &mut Scope::empty());
    }
}
