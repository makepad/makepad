//! The fast-GI hook of the scene pass: scene snapshot keying, the probe
//! volume's centre, and the per-frame GI run.

use super::*;
use crate::GiReceivers;

/// How much of the screen AO's contact visibility the sun takes (tuning knob).
const CONTACT_STRENGTH: f32 = 1.0;
/// How far the ambient turns toward the screen AO's bent normal (tuning knob).
const BENT_NORMAL_WEIGHT: f32 = 1.0;

/// Screen AO for one view. The host supplies its frame/sample index and
/// resets history on camera cuts; radius is in world units.
#[derive(Clone, Copy, Debug)]
pub struct ScreenAoParams {
    pub strength: f32,
    pub radius: f32,
    pub tier: crate::cortao::CortaoTier,
    /// The AO chain's internal size (`Auto`: half size for 4K-class frames).
    pub resolution: crate::cortao::CortaoResolution,
    pub history: bool,
    pub frame: u64,
    pub reset: bool,
}

/// Everything a settled bake reads, kept to compare the next frame's with.
pub(super) struct SettledInputs {
    scene: [u64; 6],
    sun: [[u32; 3]; 4],
    lights: Vec<makepad_scene::Light>,
    grid: crate::settled_gi::SettledGrid,
    passes: u8,
}

impl Renderer {
    /// Apply a world's camera-following probe lighting without invalidating
    /// an unchanged field. Soft local shadows stay enabled after GI is disabled.
    /// The effects quality in force takes its share of the strength, down to none.
    pub fn set_gi_settings(&mut self, settings: Option<makepad_scene::GiSettings>) {
        self.fx.gi_asked = settings;
        let share = self.fx.budget.gi_strength;
        if let Some(settings) = settings.filter(|_| share > 0.0) {
            let settings = makepad_scene::GiSettings { strength: settings.strength * share, ..settings };
            let config = crate::GiConfig { gpu_budget_ms: self.gi_budget_ms, ..crate::GiConfig::from(settings) };
            if self.gi_config() != config {
                self.set_gi_config(config);
            }
            self.gi.set_mode(crate::GiMode::Fast);
            self.set_soft_local_shadows(true);
        } else {
            self.gi.set_mode(crate::GiMode::Off);
        }
    }

    /// Apply how the world is lit (`World::lighting`, the one place it is
    /// said; every frame, a change only when it changed): the sun's play
    /// area and contact-hardening filter (`set_lighting_mode`, `set_pcss`),
    /// and in `Settled` the lightmap's sky + bounce encoding and the frozen
    /// ambient-cube field (settled_gi.rs) over `bounds` (`None`: the static
    /// scene's). The field bakes through fast GI's tracer, so it bakes while
    /// fast GI is on (`set_gi_settings`); a field loaded with
    /// `load_settled_probes` binds in any GI mode.
    pub(super) fn apply_lighting(&mut self, lighting: &makepad_scene::LightingConfig) {
        let lighting = lighting.sanitized();
        if self.lighting == lighting { return; }
        let had_atlas = self.world_atlas_required();
        self.set_pcss(lighting.pcss);
        self.set_lighting_mode(lighting.mode, lighting.bounds);
        self.lighting = lighting;
        if !self.fx.budget.realtime_sun { self.sync_sun_mode(); }
        if had_atlas != self.world_atlas_required() {
            self.clear_world_atlas();
            self.rebuild_csm_static_casters();
        }
    }

    /// Whether the settled field and lightmap are in place: `None` outside
    /// `LightingMode::Settled`, else `0..1`, 1 once the probe field (when
    /// fast GI bakes it or one was loaded) and the lightmap are done. A
    /// host may hold its view behind a loading screen until 1.
    pub fn settled_bake_progress(&self) -> Option<f32> {
        if !self.lighting.settled() { return None; }
        let field = self.gi.settled.progress()
            .filter(|p| *p >= 1.0 || self.gi.mode() == crate::GiMode::Fast)
            .unwrap_or(1.0);
        let lightmap = self.gpu_baker.bake_progress().map_or(1.0, |(done, total)| if total == 0 { 1.0 } else { done as f32 / total as f32 });
        Some(field.min(lightmap))
    }

    /// Adopt a settled field baked before ([`crate::bake_blob::encode_probes`],
    /// `probes.bin`) for the current settled world: it replaces the bake
    /// and binds at once. `expected` is the host's signature of the bake
    /// inputs ([`crate::bake_blob::bake_signature`]); a blob of other
    /// inputs is refused and the field bakes as before.
    pub fn load_settled_probes(&mut self, cx: &mut Cx, bytes: &[u8], expected: &crate::bake_blob::BakeSignature) -> Result<(), String> {
        let token = self.gi.settled.request_token().ok_or("load_settled_probes: the world is not settled")?;
        let blob = crate::bake_blob::decode_probes(bytes, expected).map_err(|e| format!("probes.bin: {e:?}"))?;
        self.gi.settled.load(cx, &blob, token)
    }

    /// Start reading the baked settled field back for export (a GPU bake;
    /// a loaded field is its file already). Collect it with
    /// `take_settled_probes_export`.
    pub fn export_settled_probes(&mut self, cx: &mut Cx) -> Result<(), makepad_platform::ReadbackError> {
        self.gi.settled.request_export(cx)
    }

    /// The exported field as `probes.bin` bytes signed with `sig`, once its
    /// readback landed; `None` while it is in flight or none was asked for.
    pub fn take_settled_probes_export(&mut self, cx: &mut Cx, sig: &crate::bake_blob::BakeSignature) -> Option<Result<Vec<u8>, makepad_platform::ReadbackError>> {
        self.gi.settled.poll_export(cx).map(|r| r.map(|blob| crate::bake_blob::encode_probes(sig, &blob)))
    }

    /// What the lightmap's bake depends on beyond the world: its encoding
    /// (settled or not) and the settled field its bounce gathers from. In
    /// the lightmap kick key, so either change bakes it again.
    pub(super) fn settled_lightmap_key(&self) -> u64 {
        match (self.lighting.settled(), self.gi.settled.published_token()) {
            (false, _) => 0,
            (true, None) => 1,
            (true, Some(token)) => token.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 2,
        }
    }

    /// This frame's settled request (or none) and the rooms around the eye.
    /// The inputs are compared, never hashed: a change names a new bake.
    pub(super) fn update_settled_gi(&mut self, world: &World, sun: &SunLight, eye: Vec3f) {
        let request = self.lighting.settled().then(|| self.settled_grid(world)).flatten().map(|grid| {
            let [_, _, terrain, voxel, models, models_gi] = self.gi_scene_key(world);
            let scene = [terrain, voxel, models, models_gi, world.content_generation, world.rooms_rev];
            let sun_bits = [sun.dir, sun.color, sun.sky, sun.ground].map(|v| [v.x, v.y, v.z].map(f32::to_bits));
            let passes = self.lighting.bounce_passes;
            let same = self.settled_inputs.as_ref().is_some_and(|i| i.scene == scene && i.sun == sun_bits && i.grid == grid && i.passes == passes && i.lights == world.lights);
            if !same {
                self.settled_inputs = Some(SettledInputs { scene, sun: sun_bits, lights: world.lights.clone(), grid, passes });
                self.settled_token = self.settled_token.wrapping_add(1);
            }
            crate::settled_gi::SettledRequest { grid, bounce_passes: passes, token: self.settled_token, auto_bake: self.lighting.auto_bake }
        });
        self.gi.settled.set_request(request);
        self.gi.settled.set_rooms(&world.rooms, world.rooms_rev, eye);
    }

    /// The probe lattice over the settled play area: the host's bounds, else
    /// the lightmap's static scene, else the rooms.
    fn settled_grid(&self, world: &World) -> Option<crate::settled_gi::SettledGrid> {
        let rooms = world.rooms.iter().map(|r| (r.min, r.max)).reduce(|(a, b), (lo, hi)| (Vec3f::min_componentwise(a, lo), Vec3f::max_componentwise(b, hi)));
        let (min, max) = self.lighting.bounds.or_else(|| self.gpu_baker.static_scene_bounds()).or(rooms)?;
        crate::settled_gi::SettledGrid::plan(min, max, self.lighting.probe_spacing, crate::settled_gi::settled_probe_cap(self.graphics_tier))
    }

    /// The GPU device was replaced (`Event::GpuReset`): the GI field and cascades, and the
    /// baked lightmaps, lived only on the GPU. GI starts over; the lightmap bakes again into
    /// its regions.
    pub fn gpu_reset(&mut self) {
        self.gi.release();
        self.gi.settled.release();
        self.volume_fog.reset();
        self.ssr.reset();
        self.ibl.clouds.forget();
        self.radiance.reset();
        self.gpu_baker.debug_redirty();
        self.clustered.shadows.invalidate();
    }

    /// Hosts that light in linear space (HDR output) tell GI their albedo
    /// inputs are sRGB-encoded, so bounce light is computed on decoded
    /// albedo. Changing the decode wakes the probe field.
    pub fn set_gi_linear_albedo(&mut self, on: bool) { self.gi.set_linear_albedo(on); }

    /// Screen-space ambient occlusion for a host WITHOUT a depth prepass:
    /// call once per frame after `make_child_pass(scene_pass)` and before
    /// `draw_scene_full`. `depth` is the scene pass's depth target
    /// (`TextureFormat::DepthD32Sampled`); it still holds the previous
    /// frame, so what occludes and moves trails the image by one frame; the
    /// camera's own move is made up for when the scene is drawn. It is bound
    /// through `set_ssao`: the model lanes apply its visibility to their ambient
    /// term only (never sun or lamps), as dark as `params.strength` (0 turns
    /// it off) over `params.radius` metres. CORTAO returns full-resolution
    /// visibility, with optional temporal history owned by this view.
    ///
    /// The pack it binds also turns the ambient toward the open sky (its bent
    /// normal) and, on tiers with contact shadows (`TierBudget::contact_shadows`)
    /// while the sun casts shadows, takes the sun's contact shadows off the last
    /// frame's sun.
    pub fn run_screen_ao(&mut self, cx: &mut Cx2d, scene_pass: &DrawPass, depth: &Texture, size: DVec2, mut params: ScreenAoParams) {
        // A dropped pass fades out first, its contacts with it.
        let share = self.fx.budget.ao_strength;
        params.strength *= share;
        let strength = params.strength;
        // Re-enabling AO must not blend a history from before it was off.
        params.reset |= self.ssao.is_none();
        let contact = self.screen_contact();
        let near = self.screen_near_light();
        let colored = near.is_some();
        self.gi.set_screen_ao_movers(self.taa.objects.last_movers());
        let out = if strength > 0.0 && crate::ssao::ssao_available(cx.cx.gpu_info().float16_blend_targets) { self.gi.run_screen_ao(cx, scene_pass.draw_pass_id(), depth, size, params, contact, near, self.ibl.clouds.sample().filter(|_| contact.steps > 0)) } else { None };
        let bound = out.is_some();
        self.set_ssao(out.map(|t| (t, strength.min(1.0))));
        if bound {
            // The colour pack holds the bent normal's sky in its colour, not as a direction.
            let bent = if colored { 0.0 } else { BENT_NORMAL_WEIGHT };
            self.ssao_terms = [if contact.steps > 0 { CONTACT_STRENGTH * share } else { 0.0 }, bent, if colored { 1.0 } else { 0.0 }];
        }
    }

    /// The pack [`Self::run_screen_ao`] bound for this frame, at the scene's size.
    pub fn screen_ao(&self) -> Option<&Texture> { self.ssao.as_ref().map(|(pack, _)| pack) }

    /// Probe GI and the settled lightmap already carry the near bounce.
    pub(super) fn screen_bounce_wanted(&self) -> bool {
        self.fx.budget.tier.ssgi && !self.gi.shader_features().0 && !self.gpu_baker.settled_active()
    }

    /// Gather only over a pyramid that the last frame's post chain rebuilt.
    fn screen_near_light(&mut self) -> Option<crate::cortao::CortaoNearLight> {
        let sun = self.screen_ao_sun?;
        let wanted = self.screen_bounce_wanted();
        let radiance = self.radiance.take_recorded()?;
        wanted.then(|| crate::cortao::CortaoNearLight {
            radiance: radiance.clone(),
            sky: [sun.sky.x, sun.sky.y, sun.sky.z],
            ground: [sun.ground.x, sun.ground.y, sun.ground.z],
        })
    }

    /// The contact march the tier allows, toward the last frame's sun while it
    /// is up (a sun under the horizon lights nothing a contact could shadow)
    /// and casts shadows: with them off (`GpuLightmapMode::Off`) every receiver
    /// sees the full sun, so a contact has no shadow to finish.
    fn screen_contact(&self) -> crate::cortao::CortaoContact {
        let budget = self.fx.budget.tier;
        let shadows = self.gpu_baker.mode() != crate::gpu_lightmap::GpuLightmapMode::Off;
        match self.screen_ao_sun {
            Some(sun) if budget.contact_shadows && budget.contact_taps > 0 && shadows && sun.dir.y > 0.0 => crate::cortao::CortaoContact {
                steps: budget.contact_taps,
                toward_light: [sun.dir.x, sun.dir.y, sun.dir.z],
                ..Default::default()
            },
            _ => crate::cortao::CortaoContact::default(),
        }
    }

    /// The lanes' `ssao_ctl` for the bound occlusion pack at `strength`
    /// (shaders/brdf.rs `SceneScreenAo`): (ambient strength, contact strength,
    /// bent-normal weight, 1 for the colour pack).
    pub(super) fn ssao_ctl(&self, strength: f32) -> [f32; 4] {
        if strength <= 0.0 { return [strength, 0.0, 0.0, 0.0]; }
        let [contact, bent, colored] = self.ssao_terms;
        [strength, contact, bent, colored]
    }

    /// Choose how the scene's receivers obtain their GI ambient.
    pub fn set_gi_receivers(&mut self, receivers: GiReceivers) { self.gi.set_receivers(receivers); }

    /// The scene's current GI receiver setting.
    pub fn gi_receivers(&self) -> GiReceivers { self.gi.receivers() }

    /// Gather GI into a quarter-resolution cache. Call once per frame beside
    /// `run_screen_ao`, after `make_child_pass(scene_pass)` and before
    /// `draw_scene_full`. The sampled scene depth (`DepthD32Sampled`), pass
    /// camera and render origin are from the previous scene draw. Returns
    /// true when the fill is recorded. A new target waits one frame for depth.
    /// In [`GiReceivers::Exact`] (the default), it records nothing and every receiver gathers.
    pub fn run_gi_screen(&mut self, cx: &mut Cx2d, scene_pass: &DrawPass, depth: &Texture, size: DVec2) -> bool {
        self.gi.run_gi_screen(cx, scene_pass.draw_pass_id(), depth, size, self.gi.last_scene_origin)
    }

    /// Call instead of [`Self::run_gi_screen`] when the frame cannot use a
    /// single camera's cache, as in a split view, XR or an auxiliary scope.
    pub fn skip_gi_screen(&mut self, cx: &mut Cx) { self.gi.skip_gi_screen(cx); }

    /// The last `run_screen_ao` bound nothing only because the AO's pipelines
    /// are still being made (native compiles them in the background, and
    /// `Cx::draw_shaders_pending` sees only WebGL's): a host settling a still
    /// frame records again rather than taking one without its AO.
    pub fn screen_ao_pending(&self) -> bool { self.gi.screen_ao_pending() }

    /// A host's own GI scene, replacing what the renderer would take from the
    /// world and its models: its solids (meshes or distance fields, in the
    /// pass's world frame) under the key that identifies them. A changed key
    /// is the next snapshot; the voxel worker re-voxelizes only the bricks of
    /// the instances that differ. `None`: the renderer's own scene.
    pub fn set_gi_scene(&mut self, scene: Option<(u64, Vec<crate::fast_gi::GiInstance>)>) {
        self.gi_host_scene = scene;
    }

    /// Additional host GI fields composed alongside the renderer's own world
    /// snapshot (terrain, static shapes, and static models). A changed `key`
    /// triggers an incremental GI snapshot diff for only the affected bricks.
    pub fn set_gi_fields(&mut self, key: u64, fields: Vec<crate::fast_gi::GiInstance>) {
        self.gi_extra_key = if fields.is_empty() { 0 } else { key };
        self.gi_extra_instances = fields;
    }

    /// The GI's work is not done: draw again (a settling host stops drawing
    /// when this goes false).
    pub fn gi_wants_frames(&self) -> bool { self.gi.wants_frames() }

    /// Binds what a host's own shader needs to sample the GI
    /// (`mod.draw.FastGiSampling`); `gi_shading` says whether it reads anything.
    pub fn bind_gi(&self, cx: &mut Cx, draw: &mut DrawVars) {
        self.gi.bind(cx, draw);
        self.gi.bind_host_screen(cx, draw);
    }

    /// The host fills this cache with `gi_screen_value` over its own G-buffer at
    /// `view`, in its receivers' coordinate frame. Its receivers spread
    /// `mod.draw.FastGiScreen`, bind through `bind_gi` and call `gi_ambient_at`.
    /// Pass `None` to gather directly on every pixel.
    pub fn set_gi_screen(&mut self, screen: Option<crate::GiScreenCache>) { self.gi.set_screen(screen); }

    /// Whether the GI has something to sample this frame.
    pub fn gi_shading(&self) -> bool { self.gi.shader_features().0 }

    /// Queue GPU-confirmed valid/invalid/untraced probe counts. Call after
    /// drawing the scene, while its parent pass is active. This adds one tiny
    /// reduction pass and an asynchronous readback; it never waits for the GPU.
    /// Returns false when a request is already in flight; a deferred reduction
    /// is reattached on this draw. Poll before retrying on a later draw/report.
    /// Requests waiting for a ticket are retained and retried on later draws.
    pub fn request_gi_probe_counts(&mut self, cx: &mut CxDraw) -> Result<bool, makepad_platform::ReadbackError> {
        self.gi.request_probe_counts(cx)
    }

    /// Consume only GI's readback ticket, on Event::Signal or the report
    /// cadence. None means no completed sample. On success `gi_stats()` also
    /// holds the counts and their request frame; the empty-field guard reports
    /// once if that sample followed a full sweep in a scene with geometry.
    /// A reset discards old-generation results. No redraw or GPU wait is needed.
    pub fn poll_gi_probe_counts(&mut self, cx: &mut Cx) -> Result<Option<crate::GiStats>, makepad_platform::ReadbackError> {
        self.gi.poll_probe_counts(cx)
    }

    /// World and placed-model revisions used to request a GI snapshot.
    pub(crate) fn gi_scene_key(&self, world: &World) -> crate::fast_gi::SceneKey {
        let terrain_rev = world.terrain.as_deref().map_or(0, |t| t.revision);
        let voxel_rev = world.voxel.as_ref().map_or(0, |v| v.meshes.iter().fold(0xcbf29ce484222325u64, |h, (key, mesh)| {
            [key.x as u64, key.y as u64, key.z as u64, mesh.rev].into_iter().fold(h, |h, value| h.wrapping_mul(1099511628211) ^ value)
        }));
        let models_gi = self.models_gi_rev.wrapping_mul(1099511628211) ^ self.gi_extra_key;
        [world.render_rev, world.content_generation, terrain_rev, voxel_rev, self.models_rev, models_gi]
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_fast_gi(
        &mut self,
        cx: &mut Cx3d,
        world: &World,
        camera_pos: Vec3f,
        scene_state: &SceneState3D,
        _skins: Option<&[SkinnedDraw]>,
        sun: &SunLight,
        stats: &mut RenderStats,
    ) {
        // Orbit cameras shade their subject, not empty space around a
        // distant lens. Player views use the followed body; XR falls
        // back to its world-space eye when no game camera is active.
        let center=if let Some(focus)=self.csm_focus {
            camera_pos-vec3f(scene_state.view.v[2],scene_state.view.v[6],scene_state.view.v[10])*focus
        }else if let Some(e)=world.entity(world.camera.third).or_else(||world.entity(world.camera.follow)) {e.pos+vec3f(0.0,1.0,0.0)}
        else if self.stage.mode==StageMode::Flat {world.camera.target}else{camera_pos};
        // Primitive paint and analytic lamps do not change the voxel layout.
        let key=self.gi_scene_key(world);
        let center=self.gi.config().anchor.unwrap_or(center);
        // A settled field's voxel windows stay on its play area.
        let center=self.gi.settled.center().unwrap_or(center);
        // A host's scene has its own key: nothing of the world's enters it.
        let key=self.gi_host_scene.as_ref().map_or(key,|(host,_)|[*host,0,0,0,0,0]);
        if self.gi.wants_scene(key,center) {
            let start=Cx::monotonic_now();
            let snapshot=match &self.gi_host_scene {
                Some((_,instances))=>{let triangles=instances.iter().map(|i|i.triangles()).sum();crate::fast_gi::Snapshot{instances:instances.clone(),triangles,region:None}},
                None=>self.gi_snapshot(cx.cx,world,self.gi.region(center)),
            };
            self.gi.submit_scene(key,center,snapshot);
            self.gi.stats.snapshot_us=((Cx::monotonic_now()-start)*1e6)as u64;
        }
        self.gi.set_scene_stale(!self.gi.scene_is(key));
        self.gi.set_emission_gain(self.lin_ctl()[3]);
        self.gi.run(cx.cx,center,sun,&self.clustered);
        if self.gi.stats.batch>0 {if let Some(parent)=self.gi.relight_pass(){self.clustered.parent_shadows(cx.cx,parent);}}
        stats.gi=self.gi.stats;
        if crate::fast_gi::gi_stats_enabled() && self.clustered_frames%120==0 {
            if let Err(error)=self.poll_gi_probe_counts(cx.cx.cx) {
                error!("fast GI: probe count readback failed: {error}");
            }
            if self.gi.mode()==crate::GiMode::Fast {
                if let Err(error)=self.request_gi_probe_counts(cx.cx) {
                    error!("fast GI: probe count request failed: {error}");
                }
            }
            stats.gi=self.gi.stats;
            let g=&stats.gi;
            log!("fast GI: {} instances / {} triangles ({} outside region), {} probes ({} pending), {} valid / {} invalid / {} untraced (count request frame {:?}), batch {} of budget {}, {} lights, {}us snapshot, {}us encode ({} static bytes), voxels {} jobs / {} bricks / {:.1}ms, GPU [trace, relight, gather, scatter] mean {:?}ms max120 {:?}ms, sum mean {:.3}ms max120 {:.3}ms max600 {:.3}ms aim {:.3}ms, AO {:.3}ms, {} bytes resident, {} uploaded; building={} unsupported={}",
                g.instances,g.triangles,g.omitted_instances,g.probes,g.pending_probes,g.valid_probes,g.invalid_probes,g.untraced_probes,g.probe_counts_frame,g.batch,g.budget,g.selected_lights,g.snapshot_us,g.encode_us,g.static_encode_bytes,g.voxel_jobs,g.voxel_bricks,g.voxel_ms,g.gpu_ms.map(|v|(v*1000.0).round()/1000.0),g.gpu_peak_ms.map(|v|(v*1000.0).round()/1000.0),g.frame_sum_mean,g.frame_sum_max120,g.frame_sum_max,g.gpu_aim_ms,g.ao_gpu_ms,g.resident_bytes,g.uploads_bytes,g.building,g.rejected_scene);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_scene::GiSettings;

    #[test]
    fn settings_enable_and_disable_without_resetting_an_unchanged_field() {
        let mut renderer = Renderer::default();
        assert_eq!(renderer.gi_mode(), crate::GiMode::Off);
        let settings = GiSettings { spacing: 0.75, ..Default::default() };
        renderer.set_gi_settings(Some(settings));
        let config = renderer.gi_config();
        assert_eq!(config, crate::GiConfig::from(settings));
        assert_eq!(renderer.gi_mode(), crate::GiMode::Fast);
        assert!(renderer.clustered.shadows.soft_filter);
        // release() clears statistics along with the field. Preserve a
        // resident probe count across repeated frames and lighting edits.
        renderer.gi.stats.probes = config.probe_count() * config.cascades;
        let probes = renderer.gi_stats().probes;
        renderer.set_gi_settings(Some(settings));
        assert_eq!(renderer.gi_config(), config, "unchanged config");
        assert_eq!(renderer.gi_stats().probes, probes, "unchanged settings keep the field");
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut issue = |r: &mut Renderer| r.gi.test_transport_issue(&mut cx, &r.clustered);
        for _ in 0..39 { assert!(issue(&mut renderer).is_some(), "the initial cold field must converge"); }
        assert_eq!(issue(&mut renderer), None, "the unchanged field sleeps");
        let dim = GiSettings { strength: 0.4, ..settings };
        renderer.set_gi_settings(Some(dim));
        assert_eq!(issue(&mut renderer), None, "receiver strength alone must issue nothing");
        renderer.set_gi_settings(Some(GiSettings { bounce: 0.0, ..dim }));
        for _ in 0..19 {
            assert_eq!(issue(&mut renderer), Some(0.85), "a feedback change must restart warm transport");
        }
        assert_eq!(issue(&mut renderer), None, "the field sleeps again after its warm issues");
        renderer.set_gi_config(crate::GiConfig { gpu_budget_ms: 3.0, ..renderer.gi_config() });
        assert_eq!(issue(&mut renderer), None, "the GPU budget alone must issue nothing");
        assert_eq!(renderer.gi_stats().probes, probes, "lighting changes keep the field");
        let medium = crate::quality_tier::GraphicsTier::Medium;
        renderer.set_graphics_tier(medium);
        assert_eq!(issue(&mut renderer), None, "the tier's GPU budget alone must issue nothing");
        renderer.set_gi_settings(Some(settings));
        assert_eq!(renderer.gi_config().gpu_budget_ms, medium.budget().gi_budget_ms, "the host's GI settings must keep the tier's budget");
        assert_eq!(renderer.gi_stats().probes, probes, "the tier's budget keeps the field");
        renderer.set_gi_settings(Some(GiSettings { spacing: 1.5, ..settings }));
        assert_eq!(renderer.gi_stats().probes, 0, "spacing rebuilds the field");
        renderer.set_gi_settings(None);
        assert_eq!(renderer.gi_mode(), crate::GiMode::Off);
        assert!(renderer.clustered.shadows.soft_filter, "disabling GI keeps shadow quality");
    }

    #[test]
    fn the_contact_march_follows_the_suns_shadows() {
        use crate::gpu_lightmap::GpuLightmapMode;
        let mut renderer = Renderer::default();
        let taps = renderer.fx.budget.tier.contact_taps;
        assert!(taps > 0, "the default tier marches contacts");
        renderer.screen_ao_sun = Some(SunLight { dir: vec3f(0.3, 0.8, 0.5).normalize(), ..Default::default() });
        for (mode, steps) in [(GpuLightmapMode::Realtime, taps), (GpuLightmapMode::OnChange, taps), (GpuLightmapMode::Off, 0)] {
            renderer.set_gpu_lightmap_mode(mode);
            assert_eq!(renderer.screen_contact().steps, steps, "{mode:?}: contact shadows only while the sun casts shadows");
        }
        renderer.set_gpu_lightmap_mode(GpuLightmapMode::Realtime);
        renderer.screen_ao_sun = Some(SunLight { dir: vec3f(0.3, -0.8, 0.5).normalize(), ..Default::default() });
        assert_eq!(renderer.screen_contact().steps, 0, "a sun under the horizon shadows no contact");
    }
}
