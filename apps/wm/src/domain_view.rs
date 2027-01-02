//! A HAL child's lent surface in the ordinary desk. The HAL owns compilation and rendering;
//! this widget only presents the latest frame and forwards input in the child's points.
use crate::own_chrome::ChromePresses;
use crate::tile::{draw_parts, TileHost};
use crate::window_frame::{DrawWindowInside, WindowEdge};
use makepad_app_host::ClientId;
use makepad_widgets::*;
use makepad_widgets::makepad_draw::render_target::{RenderTarget, RenderTargetFormat};
use makepad_widgets::makepad_platform::window_size::window_pixels;
use makepad_boot_galaxy::{self as galaxy, Reveal};
#[cfg(not(target_arch = "wasm32"))]
use makepad_hal::{input, Id, Range, RawEvent};

// The loader owns the field, its stars and the Gaussian layer. A tile
// supplies the widget projection and clip in place of its full viewport.
fn boot_document(vm: &mut ScriptVm) -> ScriptValue {
    vm.eval(makepad_widgets::makepad_script::ScriptMod::new("", "relax_boot_document",
        "boot.splash", 0, 0, include_str!("../../../tools/run/boot/resources/boot.splash"), &[]))
}

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    mod.widgets.DrawDomain = set_type_default() do #(DrawDomain::script_shader(vm)){
        ..mod.draw.DrawQuad
        tex: texture_2d(float)
        fade: 1.0
        light: 1.0
        crop_origin: vec2(0.0, 0.0)
        crop_span: vec2(1.0, 1.0)
        // The child's surface in pixels, and the size it was last told (0: show it whole). A
        // frame of another size (an older one, while a resize waits for the child) shows at its
        // own size from the top-left, its edge pixels continuing past it: never stretched.
        tex_px: vec2(1.0, 1.0)
        expect_px: vec2(0.0, 0.0)
        // The window's edge, where the desk shows this surface as the window (`set_window_edge`).
        radius: 0.0
        rim: vec2(0.0, 0.0)
        window_cut: mod.draw.window_cut
        pixel: fn() {
            // Before the surface is read, so that its colour takes no register meanwhile.
            let cut = self.window_cut(self.pos * self.rect_size, self.rect_size, self.radius, self.rim)
            let uv = self.crop_origin + self.pos * self.crop_span
            let anchored = min(uv * self.expect_px, max(self.tex_px - vec2(0.5, 0.5), vec2(0.5, 0.5))) / self.tex_px
            let at = mix(uv, anchored, step(0.5, min(self.expect_px.x, self.expect_px.y)))
            let color = self.tex.sample(at) * self.fade * vec4(self.light, self.light, self.light, 1.0)
            return vec4(vec3(self.rim.x * cut.x), cut.x) + color * cut.y
        }
    }
    let boot = #(boot_document(vm))
    mod.draw.DrawLaunch = set_type_default() do #(DrawLaunch::script_shader(vm)){
        ..mod.draw.DrawQuad
        rect: vec4(0.0)
        info: vec4(0.0)
        viewport: uniform(vec2(1.0))
        dpi: uniform(1.0)
        reduce_motion: uniform(0.0)
        time: uniform(0.0)
        view: uniform(vec4(0.0))
        field_params: uniform(vec4(0.0))
        field_fall: uniform(vec4(0.0))
        field_stars: uniform(vec4(0.0))
        field_frame: uniform(vec4(0.0))
        field_fault: uniform(vec4(0.0))
        field_layer: uniform(vec4(0.0))
        field_bar: uniform(vec4(0.0))
        d: varying(vec2f)
        px: varying(vec2f)
        aux: varying(vec4f)
        field_point: boot.ignition.field_point
        noise_at: boot.ignition.direct_noise
        rest_light: fn(q: vec2) -> vec4 { return vec4(0.0) }
        vertex: fn(){
            let p = self.field_point(self.geom.pos)
            let at = p + self.rect_pos
            let clipped = clamp(at, self.rect_pos, self.rect_pos + self.rect_size)
            let w = clamp(clipped + self.draw_list.view_shift, self.draw_list.view_clip.xy, self.draw_list.view_clip.zw)
            self.d = self.d + (w - self.draw_list.view_shift - at)
            self.world = self.draw_list.view_transform * vec4(w, self.draw_depth + self.draw_call.zbias, 1.0)
            self.vertex_pos = self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
        }
        fragment: boot.ignition.fragment
    }
    mod.draw.LaunchStars = mod.draw.DrawLaunch {
        tint: varying(vec4f)
        dot_tint: varying(vec4f)
        core: varying(vec4f)
        glow: varying(vec4f)
        field_point: boot.ignition_stars.field_point
        fragment: boot.ignition_stars.fragment
    }
    mod.draw.LaunchLayer = mod.draw.DrawQuad {
        image_texture: texture_2d(float)
        rect: uniform(vec4(0.0))
        dpi: uniform(1.0)
        opacity: instance(1.0)
        mode: instance(0.0)
        dim: instance(0.0)
        dir: instance(vec2(0.0))
        sigma: instance(4.0)
        pixel: boot.layer.pixel
    }
    // The whole of a lean card's ground, one opaque quad: the deep field, its haze, and the baked
    // disk turned to its place. `view`: the galaxy's centre and the bake's half side, in points.
    mod.draw.LaunchGround = mod.draw.DrawQuad {
        disk: texture_2d(float)
        view: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        turn: uniform(vec2(1.0, 0.0))
        light: uniform(1.0)
        fault: uniform(0.0)
        pixel: fn() {
            let d = (self.pos * self.rect_size - self.view.xy) / self.view.z
            let q = vec2(d.x * self.turn.x + d.y * self.turn.y, d.y * self.turn.x - d.x * self.turn.y)
            let haze = max(1.0 - 0.4 * dot(d, d), 0.0)
            let c = #x08060f.rgb + mix(#x150f2c.rgb, #x2a0d12.rgb, self.fault) * haze * haze
            // (the bake is dark at its edge, which goes on past it)
            return vec4(c + self.disk.sample(clamp(q * 0.5 + vec2(0.5), vec2(0.0), vec2(1.0))).rgb * self.light, 1.0)
        }
    }
    // The ground of what lies over a live app: a rounded plate, with sides as round as it is high.
    mod.draw.BusyPlate = mod.draw.DrawQuad {
        opacity: instance(0.0)
        dpi: uniform(1.0)
        pixel: fn() {
            let half = self.rect_size * 0.5
            let round = min(half.x, half.y)
            let q = abs(self.pos * self.rect_size - half) - half + vec2(round, round)
            let inside = (round - length(max(q, vec2(0.0)))) * max(self.dpi, 1.0)
            let cover = clamp(inside + 0.5, 0.0, 1.0) * self.opacity
            let rim = clamp(1.5 - inside, 0.0, 1.0)
            let ground = mix(#x0d0a1a, #x8a80b4, rim * 0.6)
            let a = cover * mix(0.80, 0.90, rim)
            return vec4(ground.rgb * a, a)
        }
    }
    mod.widgets.MpDomainViewBase = #(MpDomainView::register_widget(vm))
    mod.widgets.MpDomainView = set_type_default() do mod.widgets.MpDomainViewBase {
        width: Fill height: Fill
        galaxy: mod.draw.DrawLaunch{}
        stars: mod.draw.LaunchStars{}
        blur: mod.draw.LaunchLayer{}
        ground: mod.draw.LaunchGround{}
        draw_app: mod.widgets.DrawDomain{}
        draw_inside: mod.draw.DrawWindowInside{}
        status: Label{text: "starting…" width: Fill align: Align{x: 0.5} draw_text.color: #xADB5D2 draw_text.text_style.font_size: 12}
        title: Label{text: "" width: Fill align: Align{x: 0.5} draw_text.color: #xF6F1EA draw_text.text_style.font_size: 14}
        busy_plate: mod.draw.BusyPlate{}
        busy_text +: {color: #xF6F1EA text_style: theme.font_regular{font_size: 10}}
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawDomain {
    #[deref] draw_super: DrawQuad,
    #[live] fade: f32,
    #[live] light: f32,
    #[live] crop_origin: Vec2f,
    #[live] crop_span: Vec2f,
    #[live] tex_px: Vec2f,
    #[live] expect_px: Vec2f,
    #[live] radius: f32,
    #[live] rim: Vec2f,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLaunch {
    #[deref] draw_super: DrawQuad,
    #[live] rect: Vec4f,
    #[live] info: Vec4f,
}

type Record = ([f32; 4], [f32; 4]);

/// Of a lean card's functions and dust grains, one in this many is drawn.
const LEAN_EVERY: u32 = 24;
/// A lean card's next frame is asked for after this long (s): short of two 60 Hz refreshes, so
/// the second one shows it.
const LEAN_FRAME: f64 = 0.028;
/// The side of the baked disk (pixels), and the half side it covers (disk radii, boot.splash's
/// `disk_extent`).
const DISK_BAKE: u32 = 256;
const DISK_REACH: f32 = 1.4;

#[derive(Default)]
struct LaunchField {
    fixed: Vec<Record>,
    stars: Vec<Record>,
    slots: std::collections::HashMap<u32, usize>,
    /// Functions installed, of which one in `every` is a star.
    births: u32,
    every: u32,
    previous: f32,
    reach: f32,
    rate: f32,
    seen: Option<u32>,
}

#[cfg(makepad_os)]
fn install_word(i: u32) -> u64 {
    unsafe extern "C" { fn mkp_jit_install(i: u32) -> u64; }
    // SAFETY: this scalar read has no pointer arguments. The host checks i.
    unsafe { mkp_jit_install(i) }
}

/// How a field is drawn: the shader's uniforms that are not the tile's own.
struct FieldLook {
    time: f32,
    view: [f32; 4],
    params: [f32; 4],
    fall: [f32; 4],
    exposure: f32,
    fault: f32,
    layer: [f32; 4],
    /// the bar under the galaxy: (width, centre y, fraction, over budget); zero width hides it
    bar: [f32; 4],
}

/// How fast the shown progress closes on the reported one (per second): an eighth of the gap
/// each frame at 60 fps, so most of a jump shows within a quarter of a second.
const PROGRESS_EASE: f32 = 8.0;

/// The shown progress `dt` seconds on toward `target`: a lower target (a new launch) shows at
/// once, a higher one is closed in on and reached once less than a pixel of a wide bar is left.
fn ease_progress(shown: f32, target: f32, dt: f32) -> f32 {
    let target = target.clamp(0.0, 1.0);
    if target <= shown { return target; }
    let next = shown + (target - shown) * (1.0 - (-dt.max(0.0) * PROGRESS_EASE).exp());
    if target - next < 0.001 { target } else { next }
}

/// The top of the title under a launching tile `h` points high (the status line is 24 below it).
fn label_top(h: f64) -> f64 {
    (h * 0.86).min(h - 56.0).max(0.0)
}

impl LaunchField {
    /// The small galaxy over an app that waits for the JIT: the disk and enough stars along its
    /// arms to see it turn, all of them long there.
    fn badge() -> Self {
        let star = |i: u32| galaxy::star_record(i * 29, 0.0, 40 + (i % 60) as u8, -10.0, 0.0, 0.0);
        Self { fixed: vec![([0.0; 4], [3.0, 0.0, 0.0, 0.0])], stars: (0..260).map(star).collect(), reach: 1.0, ..Default::default() }
    }

    fn draw(&self, cx: &mut Cx2d, disk: &mut DrawLaunch, stars: &mut DrawLaunch, rect: Rect, dpi: f32, look: &FieldLook) {
        for (draw, records) in [(disk, &self.fixed), (stars, &self.stars)] {
            if records.is_empty() { continue; }
            draw.draw_vars.set_uniform(cx, id!(viewport), &[rect.size.x as f32, rect.size.y as f32]);
            draw.draw_vars.set_uniform(cx, id!(dpi), &[dpi]);
            draw.draw_vars.set_uniform(cx, id!(time), &[look.time]);
            draw.draw_vars.set_uniform(cx, id!(view), &look.view);
            draw.draw_vars.set_uniform(cx, id!(field_params), &look.params);
            draw.draw_vars.set_uniform(cx, id!(field_fall), &look.fall);
            draw.draw_vars.set_uniform(cx, id!(field_stars), &[look.exposure, 0.0, 0.0, 0.0]);
            draw.draw_vars.set_uniform(cx, id!(field_fault), &[look.fault, 0.0, 0.0, 0.0]);
            draw.draw_vars.set_uniform(cx, id!(field_layer), &look.layer);
            draw.draw_vars.set_uniform(cx, id!(field_bar), &look.bar);
            draw.rect_pos = rect.pos.into();
            draw.rect_size = rect.size.into();
            draw.begin_many_instances(cx);
            for &([a, r, size, born], [kind, gold, glint, seed]) in records {
                draw.rect = vec4(a, r, size, born);
                draw.info = vec4(kind, gold, glint, seed);
                draw.draw(cx);
            }
            draw.end_many_instances(cx);
        }
    }

    fn start(&mut self, lean: bool) {
        self.every = if lean { LEAN_EVERY } else { 1 };
        self.reach = galaxy::REACH0;
        #[cfg(makepad_os)]
        { self.seen = Some(install_word(u32::MAX) as u32); }
        // (a lean card's ground is `draw_ground`; its progress is the bar's alone)
        if !lean {
            for band in 0..4 {
                self.fixed.push(([0.0; 4], [6.0, band as f32, 0.0, 0.0]));
            }
            for kind in [3.0, 4.0, 5.0, 7.0] {
                self.fixed.push(([0.0; 4], [kind, 0.0, 0.0, 0.0]));
            }
        }
        self.fixed.push(([0.0; 4], [8.0, 0.0, 0.0, 0.0]));
        for i in (0..galaxy::DUST).step_by(self.every as usize) {
            let d = galaxy::dust_at(i as u32);
            self.fixed.push(([d.angle, d.radius, d.size, d.target], [1.0, d.delay, d.turn, d.seed]));
        }
    }

    fn install(&mut self, f: galaxy::Install, time: f32) {
        if f.aux { return; }
        if let Some(&i) = self.slots.get(&f.slot) {
            let (rect, info) = &mut self.stars[i];
            rect[2] = galaxy::size_of(f.weight);
            info[if f.o3 { 1 } else { 2 }] = time + 1.0;
        } else if !f.o3 {
            // An O3 install without a birth belongs to the already-running desktop.
            let birth = self.births;
            self.births += 1;
            if birth % self.every.max(1) != 0 { return; }
            self.slots.insert(f.slot, self.stars.len());
            self.stars.push(galaxy::star_record(birth, 0.0, f.weight, time, 0.0, 0.0));
        }
    }

    fn advance(&mut self, time: f32, linked: u32) {
        let (old, known) = (self.stars.len(), self.births);
        let dt = (time - self.previous).max(0.0);
        #[cfg(makepad_os)]
        if let Some(mut i) = self.seen {
            let end = install_word(u32::MAX) as u32;
            while i < end {
                let Some(f) = galaxy::Install::unpack(install_word(i)) else { break };
                self.install(f, time);
                i += 1;
            }
            self.seen = Some(i);
        }
        // Hosts without the install log only report a linked function count.
        if self.seen.is_none() {
            for slot in known..linked {
                self.install(galaxy::Install { slot, weight: 56, o3: false, aux: false }, time);
            }
        }
        let born = (self.stars.len() - old) as f32;
        for (i, (rect, _)) in self.stars[old..].iter_mut().enumerate() {
            rect[3] = self.previous + dt * (i + 1) as f32 / born;
        }
        self.reach += (galaxy::reach_of(self.births as f32) - self.reach) * (1.0 - (-dt * 4.0).exp());
        self.rate += ((self.births - known) as f32 / dt.max(1.0 / 240.0) - self.rate) * (1.0 - (-dt * 2.5).exp());
        self.previous = time;
    }
}

#[derive(Script, ScriptHook, Widget)]
pub struct MpDomainView {
    #[uid] uid: WidgetUid,
    #[source] source: ScriptObjectRef,
    #[walk] walk: Walk,
    #[layout] layout: Layout,
    #[redraw] #[live] galaxy: DrawLaunch,
    #[redraw] #[live] blur: DrawQuad,
    #[rust] blur_targets: Option<[RenderTarget; 2]>,
    #[rust] blurred_frame: Option<u64>,
    #[redraw] #[live] stars: DrawLaunch,
    /// The card is drawn for a tile-based mobile GPU: the disk is baked once and the ground is one
    /// quad that samples it, one star in `LEAN_EVERY` is drawn, no Gaussian is under the app that
    /// fades in, and what moves is drawn at most 30 times a second.
    #[rust(cfg!(makepad_os))] lean: bool,
    #[redraw] #[live] ground: DrawQuad,
    /// The baked disk, and whether it is the halted one.
    #[rust] disk: Option<(RenderTarget, bool)>,
    /// The next frame of a lean card.
    #[rust] pace: Timer,
    #[rust] linked: u32,
    #[rust] field: LaunchField,
    /// The surface but for the window's edge, and the frame along it.
    #[redraw] #[live] draw_inside: DrawWindowInside,
    #[live] draw_app: DrawDomain,
    #[find] #[redraw] #[live] status: WidgetRef,
    #[rust] started: Option<f64>,
    #[rust] line: String,
    #[find] #[redraw] #[live] title: WidgetRef,
    /// The launch's reported progress (`set_progress`), and the progress shown, which eases
    /// toward it each frame from when it last moved (`shown_at`).
    #[rust] progress: f32,
    #[rust] shown: f32,
    #[rust] shown_at: Option<f64>,
    #[rust] #[area] area: Area,
    #[rust] client: Option<ClientId>,
    #[rust] domain: Option<u32>,
    #[rust] window: Option<LentId>,
    #[rust] texture: Option<Texture>,
    #[rust] surface: Option<LentId>,
    #[rust] ready: bool,
    #[rust] asked: Option<(Vec2d, f64)>,
    /// The newest size and scale, while the child has yet to show a frame of the one it was told
    /// (`asked`): a drag moves on faster than an app draws, and every size makes it new surfaces.
    #[rust] wanted: Option<(Vec2d, f64)>,
    /// The child is told `wanted` by then, whatever it shows.
    #[rust] ask_late: Timer,
    #[rust] target: Option<Vec2d>,
    #[rust] child_size: Vec2d,
    /// The surface's pixels (its latest ChildWindow): what `presented_image` names.
    #[rust] child_px: [u32; 2],
    /// Since a live resize began, until a frame of the size the child was told arrives after
    /// it: frames of another size show at their own size from the top-left (`expect_px`).
    #[rust] anchor_frames: bool,
    #[rust] live_resize: bool,
    /// The window's edge, while the desk shows this surface as the window.
    #[rust] edge: WindowEdge,
    /// What of the surface its next draw shows (`set_visible_parts`).
    #[rust] parts: Option<Vec<Rect>>,
    /// The app fills its window: its surface has no see-through pixel.
    #[rust] solid: bool,
    #[rust] crop: Option<(Vec2d, Vec2d)>,
    #[rust(1.0f32)] fade: f32,
    #[rust(true)] takes_key_focus: bool,
    #[rust] serial: u64,
    /// The child's frames so far (`TileHost::presents`): `serial` also moves on a new window.
    #[rust] frames: u64,
    /// The app ended: its card has the desk's title bar (`WmDesk::set_own_chrome`).
    #[rust] desk_chrome: bool,
    #[rust] chrome_press: ChromePresses,
    #[rust] last_pointer: Vec2d,
    #[rust] first_frame: Option<f64>,
    #[rust] early_size: Option<(Vec2d, f64)>,
    /// The desk shows none of this tile (`set_visible(false)`), and whether the domain's current
    /// run was told so: a relaunched domain (`clear_window`) is told again once it has drawn.
    #[rust] hidden: bool,
    #[rust] hidden_told: bool,
    #[redraw] #[live] busy_plate: DrawQuad,
    #[redraw] #[live] busy_text: DrawText,
    /// The running app waits for the JIT (`set_jit_busy`), since when, and how far the badge that
    /// says so has faded in; the fade last moved at `jit_busy_step`.
    #[rust] jit_busy: bool,
    #[rust] jit_busy_since: Option<f64>,
    #[rust] jit_busy_fade: f32,
    #[rust] jit_busy_step: Option<f64>,
    #[rust] jit_busy_detail: String,
    #[rust] jit_field: Option<LaunchField>,
}

/// How long a child may take to show the size it was told before it is told the next one (s).
const ASK_PATIENCE: f64 = 0.5;

/// The badge over an app that waits for the JIT comes and goes over this long (s).
const JIT_BUSY_FADE: f64 = 0.15;

impl MpDomainView {
    /// A frozen window has no draw walk. Keep its input on the current
    /// desktop draw list, including focus and any in-progress pointer capture.
    pub(crate) fn place_cached(&mut self, cx: &mut Cx2d, rect: Rect) {
        cx.add_rect_area(&mut self.area, rect);
        self.update_ime(cx);
    }

    fn update_ime(&self, cx: &mut Cx) {
        // A phone raises its keyboard when the app inside asks, never for the tile.
        if !cfg!(target_os = "android") && self.window.is_some() && cx.has_key_focus(self.area) {
            cx.push_unique_platform_op(CxOsOp::ShowTextIME(self.area,
                Rect { pos: self.last_pointer, size: Vec2d::default() }, TextInputConfig::default()));
        }
    }

    /// Whether the app fills its window (`desk::fills_its_window`).
    pub(crate) fn set_solid(&mut self, solid: bool) { self.solid = solid; }

    pub fn linked_functions(&mut self, count: u32) {
        self.linked = count;
    }

    // Match the loader's separable Gaussian on a quarter-resolution image.
    // The blurred frame is cached through the reveal when the child is still.
    fn draw_blurred(&mut self, cx: &mut Cx2d, rect: Rect, dpi: f64) {
        let Some(texture) = self.texture.as_ref() else { return };
        let targets = self.blur_targets.get_or_insert_with(|| [
            RenderTarget::new(cx, "launch_blur_x"), RenderTarget::new(cx, "launch_blur_y"),
        ]);
        let size = |v: f64| (v * dpi * 0.25).ceil().max(1.0) as u32;
        let (w, h) = (size(rect.size.x), size(rect.size.y));
        if self.blurred_frame != Some(self.frames) || targets[1].size() != (w, h) {
            let draw = Rect { pos: dvec2(0.0, 0.0), size: dvec2(w as f64, h as f64) };
            for i in 0..2 {
                targets[i].ensure(cx, (w, h), RenderTargetFormat::Bgra8);
                targets[i].begin(cx, vec4(0.0, 0.0, 0.0, 0.0));
                let source = if i == 0 { texture } else { &targets[0].texture };
                let step = if i == 0 { [1.0 / w as f32, 0.0] } else { [0.0, 1.0 / h as f32] };
                self.blur.draw_vars.set_texture(0, source);
                self.blur.draw_vars.set_dyn_instance(cx, id!(dir), &step);
                self.blur.draw_vars.set_dyn_instance(cx, id!(mode), &[i as f32 + 1.0]);
                self.blur.draw_vars.set_dyn_instance(cx, id!(sigma), &[galaxy::SIGMA]);
                self.blur.draw_abs(cx, draw);
                targets[i].end(cx);
            }
            self.blurred_frame = Some(self.frames);
        }
        self.blur.draw_vars.set_texture(0, &targets[1].texture);
        self.blur.draw_vars.set_uniform(cx, id!(dpi), &[dpi as f32]);
        self.blur.draw_vars.set_uniform(cx, id!(rect), &[0.0, 0.0, rect.size.x as f32, rect.size.y as f32]);
        self.blur.draw_vars.set_dyn_instance(cx, id!(mode), &[0.0]);
        self.blur.draw_vars.set_dyn_instance(cx, id!(dim), &[galaxy::BLUR_DIM]);
        self.blur.draw_vars.set_dyn_instance(cx, id!(opacity), &[self.fade]);
        self.blur.draw_abs(cx, rect);
    }

    /// Moves the shown progress on to `now`.
    fn step_progress(&mut self, now: f64) -> f32 {
        let dt = self.shown_at.replace(now).map_or(0.0, |at| (now - at).max(0.0)) as f32;
        self.shown = ease_progress(self.shown, self.progress, dt);
        self.shown
    }

    /// The card moves: draws it again, on the next frame or, lean, on the next 30 Hz beat.
    fn animate(&mut self, cx: &mut Cx) {
        if !self.lean {
            self.redraw(cx);
        } else if self.pace.is_empty() {
            self.pace = cx.start_timeout(LEAN_FRAME);
        }
    }

    /// A lean card's ground: the whole tile once, opaque.
    fn draw_ground(&mut self, cx: &mut Cx2d, rect: Rect, look: &FieldLook, light: f32) {
        let halted = look.fault > 0.0;
        if self.disk.as_ref().is_none_or(|(_, baked)| *baked != halted) {
            let (mut target, _) = self.disk.take().unwrap_or_else(|| (RenderTarget::new(cx, "launch_disk"), halted));
            target.ensure_kept(cx, (DISK_BAKE, DISK_BAKE), RenderTargetFormat::Bgra8);
            target.begin(cx, vec4(0.0, 0.0, 0.0, 0.0));
            let side = DISK_BAKE as f32;
            let full = FieldLook {
                time: 0.0,
                view: [side * 0.5, side * 0.5, side * 0.5 / DISK_REACH, 1.0],
                params: [0.0, 1.0, -1.0, -1.0],
                fall: [1.0, 0.0, 0.0, -1.0],
                exposure: 1.0,
                fault: look.fault,
                layer: [1.0, 1.0, 0.0, -1.0],
                bar: [0.0; 4],
            };
            let disk = LaunchField { fixed: vec![([0.0; 4], [3.0, 0.0, 0.0, 0.0])], ..Default::default() };
            disk.draw(cx, &mut self.galaxy, &mut self.stars, Rect { pos: Vec2d::default(), size: dvec2(side as f64, side as f64) }, 1.0, &full);
            target.end(cx);
            self.disk = Some((target, halted));
        }
        let Some((disk, _)) = &self.disk else { return };
        let vars = &mut self.ground.draw_vars;
        vars.set_texture(0, &disk.texture);
        vars.set_uniform(cx, id!(view), &[look.view[0], look.view[1], look.view[2] * DISK_REACH, 0.0]);
        vars.set_uniform(cx, id!(turn), &[look.params[0].cos(), look.params[0].sin()]);
        vars.set_uniform(cx, id!(light), &[light]);
        vars.set_uniform(cx, id!(fault), &[look.fault]);
        self.ground.draw_abs(cx, rect);
    }

    fn draw_field(&mut self, cx: &mut Cx2d, rect: Rect, dpi: f32, time: f32, elapsed: f32, working: bool) {
        let progress = self.step_progress(Cx::time_now());
        let field = &mut self.field;
        if field.fixed.is_empty() { field.start(self.lean); }
        field.advance(time, self.linked);
        let (w, h) = (rect.size.x as f32, rect.size.y as f32);
        let (radius, cy) = galaxy::geometry(w, h, !working);
        let scale = (radius / 220.0).clamp(0.75, 2.0);
        let age = if self.ready { elapsed } else { -1.0 };
        let backdrop = Reveal::backdrop(elapsed);
        let exposure = galaxy::exposure(field.stars.len() as f32);
        let glitter = 1.0 - (-field.rate / 2000.0).exp();
        let look = FieldLook {
            time,
            view: [w * 0.5, cy, radius, field.reach],
            params: [galaxy::spin(time), scale, age, age],
            fall: [progress, backdrop, glitter, age],
            exposure,
            fault: if working { 0.0 } else { 1.0 },
            layer: [1.0, Reveal::at(elapsed, false).galaxy, backdrop, progress],
            // as wide as the loader's, just over the title, where the tile has the room for it
            bar: if working && w >= 300.0 && h >= 220.0 {
                [(w - 72.0).min(260.0), label_top(h as f64) as f32 - 8.0, progress, 0.0]
            } else { [0.0; 4] },
        };
        if self.lean {
            // the disk brightens with the progress; the app fades in over an opaque ground
            self.draw_ground(cx, rect, &look, (0.35 + 0.65 * progress) * look.layer[1]);
        }
        self.field.draw(cx, &mut self.galaxy, &mut self.stars, rect, dpi, &look);
    }

    /// The app waits for the JIT in the middle of its run (`busy`), or goes on. Its last frame
    /// stays up; `detail` is what the badge over it says.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_jit_busy(&mut self, cx: &mut Cx, busy: bool, detail: &str) {
        if busy { self.jit_busy_detail = if detail.is_empty() { "Relax compiling…" } else { detail }.to_string(); }
        if self.jit_busy == busy { return; }
        self.jit_busy = busy;
        self.redraw(cx);
    }

    /// The badge shows over the app, or is still fading.
    fn jit_badge_shows(&self) -> bool {
        self.ready && (self.jit_busy || self.jit_busy_fade > 0.01)
    }

    /// Moves the badge's fade on to `now`.
    fn step_jit_busy(&mut self, now: f64) {
        let since_last = self.jit_busy_step.replace(now).map_or(0.0, |at| (now - at).max(0.0));
        if self.jit_busy { self.jit_busy_since.get_or_insert(now); }
        let step = (since_last / JIT_BUSY_FADE) as f32;
        self.jit_busy_fade = (self.jit_busy_fade + if self.jit_busy { step } else { -step }).clamp(0.0, 1.0);
        if !self.jit_badge_shows() {
            self.clear_jit_busy();
            // the desk's capture of this tile has the badge in it
            self.serial += 1;
        }
    }

    fn clear_jit_busy(&mut self) {
        self.jit_busy = false;
        self.jit_busy_since = None;
        self.jit_busy_step = None;
        self.jit_busy_fade = 0.0;
    }

    /// A small galaxy in a round badge, its words under it where the tile has the room.
    fn draw_jit_busy(&mut self, cx: &mut Cx2d, rect: Rect, dpi: f64, now: f64) {
        let fade = self.jit_busy_fade;
        let time = self.jit_busy_since.map_or(0.0, |at| (now - at) as f32);
        let side = (rect.size.x.min(rect.size.y) * 0.35).clamp(40.0, 112.0);
        let words = rect.size.x >= 170.0 && rect.size.y >= 150.0;
        let middle = rect.pos + rect.size * 0.5 - dvec2(0.0, if words { 17.0 } else { 0.0 });
        let badge = Rect { pos: middle - dvec2(side, side) * 0.5, size: dvec2(side, side) }.device_round(dpi);
        self.busy_plate.draw_vars.set_uniform(cx, id!(dpi), &[dpi as f32]);
        self.busy_plate.draw_vars.set_dyn_instance(cx, id!(opacity), &[fade]);
        self.busy_plate.draw_abs(cx, badge);
        // under it a pill as wide as its words, which are centred on their ink
        let caption = words.then(|| {
            let run = self.busy_text.layout(cx, 0.0, 0.0, None, false, Align::default(), &self.jit_busy_detail);
            let text = dvec2(run.size_in_lpxs.width as f64, run.size_in_lpxs.height as f64);
            let size = dvec2((text.x + 28.0).min(rect.size.x - 16.0), 26.0);
            let pill = Rect { pos: dvec2(middle.x - size.x * 0.5, badge.pos.y + side + 8.0), size }.device_round(dpi);
            self.busy_plate.draw_abs(cx, pill);
            pill.pos + (pill.size - text) * 0.5 + dvec2(0.0, run.ink_center_offset_in_lpxs() as f64)
        });
        let field = self.jit_field.get_or_insert_with(LaunchField::badge);
        let half = side as f32 * 0.5;
        let look = FieldLook {
            time,
            view: [half, half, half * 0.70, field.reach],
            // a turn in three seconds and a half
            params: [time * 1.8, 0.75, -1.0, -1.0],
            fall: [1.0, 0.0, 0.0, -1.0],
            exposure: 1.0,
            fault: 0.0,
            // neither a backdrop nor the progress arc or bar
            layer: [1.0, fade, 0.0, -1.0],
            bar: [0.0; 4],
        };
        field.draw(cx, &mut self.galaxy, &mut self.stars, badge, dpi as f32, &look);
        if let Some(at) = caption {
            self.busy_text.color.w = fade;
            self.busy_text.draw_abs(cx, at, &self.jit_busy_detail);
        }
    }

    /// The launch's progress so far, 0 to 1: the shown one eases up toward it, and a lower one
    /// (a new launch) shows at once.
    pub fn set_progress(&mut self, p: f32) { self.progress = p.clamp(0.0, 1.0); }
    pub fn progress(&self) -> f32 { self.progress }
    pub fn set_client(&mut self, client: ClientId) { self.client = Some(client); }

    pub fn set_own_chrome(&mut self, own: bool) {
        self.desk_chrome = !own;
        self.chrome_press.clear();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn take_caption_press(&mut self, cx: &mut Cx, request: u32, response: WindowDragQueryResponse) -> Option<Vec2d> {
        use makepad_studio_protocol::{HostedDragAnswer, drag_answer, drag_double};
        let response = if matches!(response, WindowDragQueryResponse::Caption) { drag_answer::CAPTION } else { drag_answer::CLIENT };
        // A domain's caption click (released before the answer) drags nothing.
        let crate::own_chrome::CaptionPress::Drag(abs) = self.chrome_press.answer(&HostedDragAnswer { id: request, response, double_click: drag_double::MAXIMISE })? else { return None };
        if let (Some(domain), Some(window)) = (self.domain, self.window) {
            cx.hal_forward(domain, window, &RawEvent::mouse_cancel(Id::NONE,
                self.last_pointer.x, self.last_pointer.y, MouseButton::PRIMARY.bits(), 0), &[]);
        }
        Some(abs)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_domain(&mut self, domain: u32) { self.domain = Some(domain); }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn child_window(&mut self, cx: &mut Cx, e: &ChildWindowEvent) {
        self.domain = Some(e.child);
        if self.takes_key_focus && cx.has_key_focus(self.area) { cx.hal_focus_child(e.child); }
        // A resize keeps the window's surface (the HAL shows the old size until the first frame
        // at the new one): the last frame stays up. Another surface is a window with nothing in it yet.
        let surface = (self.surface != Some(e.texture)).then_some(e.texture);
        if surface.is_some() { self.ready = false; }
        self.surface = Some(e.texture);
        self.window = Some(e.window);
        let shown = (self.child_size, self.child_px);
        self.child_size = dvec2(e.width as f64 / e.dpi, e.height as f64 / e.dpi);
        self.child_px = [e.width, e.height];
        // A phone face supplies its own DPI. A resized boot card uses the child's DPI.
        let initial = self.early_size.take().or_else(|| self.target.map(|size| (size, e.dpi)));
        if let Some((size, dpi)) = initial { self.ask(cx, size, dpi); }
        if self.wanted.is_some() && self.shows_asked() { self.tell_wanted(cx); }
        match (&self.texture, surface) {
            (Some(texture), Some(surface)) => texture.set_hal_lent(cx, surface),
            (None, _) => self.texture = Some(Texture::from_hal_lent(cx, e.texture)),
            // The answer to a request that changed nothing: the desk shows this window already.
            (Some(_), None) if shown == (self.child_size, self.child_px) => return,
            (Some(_), None) => {}
        }
        self.serial += 1;
        self.redraw(cx);
    }

    /// Tells the child its size and scale, once. The scale crosses the HAL as an `f32` and comes
    /// back in the child's `ChildWindow`: compared any finer, the window's own scale and that
    /// answer differ for good, and each frame would ask again.
    #[cfg(not(target_arch = "wasm32"))]
    fn ask(&mut self, cx: &mut Cx, size: Vec2d, dpi: f64) {
        if self.domain.is_none() || self.window.is_none() { return }
        let ask = (size, dpi as f32 as f64);
        if size.x <= 0.0 || size.y <= 0.0 || self.newest_ask() == Some(ask) { return; }
        self.wanted = Some(ask);
        if self.asked.is_none() || self.shows_asked() {
            self.tell_wanted(cx);
        } else if self.ask_late.is_empty() {
            self.ask_late = cx.start_timeout(ASK_PATIENCE);
        }
    }

    /// Tells the child the newest size.
    #[cfg(not(target_arch = "wasm32"))]
    fn tell_wanted(&mut self, cx: &mut Cx) {
        cx.stop_timer(std::mem::replace(&mut self.ask_late, Timer::empty()));
        let (Some(domain), Some(window), Some(ask)) = (self.domain, self.window, self.wanted.take()) else { return };
        if self.asked != Some(ask) {
            self.asked = Some(ask);
            cx.hal_child_geom(domain, window, ask.0, ask.1);
        }
    }

    /// The child's surface has the size it was told.
    #[cfg(not(target_arch = "wasm32"))]
    fn shows_asked(&self) -> bool {
        self.asked.is_some_and(|(size, dpi)| window_pixels([size.x, size.y], dpi) == self.child_px)
    }

    /// The size and scale last asked for, told or not yet.
    fn newest_ask(&self) -> Option<(Vec2d, f64)> { self.wanted.or(self.asked) }

    /// The size the child is to have, in its pixels, while frames of another size are anchored
    /// at the top-left; zero once a frame of that size came after the live resize.
    fn expect_px(&mut self) -> Vec2f {
        let told = self.newest_ask().map(|(size, dpi)| window_pixels([size.x, size.y], dpi));
        if self.anchor_frames && !self.live_resize && told.is_none_or(|told| told == self.child_px) {
            self.anchor_frames = false;
        }
        match told.filter(|_| self.anchor_frames) {
            Some([w, h]) => vec2(w as f32, h as f32),
            None => vec2(0.0, 0.0),
        }
    }

    /// The child's surface size in points (its latest ChildWindow).
    pub fn child_size(&self) -> Vec2d { self.child_size }

    /// The WM decided the child's viewport (a phone face) outside a draw: ask the child for it now,
    /// or with its first window if it has none yet.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn ask_size(&mut self, cx: &mut Cx, size: Vec2d, dpi: f64) {
        if self.domain.is_none() || self.window.is_none() {
            self.early_size = Some((size, dpi));
            return;
        }
        self.ask(cx, size, dpi);
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn child_frame(&mut self, cx: &mut Cx, surface: LentId) {
        if self.surface != Some(surface) { return; }
        self.ready = true;
        // the launch is done: its bar fills as the app fades in
        self.progress = 1.0;
        // a new frame: it waits no longer
        self.jit_busy = false;
        // a covered tile whose domain came back (relaunch, a new window) holds its frames again
        if self.hidden && !self.hidden_told {
            self.tell_visible(cx, false);
        }
        self.first_frame.get_or_insert_with(crate::host::now);
        self.frames += 1;
        self.serial += 1;
        self.redraw(cx);
    }

    /// Sends `HostedVisible` to the domain's window. False while there is none.
    fn tell_visible(&mut self, cx: &mut Cx, visible: bool) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        if let (Some(domain), Some(window)) = (self.domain, self.window) {
            let json = makepad_studio_protocol::HostedVisible { visible }.to_json();
            let data = Range { off: 0, len: json.len() as u32 };
            cx.hal_forward(domain, window, &RawEvent::app_message(Id::NONE, data), json.as_bytes());
            self.hidden_told = !visible;
            return true;
        }
        let _ = (cx, visible);
        false
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn clear_window(&mut self, cx: &mut Cx) {
        self.chrome_press.clear();
        self.window = None;
        self.hidden_told = false;
        self.texture = None;
        self.surface = None;
        self.ready = false;
        self.clear_jit_busy();
        self.asked = None;
        self.wanted = None;
        cx.stop_timer(std::mem::replace(&mut self.ask_late, Timer::empty()));
        self.first_frame = None;
        self.blur_targets = None;
        self.blurred_frame = None;
        self.disk = None;
        self.started = None;
        self.field = LaunchField::default();
        self.linked = 0;
        self.progress = 0.0;
        self.shown = 0.0;
        self.shown_at = None;
        self.serial += 1;
        self.redraw(cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn local(&self, abs: Vec2d, rect: Rect) -> Vec2d {
        // An anchored frame shows at its own size; else the desk may animate a cached-size
        // surface into a smaller tile.
        if self.anchor_frames { return abs - rect.pos; }
        let size = self.child_size;
        dvec2((abs.x - rect.pos.x) * size.x / rect.size.x,
            (abs.y - rect.pos.y) * size.y / rect.size.y)
    }
}

/// What a window's card says of its app until the app draws: its name, then what goes on.
pub(crate) fn launch_line(name: &str, status: DomainStatus, message: &str) -> String {
    match status {
        DomainStatus::Compiling => format!("{name}\n{message}"),
        DomainStatus::Running => {
            let what = message.strip_prefix("jit-busy").map_or(message, |detail| detail.trim_start_matches([':', ' ']));
            format!("{name}\n{}", if what.is_empty() { "starting app" } else { what })
        }
        DomainStatus::Crashed => format!("crashed: {message}"),
        DomainStatus::Exited => format!("exited {message}"),
    }
}

#[cfg(test)]
impl MpDomainView {
    /// The window's edge its surface draws with.
    pub(crate) fn window_edge(&self) -> WindowEdge { self.edge }
    #[cfg(test)]
    pub(crate) fn edge_shader(&self) -> usize { self.draw_app.draw_vars.draw_shader_id.unwrap().index }
    /// Its first frame came `secs` ago.
    pub(crate) fn first_frame_ago(&mut self, secs: f64) { self.first_frame = Some(crate::host::now() - secs); }
}

impl TileHost for MpDomainView {
    fn client(&self) -> Option<ClientId> { self.client }
    fn set_status_line(&mut self, cx: &mut Cx, line: &str) {
        if self.started.is_none() {
            self.started = Some(Cx::time_now());
            if self.field.fixed.is_empty() { self.field.start(self.lean); }
        }
        let (name, what) = line.split_once('\n').unwrap_or(("", line));
        self.title.set_text(cx, name);
        self.status.set_text(cx, what);
        self.line = line.to_string();
        self.redraw(cx);
    }
    fn focus_keyboard(&mut self, cx: &mut Cx) -> bool {
        if !self.takes_key_focus { return true; }
        if !self.area.is_valid(cx) { return false; }
        cx.set_key_focus(self.area);
        #[cfg(not(target_arch = "wasm32"))]
        cx.hal_focus_child(if self.window.is_some() { self.domain.unwrap_or(0) } else { 0 });
        true
    }
    fn release_keyboard(&mut self, cx: &mut Cx) {
        if cx.has_key_focus(self.area) {
            cx.set_key_focus(Area::Empty);
            #[cfg(not(target_arch = "wasm32"))]
            cx.hal_focus_child(0);
        }
    }
    fn set_takes_key_focus(&mut self, on: bool) { self.takes_key_focus = on; }
    fn set_remote_cursor(&mut self, _cx: &mut Cx, _cursor: MouseCursor) {}
    fn has_frame(&self) -> bool { self.ready }
    fn arrival_fade(&self) -> f32 {
        self.first_frame.map_or(1.0, |at| Reveal::at((crate::host::now() - at) as f32, false).sharp)
    }
    fn set_target_size(&mut self, size: Option<Vec2d>) { self.target = size; }
    fn set_live_resize(&mut self, on: bool) {
        self.live_resize = on;
        self.anchor_frames |= on;
    }
    fn set_window_edge(&mut self, edge: Option<WindowEdge>) { self.edge = edge.unwrap_or_default(); }
    fn opaque(&self) -> bool {
        self.solid && self.ready && self.texture.is_some() && self.fade >= 1.0
            && self.first_frame.is_some_and(|at| Reveal::at((crate::host::now() - at) as f32, false).done)
    }
    fn set_visible_parts(&mut self, parts: Option<Vec<Rect>>) { self.parts = parts; }
    fn set_close_crop(&mut self, crop: Option<(Vec2d, Vec2d)>) { self.crop = crop; }
    fn set_fade(&mut self, fade: f32) { self.fade = fade; }
    fn content_serial(&self) -> Option<u64> { (self.has_frame() && !self.jit_badge_shows()).then_some(self.serial) }
    fn presents(&self) -> u64 { self.frames }
    fn presented_image(&self) -> Option<(Texture, [u32; 2])> {
        Some((self.texture.clone().filter(|_| self.ready)?, self.child_px))
    }
    /// The same `HostedVisible` a process child gets, as an app message to the domain's window:
    /// a covered domain holds its frames (except for a remote request that needs one).
    fn set_visible(&mut self, cx: &mut Cx, visible: bool) -> bool {
        self.hidden = !visible;
        self.tell_visible(cx, visible)
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn modifiers(m: &KeyModifiers) -> u32 {
    (if m.shift { input::MOD_SHIFT } else { 0 }) |
    (if m.control { input::MOD_CONTROL } else { 0 }) |
    (if m.alt { input::MOD_ALT } else { 0 }) |
    (if m.logo { input::MOD_LOGO } else { 0 })
}

impl Widget for MpDomainView {
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        // A capture pass can have a different scale. Children render at the window's scale.
        let dpi = cx.get_current_window_id().map(|w| cx.windows[w].window_geom.dpi_factor)
            .unwrap_or_else(|| cx.current_dpi_factor());
        cx.begin_turtle(walk, self.layout);
        let rect = cx.turtle().rect().device_round(dpi);
        let parts = self.parts.take();
        #[cfg(not(target_arch = "wasm32"))]
        self.ask(cx, self.target.unwrap_or(rect.size), dpi);
        let elapsed = self.first_frame.filter(|_| self.ready).map_or(0.0, |at| (crate::host::now() - at) as f32);
        let reveal = Reveal::at(elapsed, false);
        let fade = reveal.sharp;
        if self.ready && !reveal.done {
            if !self.lean { self.draw_blurred(cx, rect, dpi); }
        } else if reveal.done && (self.blur_targets.take().is_some() | self.disk.take().is_some()) {
            self.blurred_frame = None;
            self.field = LaunchField::default();
        }
        let working = !self.line.starts_with("crashed") && !self.line.starts_with("exited");
        if !self.ready || fade < 1.0 {
            let time = if working { self.started.map_or(0.0, |t| (Cx::time_now() - t) as f32) } else { 1.5 };
            self.draw_field(cx, rect, dpi as f32, time, elapsed, working);
        }
        if let Some(texture) = self.texture.clone().filter(|_| self.ready) {
            let (origin, span) = self.crop.unwrap_or((dvec2(0.0, 0.0), dvec2(1.0, 1.0)));
            let tex_px = vec2(self.child_px[0].max(1) as f32, self.child_px[1].max(1) as f32);
            let expect_px = self.expect_px();
            let (inside, frame) = self.edge.split(rect, parts, dpi);
            let draw = &mut self.draw_inside;
            draw.set_texture(0, &texture);
            draw.crop = vec4(origin.x as f32, origin.y as f32, span.x as f32, span.y as f32);
            // As `DrawDomain` places it: a frame of another size at its own size, or all of it.
            (draw.stretch, draw.last) = if expect_px.x.min(expect_px.y) >= 0.5 {
                (expect_px / tex_px, vec2((tex_px.x - 0.5).max(0.5), (tex_px.y - 0.5).max(0.5)) / tex_px)
            } else {
                (vec2(1.0, 1.0), vec2(f32::MAX, f32::MAX))
            };
            draw.tint = vec4(1.0, 1.0, 1.0, 1.0) * (self.fade * fade);
            draw_parts(cx, inside.as_deref(), |cx| draw.draw_abs(cx, rect));
            if !frame.is_empty() {
                let draw = &mut self.draw_app;
                draw.set_texture(0, &texture);
                draw.crop_origin = vec2(origin.x as f32, origin.y as f32);
                draw.crop_span = vec2(span.x as f32, span.y as f32);
                draw.light = 1.0;
                draw.fade = self.fade * fade;
                draw.tex_px = tex_px;
                draw.expect_px = expect_px;
                draw.radius = self.edge.radius;
                draw.rim = self.edge.rim;
                draw_parts(cx, Some(&frame), |cx| draw.draw_abs(cx, rect));
            }
            if fade < 1.0 { self.animate(cx); }
            if self.jit_badge_shows() {
                let now = crate::host::now();
                self.step_jit_busy(now);
                if self.jit_badge_shows() {
                    self.draw_jit_busy(cx, rect, dpi, now);
                    if !self.hidden { self.animate(cx); }
                }
            }
        } else {
            let width = (rect.size.x - 24.0).max(1.0);
            let center = rect.pos.x + rect.size.x * 0.5;
            let y = rect.pos.y + label_top(rect.size.y);
            let label = |top| Walk::abs_rect(Rect { pos: dvec2(center - width * 0.5, top), size: dvec2(width, 24.0) });
            if rect.size.y > 90.0 {
                self.title.draw_walk_all(cx, scope, label(y));
            }
            self.status.draw_walk_all(cx, scope, label(if rect.size.y > 90.0 { y + 24.0 } else { y }));
            if self.started.is_some() && working && !self.hidden { self.animate(cx); }
        }
        cx.end_turtle_with_area(&mut self.area);
        self.update_ime(cx);
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if self.pace.is_event(event).is_some() {
            self.pace = Timer::empty();
            self.redraw(cx);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.ask_late.is_event(event).is_some() { self.tell_wanted(cx); }
        // the bake was GPU-only
        if let Event::GpuReset = event { self.disk = None; }
        #[cfg(target_arch = "wasm32")]
        let _ = (cx, event);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(client) = self.client else { return };
            let hit = event.hits(cx, self.area);
            let origin_flags = if cx.injected_by().is_some() { input::MOD_INJECTED } else { 0 };
            let (Some(domain), Some(window)) = (self.domain, self.window) else {
                if matches!(hit, Hit::FingerDown(_)) {
                    self.focus_keyboard(cx);
                    cx.widget_action(self.uid, crate::run_view::MpRunViewAction::Clicked { client });
                }
                return;
            };
            match hit {
                Hit::KeyFocus(_) => { cx.hal_focus_child(domain); self.redraw(cx); }
                Hit::KeyFocusLost(_) => { cx.hal_focus_child(0); cx.hide_text_ime(); }
                Hit::FingerDown(e) => {
                    if self.takes_key_focus { self.focus_keyboard(cx); }
                    self.last_pointer = self.local(e.abs, e.rect);
                    cx.widget_action(self.uid, crate::run_view::MpRunViewAction::Clicked { client });
                    cx.hal_forward_mouse_down(domain, window, self.local(e.abs, e.rect),
                        e.device.mouse_button().unwrap_or(MouseButton::PRIMARY).bits(), modifiers(&e.modifiers) | origin_flags);
                    if !self.desk_chrome && e.device.mouse_button().unwrap_or(MouseButton::PRIMARY) == MouseButton::PRIMARY {
                        let query = self.chrome_press.begin(e.abs, self.last_pointer);
                        cx.hal_query_child_drag(domain, window, query.id, self.last_pointer);
                    }
                }
                Hit::FingerMove(e) => cx.hal_forward_mouse_move(domain, window, self.local(e.abs, e.rect), modifiers(&e.modifiers) | origin_flags),
                Hit::FingerHoverIn(e) | Hit::FingerHoverOver(e) => cx.hal_forward_mouse_move(domain, window, self.local(e.abs, e.rect), modifiers(&e.modifiers) | origin_flags),
                Hit::FingerUp(e) => {
                    self.chrome_press.end();
                    let p = self.local(e.abs, e.rect);
                    let button = e.device.mouse_button().unwrap_or(MouseButton::PRIMARY).bits();
                    if e.cancelled {
                        cx.hal_forward(domain, window, &RawEvent::mouse_cancel(Id::NONE, p.x, p.y, button, modifiers(&e.modifiers) | origin_flags), &[]);
                    } else { cx.hal_forward_mouse_up(domain, window, p, button, modifiers(&e.modifiers) | origin_flags); }
                }
                Hit::FingerHoverOut(e) => {
                    let p = self.local(e.abs, e.rect);
                    cx.hal_forward(domain, window, &RawEvent::mouse_leave(Id::NONE, p.x, p.y), &[]);
                }
                Hit::FingerScroll(e) => cx.hal_forward_scroll(domain, window, self.local(e.abs, e.rect), e.scroll, e.phase, modifiers(&e.modifiers) | origin_flags),
                Hit::KeyDown(e) => cx.hal_forward(domain, window, &RawEvent::key_down(Id::NONE, e.key_code.to_index(), e.is_repeat, modifiers(&e.modifiers) | origin_flags), &[]),
                Hit::KeyUp(e) => cx.hal_forward(domain, window, &RawEvent::key_up(Id::NONE, e.key_code.to_index(), modifiers(&e.modifiers) | origin_flags), &[]),
                Hit::TextInput(e) => {
                    let data = Range { off: 0, len: e.input.len() as u32 };
                    let raw = if e.replace_last {
                        RawEvent::ime(Id::NONE, input::ime::COMMIT, 0, 1, data)
                    } else {
                        RawEvent::text(Id::NONE, if e.was_paste { input::text::PASTE } else { input::text::TYPED }, data, origin_flags)
                    };
                    cx.hal_forward(domain, window, &raw, e.input.as_bytes());
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod launch_tests {
    use super::*;

    #[test]
    fn tier_up_keeps_its_star_and_ignores_background_work() {
        let mut field = LaunchField::default();
        let f = galaxy::Install { slot: 9, weight: 50, aux: false, o3: false };
        field.install(f, 0.1);
        let before = field.stars[0];
        field.install(galaxy::Install { o3: true, weight: 80, ..f }, 0.4);
        field.install(galaxy::Install { o3: true, slot: 8, ..f }, 0.6);
        field.install(galaxy::Install { aux: true, slot: 7, ..f }, 0.8);
        assert_eq!(field.stars.len(), 1);
        let after = field.stars[0];
        assert_eq!(&after.0[..2], &before.0[..2]);
        assert!(after.0[2] > before.0[2]);
        assert_eq!(after.1[1], 1.4);
    }

    /// A view with its style: its labels, its shaders.
    fn styled_view(cx: &mut Cx) -> MpDomainView {
        cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            crate::device_shaders::script_mod(vm);
            crate::window_frame::script_mod(vm);
            super::script_mod(vm);
            let value = script_eval!(vm, {mod.widgets.MpDomainView{}});
            MpDomainView::script_from_value(vm, value)
        })
    }

    /// Until its first frame a card shows each step of the link, then the functions as they come,
    /// and what the app waits for in between.
    #[test]
    fn a_card_says_what_its_launch_does_until_the_first_frame() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut view = styled_view(&mut cx);
        for (status, message, shows) in [
            (DomainStatus::Compiling, "placing data", "placing data"),
            (DomainStatus::Compiling, "preparing functions", "preparing functions"),
            (DomainStatus::Running, "", "starting app"),
            (DomainStatus::Running, "linked 120 functions", "linked 120 functions"),
            (DomainStatus::Running, "jit-busy: linking functions", "linking functions"),
            (DomainStatus::Running, "jit-busy", "starting app"),
        ] {
            view.set_status_line(&mut cx, &launch_line("Demo", status, message));
            assert_eq!((view.title.text(), view.status.text()), ("Demo".to_string(), shows.to_string()));
            assert!(!view.jit_badge_shows());
        }
        assert_eq!(launch_line("Demo", DomainStatus::Crashed, "out of memory"), "crashed: out of memory");
    }

    /// A lean card draws a few hundred small quads over its ground and spreads as the full one.
    #[test]
    fn a_lean_card_draws_a_share_of_the_galaxy() {
        let mut fields = [false, true].map(|lean| {
            let mut field = LaunchField::default();
            field.start(lean);
            #[cfg(makepad_os)]
            { field.seen = None; }
            field
        });
        for field in &mut fields {
            for i in 1..=60 { field.advance(i as f32 / 30.0, i * 200); }
        }
        let [full, lean] = &fields;
        assert_eq!((full.stars.len(), lean.stars.len()), (12_000, 500));
        assert_eq!(lean.reach, full.reach);
        assert!(lean.fixed.len() <= 1 + (galaxy::DUST as usize).div_ceil(LEAN_EVERY as usize), "{}", lean.fixed.len());
        assert!(lean.fixed.iter().all(|(_, kind)| kind[0] == 1.0 || kind[0] == 8.0), "nothing as large as the tile");
        for kind in [3.0, 4.0, 5.0, 6.0, 7.0] {
            assert!(full.fixed.iter().any(|(_, k)| k[0] == kind), "{kind}");
        }
    }

    /// A lean card bakes its disk once and asks for its next frame with one timer; a full one is
    /// drawn on every frame.
    #[test]
    fn a_lean_card_bakes_once_and_paces_itself() {
        use makepad_widgets::makepad_draw::cx_draw::CxDraw;
        for lean in [false, true] {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            let mut view = styled_view(&mut cx);
            view.lean = lean;
            view.set_status_line(&mut cx, "Demo\nstarting…");
            let root = DrawPass::new(&mut cx);
            let size = dvec2(640.0, 480.0);
            root.set_size(&mut cx, size);
            let mut list = DrawList2d::new(&mut cx);
            let mut baked = None;
            for frame in 0..3 {
                cx.new_draw_event = DrawEvent::default();
                let event = DrawEvent::default();
                let mut draw = CxDraw::new(&mut cx, &event);
                draw.begin_pass(&root, Some(1.0));
                let mut cx2d = Cx2d::new(&mut draw);
                list.begin_always(&mut cx2d);
                cx2d.begin_root_turtle(size, Layout::flow_overlay());
                view.draw_walk_all(&mut cx2d, &mut Scope::empty(), Walk::fill());
                cx2d.end_pass_sized_turtle();
                list.end(&mut cx2d);
                drop(cx2d);
                draw.end_pass(&root);
                drop(draw);
                assert_eq!(cx.new_draw_event.will_redraw(), !lean, "frame {frame}");
                assert_eq!(view.pace.is_empty(), !lean);
                assert_eq!(view.ground.area().is_empty(), !lean);
                let disk = view.disk.as_ref().map(|(target, _)| (target.texture.texture_id(), view.pace.0));
                assert_eq!(disk.is_some(), lean);
                if frame > 0 { assert_eq!(disk, baked, "one bake, one timer"); }
                baked = disk;
            }
            if lean {
                let timer = Event::Timer(TimerEvent { timer_id: view.pace.0, time: None });
                view.handle_event(&mut cx, &timer, &mut Scope::empty());
                assert!(view.pace.is_empty() && cx.new_draw_event.will_redraw());
            }
        }
    }

    /// A resize keeps the child's surface: its last frame stays up (no launch field, nothing
    /// blank) and shows at its own size until a frame of the size it was told comes after the drag.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_resize_keeps_the_last_frame_up_until_the_new_size_arrives() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut view = cx.with_vm(MpDomainView::script_new);
        let (window, alias) = (LentId { index: 3, gen: 1 }, LentId { index: 900, gen: 1 });
        let event = |width, height| ChildWindowEvent { child: 1, window, texture: alias, width, height, dpi: 2.0, title: String::new() };
        view.child_window(&mut cx, &event(640, 400));
        assert!(view.presented_image().is_none(), "nothing presented yet");
        view.child_frame(&mut cx, alias);
        let (texture, px) = view.presented_image().unwrap();
        assert_eq!(px, [640, 400]);
        assert_eq!(view.expect_px(), vec2(0.0, 0.0), "a settled window fills its tile");
        // A drag grows the tile: the child is told, its last frame stays, unstretched.
        view.set_live_resize(true);
        view.ask_size(&mut cx, dvec2(400.0, 250.0), 2.0);
        assert!(view.has_frame());
        assert_eq!(view.expect_px(), vec2(800.0, 500.0));
        assert_eq!(view.local(dvec2(110.0, 70.0), Rect { pos: dvec2(10.0, 20.0), size: dvec2(400.0, 250.0) }), dvec2(100.0, 50.0));
        // The new size comes on the same surface, right before its frame.
        view.child_window(&mut cx, &event(800, 500));
        assert!(view.has_frame(), "a resize never shows the launch field");
        view.child_frame(&mut cx, alias);
        let (same, px) = view.presented_image().unwrap();
        assert_eq!((same.texture_id(), px), (texture.texture_id(), [800, 500]));
        // Anchored while the drag lasts; after it, the frame of the told size fills the tile.
        assert_eq!(view.expect_px(), vec2(800.0, 500.0));
        view.set_live_resize(false);
        assert_eq!(view.expect_px(), vec2(0.0, 0.0));
        // Another surface is another window: nothing to show until its first frame.
        view.child_window(&mut cx, &ChildWindowEvent { texture: LentId { index: 901, gen: 1 }, ..event(800, 500) });
        assert!(!view.has_frame() && view.presented_image().is_none());
    }

    #[test]
    fn loader_shaders_compile_in_a_tile() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            crate::device_shaders::script_mod(vm);
            crate::window_frame::script_mod(vm);
            super::script_mod(vm);
            for (name, value) in [
                ("surface", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.widgets.DrawDomain, "metal", false)})),
                ("disk", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawLaunch, "metal", false)})),
                ("stars", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.LaunchStars, "metal", false)})),
                ("layer", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.LaunchLayer, "metal", false)})),
                ("ground", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.LaunchGround, "metal", false)})),
                ("busy plate", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.BusyPlate, "metal", false)})),
            ] {
                let source = vm.heap().string_with(value, |_heap, text| text.to_string()).expect("shader source");
                assert!(!source.starts_with("ERRORS"), "{name}: {source}");
            }
        });
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn first_child_window_uses_the_boot_target_unless_a_face_asked_first() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let e = ChildWindowEvent {
            child: 7, window: LentId { index: 1, gen: 1 }, texture: LentId { index: 2, gen: 1 },
            width: 800, height: 600, dpi: 2.0, title: String::new(),
        };
        let target = dvec2(920.0, 510.0);
        for early in [None, Some((dvec2(130.0, 90.0), 1.5))] {
            let mut view = cx.with_vm(MpDomainView::script_new);
            view.set_target_size(Some(target));
            if let Some((size, dpi)) = early { view.ask_size(&mut cx, size, dpi); }
            view.child_window(&mut cx, &e);
            if early.is_none() { view.child_window(&mut cx, &e); }
            let requests: Vec<_> = cx.take_platform_ops().into_iter().filter_map(|op| match op {
                CxOsOp::ChildGeom { child, window, size, dpi } => Some((child, window, size, dpi)),
                _ => None,
            }).collect();
            let (size, dpi) = early.unwrap_or((target, e.dpi));
            assert_eq!(requests, [(e.child, e.window, size, dpi)]);
        }
    }

    /// A window scale no `f32` holds: the child's answer to a request is not a new one, neither
    /// for the child nor for the desk's capture of the window.
    #[test]
    fn the_answer_to_a_size_request_asks_and_draws_nothing_more() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut view = cx.with_vm(MpDomainView::script_new);
        let (size, dpi) = (dvec2(800.0, 500.0), 1.1f64);
        let e = ChildWindowEvent {
            child: 7, window: LentId { index: 1, gen: 1 }, texture: LentId { index: 2, gen: 1 },
            width: 880, height: 550, dpi: dpi as f32 as f64, title: String::new(),
        };
        assert_ne!(e.dpi, dpi);
        view.set_target_size(Some(size));
        view.child_window(&mut cx, &e);
        view.child_frame(&mut cx, e.texture);
        let serial = view.content_serial();
        for _ in 0..3 {
            view.ask(&mut cx, size, dpi);
            view.child_window(&mut cx, &e);
        }
        let asked = cx.take_platform_ops().into_iter().filter(|op| matches!(op, CxOsOp::ChildGeom { .. })).count();
        assert_eq!((asked, view.content_serial()), (1, serial));
    }

    /// A scale dragged there and back faster than the child draws: it is told one size at a time,
    /// always the newest, and at the end the last one.
    #[test]
    fn a_child_is_told_its_next_size_once_it_shows_the_last() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut view = cx.with_vm(MpDomainView::script_new);
        let mut e = ChildWindowEvent {
            child: 7, window: LentId { index: 1, gen: 1 }, texture: LentId { index: 2, gen: 1 },
            width: 800, height: 500, dpi: 1.0, title: String::new(),
        };
        view.child_window(&mut cx, &e);
        fn told(cx: &mut Cx) -> Vec<(Vec2d, f64)> {
            cx.take_platform_ops().into_iter().filter_map(|op| match op {
                CxOsOp::ChildGeom { size, dpi, .. } => Some((size, dpi)),
                _ => None,
            }).collect()
        }
        // A tile between fixed gaps in points: its pixels change a little with each step.
        let tile = |step: i32| {
            let dpi = f64::from(300 - (step - 200).abs()) / 100.0;
            (dvec2(1920.0 / dpi - 24.0, 1080.0 / dpi - 48.0), dpi)
        };
        let (mut asks, mut at) = (Vec::new(), None);
        for step in 0..=400 {
            let (size, dpi) = tile(step);
            view.ask_size(&mut cx, size, dpi);
            let news = told(&mut cx);
            assert!(news.len() <= 1);
            if let Some(ask) = news.first() { assert!(at.is_none(), "two sizes at once"); at = Some((*ask, step)); asks.push(*ask); }
            // The child shows a size four steps after it was told.
            if let Some(((size, dpi), since)) = at.filter(|(_, since)| step - since >= 4) {
                [e.width, e.height] = window_pixels([size.x, size.y], dpi);
                e.dpi = dpi;
                at = None;
                view.child_window(&mut cx, &e);
                if let Some(ask) = told(&mut cx).first() { assert!(since < step); at = Some((*ask, step)); asks.push(*ask); }
            }
        }
        assert!((80..=102).contains(&asks.len()), "{} sizes for 400 steps", asks.len());
        // One that shows nothing hears the newest size all the same.
        if view.wanted.is_none() { view.ask_size(&mut cx, dvec2(700.0, 400.0), 1.0); }
        if let Some(late) = view.wanted {
            let timer = Event::Timer(TimerEvent { timer_id: view.ask_late.0, time: None });
            view.handle_event(&mut cx, &timer, &mut Scope::empty());
            assert_eq!(told(&mut cx), [(late.0, late.1)]);
        }
        assert!(view.wanted.is_none() && view.ask_late.is_empty());
        view.clear_window(&mut cx);
        assert!(view.newest_ask().is_none());
    }

    #[test]
    fn launch_progress_glides_up_each_frame_and_drops_at_once() {
        let frame = 1.0 / 60.0;
        let (mut shown, mut frames) = (0.0, 0);
        while shown < 0.95 {
            let next = ease_progress(shown, 0.95, frame);
            assert!(next > shown && next <= 0.95, "{shown} -> {next}");
            (shown, frames) = (next, frames + 1);
        }
        assert!((20..60).contains(&frames), "{frames} frames");
        assert_eq!(ease_progress(0.95, 1.0, 0.0), 0.95, "no time, no motion");
        assert_eq!(ease_progress(0.95, 0.1, frame), 0.1, "a new launch starts low at once");
        assert_eq!(ease_progress(0.5, 2.0, 10.0), 1.0);

        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut view = cx.with_vm(MpDomainView::script_new);
        view.set_progress(0.5);
        assert_eq!(view.step_progress(1.0), 0.0);
        let half = view.step_progress(1.0 + frame as f64);
        assert!(half > 0.0 && half < 0.5 && view.progress() == 0.5);
        let surface = LentId { index: 2, gen: 1 };
        view.surface = Some(surface);
        view.child_frame(&mut cx, LentId { index: 3, gen: 1 });
        assert_eq!(view.progress(), 0.5, "another surface's frame is not this launch's");
        view.child_frame(&mut cx, surface);
        assert_eq!(view.progress(), 1.0, "the first frame fills it");
        view.clear_window(&mut cx);
        assert_eq!((view.progress(), view.step_progress(2.0)), (0.0, 0.0));
    }

    #[test]
    fn the_jit_badge_fades_over_the_last_frame_and_goes_with_the_next() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut view = cx.with_vm(MpDomainView::script_new);
        let surface = LentId { index: 2, gen: 1 };
        view.surface = Some(surface);
        view.set_jit_busy(&mut cx, true, "");
        assert!(!view.jit_badge_shows(), "an app without a frame has the launch galaxy");
        view.child_frame(&mut cx, surface);
        assert!(!view.jit_busy);

        let settled = view.content_serial();
        assert!(settled.is_some());
        view.set_jit_busy(&mut cx, true, "Relax compiling…");
        assert!(view.ready && view.content_serial().is_none(), "the tile keeps its frame and is drawn anew");
        for (at, fade) in [(10.0, 0.0), (10.075, 0.5), (10.15, 1.0), (12.0, 1.0)] {
            view.step_jit_busy(at);
            assert!((view.jit_busy_fade - fade).abs() < 1e-4, "{at}: {}", view.jit_busy_fade);
        }
        assert_eq!(view.jit_busy_since, Some(10.0));

        view.child_frame(&mut cx, surface);
        assert!(!view.jit_busy && view.jit_badge_shows(), "it fades out over the new frame");
        view.step_jit_busy(12.075);
        assert!((view.jit_busy_fade - 0.5).abs() < 1e-4);
        // caught again halfway: no jump back to the start
        view.set_jit_busy(&mut cx, true, "");
        view.step_jit_busy(12.09);
        assert!(view.jit_busy_fade > 0.5 && view.jit_busy_since == Some(10.0));
        view.set_jit_busy(&mut cx, false, "");
        view.step_jit_busy(12.3);
        assert_eq!((view.jit_busy_fade, view.jit_busy_since, view.jit_badge_shows()), (0.0, None, false));
        assert!(view.ready && view.content_serial().is_some() && view.content_serial() != settled);

        view.set_jit_busy(&mut cx, true, "");
        view.step_jit_busy(20.0);
        view.clear_window(&mut cx);
        assert!(!view.jit_busy && view.jit_busy_since.is_none());
    }
}
