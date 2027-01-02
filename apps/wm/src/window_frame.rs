use crate::desk::{visible_parts, whole_pixels};
use makepad_widgets::gauss_view::CaptureGauss;
use makepad_widgets::makepad_draw::overlay::{Overlay, OverlayScope};
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*

    // Signed distance from `p` to the edge of a `size` box whose corners have the visible
    // radius `radius` (negative inside).
    let window_sd = fn(p: vec2, size: vec2, radius: float) -> float {
        let half = size * 0.5
        let k = min(radius, min(half.x, half.y))
        let q = abs(p - half) - half + vec2(k, k)
        return min(max(q.x, q.y), 0.0) + length(max(q, vec2(0.0, 0.0))) - k
    }
    mod.draw.window_sd = window_sd

    // How the edge of a `size` window takes its surface at `p` (points): the premultiplied light
    // and opacity of the 1-px rim just inside its rounded edge (`rim` = luminance, opacity),
    // and what is left of the surface under it (in y). Square and rimless: all of it.
    let window_cut = fn(p: vec2, size: vec2, radius: float, rim: vec2) -> vec2 {
        if radius < 0.001 && rim.y < 0.001 { return vec2(0.0, 1.0) }
        let step = length(dFdx(p))
        let aa = 1.0 / max(length(vec2(step, length(dFdy(p)))), 0.00001)
        let d = window_sd(p, size, radius)
        // Inside the rim: nearly all of the window.
        if d < -1.0 - 2.0 / aa { return vec2(0.0, 1.0) }
        let h = 0.5 * step
        let line = (smoothstep(-1.0 - h, -1.0 + h, d) - smoothstep(-h, h, d)) * rim.y
        return vec2(line, clamp(0.5 - d * aa, 0.0, 1.0) * (1.0 - line))
    }
    mod.draw.window_cut = window_cut

    // A window's surface as the desk shows it: the premultiplied `color` at `p` (points) in a
    // `size` window, cut at its rounded edge, under the 1-px rim just inside that edge
    // (`rim` = luminance, opacity). The rim rides on the surface quad: no pass of its own
    // over the whole window. Square and rimless, `color` is shown as it is.
    mod.draw.window_edge = fn(color: vec4, p: vec2, size: vec2, radius: float, rim: vec2) -> vec4 {
        let cut = window_cut(p, size, radius, rim)
        return vec4(vec3(rim.x * cut.x), cut.x) + color * cut.y
    }

    // A window's drop shadow in the strips around it (the desk's `shadow_strips`): a key light over an
    // ambient one, under the outline, with the window's own box cut out. The key is the exact
    // blur of the sharp box: at the key's sigma the corner it leaves out moves it by under
    // 0.03. The narrow ambient layer is one erf (Abramowitz-Stegun 7.1.27) over the rounded
    // box's distance, its corner widened to 1.63 sigma, where a blurred corner falls off like
    // a circle of about that radius. Which GPU draws it so is `device_shaders`' to say.
    mod.draw.DrawWindowShadow = set_type_default() do #(DrawWindowShadow::script_shader(vm)) {
        ..mod.draw._WindowShadowDevice,
        ..mod.draw.DrawQuad
        window_box: vec4(0.0, 0.0, 0.0, 0.0)
        key: vec4(0.0, 0.0, 0.0, 0.0)
        ambient: vec4(0.0, 0.0, 0.0, 0.0)
        shape: vec4(0.0, 0.0, 0.0, 0.0)
        window_sd: window_sd
        exact_pixel: fn() -> vec4 {
            let p = self.pos * self.rect_size - self.window_box.xy
            let size = self.window_box.zw
            let radius = self.shape.x
            let px = 0.5 * length(dFdx(p))
            let d = self.window_sd(p, size, radius)
            if d <= -px { return vec4(0.0) }
            let outside = smoothstep(-px, px, d)
            let edge = 1.0 - smoothstep(1.0 - px, 1.0 + px, d)
            let k = self.key
            let a = self.ambient
            let key = k.z * GaussShadow.box_shadow(vec2(0.0, 0.0), size, p - vec2(0.0, k.y), k.x)
            let x = self.window_sd(p - vec2(0.0, a.y), size, max(radius, 1.63 * a.x)) * (0.70710678 / max(a.x, 0.001))
            let ax = abs(x)
            let t = 1.0 + (0.278393 + (0.230389 + 0.078108 * ax * ax) * ax) * ax
            let t2 = t * t
            let ambient = a.z * (0.5 - 0.5 * sign(x) * (1.0 - 1.0 / (t2 * t2)))
            let shadow = key + (1.0 - key) * ambient
            return vec4(0.0, 0.0, 0.0, mix(shadow, 1.0, edge * self.shape.y) * outside * self.shape.z)
        }
    }

    // A window's surface well inside its edge, where nothing cuts it: nearly all of the window.
    // Everything but the sample is the same or linear across the quad, so the vertices do it.
    mod.draw.DrawWindowInside = set_type_default() do #(DrawWindowInside::script_shader(vm)) {
        ..mod.draw.DrawQuad
        image: texture_2d(float)
        crop: vec4(0.0, 0.0, 1.0, 1.0)
        stretch: vec2(1.0, 1.0)
        last: vec2(1.0, 1.0)
        tint: vec4(1.0, 1.0, 1.0, 1.0)
        // Where the surface is read, and the last place it may be.
        place: varying(vec4(0.0))
        light: varying(vec4(0.0))
        vertex: fn() {
            let at = self.clip_and_transform_vertex(self.rect_pos, self.rect_size)
            let uv = (self.crop.xy + self.pos * self.crop.zw) * self.stretch
            self.place = vec4(uv.x, uv.y, self.last.x, self.last.y)
            self.light = self.tint
            return at
        }
        pixel: fn() {
            return self.image.sample(min(self.place.xy, self.place.zw)) * self.light
        }
    }
}

/// A window's surface inside its edge (`mod.draw.DrawWindowInside`).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWindowInside {
    #[deref] draw_super: DrawQuad,
    /// The part of the surface the quad shows: origin and size, of 1.
    #[live] pub crop: Vec4f,
    /// What that is scaled by, and where the surface's last texel is read.
    #[live] pub stretch: Vec2f,
    #[live] pub last: Vec2f,
    /// Multiplies the premultiplied colour.
    #[live] pub tint: Vec4f,
}

/// How the desk shows a window's surface: its visible corner radius and its rim
/// (`mod.draw.window_edge`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindowEdge {
    pub radius: f32,
    /// Luminance and opacity of the 1-px line just inside the edge.
    pub rim: Vec2f,
}

impl WindowEdge {
    /// The part of a window at `r` that its edge leaves as it is, on whole device pixels: past
    /// the rim and its antialiasing, at the corners too.
    pub fn inside(&self, r: Rect, dpi: f64) -> Option<Rect> {
        if self.radius < 0.001 && self.rim.y < 0.001 { return Some(r); }
        let inset = self.radius as f64 * 0.3 + 3.0;
        whole_pixels(Rect { pos: r.pos + dvec2(inset, inset), size: r.size - dvec2(2.0 * inset, 2.0 * inset) }, dpi)
    }

    /// What of a surface at `r` is drawn without its edge, and what with it, where `parts` of the
    /// surface show (None: all of it). The edge's shading covers no more than a thin frame.
    pub fn split(&self, r: Rect, parts: Option<Vec<Rect>>, dpi: f64) -> (Option<Vec<Rect>>, Vec<Rect>) {
        let Some(inside) = self.inside(r, dpi) else { return (Some(Vec::new()), parts.unwrap_or_else(|| vec![r])) };
        if inside == r { return (parts, Vec::new()); }
        let parts = parts.unwrap_or_else(|| vec![r]);
        let frame = parts.iter().flat_map(|part| visible_parts(*part, [inside], 0.0)).collect();
        (Some(parts.iter().filter_map(|part| overlap(*part, inside)).collect()), frame)
    }
}

/// What `a` and `b` share, if anything.
fn overlap(a: Rect, b: Rect) -> Option<Rect> {
    let (ae, be) = (a.pos + a.size, b.pos + b.size);
    let pos = dvec2(a.pos.x.max(b.pos.x), a.pos.y.max(b.pos.y));
    let size = dvec2(ae.x.min(be.x), ae.y.min(be.y)) - pos;
    (size.x > 0.0 && size.y > 0.0).then_some(Rect { pos, size })
}

/// A window's drop shadow (`mod.draw.DrawWindowShadow`). Every value is an instance: the
/// strips around a window are one draw.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWindowShadow {
    #[deref] draw_super: DrawQuad,
    /// The window's origin in the strip, and its size.
    #[live] pub window_box: Vec4f,
    /// Each layer: sigma, vertical offset, peak alpha.
    #[live] pub key: Vec4f,
    #[live] pub ambient: Vec4f,
    /// The window's visible corner radius, the outline's opacity and the shadow's.
    #[live] pub shape: Vec4f,
}

/// An app's frame in a texture of its own. Everything the app draws — its
/// root, the lists it lifts with `begin_overlay_*` (popups, a blur layer),
/// and the gauss pyramid those may ask for — records into THIS pass tree:
/// the overlay root is the capture's for the duration of `begin`/`end`
/// (never the window's overlay slot), and `request_window_gauss` inside
/// resolves to a pyramid built from this very texture
/// (`CaptureGauss`). A presenter composites the texture and nothing else.
pub struct WindowFrame {
    pass: DrawPass,
    list: DrawList2d,
    texture: Texture,
    /// `None` for a flat frame (`new_flat`).
    depth: Option<Texture>,
    frozen: bool,
    overlay: Overlay,
    overlay_scope: Option<OverlayScope>,
    gauss: CaptureGauss,
    rect: Rect,
}
impl WindowFrame {
    /// A frame for widgets drawn in-process, whose draws may order by
    /// `draw_depth`. Like the window, it clips at the window's edges.
    pub fn new_with_name(cx: &mut Cx, name: &str) -> Self {
        let depth = Texture::new_with_format(
            cx,
            TextureFormat::DepthD32 {
                size: TextureSize::Auto,
                initial: true,
            },
        );
        Self::new(cx, name, Some(depth))
    }
    /// A frame around a surface rendered elsewhere (a domain's lent texture)
    /// and flat chrome, in painter's order: no depth target, and the whole
    /// window is recorded even where it hangs past the screen, so a move can
    /// bring any part of the capture back on screen.
    pub fn new_flat(cx: &mut Cx, name: &str) -> Self {
        Self::new(cx, name, None)
    }
    fn new(cx: &mut Cx, name: &str, depth: Option<Texture>) -> Self {
        let pass = DrawPass::new_with_name(cx, name);
        let texture = Texture::new_with_format(
            cx,
            TextureFormat::RenderBGRAu8 {
                size: TextureSize::Auto,
                initial: true,
            },
        );
        pass.set_color_texture(
            cx,
            &texture,
            DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)),
        );
        if let Some(depth) = &depth {
            pass.set_depth_texture(cx, depth, DrawPassClearDepth::ClearWith(1.0));
        }
        Self {
            pass,
            list: DrawList2d::new(cx),
            texture,
            depth,
            frozen: false,
            overlay: Overlay { draw_list: DrawList::new(cx) },
            overlay_scope: None,
            gauss: CaptureGauss::new(cx),
            rect: Rect::default(),
        }
    }
    pub fn frozen(&self) -> bool {
        self.frozen
    }
    /// Made by `new_flat`.
    pub fn flat(&self) -> bool {
        self.depth.is_none()
    }
    pub fn pass_id(&self) -> DrawPassId {
        self.pass.draw_pass_id()
    }
    pub fn texture(&self) -> &Texture { &self.texture }
    /// The capture is going away: its gauss request state is keyed by the
    /// pass slot, which the next capture may reuse.
    pub fn forget(self, cx: &mut Cx) {
        CaptureGauss::forget(cx, self.pass.draw_pass_id());
    }
    pub fn begin(&mut self, cx: &mut Cx2d, rect: Rect) {
        self.frozen = false;
        // The window's content, at the window's density: also under a pixel-addressed target
        // (Desk Link draws the desktop C inside its dpi-1 picture pass; at the picture's dpi C
        // was half the screen's pixels at 2.0 and the panel and the stream showed it magnified).
        let dpi = cx.owning_window_dpi_factor();
        let root_size = cx.owning_window_or_root_pass_size();
        self.pass.set_size(cx, rect.size);
        cx.set_pass_shift_scale(&self.pass, rect.pos, dvec2(1.0, 1.0));
        cx.make_child_pass(&self.pass);
        cx.begin_pass(&self.pass, Some(dpi));
        self.list.begin_always(cx);
        if self.flat() {
            // The pass itself bounds what is kept: the window's own rect.
            cx.begin_unclipped_root_turtle(root_size, Layout::flow_overlay());
        } else {
            cx.begin_root_turtle(root_size, Layout::flow_overlay());
        }
        // From here every overlay the app lifts and every gauss it asks for
        // is the capture's own.
        self.rect = rect;
        let pass = self.pass.draw_pass_id();
        self.overlay_scope = Some(self.overlay.begin_nested_for_pass(cx, pass));
        self.gauss.begin(cx, pass, rect.pos, rect.size, root_size);
    }
    /// Shows the last recording again, unless something in it asked to be drawn: then this
    /// answers `false`, and the frame wants a `begin`. Its pass stays in the tree of passes, so
    /// what animates in its shaders alone goes on.
    pub fn keep(&mut self, cx: &mut Cx2d) -> bool {
        let list = self.list.id();
        if self.frozen || cx.draw_lists[list].codeflow_parent_id != cx.draw_list_stack.last().copied()
            || cx.draw_event.draw_list_will_redraw(cx, list) {
            return false;
        }
        cx.make_child_pass(&self.pass);
        true
    }
    pub fn end(&mut self, cx: &mut Cx2d) {
        let pass = self.pass.draw_pass_id();
        // The scene (when a pyramid was built) goes under the overlays,
        // the overlays last — the window's own order.
        let gauss_changed = self.gauss.end(cx, pass, self.rect);
        if let Some(scope) = self.overlay_scope.take() {
            self.overlay.end_nested(cx, scope);
        }
        if self.flat() {
            cx.end_pass_sized_turtle_no_clip();
        } else {
            cx.end_pass_sized_turtle();
        }
        self.list.end(cx);
        cx.end_pass(&self.pass);
        if gauss_changed {
            cx.repaint_pass_and_child_passes(pass);
        }
    }
    pub fn freeze(&mut self, cx: &mut Cx) {
        if self.frozen {
            return;
        }
        let pass = &mut cx.passes[self.pass.draw_pass_id()];
        // Several logical draws may precede a GPU submission. Keep the producer
        // attached until its first paint, otherwise its texture remains empty.
        if pass.paint_dirty {
            return;
        }
        pass.main_draw_list_id = None;
        pass.parent = CxDrawPassParent::None;
        pass.paint_dirty = false;
        pass.live_with_parent = false;
        self.frozen = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Desk Link capture C (a `WindowFrame`) is drawn inside the dpi-1 picture target; its
    /// pass rasterises at the window's dpi, so at 2.0 C is the screen's own pixels and the
    /// window pass shows it 1:1 (it was dpi 1: half the pixels, magnified, on the panel and in
    /// the stream; WMSHARP).
    #[test]
    fn a_window_frame_under_a_pixel_target_rasterises_at_the_windows_dpi() {
        use makepad_widgets::makepad_draw::render_target::{RenderTarget, RenderTargetFormat};
        use makepad_widgets::makepad_draw::cx_draw::CxDraw;
        for dpi in [1.0, 1.3, 2.0, 2.07] {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            let window = WindowHandle::new(&mut cx);
            let window_id = window.window_id();
            cx.windows[window_id].is_created = true;
            cx.windows[window_id].window_geom.inner_size = dvec2(1920.0, 1080.0);
            cx.windows[window_id].window_geom.dpi_factor = dpi;
            let root_pass = DrawPass::new(&mut cx);
            window.set_pass(&mut cx, &root_pass);
            let mut picture = RenderTarget::new(&mut cx, "picture");
            picture.ensure(&mut cx, (960, 6480), RenderTargetFormat::SharedBgra8);
            let mut frame = WindowFrame::new_with_name(&mut cx, "c");
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            draw.begin_pass(&root_pass, Some(dpi));
            {
                let mut cx = Cx2d::new(&mut draw);
                picture.begin(&mut cx, vec4(0.0, 0.0, 0.0, 0.0));
                frame.begin(&mut cx, Rect { pos: dvec2(0.0, 0.0), size: dvec2(1920.0, 1080.0) });
                assert_eq!(cx.current_dpi_factor(), dpi, "C draws at the window's dpi {dpi}");
                frame.end(&mut cx);
                picture.end(&mut cx);
            }
            draw.end_pass(&root_pass);
            drop(draw);
            assert_eq!(cx.passes[frame.pass_id()].dpi_factor, Some(dpi));
        }
    }

    /// What the desk draws over every window compiles on every backend: the shadow and the
    /// surface (with them `mod.draw.window_sd` and `window_cut`), the chrome and its glyphs.
    #[test]
    fn the_window_shaders_compile_on_every_backend() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            crate::device_shaders::script_mod(vm);
            super::script_mod(vm);
            crate::domain_view::script_mod(vm);
            crate::desktop::script_mod(vm);
            crate::scene::script_mod(vm);
            let chrome = crate::desktop::DrawDesktopChrome::script_shader(vm);
            let caption = crate::desktop::DrawMacCaption::script_shader(vm);
            script_eval!(vm, {
                mod.draw.TestChrome = #(chrome){}
                mod.draw.TestCaption = #(caption){}
            });
            for backend in ["metal", "hlsl", "glsl", "wgsl"] {
                for (name, value) in [
                    ("shadow", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawWindowShadow, #(backend.to_string()), false)})),
                    ("inside", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawWindowInside, #(backend.to_string()), false)})),
                    ("surface", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.widgets.DrawDomain, #(backend.to_string()), false)})),
                    ("chrome", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.TestChrome, #(backend.to_string()), false)})),
                    ("caption", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.TestCaption, #(backend.to_string()), false)})),
                    ("wallpaper", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.widgets.WmWallpaperView.draw_bg, #(backend.to_string()), false)})),
                ] {
                    let text = vm.heap().string_with(value, |_heap, text| text.to_string()).expect("the compiler answers with source");
                    assert!(!text.starts_with("ERRORS"), "the {name} on {backend}: {text}");
                }
            }
        });
    }

    /// A flat frame has no depth target and keeps the part of the window
    /// past the screen edge; a frame for in-process widgets keeps both.
    #[test]
    fn a_flat_frame_has_no_depth_and_records_past_the_screen_edge() {
        use makepad_widgets::makepad_draw::cx_draw::CxDraw;
        let size = dvec2(1280.0, 800.0);
        let window = Rect { pos: dvec2(-120.0, 40.0), size: dvec2(400.0, 300.0) };
        for flat in [false, true] {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            let root = DrawPass::new(&mut cx);
            root.set_size(&mut cx, size);
            let mut list = DrawList2d::new(&mut cx);
            let mut frame = if flat { WindowFrame::new_flat(&mut cx, "c") } else { WindowFrame::new_with_name(&mut cx, "c") };
            assert_eq!(frame.flat(), flat);
            assert_eq!(cx.passes[frame.pass_id()].depth_texture.is_some(), !flat);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            draw.begin_pass(&root, Some(1.0));
            {
                let mut cx = Cx2d::new(&mut draw);
                list.begin_always(&mut cx);
                cx.begin_root_turtle(size, Layout::flow_overlay());
                frame.begin(&mut cx, window);
                // An area keeps the clip it was recorded under, as a draw does.
                let mut area = Area::Empty;
                cx.add_rect_area(&mut area, window);
                frame.end(&mut cx);
                let kept = area.clipped_rect(&cx);
                let expected = if flat { window } else { Rect { pos: dvec2(0.0, 40.0), size: dvec2(280.0, 300.0) } };
                assert_eq!(kept, expected, "flat {flat}");
                cx.end_pass_sized_turtle();
                list.end(&mut cx);
            }
            draw.end_pass(&root);
        }
    }
}
