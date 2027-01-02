//! Transmissive glass and water over an opaque backdrop.
//!
//! A shader cannot read the target it draws into, so a view with glass in it
//! records its opaque world into a child pass of its own:
//!
//! | pass | reads | writes |
//! |---|---|---|
//! | opaque child O | the scene's usual inputs | colour A, depth DA |
//! | prefilter H | A | half-size blurred colour |
//! | the host's scene S | A, DA (seed), then A and H (glass) | host colour and depth |
//!
//! S starts by copying A and DA into its own targets, then replays the
//! transmissive layers (which refract A, or H for rough glass), then records
//! water, blended surfaces and effects as ever. Each image has one writer and
//! no pass samples a texture it attaches. A split for water alone skips H
//! and reads A and DA directly for refraction.
//!
//! Views that cannot split (no HDR float target, extra attachments, XR,
//! secondary views, something already drawn into the host pass) draw glass as
//! a blended surface instead; see `draw_models_inner`.

use super::*;
use makepad_scene::MaterialKind;

script_mod! {
    use mod.prelude.widgets_internal.*

    mod.draw.DrawGlassPrefilter = mod.std.set_type_default() do #(DrawGlassPrefilter::script_shader(vm)){
        ..mod.draw.DrawQuad,
        color_format: @Rgba16F
        depth_clip: 0.0
        alpha_blend: false
        glass_source: texture_2d(float)
        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(self.geom.pos.x * 2.0 - 1.0, 1.0 - self.geom.pos.y * 2.0, 0.0, 1.0)
        }
        fragment: fn() {
            // Four texels into one; an odd edge repeats its last texel.
            let size = self.glass_source.size()
            let target = floor((size + vec2(1.0, 1.0)) * 0.5)
            let base = floor(self.pos * target) * 2.0
            let last = size - vec2(1.0, 1.0)
            let a = (min(base, last) + vec2(0.5, 0.5)) / size
            let b = (min(base + vec2(1.0, 1.0), last) + vec2(0.5, 0.5)) / size
            self.fb0 = (self.glass_source.sample_nearest(a)
                + self.glass_source.sample_nearest(vec2(b.x, a.y))
                + self.glass_source.sample_nearest(vec2(a.x, b.y))
                + self.glass_source.sample_nearest(b)) * 0.25
        }
    }

    mod.draw.DrawGlassSeed = mod.std.set_type_default() do #(DrawGlassSeed::script_shader(vm)){
        ..mod.draw.DrawQuad,
        color_format: @Rgba16F
        depth_clip: 0.0
        alpha_blend: false
        glass_source: texture_2d(float)
        glass_depth: texture_2d(float),
        ..mod.draw.VolumeFogCamera,
        shore_field: texture_2d(float)
        shore_rect: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        shore_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        shore_sky: uniform(vec3(0.0, 0.0, 0.0))
        // In the existing copy, tint the thin film left above the water
        // line. Reconstruct the bank normal before branching on depth.
        wet_bank: fn(c: vec4, raw: float) -> vec4 {
            if self.shore_ctl.x < 0.5 { return c }
            let p = self.unproject(self.pos, raw)
            let normal = cross(dFdx(p), dFdy(p))
            if raw >= 1.0 { return c }
            let edge = min(p.xz - self.shore_rect.xy, self.shore_rect.zw - p.xz)
            if min(edge.x, edge.y) < -0.2 { return c }
            var stage = self.shore_ctl.y
            if self.shore_ctl.x > 1.5 {
                // Top half of the same (stage, flow, depth) field that
                // displaces the river. Require a wet cell nearby.
                let uv = (p.xz - self.shore_rect.xy) * self.shore_ctl.zw
                let field = self.shore_field.sample_nearest(uv)
                stage = field.x - self.shore_ctl.y
                if abs(p.y - stage) > 0.32 { return c }
                if field.w <= 0.02 {
                    let step_uv = vec2(1.0, 1.0) / self.shore_field.size()
                    let dx = vec2(step_uv.x, 0.0)
                    let dy = vec2(0.0, step_uv.y)
                    let a = max(self.shore_field.sample_nearest(uv + dx).w, self.shore_field.sample_nearest(uv - dx).w)
                    let b = max(self.shore_field.sample_nearest(uv + dy).w, self.shore_field.sample_nearest(uv - dy).w)
                    if max(a, b) <= 0.02 { return c }
                }
            }
            let h = p.y - stage
            let film = smoothstep(-0.2, 0.0, h) * (1.0 - smoothstep(0.025, 0.29, h))
            let eye = self.u_eye.xyz - p
            let nv = clamp(abs(dot(normal, eye)) / max(length(normal) * length(eye), 0.0000001), 0.0, 1.0)
            let gloss = 0.025 + 0.38 * pow(1.0 - nv, 5.0)
            return vec4(mix(c.xyz, c.xyz * 0.56 + self.shore_sky * gloss, film), c.w)
        }
        // The quad rasterises at the near plane and every pixel moves back to
        // the opaque child's depth.
        depth_out: mod.shader.fragment_depth(@greater)
        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(self.geom.pos.x * 2.0 - 1.0, 1.0 - self.geom.pos.y * 2.0, 0.0, 1.0)
        }
        fragment: fn() {
            let raw = self.glass_depth.sample_nearest(self.pos).x
            self.depth_out = raw
            self.fb0 = self.wet_bank(self.glass_source.sample_nearest(self.pos), raw)
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawGlassPrefilter {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawGlassSeed {
    #[deref]
    pub draw_super: DrawQuad,
}

/// Drawings a view's passes and targets outlive its last split draw.
const VIEW_KEEP_DRAWINGS: u64 = 120;

/// One host pass's split passes and targets.
pub(super) struct GlassView {
    host: DrawPassId,
    drawing: u64,
    opaque: DrawPass,
    pub(super) opaque_list: DrawList,
    prefilter: DrawPass,
    prefilter_list: DrawList,
    /// A: the opaque colour, also the sharp backdrop.
    pub(super) colour: Texture,
    /// DA: the opaque depth.
    pub(super) depth: Texture,
    /// H: A at half size.
    blurred: Texture,
    half: DVec2,
    blur: bool,
}

impl GlassView {
    fn new(cx: &mut Cx, host: DrawPassId, time: Option<f32>) -> Self {
        let half_float = || TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true };
        Self {
            host,
            drawing: 0,
            opaque: crate::renderer::new_scene_pass(cx, "glass opaque", time),
            opaque_list: DrawList::new(cx),
            prefilter: crate::renderer::new_scene_pass(cx, "glass prefilter", time),
            prefilter_list: DrawList::new(cx),
            colour: Texture::new_with_format(cx, half_float()),
            depth: Texture::new_with_format(cx, TextureFormat::DepthD32Sampled { size: TextureSize::Auto, initial: true }),
            blurred: Texture::new_with_format(cx, half_float()),
            half: dvec2(1.0, 1.0),
            blur: false,
        }
    }

    fn withdraw(&self, cx: &mut Cx) {
        self.opaque.withdraw(cx);
        self.prefilter.withdraw(cx);
    }
}

#[derive(Default)]
pub(super) struct GlassState {
    /// The near rooms behind panes (renderer/portals.rs).
    pub(super) portals: super::portals::PortalState,
    views: Vec<GlassView>,
    prefilter: Option<Box<DrawGlassPrefilter>>,
    seed: Option<Box<DrawGlassSeed>>,
    /// Set while a split view records its glass: (sharp, blurred) backdrop.
    pub(super) backdrop: Option<(Texture, Texture)>,
    /// [`Renderer::prepare_glass_view`]: the view being prepared splits, so it
    /// attaches no reflection targets.
    pub(super) no_reflections: bool,
    /// Why a split pipeline cannot be made on this device.
    failure: Option<String>,
    /// A test device makes no pipelines: take them (and the float targets)
    /// as made.
    #[cfg(test)]
    pub(super) assume_ready: bool,
}

impl Renderer {
    /// Call before [`Self::ssr_available`] / [`Self::run_ssr`] with the world
    /// the view is about to draw: a view that splits for glass or water takes no post-pass
    /// reflections (its opaque world is drawn before the pass that would
    /// carry their attachments). A host that attaches them anyway keeps its
    /// reflections and draws glass blended. Returns whether the view requests a split.
    pub fn prepare_glass_view(&mut self, cx: &mut Cx, world: &World) -> bool {
        let pending = world.materials.iter().any(|m| matches!(&m.kind, MaterialKind::Pbr(p) if p.transmission > 0.0))
            && !world.items.is_empty();
        let glass = self.hdr_output && self.glass_targets(cx) && self.pbr_materials_enabled
            && (pending || self.static_models.iter().any(|(_, m)| m.has_glass()));
        let water = self.stage.mode == StageMode::Flat && self.hdr_output && self.glass_targets(cx)
            && super::water::reflective_water(world);
        self.glass.no_reflections = glass || water;
        self.glass.no_reflections
    }

    /// The split's child targets are half float plus sampled depth.
    fn glass_targets(&self, cx: &Cx) -> bool {
        #[cfg(test)]
        if self.glass.assume_ready {
            return true;
        }
        cx.gpu_info().float16_blend_targets
    }

    /// Why glass draws blended on this device although the view asked for the
    /// split: a picture to report, not to certify.
    pub fn glass_failure(&self) -> Option<&str> {
        self.glass.failure.as_deref()
    }

    /// Whether a model with a transmissive layer is in this draw's lists.
    fn draws_glass(&self) -> bool {
        if !self.static_models.iter().any(|(_, m)| m.has_glass()) {
            return false;
        }
        let glass: std::collections::HashSet<&str> = self.static_models.iter()
            .filter(|(_, m)| m.has_glass()).map(|(name, _)| name.as_str()).collect();
        self.placed_models.live().map(|(_, m)| m).chain(&self.world_attachments)
            .any(|instance| glass.contains(instance.model.as_str()))
    }

    /// Whether the current pass can be seeded from an opaque child: it owns a
    /// cleared half-float colour and sampled depth, keeps a 3D camera, and
    /// nothing has been drawn into it yet. Returns its size in pixels.
    fn glass_host(&self, cx: &mut Cx, host: DrawPassId) -> Option<DVec2> {
        let pass = &cx.passes[host];
        if matches!(pass.parent, CxDrawPassParent::Xr) || pass.dont_clear || !pass.keep_camera_matrix
            || pass.color_textures.len() != 1
            || !matches!(pass.clear_depth, DrawPassClearDepth::ClearWith(depth) if depth >= 1.0)
            || !matches!(pass.color_textures[0].clear_color, DrawPassClearColor::ClearWith(_))
            || pass.main_draw_list_id.is_some_and(|list| cx.draw_lists[list].draw_items.len() != 0)
        {
            return None;
        }
        let colour = pass.color_textures[0].texture.clone();
        let depth = pass.depth_texture.clone()?;
        let dpi = pass.dpi_factor?;
        if pass.holds_linear_light()
            || !matches!(colour.get_format(cx), TextureFormat::RenderRGBAf16 { .. })
            || !matches!(depth.get_format(cx), TextureFormat::DepthD32Sampled { .. })
        {
            return None;
        }
        let rect = cx.get_pass_rect(host, dpi)?;
        let (width, height) = Cx::pass_pixel_size(rect.size, dpi);
        (width >= 2 && height >= 2).then(|| dvec2(width as f64, height as f64))
    }

    /// The split for the view being drawn, its opaque pass and list begun, or
    /// `None` when the view draws as ever.
    pub(super) fn open_glass_view(&mut self, cx: &mut Cx3d, scene: bool, water: bool) -> Option<GlassView> {
        self.glass.backdrop = None;
        let host = cx.current_pass_id();
        let drawing = cx.drawing_id();
        // Release what no view has split for in a while.
        let mut at = 0;
        while at < self.glass.views.len() {
            if drawing.saturating_sub(self.glass.views[at].drawing) > VIEW_KEEP_DRAWINGS {
                self.glass.views.swap_remove(at).withdraw(cx.cx);
            } else {
                at += 1;
            }
        }
        if !scene {
            return None;
        }
        let held = self.glass.views.iter().position(|v| v.host == host);
        let supported = self.hdr_output && self.glass_targets(cx.cx) && self.stage.mode == StageMode::Flat;
        let glass = supported && self.pbr_materials_enabled && self.draws_glass();
        // A water-only view needs neither PBR nor a blur. The ordinary
        // host check preserves extra attachments such as reflections.
        let pixels = (supported && (water || glass)).then(|| self.glass_host(cx.cx, host)).flatten();
        // Before the first PBR pipeline the glass draws blended for a while.
        if pixels.is_some() && glass && !self.pbr_ready {
            let failed = self.pbr_draw.as_ref().and_then(|d| d.skinned.draw_vars.draw_shader_id)
                .is_some_and(|id| cx.cx.draw_shader_failed(id));
            self.items.fallback |= !failed;
        }
        let Some(pixels) = pixels.filter(|_| !glass || self.pbr_ready) else {
            if let Some(at) = held {
                self.glass.views.swap_remove(at).withdraw(cx.cx);
            }
            return None;
        };
        if self.glass.seed.is_none() || self.glass.prefilter.is_none() {
            // Held VM: draw blended this frame.
            let Some((prefilter, seed)) = cx.cx.try_with_vm(|vm| (
                Box::new(DrawGlassPrefilter::script_new_with_default(vm)),
                Box::new(DrawGlassSeed::script_new_with_default(vm)),
            )) else {
                self.items.fallback = true;
                return None;
            };
            self.glass.prefilter = Some(prefilter);
            self.glass.seed = Some(seed);
        }
        let mut view = match held {
            Some(at) => self.glass.views.swap_remove(at),
            None => GlassView::new(cx.cx, host, self.scene_time),
        };
        view.drawing = drawing;
        if glass {
            view.half = dvec2(((pixels.x + 1.0) * 0.5).floor(), ((pixels.y + 1.0) * 0.5).floor());
            view.prefilter.set_color_texture(cx.cx, &view.blurred, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)));
            view.prefilter.clear_depth_texture(cx.cx);
        } else if view.blur {
            view.prefilter.withdraw(cx.cx);
        }
        view.blur = glass;
        // Ask for both pipelines, so they are made while the fallback draws.
        if let Some(draw) = &mut self.glass.seed { draw.draw_super.draw_vars.ensure_compiled(cx.cx); }
        if let Some(draw) = self.glass.prefilter.as_mut().filter(|_| glass) { draw.draw_super.draw_vars.ensure_compiled(cx.cx); }
        let seed = self.glass.seed.as_ref().and_then(|d| d.draw_super.draw_vars.draw_shader_id);
        let prefilter = self.glass.prefilter.as_ref().filter(|_| glass).and_then(|d| d.draw_super.draw_vars.draw_shader_id);
        let seed_ready = seed.is_some_and(|id| cx.cx.draw_shader_ready_in(id, host));
        let prefilter_ready = !glass || prefilter.is_some_and(|id| cx.cx.draw_shader_ready_in(id, view.prefilter.draw_pass_id()));
        #[cfg(test)]
        let (seed_ready, prefilter_ready) = (seed_ready || self.glass.assume_ready, prefilter_ready || self.glass.assume_ready);
        if !seed_ready || !prefilter_ready {
            // A pipeline that failed leaves the glass blended for good: say so
            // once and do not wait for it. Otherwise the picture is short of
            // whole and a later draw replaces it.
            let failure = seed.and_then(|id| cx.cx.draw_shader_failure_in(id, host))
                .or_else(|| prefilter.and_then(|id| cx.cx.draw_shader_failure_in(id, view.prefilter.draw_pass_id())));
            match failure {
                Some(failure) if self.glass.failure.is_none() => {
                    log!("glass: pipeline failed, transmissive layers draw blended: {failure}");
                    self.glass.failure = Some(failure.to_string());
                }
                Some(_) => {}
                None => self.items.fallback = true,
            }
            self.glass.views.push(view);
            return None;
        }
        self.glass.failure = None;

        let (clear_colour, clear_depth, camera_view, camera_projection, time) = {
            let pass = &cx.cx.passes[host];
            (pass.color_textures[0].clear_color.clone(), pass.clear_depth.clone(),
                pass.pass_uniforms.camera_view, pass.pass_uniforms.camera_projection, pass.own_time)
        };
        // What the host pass waits for, the opaque pass waits for: shadow
        // maps, caches and other views sampled by the opaque world.
        let own = [view.opaque.draw_pass_id(), view.prefilter.draw_pass_id()];
        view.opaque.set_pass_parent(cx.cx, host);
        view.opaque.set_color_texture(cx.cx, &view.colour, clear_colour);
        view.opaque.set_depth_texture(cx.cx, &view.depth, clear_depth);
        view.opaque.set_camera(cx.cx, camera_view, camera_projection);
        view.opaque.set_keep_camera_matrix(cx.cx, true);
        view.opaque.set_own_time(cx.cx, time);
        cx.cx.begin_pass(&view.opaque, None);
        view.opaque_list.begin_always(cx.cx);
        for id in cx.cx.passes.id_iter() {
            if !own.contains(&id) && matches!(cx.cx.passes[id].parent, CxDrawPassParent::DrawPass(p) if p == host) {
                cx.cx.read_pass_id(id);
            }
        }
        // Set before the opaque walk, which holds the transmissive layers
        // back by it. Nothing samples these until the replay, after both
        // child passes have closed.
        self.glass.backdrop = glass.then(|| (view.colour.clone(), view.blurred.clone()));
        Some(view)
    }

    /// Close the opaque pass and record the half-size blur of its colour.
    pub(super) fn close_glass_opaque(&mut self, cx: &mut Cx3d, view: &mut GlassView) {
        view.opaque_list.end(cx.cx);
        cx.cx.end_pass(&view.opaque);
        if !view.blur { return; }
        let Some(draw) = self.glass.prefilter.as_mut() else { return };
        view.prefilter.set_pass_parent(cx.cx, view.host);
        cx.cx.begin_pass(&view.prefilter, Some(1.0));
        view.prefilter.set_size(cx.cx, view.half);
        view.prefilter_list.begin_always(cx.cx);
        cx.cx.read_pass(&view.opaque);
        draw.draw_super.draw_vars.set_texture(0, &view.colour);
        if draw.draw_super.draw_vars.can_instance() {
            cx.cx.add_instance(&mut draw.draw_super.draw_vars);
        }
        view.prefilter_list.end(cx.cx);
        cx.cx.end_pass(&view.prefilter);
    }

    /// First in the host's scene list: copy the opaque colour and depth, the
    /// backdrop the transmissive layers then sample.
    pub(super) fn seed_glass(&mut self, cx: &mut Cx3d, view: &GlassView, water: Option<&WaterView>, eye: Vec3f, sky: Vec3f) {
        let origin = self.render_origin_for(eye);
        let Some(draw) = self.glass.seed.as_mut() else { return };
        cx.cx.read_pass(&view.opaque);
        if view.blur { cx.cx.read_pass(&view.prefilter); }
        let dv = &mut draw.draw_super.draw_vars;
        dv.set_texture(0, &view.colour);
        dv.set_texture(1, &view.depth);
        let river = &self.water.sierra;
        let bounds = |v: &WaterSurface| {
            if v.unbounded { return [-1.0e6, -1.0e6, 1.0e6, 1.0e6]; }
            river.bounds(v).map_or([v.min.x, v.min.z, v.max.x, v.max.z], |(rect, _)| rect)
        };
        // One closest sheet per view, like the fallback water column.
        // Imported meshes need not have a horizontal waterline.
        let shore = water.and_then(|w| w.volumes.iter().filter(|v| v.draw_sheet && v.mesh.is_none() && v.look.glow == [0.0; 3])
            .min_by_key(|v| {
                let r = bounds(v);
                let dx = eye.x - eye.x.clamp(r[0], r[2]);
                let dz = eye.z - eye.z.clamp(r[1], r[3]);
                (v.unbounded, (dx * dx + dz * dz).to_bits())
            }));
        let mut ctl = [0.0; 4];
        let mut field = &view.colour;
        if let Some(volume) = shore {
            let pass = &cx.cx.passes[view.host].pass_uniforms;
            let clip = Mat4f::mul(&pass.camera_projection, &pass.camera_view);
            crate::volume_fog::VolumeFogCamera::from_clip(clip).bind(cx.cx, dv);
            let mut r = bounds(volume);
            r[0] -= origin.x;
            r[1] -= origin.z;
            r[2] -= origin.x;
            r[3] -= origin.z;
            ctl = [1.0, volume.level() - origin.y, 0.0, 0.0];
            if let Some(tex) = river.field(volume) {
                field = tex;
                ctl = [2.0, origin.y, 1.0 / (r[2] - r[0]), 0.5 / (r[3] - r[1])];
            }
            dv.set_uniform(cx.cx, id!(shore_rect), &r);
            dv.set_uniform(cx.cx, id!(shore_sky), &[sky.x, sky.y, sky.z]);
        }
        dv.set_texture(2, field);
        dv.set_uniform(cx.cx, id!(shore_ctl), &ctl);
        if dv.can_instance() { cx.cx.add_instance(dv); }
    }

    pub(super) fn close_glass_view(&mut self, view: GlassView) {
        self.glass.backdrop = None;
        self.glass.views.push(view);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::model::tests::{rooms_and_door_glb, Door};
    use makepad_draw::makepad_platform::makepad_script::script_eval;

    #[test]
    fn a_view_with_glass_splits_into_opaque_blur_and_seeded_host_passes() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw } });
            vm.heap_mut().new_module(id!(widgets));
            crate::script_mod(vm);
        });
        let mut model = StaticModel::parse_glb(&rooms_and_door_glb(Door::Animated)).unwrap();
        model.pbr.transmission = 0.9;
        for layer in &mut model.draw_layers {
            layer.pbr.transmission = 0.9;
        }
        model.prelit = false;
        let mut renderer = Renderer::default();
        renderer.set_hdr_output(true);
        renderer.glass.assume_ready = true;
        let prepared = PreparedStaticPreview::prepare(model).unwrap();
        let uploaded = renderer.upload_static_preview(&mut cx, prepared);
        renderer.install_uploaded_static("map", uploaded);
        let glass_room = vec![ModelInstance::on_body_authored("map".into(), 1.0, Vec3f::default(), &Mat4f::identity())];
        renderer.set_models(glass_room);

        let size = dvec2(64.0, 48.0);
        let host = DrawPass::new(&mut cx);
        host.set_size(&mut cx, size);
        let colour = Texture::new_with_format(&mut cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true });
        let depth = Texture::new_with_format(&mut cx, TextureFormat::DepthD32Sampled { size: TextureSize::Auto, initial: true });
        host.add_color_texture(&mut cx, &colour, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 1.0)));
        host.set_depth_texture(&mut cx, &depth, DrawPassClearDepth::ClearWith(1.0));
        host.set_keep_camera_matrix(&mut cx, true);
        let mut scene_list = DrawList::new(&mut cx);
        let mut sky = cx.with_vm(|vm| DrawSceneSky::script_new_with_default(vm));
        let mut draws = SceneDraws {
            sky: &mut sky, sky_analytic: None, cube: None, alpha: None, terrain: None,
            shadow: None, firework: None, flare: None, shadow_sdf: None, water: None,
            screen: None, screen_instances: &[], view_model: None,
        };
        let world = World::default();
        let state = SceneState3D { projection: Mat4f::perspective(70.0, 1.33, 0.1, 200.0), ..Default::default() };
        assert!(renderer.prepare_glass_view(&mut cx, &world));

        let event = DrawEvent::default();
        for frame in 0..2 {
            // The model lane sets this from its pipeline, which never comes here.
            renderer.pbr_ready = true;
            let mut draw = CxDraw::new(&mut cx, &event);
            draw.begin_pass(&host, Some(1.0));
            renderer.draw_scene(&mut Cx3d::new(&mut draw), &mut scene_list, &mut draws, &world, state);
            draw.end_pass(&host);
            drop(draw);
            let [view] = renderer.glass.views.as_slice() else { panic!("frame {frame}: one split view") };
            assert_eq!(view.host, host.draw_pass_id());
            assert_eq!(view.half, dvec2(32.0, 24.0));
            for pass in [&view.opaque, &view.prefilter] {
                assert!(matches!(cx.passes[pass.draw_pass_id()].parent, CxDrawPassParent::DrawPass(p) if p == host.draw_pass_id()));
            }
            // No pass attaches a texture it samples.
            let targets = [&view.colour, &view.depth, &view.blurred, &colour, &depth].map(Texture::texture_id);
            for (i, a) in targets.iter().enumerate() {
                assert!(!targets[i + 1..].contains(a));
            }
        }

        renderer.set_models(Vec::new());
        renderer.pbr_ready = true;
        let mut draw = CxDraw::new(&mut cx, &event);
        draw.begin_pass(&host, Some(1.0));
        renderer.draw_scene(&mut Cx3d::new(&mut draw), &mut scene_list, &mut draws, &world, state);
        draw.end_pass(&host);
        assert!(renderer.glass.views.is_empty(), "a view without glass holds no split targets");
        drop(draw);

        renderer.static_models.clear();
        // A refracting surface alone needs just the sharp colour and
        // sampled depth. It can split even before any PBR pipeline exists.
        renderer.pbr_ready = false;
        let mut world = world;
        let volume = super::super::water_tests::sierra_volume(None, Default::default());
        world.water = Some(std::sync::Arc::new(WaterView { volumes: vec![volume], ..Default::default() }));
        let mut water = cx.with_vm(|vm| DrawSceneWater::script_new_with_default(vm));
        water.draw_vars.ensure_compiled(&mut cx);
        let shader = water.draw_vars.draw_shader_id.expect("water shader");
        draws.water = Some(&mut water);
        for sierra in [true, false] {
            if !sierra {
                let v = &mut std::sync::Arc::make_mut(world.water.as_mut().unwrap()).volumes[0];
                v.sierra = None;
                v.waves.clear();
            }
            assert!(renderer.prepare_glass_view(&mut cx, &world));
            assert!(renderer.glass.no_reflections, "water needs the single-colour host");
            let mut draw = CxDraw::new(&mut cx, &event);
            draw.begin_pass(&host, Some(1.0));
            renderer.draw_scene(&mut Cx3d::new(&mut draw), &mut scene_list, &mut draws, &world, state);
            draw.end_pass(&host);
            let [view] = renderer.glass.views.as_slice() else { panic!("one opaque copy for refracting water") };
            assert!(!view.blur);
            assert!(draw.passes[view.prefilter.draw_pass_id()].main_draw_list_id.is_none());
            let items = &draw.draw_lists[scene_list.id()].draw_items;
            let surface = (0..items.len()).filter_map(|i| items[i].draw_call())
                .find(|call| call.draw_shader_id == shader).expect("water in the seeded host");
            for texture in [&view.colour, &view.depth] {
                assert!(surface.texture_slots.iter().flatten().any(|t| t.texture_id() == texture.texture_id()));
            }
            for texture in [&colour, &depth, &view.blurred] {
                assert!(surface.texture_slots.iter().flatten().all(|t| t.texture_id() != texture.texture_id()));
            }
            assert_eq!(renderer.clustered.uw, [[0.0; 4]; 3], "only the surface absorbs the captured bed");
            let slots = &draw.draw_shaders[shader.index].mapping.textures;
            for (name, tex) in [(id!(sierra_opaque), &view.colour), (id!(sierra_depth), &view.depth)] {
                let at = slots.iter().position(|t| t.id == name).unwrap();
                assert_eq!(surface.texture_slots[at].as_ref().unwrap().texture_id(), tex.texture_id());
            }
        }
        let v = &mut std::sync::Arc::make_mut(world.water.as_mut().unwrap()).volumes[0];
        v.draw_sheet = false;
        assert!(!renderer.prepare_glass_view(&mut cx, &world), "simulation alone needs no copy");
    }

    /// The replay in the host's pass: glass writes depth over the seeded
    /// world, an authored blend does not, and nothing in the opaque child
    /// draws it or samples the child's own targets.
    #[test]
    fn transmissive_layers_replay_after_the_seed_and_only_authored_blend_skips_depth() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut skinned = cx.with_vm(|vm| {
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw } });
            vm.heap_mut().new_module(id!(widgets));
            crate::script_mod(vm);
            DrawSceneSkinned::script_new_with_default(vm)
        });
        let mut model = StaticModel::parse_glb(&rooms_and_door_glb(Door::Animated)).unwrap();
        model.pbr.transmission = 0.9;
        model.prelit = false;
        for part in &mut model.anim_parts {
            for layer in &mut part.layers {
                layer.pbr.transmission = 0.9;
                layer.pbr.surface = Some(crate::material_surface::MaterialSurface {
                    alpha_mode: 2,
                    base_alpha: 0.5,
                    ..Default::default()
                }.into());
            }
        }
        let mut renderer = Renderer::default();
        renderer.set_hdr_output(true);
        renderer.glass.assume_ready = true;
        let uploaded = renderer.upload_static_preview(&mut cx, PreparedStaticPreview::prepare(model).unwrap());
        let body = uploaded.geometry.geometry_id();
        let door = uploaded.anim_parts[0].draws[0].0.geometry_id();
        renderer.install_uploaded_static("map", uploaded);
        renderer.set_models(vec![ModelInstance::on_body_authored("map".into(), 1.0, Vec3f::default(), &Mat4f::identity())]);

        let size = dvec2(64.0, 48.0);
        let host = DrawPass::new(&mut cx);
        host.set_size(&mut cx, size);
        let colour = Texture::new_with_format(&mut cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true });
        let depth = Texture::new_with_format(&mut cx, TextureFormat::DepthD32Sampled { size: TextureSize::Auto, initial: true });
        host.add_color_texture(&mut cx, &colour, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 1.0)));
        host.set_depth_texture(&mut cx, &depth, DrawPassClearDepth::ClearWith(1.0));
        host.set_keep_camera_matrix(&mut cx, true);
        let mut scene_list = DrawList::new(&mut cx);
        let mut sky = cx.with_vm(|vm| DrawSceneSky::script_new_with_default(vm));
        let mut draws = SceneDraws {
            sky: &mut sky, sky_analytic: None, cube: None, alpha: None, terrain: None,
            shadow: None, firework: None, flare: None, shadow_sdf: None, water: None,
            screen: None, screen_instances: &[], view_model: None,
        };
        let world = World::default();
        let eye = vec3f(6.0, 2.0, 12.0);
        let state = SceneState3D {
            view: Mat4f::look_at(eye, vec3f(6.0, 2.0, 0.0), vec3f(0.0, 1.0, 0.0)),
            projection: Mat4f::perspective(70.0, 1.33, 0.1, 200.0),
            camera_pos: eye,
            ..Default::default()
        };
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        draw.begin_pass(&host, Some(1.0));
        // The previous draw's PBR answer is what opens the split.
        renderer.pbr_ready = true;
        renderer.draw_scene_full(&mut Cx3d::new(&mut draw), &mut scene_list, &mut draws, &world, state, None, Some(&mut skinned));
        draw.end_pass(&host);

        let [view] = renderer.glass.views.as_slice() else { panic!("one split view") };
        let calls = |list: DrawListId| {
            let items = &draw.draw_lists[list].draw_items;
            (0..items.len()).filter_map(|i| items[i].draw_call()).collect::<Vec<_>>()
        };
        let child = calls(view.opaque_list.id());
        let targets = [view.colour.texture_id(), view.blurred.texture_id()];
        for call in &child {
            assert!(call.geometry_id != Some(body) && call.geometry_id != Some(door), "glass is held back");
            assert!(call.texture_slots.iter().flatten().all(|t| !targets.contains(&t.texture_id())));
        }
        let host_calls = calls(scene_list.id());
        let replay = |geometry| {
            let call = host_calls.iter().find(|call| call.geometry_id == Some(geometry)).expect("replayed");
            assert!(call.texture_slots.iter().flatten().any(|t| t.texture_id() == targets[0]), "samples the backdrop");
            (call.options.depth_write, call.options.alpha_blend)
        };
        assert_eq!(replay(body), (true, false));
        assert_eq!(replay(door), (false, true));
    }

    /// The sky shades only what the opaque world leaves empty, so it is recorded after the
    /// world's models (and ahead of the glass split, which copies the opaque world and the sky).
    #[test]
    fn the_sky_is_drawn_after_the_opaque_world() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut skinned = cx.with_vm(|vm| {
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw } });
            vm.heap_mut().new_module(id!(widgets));
            crate::script_mod(vm);
            DrawSceneSkinned::script_new_with_default(vm)
        });
        let mut model = StaticModel::parse_glb(&rooms_and_door_glb(Door::Animated)).unwrap();
        model.prelit = false;
        let mut renderer = Renderer::default();
        renderer.set_hdr_output(true);
        let uploaded = renderer.upload_static_preview(&mut cx, PreparedStaticPreview::prepare(model).unwrap());
        let body = uploaded.geometry.geometry_id();
        renderer.install_uploaded_static("map", uploaded);
        renderer.set_models(vec![ModelInstance::on_body_authored("map".into(), 1.0, Vec3f::default(), &Mat4f::identity())]);

        let host = DrawPass::new(&mut cx);
        host.set_size(&mut cx, dvec2(64.0, 48.0));
        let colour = Texture::new_with_format(&mut cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true });
        let depth = Texture::new_with_format(&mut cx, TextureFormat::DepthD32Sampled { size: TextureSize::Auto, initial: true });
        host.add_color_texture(&mut cx, &colour, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 1.0)));
        host.set_depth_texture(&mut cx, &depth, DrawPassClearDepth::ClearWith(1.0));
        host.set_keep_camera_matrix(&mut cx, true);
        let mut scene_list = DrawList::new(&mut cx);
        let mut sky = cx.with_vm(|vm| DrawSceneSky::script_new_with_default(vm));
        sky.cube.draw_vars.ensure_compiled(&mut cx);
        let sky_shader = sky.cube.draw_vars.draw_shader_id.expect("sky shader");
        let mut draws = SceneDraws {
            sky: &mut sky, sky_analytic: None, cube: None, alpha: None, terrain: None,
            shadow: None, firework: None, flare: None, shadow_sdf: None, water: None,
            screen: None, screen_instances: &[], view_model: None,
        };
        let mut world = World::default();
        world.sky = Some(Default::default());
        let eye = vec3f(6.0, 2.0, 12.0);
        let state = SceneState3D {
            view: Mat4f::look_at(eye, vec3f(6.0, 2.0, 0.0), vec3f(0.0, 1.0, 0.0)),
            projection: Mat4f::perspective(70.0, 1.33, 0.1, 200.0),
            camera_pos: eye,
            ..Default::default()
        };
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        draw.begin_pass(&host, Some(1.0));
        renderer.pbr_ready = true;
        let stats = renderer.draw_scene_full(&mut Cx3d::new(&mut draw), &mut scene_list, &mut draws, &world, state, None, Some(&mut skinned));
        draw.end_pass(&host);
        assert!(stats.sky_drawn);
        let items = &draw.draw_lists[scene_list.id()].draw_items;
        let calls = (0..items.len()).filter_map(|i| items[i].draw_call()).collect::<Vec<_>>();
        let at = |found: &dyn Fn(&CxDrawCall) -> bool| calls.iter().position(|call| found(call));
        let model_at = at(&|call| call.geometry_id == Some(body)).expect("the opaque model is drawn");
        let sky_at = at(&|call| call.draw_shader_id == sky_shader).expect("the sky is drawn");
        assert!(model_at < sky_at, "model {model_at}, sky {sky_at}");
        assert!(!calls[sky_at].options.depth_write, "the sky never writes depth");
    }
}
