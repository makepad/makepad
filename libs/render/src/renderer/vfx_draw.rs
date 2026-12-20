//! Particles, smoke clouds and VFX decals: the host API and both draw paths
//! (the scene's late layer, or the separate soft pass) — see vfx/mod.rs.

use super::*;
use crate::particles::{particle_sheet, ParticleSystem};
use crate::smoke::DrawSceneSmoke;
use crate::vfx::{
    effects_bounds, record_radius, shockwave_on_screen, vfx_ctl, DrawSceneVfx, DrawSceneVfxDecal, VfxFrame, VfxLight,
    VfxLocalLights,
};

impl Renderer {
    /// Copy this frame's effects for a secondary camera before the live VFX
    /// pass consumes its records. Passes and camera state remain independent.
    pub fn mirror_frame_effects_from(&mut self, live: &Self) {
        self.vfx.records.clone_from(&live.vfx.records);
        self.vfx.decals.clone_from(&live.vfx.decals);
        self.vfx.plumes.clone_from(&live.vfx.plumes);
        self.vfx.shockwaves.clone_from(&live.vfx.shockwaves);
        self.vfx.cpu_sim = live.vfx.cpu_sim;
        self.vfx.pass_enabled = live.vfx.pass_enabled;
        self.smoke_volumes.clone_from(&live.smoke_volumes);
        self.firework_instances.clone_from(&live.firework_instances);
    }

    /// Hand this frame's particles to the renderer: explicit records (a
    /// host's markers) or burst records. Replaces the previous frame's.
    pub fn set_particles(&mut self, instances: Vec<ParticleInstance>) {
        self.vfx.records = instances;
    }

    /// Add a particle system's frame: its bursts (or their CPU expansion),
    /// its light flashes (as this frame's transient lights), its plumes
    /// (drawn with the host's smoke clouds), its pressure waves (bent into
    /// the composite) and its decals.
    pub fn set_vfx(&mut self, fx: &ParticleSystem) {
        if self.vfx.cpu_sim {
            self.vfx.records.extend(fx.cpu_instances());
        } else {
            self.vfx.records.extend(fx.instances());
        }
        self.host_lights.extend(fx.frame_lights());
        self.vfx.plumes.extend(fx.smoke_volumes());
        self.vfx.shockwaves.extend(fx.shockwaves());
        self.vfx.decals.clear();
        self.vfx.decals.extend_from_slice(fx.decals());
    }

    /// Draw particles in their own pass over the finished scene, soft
    /// against its depth (the host then calls [`Self::run_vfx`] after its
    /// scene pass). Off: they draw inside the scene pass, hard-edged.
    pub fn set_vfx_pass(&mut self, on: bool) {
        self.vfx.pass_enabled = on;
    }

    /// Evaluate particles on the CPU (one explicit record each) instead of
    /// in the vertex shader — for backends where the closed form should not
    /// run per vertex.
    pub fn set_vfx_cpu_sim(&mut self, on: bool) {
        self.vfx.cpu_sim = on;
    }

    /// GPU ms of the VFX pass (a frame or two behind; 0 without the pass).
    pub fn vfx_gpu_ms(&self) -> f64 {
        self.vfx.gpu_ms
    }

    /// Whether particles and smoke clouds draw in the separate soft pass
    /// ([`Self::run_vfx`]) rather than in the scene pass.
    pub(super) fn vfx_in_pass(&self) -> bool {
        self.vfx.pass_enabled && self.stage.mode == StageMode::Flat
    }

    /// The frame's lights that reach this frame's effects: its particles
    /// and smoke clouds. O(lights + bursts).
    fn vfx_local_lights(&self) -> VfxLocalLights {
        let clouds = self.smoke_volumes.iter().chain(self.vfx.plumes.iter());
        VfxLocalLights::pick(&self.frame_lights, effects_bounds(&self.vfx.records, clouds))
    }

    fn has_smoke(&self) -> bool {
        !self.smoke_volumes.is_empty() || !self.vfx.plumes.is_empty()
    }

    fn cull_smoke(&mut self, frustum: &Frustum) {
        for clouds in [&mut self.smoke_volumes, &mut self.vfx.plumes] {
            // Match the minimum sphere drawn by DrawSceneSmoke::set_volume.
            clouds.retain(|v| frustum.intersects_sphere(v.center, v.radius.max(0.05)));
        }
    }

    fn cull_particles(&mut self, frustum: &Frustum) {
        self.vfx.records.retain(|r| {
            let origin = vec3f(r.origin.x, r.origin.y, r.origin.z);
            let mut radius = record_radius(r);
            if !r.is_explicit() {
                // record_radius covers travel and size. Jitter spans a cube,
                // wobble spans two axes, and a streak trails its velocity.
                radius += (3.0f32.sqrt() - 1.0) * r.extra.x
                    + (std::f32::consts::SQRT_2 - 1.0) * r.extra2.z;
                if r.look.z > 0.0 {
                    let inherited = vec3f(r.inherit.x, r.inherit.y, r.inherit.z).length();
                    radius += r.look.z * (r.life.w + inherited + r.size.z.abs() * r.life.y);
                }
            }
            frustum.intersects_sphere(origin, radius)
        });
    }

    /// The scene pass's VFX layer: decals always; particles here unless the
    /// host runs the soft pass, in which case this frame's view is kept for
    /// [`Self::run_vfx`].
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_vfx_layer(
        &mut self,
        cx: &mut Cx3d,
        scene: &SceneState3D,
        stage: Mat4f,
        frustum: Option<&Frustum>,
        light: VfxLight,
        scale: f32,
        stats: &mut RenderStats,
    ) {
        self.draw_vfx_decals(cx, frustum, &light);
        // The strongest pressure wave on screen, for the composite.
        self.vfx.shockwave = shockwave_on_screen(&self.vfx.shockwaves, &scene.view, &scene.projection, &stage);
        self.vfx.shockwaves.clear();
        let mut frame = VfxFrame { scene: *scene, stage, light, scale, locals: VfxLocalLights::default() };
        if self.vfx_in_pass() {
            self.vfx.pending = Some(frame);
            return;
        }
        if let Some(f) = frustum {
            self.cull_particles(f);
        }
        if self.vfx.records.is_empty() {
            return;
        }
        frame.locals = self.vfx_local_lights();
        let mut draw = self.vfx.draw_scene.take();
        if draw.is_none() {
            draw = cx.cx.try_with_vm(|vm| Box::new(DrawSceneVfx::script_new_with_default(vm)));
        }
        if let Some(mut d) = draw {
            stats.particles += self.emit_particles(cx, &mut d, &frame, None);
            self.vfx.draw_scene = Some(d);
        } else {
            self.items.fallback = true;
        }
        self.vfx.records.clear();
    }

    fn draw_vfx_decals(&mut self, cx: &mut Cx3d, frustum: Option<&Frustum>, light: &VfxLight) {
        if self.vfx.decals.is_empty() {
            return;
        }
        if self.vfx.draw_decal.is_none() {
            self.vfx.draw_decal = cx.cx.try_with_vm(|vm| Box::new(DrawSceneVfxDecal::script_new_with_default(vm)));
        }
        let Some(mut d) = self.vfx.draw_decal.take() else { self.items.fallback = true; return };
        let geometry_id = self.ensure_flare_geometry(cx.cx);
        d.draw_vars.geometry_id = Some(geometry_id);
        d.depth_clip = 1.0;
        // Ambient plus the sun on an up-facing surface: what a mark's
        // albedo is lit by.
        let lit = light.sky + light.sun * (light.dir.y.max(0.0) * 0.8);
        d.draw_vars.set_uniform(cx.cx, live_id!(decal_light), &[lit.x, lit.y, lit.z]);
        d.draw_vars.set_uniform(cx.cx, live_id!(decal_sun), &[light.dir.x, light.dir.y, light.dir.z]);
        d.draw_vars.set_uniform(cx.cx, live_id!(lin_ctl), &light.lin);
        for m in &self.vfx.decals {
            if let Some(f) = frustum {
                if !f.intersects_sphere(m.pos, m.half_len.max(m.half_width)) {
                    continue;
                }
            }
            d.d_pos = vec4(m.pos.x, m.pos.y, m.pos.z, m.half_len);
            d.d_normal = vec4(m.normal.x, m.normal.y, m.normal.z, m.half_width);
            d.d_dir = vec4(m.dir.x, m.dir.y, m.dir.z, m.kind.id());
            d.d_color = vec4(m.color.x, m.color.y, m.color.z, m.color.w * m.fade());
            d.d_extra = vec4(m.seed, m.age, 0.0, 0.0);
            if d.draw_vars.can_instance() {
                let new_area = cx.add_instance(&mut d.draw_vars);
                d.draw_vars.area = cx.update_area_refs(d.draw_vars.area, new_area);
            }
        }
        self.vfx.draw_decal = Some(d);
    }

    /// Draw this frame's smoke clouds (the host's and the effects' plumes)
    /// far to near, and consume them. `depth`: the scene's hardware depth
    /// and its `vfx_depth` controls in the separate pass, where each cloud's
    /// march stops at the surface behind it; None in the scene pass, whose
    /// depth test hides a cloud behind the world.
    pub(super) fn draw_smoke(
        &mut self,
        cx: &mut Cx3d,
        eye: Vec3f,
        light: &VfxLight,
        axes: (Vec3f, Vec3f),
        frustum: Option<&Frustum>,
        depth: Option<(&Texture, [f32; 4])>,
    ) {
        if let Some(f) = frustum {
            self.cull_smoke(f);
        }
        if self.has_smoke() {
            self.emit_smoke(cx, eye, light, axes, &self.vfx_local_lights(), depth);
        }
    }

    fn emit_smoke(
        &mut self,
        cx: &mut Cx3d,
        eye: Vec3f,
        light: &VfxLight,
        (right, up): (Vec3f, Vec3f),
        locals: &VfxLocalLights,
        depth: Option<(&Texture, [f32; 4])>,
    ) {
        let geometry_id = self.ensure_flare_geometry(cx.cx);
        let placeholder = self.vfx.placeholder_texture(cx.cx);
        let slot = if depth.is_some() { &mut self.vfx.smoke_pass } else { &mut self.smoke_draw };
        if slot.is_none() {
            *slot = cx.cx.try_with_vm(|vm| Box::new(DrawSceneSmoke::script_new_with_default(vm)));
        }
        let Some(mut smoke) = slot.take() else {
            self.smoke_volumes.clear();
            self.vfx.plumes.clear();
            self.items.fallback = true;
            return;
        };
        smoke.draw_vars.geometry_id = Some(geometry_id);
        smoke.depth_clip = 1.0;
        let dv = &mut smoke.draw_vars;
        dv.set_texture(0, depth.map(|d| d.0).unwrap_or(&placeholder));
        dv.set_uniform(cx.cx, live_id!(vfx_depth), &depth.map(|d| d.1).unwrap_or([0.0; 4]));
        dv.set_uniform(cx.cx, live_id!(lin_ctl), &light.lin);
        dv.set_uniform(cx.cx, live_id!(eye), &[eye.x, eye.y, eye.z, 0.0]);
        dv.set_uniform(cx.cx, live_id!(light_dir), &[light.dir.x, light.dir.y, light.dir.z]);
        dv.set_uniform(cx.cx, live_id!(sun_color), &[light.sun.x, light.sun.y, light.sun.z]);
        dv.set_uniform(cx.cx, live_id!(sun_sky), &[light.sky.x, light.sky.y, light.sky.z]);
        dv.set_uniform(cx.cx, live_id!(fog_color), &[light.fog.x, light.fog.y, light.fog.z]);
        dv.set_uniform(cx.cx, live_id!(fog_density), &[light.fog_density]);
        dv.set_uniform(cx.cx, live_id!(cam_right), &[right.x, right.y, right.z, 0.0]);
        dv.set_uniform(cx.cx, live_id!(cam_up), &[up.x, up.y, up.z, 0.0]);
        locals.bind(cx.cx, dv);
        // Far to near: each cloud blends over the ones behind it.
        let mut order = std::mem::take(&mut self.vfx.smoke_order);
        order.clear();
        for v in self.smoke_volumes.drain(..).chain(self.vfx.plumes.drain(..)) {
            order.push(((v.center - eye).length(), v));
        }
        order.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
        for (_, v) in &order {
            smoke.set_volume(v);
            if smoke.draw_vars.can_instance() {
                let new_area = cx.add_instance(&mut smoke.draw_vars);
                smoke.draw_vars.area = cx.update_area_refs(smoke.draw_vars.area, new_area);
            }
        }
        self.vfx.smoke_order = order;
        if depth.is_some() {
            self.vfx.smoke_pass = Some(smoke);
        } else {
            self.smoke_draw = Some(smoke);
        }
    }

    /// Sort, thin and split the visible records, then issue them:
    /// burst chunks on the frame's particle sheet, explicit particles on a
    /// single quad. Returns the particles submitted.
    fn emit_particles(
        &mut self,
        cx: &mut Cx3d,
        draw: &mut DrawSceneVfx,
        frame: &VfxFrame,
        depth: Option<(&Texture, [f32; 4])>,
    ) -> u64 {
        if self.vfx.records.is_empty() {
            return 0;
        }
        let cam = frame.scene.camera_pos;
        let mut chunks = std::mem::take(&mut self.vfx.chunks);
        chunks.clear();
        let mut explicit: Vec<(f32, ParticleInstance)> = Vec::new();
        let mut submitted = 0u64;
        // Thermal thinning keeps a prefix of every burst: fewer particles in
        // each, never whole effects missing.
        let thinned = |r: &ParticleInstance| ((r.count() as f32) * frame.scale).ceil() as usize;
        let sheet = particle_sheet(self.vfx.records.iter().filter(|r| !r.is_explicit()).map(thinned));
        for r in &self.vfx.records {
            let o = vec3f(r.origin.x, r.origin.y, r.origin.z);
            let key = (o - cam).length();
            if r.is_explicit() {
                explicit.push((key, *r));
                submitted += 1;
                continue;
            }
            let n = thinned(r);
            if n == 0 {
                continue;
            }
            let mut c = *r;
            c.extra2.x = n as f32;
            submitted += n as u64;
            for first in (0..n).step_by(sheet) {
                c.extra.w = first as f32;
                chunks.push((key, c));
            }
        }
        // Back to front, so alpha smoke composites in order. The instances
        // are ~200 bytes each: sort (distance, index) pairs, not the
        // instances (the tie-break keeps the stable order the draw had).
        let back_to_front = |batch: &[(f32, ParticleInstance)]| {
            let mut order: Vec<(f32, u32)> = batch.iter().enumerate().map(|(i, c)| (c.0, i as u32)).collect();
            order.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
            order
        };
        let chunk_order = back_to_front(&chunks);
        let explicit_order = back_to_front(&explicit);

        let (atlas, atlas_on) = self.vfx.atlas_texture(cx.cx);
        // A retained picture needs the finished flipbook when these particles use its placeholder.
        if !atlas_on { self.items.fallback = true; }
        let l = &frame.light;
        let dv = &mut draw.draw_vars;
        dv.set_texture(0, &atlas);
        dv.set_texture(1, depth.map(|d| d.0).unwrap_or(&atlas));
        dv.set_uniform(cx.cx, live_id!(vfx_ctl), &vfx_ctl(atlas_on));
        dv.set_uniform(cx.cx, live_id!(vfx_eye), &[cam.x, cam.y, cam.z, 0.0]);
        frame.locals.bind(cx.cx, dv);
        dv.set_uniform(cx.cx, live_id!(vfx_depth), &depth.map(|d| d.1).unwrap_or([0.0; 4]));
        dv.set_uniform(cx.cx, live_id!(lin_ctl), &l.lin);
        dv.set_uniform(cx.cx, live_id!(light_dir), &[l.dir.x, l.dir.y, l.dir.z]);
        dv.set_uniform(cx.cx, live_id!(sun_color), &[l.sun.x, l.sun.y, l.sun.z]);
        dv.set_uniform(cx.cx, live_id!(sun_sky), &[l.sky.x, l.sky.y, l.sky.z]);
        dv.set_uniform(cx.cx, live_id!(fog_color), &[l.fog.x, l.fog.y, l.fog.z]);
        dv.set_uniform(cx.cx, live_id!(fog_density), &[l.fog_density]);
        draw.depth_clip = 1.0;
        for (batch, order, geometry) in [(&chunks, &chunk_order, self.vfx.sheet_geometry(cx.cx, sheet)), (&explicit, &explicit_order, self.vfx.sheet_geometry(cx.cx, 1))] {
            if batch.is_empty() {
                continue;
            }
            draw.draw_vars.geometry_id = Some(geometry);
            for &(_, i) in order.iter() {
                let c = &batch[i as usize].1;
                draw.set_record(c);
                if draw.draw_vars.can_instance() {
                    let new_area = cx.add_instance(&mut draw.draw_vars);
                    draw.draw_vars.area = cx.update_area_refs(draw.draw_vars.area, new_area);
                }
            }
        }
        self.vfx.chunks = chunks;
        submitted
    }

    /// The soft VFX pass: draws this frame's particles over the finished
    /// scene target `color`, fading each against the scene's hardware
    /// `depth`. Call right after the scene pass (and after the post chain
    /// has re-parented it): the pass slots itself between the scene and
    /// whatever consumed it. None when nothing was left for it.
    /// The soft-particle pass draws into the scene target, so it must
    /// resolve to exactly the scene pass's size. The host calls this after
    /// it has placed its scene pass (`set_pass_area`), every frame: a pass
    /// sized on its own (`set_size`) differed from an area-placed scene pass
    /// whenever the render scale was below 1, and the shared target was
    /// re-allocated between the two passes — the scene was lost and the
    /// view drew black wherever particles were alive.
    pub fn follow_scene_pass_rect(&self, cx: &mut Cx, scene_pass: &DrawPass) {
        if let Some((pass, _)) = &self.vfx.pass {
            let rect = cx.passes[scene_pass.draw_pass_id()].pass_rect.clone();
            cx.passes[pass.draw_pass_id()].pass_rect = rect;
        }
    }

    // Keep the full set available to mirror_frame_effects_from until this
    // camera consumes it. Only a flat stage uses the soft pass.
    fn take_visible_vfx(&mut self) -> Option<VfxFrame> {
        let mut frame = self.vfx.pending.take()?;
        if self.vfx.records.is_empty() && !self.has_smoke() {
            return None;
        }
        let clip = Mat4f::mul(&frame.scene.projection, &Mat4f::mul(&frame.scene.view, &frame.stage));
        let frustum = Frustum::from_clip_matrix(&clip);
        self.cull_smoke(&frustum);
        self.cull_particles(&frustum);
        if self.vfx.records.is_empty() && !self.has_smoke() {
            return None;
        }
        frame.locals = self.vfx_local_lights();
        Some(frame)
    }

    pub fn run_vfx(&mut self, cx: &mut Cx2d, size: DVec2, color: &Texture, depth: &Texture, scene_pass: &DrawPass) -> Option<DrawPassId> {
        let Some(frame) = self.take_visible_vfx() else {
            // No particles or clouds this frame: the pass must not stay
            // attached to the scene target. A detached pass still repaints
            // on its own, at the size it last had — after a resize (a split
            // pane, an adaptive render scale) that re-allocated the scene
            // target at that stale size every frame and the scene drew
            // black.
            if let Some((pass, _)) = &self.vfx.pass {
                pass.clear_color_textures(cx.cx);
            }
            return None;
        };
        if self.vfx.draw_pass.is_none() {
            self.vfx.draw_pass = cx.cx.try_with_vm(|vm| Box::new(DrawSceneVfx::script_new_with_default(vm)));
        }
        let Some(mut draw) = self.vfx.draw_pass.take() else {
            self.items.fallback = true;
            return None;
        };
        let (pass, mut list) = self.vfx.pass.take().unwrap_or_else(|| {
            let pass = super::new_scene_pass(cx.cx, "vfx", self.scene_time);
            pass.set_gpu_timing_enabled(cx.cx, true);
            (pass, DrawList::new(cx.cx))
        });
        let id = pass.draw_pass_id();
        let scene_id = scene_pass.draw_pass_id();
        pass.set_size(cx, size);
        pass.clear_color_textures(cx.cx);
        // Load, never clear: the scene is already in the target.
        pass.set_color_texture(cx.cx, color, DrawPassClearColor::InitWith(vec4(0.0, 0.0, 0.0, 0.0)));
        pass.clear_depth_texture(cx.cx);
        pass.set_keep_camera_matrix(cx.cx, true);
        pass.insert_after(cx.cx, scene_id);
        crate::scene::set_pass_camera(cx.cx, &pass, &frame.scene);
        if let Some(ms) = pass.gpu_times_ms(cx.cx).last() {
            self.vfx.note_gpu_ms(ms);
        }
        let p = frame.scene.projection.v;
        // Every backend stores clip z/w as the depth: one 0..w clip-z convention on every backend (platform/script/tests/clip_z.rs), GL included.
        // Read as z/w * 0.5 + 0.5, a depth put the scene a few metres from the
        // eye, so every particle with geometry behind it was discarded (a
        // hearth's flames; only sparks against the sky showed).
        let depth_ctl = [1.0, p[10], p[14], 0.0];
        // The scene target's own density: a pass at any other dpi would
        // re-allocate the shared target and lose the scene in it.
        let dpi = cx.current_dpi_factor();
        cx.begin_pass(&pass, Some(dpi));
        list.begin_always(cx);
        {
            let cx3d = &mut Cx3d::new(cx.cx);
            cx3d.begin_scene_3d(frame.scene);
            let previous = cx3d.set_scene_world_transform_3d(frame.stage);
            cx3d.cx.draw_lists[list.id()].draw_list_uniforms.view_transform = frame.stage;
            // Clouds first, then the particles over them (the scene pass's
            // order); the billboard axes are the camera's.
            let v = &frame.scene.view.v;
            let axes = (vec3f(v[0], v[4], v[8]), vec3f(v[1], v[5], v[9]));
            if self.has_smoke() {
                self.emit_smoke(cx3d, frame.scene.camera_pos, &frame.light, axes, &frame.locals, Some((depth, depth_ctl)));
            }
            self.emit_particles(cx3d, &mut draw, &frame, Some((depth, depth_ctl)));
            if let Some(previous) = previous {
                let _ = cx3d.set_scene_world_transform_3d(previous);
            }
            cx3d.end_scene_3d();
        }
        list.end(cx);
        cx.end_pass(&pass);
        self.vfx.records.clear();
        self.vfx.draw_pass = Some(draw);
        self.vfx.pass = Some((pass, list));
        Some(id)
    }
}

#[test]
fn soft_pass_culls_hidden_effects_and_keeps_edge_bursts() {
    use crate::smoke::SmokeVolume;

    let mut renderer = Renderer::default();
    let frame = VfxFrame {
        scene: SceneState3D {
            projection: Mat4f::perspective(90.0, 1.0, 1.0, 500.0),
            view: Mat4f::identity(),
            ..Default::default()
        },
        stage: Mat4f::identity(),
        light: VfxLight {
            dir: Vec3f::default(), sun: Vec3f::default(), sky: Vec3f::default(),
            fog: Vec3f::default(), fog_density: 0.0, lin: [0.0; 4],
        },
        scale: 1.0,
        locals: VfxLocalLights::default(),
    };
    let behind = SmokeVolume { center: vec3f(0.0, 0.0, 20.0), ..Default::default() };
    let mut burst = ParticleInstance {
        origin: vec4(0.0, 0.0, 20.0, 0.5),
        dir: vec4(-1.0, 0.0, 0.0, 0.0),
        life: vec4(1.0, 1.0, 4.0, 4.0),
        size: vec4(0.1, 0.1, 0.0, 0.0),
        extra2: vec4(10.0, 0.0, 0.0, 0.0),
        ..Default::default()
    };
    renderer.vfx.pending = Some(frame);
    renderer.set_particles(vec![burst]);
    renderer.set_smoke_volumes(vec![behind]);
    renderer.vfx.plumes.push(behind);
    assert!(renderer.take_visible_vfx().is_none());
    assert!(renderer.vfx.pending.is_none());
    assert!(renderer.vfx.records.is_empty());
    assert!(renderer.smoke_volumes.is_empty() && renderer.vfx.plumes.is_empty());

    // At depth ten the right edge is x=10. The origin is outside but
    // particles travelling left can enter the view.
    burst.origin = vec4(12.0, 0.0, -10.0, 0.75);
    renderer.vfx.pending = Some(frame);
    renderer.set_particles(vec![burst]);
    assert!(renderer.take_visible_vfx().is_some());
    assert_eq!(renderer.vfx.records, [burst]);

    renderer.vfx.records.clear();
    let front = SmokeVolume { center: vec3f(0.0, 0.0, -10.0), ..Default::default() };
    let edge = SmokeVolume { center: vec3f(10.03, 0.0, -10.0), radius: 0.001, ..Default::default() };
    renderer.vfx.pending = Some(frame);
    renderer.set_smoke_volumes(vec![behind, front, edge]);
    assert!(renderer.take_visible_vfx().is_some());
    assert_eq!(renderer.smoke_volumes, [front, edge]);
}
