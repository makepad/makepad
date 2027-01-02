//! The near rooms behind glass (portals/mod.rs), traced after the scene.
//!
//! The host announces the scene pass before drawing it ([`Renderer::run_portals`]). The
//! scene then leaves out the room pictures of the panes this pass will fill, and
//! [`Renderer::run_post`] records two children under the scene: the glazed meshes again
//! at half resolution, a ray into the room behind each pixel the scene shows, and the
//! same meshes once more over the scene itself, adding that light through the glass.
//! Reflections, fog and the temporal resolve then read a scene with its rooms in it;
//! the resolve also takes the rooms' depth, so what is inside moves as what is inside.
//!
//! Cost: with no glazed copy near enough in view, no pass at all.

use super::*;
use super::frame_util::Frustum;
use super::realm::CopyView;
use crate::portals::shader::{DrawPortalApply, DrawPortalTrace, TRACED_FROM};
use crate::portals::{Glazing, RoomTexture, LEAST_PANE};

struct PendingPortals {
    scene: DrawPassId,
    depth: Texture,
}

/// What the scene draw leaves for the passes.
struct PortalView {
    origin: Vec3f,
    eye: Vec3f,
    sun: SunLight,
    fog: (Vec3f, f32),
    /// `ClusteredLighting`'s: lin_ctl, fog_ctl, fog_eye, fog_sun, fog_glow.
    air: [[f32; 4]; 5],
}

/// A mesh with rooms behind it.
struct Pane {
    geometry: GeometryId,
    transform: Mat4f,
    glazing: Glazing,
    params: Vec4f,
    rooms: RoomTexture,
}

struct PortalStage { pass: DrawPass, list: DrawList }

struct PortalPasses {
    trace: PortalStage,
    apply: PortalStage,
    draw_trace: Box<DrawPortalTrace>,
    draw_apply: Box<DrawPortalApply>,
    /// Half the scene's size: the rooms' light and view depth.
    traced: Texture,
    /// The scene's size: the device depth of what is seen through a pane, 0 elsewhere.
    depth: Texture,
}

#[derive(Default)]
pub(super) struct PortalState {
    pending: Option<PendingPortals>,
    /// The scene draw at hand leaves its near rooms to the passes.
    near: bool,
    view: Option<PortalView>,
    panes: Vec<Pane>,
    passes: Option<PortalPasses>,
    scene_time: Option<f32>,
    /// GPU ms of both passes (a frame or two behind).
    pub(super) gpu_ms: f64,
}

/// Where a copy's room grid starts, and its x axis in the world's x and z.
fn grid_of(transform: &Mat4f) -> ([f32; 3], [f32; 2]) {
    let v = &transform.v;
    let length = v[0].hypot(v[2]);
    ([v[12], v[13], v[14]], if length > 1e-6 { [v[0] / length, v[2] / length] } else { [1.0, 0.0] })
}

impl PortalPasses {
    fn new(cx: &mut Cx, time: Option<f32>) -> Option<Self> {
        let (draw_trace, draw_apply) = cx.try_with_vm(|vm| (
            Box::new(DrawPortalTrace::script_new_with_default(vm)), Box::new(DrawPortalApply::script_new_with_default(vm)),
        ))?;
        let timed = std::env::var_os("TMP_POST_TIMING").is_some();
        let stage = |cx: &mut Cx, name: &str| {
            let pass = new_scene_pass(cx, name, time);
            pass.set_gpu_timing_enabled(cx, timed);
            PortalStage { pass, list: DrawList::new(cx) }
        };
        Some(Self {
            trace: stage(cx, "room trace"), apply: stage(cx, "room apply"), draw_trace, draw_apply,
            traced: Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true }),
            depth: Texture::new_with_format(cx, TextureFormat::RenderRf32 { size: TextureSize::Auto, initial: true }),
        })
    }

    /// Set both passes' targets over `scene`. True once their pipelines are there.
    fn target(&mut self, cx: &mut Cx, scene: &Texture) -> bool {
        let nothing = vec4(0.0, 0.0, 0.0, 0.0);
        for stage in [&self.trace, &self.apply] {
            stage.pass.clear_color_textures(cx);
            stage.pass.clear_depth_texture(cx);
        }
        self.trace.pass.add_color_texture(cx, &self.traced, DrawPassClearColor::ClearWith(nothing));
        // The scene is in its target already.
        self.apply.pass.add_color_texture(cx, scene, DrawPassClearColor::InitWith(nothing));
        self.apply.pass.add_color_texture(cx, &self.depth, DrawPassClearColor::ClearWith(nothing));
        let mut ready = true;
        for (vars, stage) in [(&mut self.draw_trace.draw_vars, &self.trace), (&mut self.draw_apply.draw_vars, &self.apply)] {
            vars.ensure_compiled(cx);
            ready &= vars.draw_shader_id.is_some_and(|id| cx.draw_shader_ready_in(id, stage.pass.draw_pass_id()));
        }
        ready
    }

    fn withdraw(&self, cx: &mut Cx) {
        for stage in [&self.trace, &self.apply] { stage.pass.withdraw(cx); }
    }
}

impl PortalState {
    pub(super) fn set_scene_time(&mut self, cx: &mut Cx, time: Option<f32>) {
        self.scene_time = time;
        if let Some(p) = &self.passes {
            for stage in [&p.trace, &p.apply] { stage.pass.set_own_time(cx, time); }
        }
    }

    /// Forget the frame at hand.
    pub(super) fn reset(&mut self) {
        self.pending = None;
        self.view = None;
        self.near = false;
        self.panes.clear();
    }

    /// What a glazed material's draw of one copy reads. `body`: a layer the passes draw too.
    pub(super) fn place(&self, cx: &Cx, vars: &mut DrawVars, transform: &Mat4f, body: bool) {
        let (at, turn) = grid_of(transform);
        vars.set_uniform(cx, id!(glaze_place), &[at[0], at[1], at[2], if self.near && body { 1.0 } else { 0.0 }]);
        vars.set_uniform(cx, id!(glaze_turn), &turn);
    }

    /// The depth of what is seen through this frame's panes, once they are drawn.
    pub(super) fn depth(&self) -> Option<&Texture> {
        self.passes.as_ref().filter(|_| !self.panes.is_empty()).map(|p| &p.depth)
    }
}

impl Renderer {
    /// Before drawing the scene into `scene_pass`: trace the rooms behind its near glass,
    /// reading `depth`, the pass's sampled depth. The host then calls [`Self::run_post`],
    /// which records the passes. Does nothing where the tier or the device does not trace.
    pub fn run_portals(&mut self, cx: &mut Cx2d, scene_pass: &DrawPass, depth: &Texture) {
        self.glass.portals.reset();
        let wanted = self.fx.budget.tier.traced_rooms && self.hdr_output && cx.gpu_info().float_color_targets
            && matches!(depth.get_format(cx.cx), TextureFormat::DepthD32Sampled { .. })
            && self.custom_draws.values().any(|m| m.glazing.is_some() && m.rooms.is_some());
        let scene = scene_pass.draw_pass_id();
        let target = cx.passes[scene].color_textures.first().map(|t| t.texture.clone())
            .filter(|t| matches!(t.get_format(cx.cx), TextureFormat::RenderRGBAf16 { .. }));
        let Some(target) = target.filter(|_| wanted) else { return self.skip_portals(cx.cx) };
        if self.glass.portals.passes.is_none() { self.glass.portals.passes = PortalPasses::new(cx.cx, self.glass.portals.scene_time); }
        if self.glass.portals.passes.as_mut().is_some_and(|p| p.target(cx.cx, &target)) {
            self.glass.portals.pending = Some(PendingPortals { scene, depth: depth.clone() });
        }
    }

    pub fn skip_portals(&mut self, cx: &mut Cx) {
        self.glass.portals.reset();
        self.glass.portals.gpu_ms = 0.0;
        if let Some(p) = &self.glass.portals.passes { p.withdraw(cx); }
    }

    /// How many glazed meshes the last scene draw left to the portal passes.
    pub fn portal_panes(&self) -> usize { self.glass.portals.panes.len() }

    /// List the glazed meshes this scene draw shows near enough to trace. Called once the
    /// frame knows which materials draw.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn collect_portals(
        &mut self, pass: DrawPassId, instances: CopyView<'_>, camera: Vec3f, eye: Vec3f, lod_scale: f32,
        focal_px: f32, frustum: Option<&Frustum>, sun: &SunLight, fog: (Vec3f, f32), staged: bool,
    ) {
        self.glass.portals.near = !staged && self.glass.portals.pending.as_ref().is_some_and(|p| p.scene == pass);
        if !self.glass.portals.near { return; }
        let c = &self.clustered;
        self.glass.portals.view = Some(PortalView {
            origin: self.render_origin_for(camera), eye: camera, sun: *sun, fog,
            air: [c.lin_ctl, c.fog_ctl, c.fog_eye, c.fog_sun, c.fog_glow],
        });
        let glazed = |name: &str| {
            let m = self.custom_draws.get(name).filter(|m| m.lane_ready)?;
            Some((m.glazing?, m.rooms.as_ref()?))
        };
        let mut panes = std::mem::take(&mut self.glass.portals.panes);
        panes.clear();
        for (_, inst) in instances.live() {
            if !inst.has_custom() || !inst.material_names().any(|name| glazed(name).is_some()) { continue; }
            let Some(root) = self.static_models.iter().find(|(name, _)| *name == inst.model).map(|(_, m)| m) else { continue };
            if frustum.is_some_and(|f| !f.intersects_obb(root.min, root.max, &inst.transform)) { continue; }
            let p = inst.transform.invert().transform_vec4(vec4(eye.x, eye.y, eye.z, 1.0));
            let near = vec4(p.x.clamp(root.min.x, root.max.x), p.y.clamp(root.min.y, root.max.y), p.z.clamp(root.min.z, root.max.z), 1.0);
            let near = inst.transform.transform_vec4(near);
            let away = (vec3f(near.x, near.y, near.z) - eye).length();
            let distance = crate::asset_lod::instance_distance(&inst.transform, eye) * lod_scale;
            let level = root.lods.partition_point(|(threshold, _)| *threshold <= distance);
            let model = if level == 0 { root } else { &root.lods[level - 1].1 };
            let main = (model.triangles > 0).then(|| (model.geometry.geometry_id(), &model.material));
            for (geometry, layer) in main.into_iter().chain(model.extra_draws.iter().map(|d| (d.0.geometry_id(), &d.4))) {
                if layer.traced_required.is_some() || layer.is_impostor() { continue; }
                let Some(material) = inst.material_of(layer.name.as_ref()) else { continue };
                let Some((glazing, rooms)) = glazed(&material.name) else { continue };
                if away * TRACED_FROM as f32 > glazing.side.min(glazing.storey) * focal_px { continue; }
                panes.push(Pane { geometry, transform: inst.transform, glazing, params: material.params, rooms: rooms.clone() });
            }
        }
        self.glass.portals.panes = panes;
    }

    /// Record the passes over `scene`, under `parent`. The one the scene pass goes under,
    /// None with no room to draw.
    pub(super) fn record_portals(&mut self, cx: &mut Cx2d, parent: DrawPassId) -> Option<DrawPassId> {
        let pending = self.glass.portals.pending.take();
        let state = &mut self.glass.portals;
        state.near = false;
        let passes = state.passes.as_mut()?;
        let (Some(pending), Some(view), false) = (pending, state.view.take(), state.panes.is_empty()) else {
            passes.withdraw(cx.cx);
            state.gpu_ms = 0.0;
            return None;
        };
        let scene = &cx.cx.passes[pending.scene];
        let projection = scene.pass_uniforms.camera_projection;
        let clip = Mat4f::mul(&projection, &scene.pass_uniforms.camera_view);
        let dpi = match scene.dpi_factor {
            Some(dpi) => dpi,
            None => cx.cx.get_delegated_dpi_factor(pending.scene),
        };
        let (width, height) = cx.cx.get_pass_rect(pending.scene, dpi).map_or((0, 0), |r| Cx::pass_pixel_size(r.size, dpi));
        if width == 0 || height == 0 { return None; }
        let full = dvec2(width as f64, height as f64);
        let half = dvec2(width.div_ceil(2) as f64, height.div_ceil(2) as f64);
        // Clip w is the view depth up to the projection's own sign: d = p10 / p11 + p14 / w.
        let depth = [-projection.v[10] / projection.v[11], projection.v[14]];
        let PortalPasses { trace, apply, draw_trace, draw_apply, traced, .. } = passes;
        draw_trace.draw_vars.set_texture(0, &pending.depth);
        draw_apply.draw_vars.set_texture(0, &pending.depth);
        draw_apply.draw_vars.set_texture(1, traced);
        for (vars, scale) in [(&mut draw_trace.draw_vars, full.x / half.x), (&mut draw_apply.draw_vars, 1.0)] {
            vars.set_uniform(cx.cx, id!(u_clip), &clip.v);
            vars.set_uniform(cx.cx, id!(u_origin), &[view.origin.x, view.origin.y, view.origin.z]);
            vars.set_uniform(cx.cx, id!(u_eye), &[view.eye.x, view.eye.y, view.eye.z]);
            vars.set_uniform(cx.cx, id!(u_view), &[depth[0], depth[1], scale as f32, 0.0]);
            view.sun.write_uniforms(cx.cx, vars);
        }
        for (name, value) in [id!(lin_ctl), id!(fog_ctl), id!(fog_eye), id!(fog_sun), id!(fog_glow)].into_iter().zip(&view.air) {
            draw_apply.draw_vars.set_uniform(cx.cx, name, value);
        }
        let (color, density) = view.fog;
        draw_apply.draw_vars.set_uniform(cx.cx, id!(fog_color), &[color.x, color.y, color.z]);
        draw_apply.draw_vars.set_uniform(cx.cx, id!(fog_density), &[density]);

        let first = trace.pass.draw_pass_id();
        apply.pass.set_pass_parent(cx.cx, parent);
        trace.pass.set_pass_parent(cx.cx, apply.pass.draw_pass_id());
        let panes = &state.panes;
        trace.record(cx, half, |cx| for pane in panes {
            draw_trace.transform = pane.transform;
            pane.bind(cx.cx, &mut draw_trace.draw_vars);
            pane.rooms.bind(cx.cx, &mut draw_trace.draw_vars, 1);
            if draw_trace.draw_vars.can_instance() { cx.add_instance(&mut draw_trace.draw_vars); }
        });
        apply.record(cx, full, |cx| for pane in panes {
            draw_apply.transform = pane.transform;
            pane.bind(cx.cx, &mut draw_apply.draw_vars);
            if draw_apply.draw_vars.can_instance() { cx.add_instance(&mut draw_apply.draw_vars); }
        });
        let ms = |stage: &PortalStage, cx: &Cx| stage.pass.gpu_times_ms(cx).last();
        if let (Some(trace), Some(apply)) = (ms(trace, cx.cx), ms(apply, cx.cx)) { state.gpu_ms = trace + apply; }
        Some(first)
    }
}

impl Pane {
    fn bind(&self, cx: &Cx, vars: &mut DrawVars) {
        let (at, turn) = grid_of(&self.transform);
        vars.set_uniform(cx, id!(glaze_place), &[at[0], at[1], at[2], 1.0]);
        vars.set_uniform(cx, id!(glaze_turn), &turn);
        vars.set_uniform(cx, id!(u_pane), &[self.params.x.max(LEAST_PANE), self.params.y, self.params.z, self.params.w]);
        vars.set_uniform(cx, id!(u_room), &self.glazing.room());
        vars.set_uniform(cx, id!(u_glass), &self.glazing.glass());
        vars.set_uniform(cx, id!(u_wear), &self.glazing.wear());
        vars.geometry_id = Some(self.geometry);
    }
}

impl PortalStage {
    fn record(&mut self, cx: &mut Cx2d, size: DVec2, draw: impl FnOnce(&mut Cx2d)) {
        self.pass.set_size(cx.cx, size);
        cx.begin_pass(&self.pass, Some(1.0));
        self.pass.set_size(cx.cx, size);
        self.list.begin_always(cx);
        draw(cx);
        self.list.end(cx);
        cx.end_pass(&self.pass);
    }
}
