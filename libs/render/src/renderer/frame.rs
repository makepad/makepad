//! The per-view scene pass: `draw_scene` / `draw_scene_full` (and
//! `draw_scene_aux` for a draw of the same frame that is not the scene's).

use super::ibl::EnvScope;
use super::*;
use super::realm::ModelList;
use super::draw_models::LayerPhase;

/// HDR lane: the analytic dome's radiance relative to the lit world. The
/// Preetham luminance at the legacy 0.1 exposure sits near a sunlit white
/// wall; a clear sky is a few times dimmer than that, and keeping it there
/// is what keeps its blue through the tone map.
pub(super) const HDR_SKY_GAIN: f32 = 0.4;
/// HDR lane height fog: the base height the game's fog density applies at,
/// and the scale height it thins over (e^-1 every this many metres up).
const HDR_FOG_BASE: f32 = 0.0;
/// Sky-derived fill: gain on the dome's mean radiance (the dome is drawn
/// at HDR_SKY_GAIN; the fill sees the whole unobstructed hemisphere, the
/// eye mostly the horizon) and the ground's bounce albedo.
const HDR_SKY_FILL_GAIN: f32 = 1.3;
const HDR_GROUND_ALBEDO: f32 = 0.18;
const HDR_FOG_SCALE_HEIGHT: f32 = 40.0;
/// Aerial perspective (clustered.rs scene_fogged): how much brighter the
/// haze grows toward the sun (x (1 + this x (lobe - 1)), the lobe 11x at
/// the sun, 0.35x away from it), and how far the extinction spreads over
/// wavelengths (red 0.7x, blue 1.35x the green optical depth at 1).
const AERIAL_FORWARD: f32 = 0.12;
const AERIAL_SPREAD: f32 = 1.0;

pub(super) enum DomeDraw<'a> {
    Gradient(&'a mut DrawSceneSky),
    Analytic(&'a mut DrawSceneSkyAnalytic, &'a crate::sky::SkyFrame, f32),
}

impl Renderer {
    /// Bounds for the contact blob and the optional baked silhouette.
    /// A whole-model silhouette contains every layer, so it is usable
    /// only for a model whose entire geometry participates.
    pub(super) fn dynamic_contact_shadow_input(
        &mut self, cx: &mut Cx, inst: &ModelInstance, sun: &SunLight,
    ) -> Option<((Vec3f, Vec3f), Option<SdfMeta>)> {
        if !inst.dynamic { return None; }
        let (_, model) = self.static_models.iter().find(|(id, _)| *id == inst.model)?;
        if let Some(ordinary) = &model.ordinary_shadow_bounds {
            return ordinary.contact.map(|bounds| (bounds, None));
        }
        let bounds = (model.min, model.max);
        self.seed_model_sdf(cx, &inst.model, sun);
        let sdf = self.model_sdf_tex.get(&inst.model).and_then(Option::as_ref).map(|(_, meta)| *meta);
        Some((bounds, sdf))
    }

    /// HDR lane: the fill comes from the sky that is actually drawn. Under
    /// the analytic dome (and no authored `ambient`) the up-hemisphere fill
    /// is the dome's own cosine-weighted radiance — blue at noon, amber at
    /// sunset, near-black at night — and the down-hemisphere fill is that
    /// light bounced off a mid-grey ground. The rig's night floor stays as
    /// the lower bound so a moonless town is dim, never pitch black.
    fn hdr_fill_from_sky(&self, world: &World, hdr: &mut SunLight) {
        if world.sun.ambient.is_some() {
            return;
        }
        let Some(frame) = analytic_sky_frame(world, hdr.dir, self.stage.shows_environment(), true, self.sky_clock) else {
            return;
        };
        let sky = crate::sky::sky_fill_linear(&frame) * frame.dome_tint * (HDR_SKY_GAIN * HDR_SKY_FILL_GAIN);
        let bounce = (hdr.color * hdr.dir.y.max(0.0) + sky) * HDR_GROUND_ALBEDO;
        let floor = hdr.sky;
        let lum = |c: Vec3f| c.x * 0.2126 + c.y * 0.7152 + c.z * 0.0722;
        let floor_mix = |c: Vec3f, f: Vec3f| if lum(c) < lum(f) * 0.35 { f * 0.35 } else { c };
        hdr.sky = floor_mix(sky, floor);
        hdr.ground = floor_mix(bounce, hdr.ground);
    }

    /// The frame's "is it day?" switches and its lamps, first thing in the
    /// frame (no device needed, so the tests drive it): the sun the frame's
    /// rig starts from (`resolve_sun`, aimed by a world's own Sun, else the
    /// environment's key) and the direction the switches read.
    /// - N1: the switches (a streamed city's night factor with its windows
    ///   and headlights, the lamps' photocell, the vehicle lamps'
    ///   `lamp_level`, and later the analytic sky unless the light is the
    ///   sun: `frame_sky`) read the daylight sun
    ///   (`daylight_dir`): the environment's own sun when it reports one,
    ///   never a moon key's direction.
    /// - I1c: the lamps are railed against the rig the frame lights with, the
    ///   environment's light folded in (`env_lamp_rig`), which in the legacy
    ///   lane is the rig the bake snapshots.
    pub(super) fn frame_lamps(&mut self, world: &World, camera_pos: Vec3f) -> (SunLight, Vec3f) {
        let (sun, daylight) = self.frame_sun_and_daylight(world);
        self.light_eye = camera_pos;
        self.light_daylight = daylight;
        self.stream_lights(camera_pos, daylight.y);
        let lamps = self.env_lamp_rig(world, sun);
        self.build_frame_lights(&lamps);
        let level = makepad_scene::light::lamp_level(daylight.y, world.sky.as_ref().map_or(0.0, |s| s.fog));
        self.lamp_level = level;
        self.frame_vehicle_lamps = crate::entity_lights::append_entity_lights_with_model_headlights(
            world, &mut self.frame_lights, &self.model_headlight_owners, level, camera_pos, &mut self.vehicle_lamp_radius,
        );
        (sun, daylight)
    }

    fn frame_sun_and_daylight(&self, world: &World) -> (SunLight, Vec3f) {
        (self.frame_start_sun(world), self.daylight_dir(world))
    }

    /// The sun the frame's rig starts from: `resolve_sun`, aimed by a
    /// world's own Sun, which steers every sun-driven system, else by the
    /// environment's key (renderer/env_sun.rs), else the rig's own.
    pub(super) fn frame_start_sun(&self, world: &World) -> SunLight {
        let mut sun = crate::sun::resolve_sun(&world.sun);
        sun.dir = self.sun_disc_centre(world, sun.dir).0;
        sun
    }

    /// The direction toward the key light's centre that the cascades and
    /// the bake take, and the cosine of the key's angular radius: a world's
    /// own Sun, else the environment's key (its radius is that bound key's,
    /// the one `env_sun_dir` turned), else `analytic_dir`, the caller's
    /// `resolve_sun` direction. A Sun and `resolve_sun` carry no radius of
    /// their own: they get the real sun's.
    pub(super) fn sun_disc_centre(&self, world: &World, analytic_dir: Vec3f) -> (Vec3f, f32) {
        if let Some(dir) = crate::world_lights::world_sun_dir(world) {
            (dir, crate::sun::SUN_COS_RADIUS)
        } else if let Some(dir) = self.env_sun_dir(world) {
            (dir, self.ibl_sun().map_or(crate::sun::SUN_COS_RADIUS, |key| key.cos_radius))
        } else {
            (analytic_dir, crate::sun::SUN_COS_RADIUS)
        }
    }

    /// The direction toward the light the frame draws `world` with (M7):
    /// its final rig's, the chain the frame runs (the start sun, the lane's
    /// rig with the environment folded in, the world's own lights last),
    /// so a world's own Sun, else the bound environment's key (the sun's or
    /// the moon's) or an authored `SunConfig.dir`, else the world's analytic
    /// sun. For a host that tests against the light itself: a held view
    /// model has no shadow map, so the host ray-tests the eye toward this.
    /// Read before a draw it is that draw's direction, unless a preparation
    /// lands in it (then the next draw's). Without an environment it is
    /// `resolve_sun`'s, aimed by a world's own Sun.
    pub fn frame_sun_dir(&self, world: &World) -> Vec3f {
        self.frame_sun(world).dir
    }

    /// The direction the next recording's shadow cascades are drawn
    /// toward. With a disc sample ([`Self::set_sun_disc_sample`]) it is the
    /// one they are fitted toward, that point of the key's disc around their
    /// snapped centre ([`crate::shadow_csm::cascade_light_dir`]); with none
    /// it is the key's centre itself, bit for bit, which the cascades snap
    /// to their 0.1 degree grid as they always have. Every other use of the
    /// sun keeps the centre. A host pass that tests its own receivers or
    /// casters against the cascades' light (a traced field's shadow, a
    /// receiver's slope bias) takes this one; one that shades takes
    /// [`Self::frame_sun_dir`].
    pub fn frame_shadow_dir(&self, world: &World) -> Vec3f {
        let (centre, cos_radius) = self.sun_disc_centre(world, crate::sun::resolve_sun(&world.sun).dir);
        match self.sun_disc_sample {
            Some(point) => crate::shadow_csm::cascade_light_dir(centre, Some((point, cos_radius))),
            None => centre,
        }
    }

    /// Shadows Off turn the lamps' shadows off with the sun's: the frame's lights light
    /// unshadowed, so no atlas face is drawn and the lit lanes drop their `local_shadows` code.
    pub(super) fn omit_lamp_shadows_when_off(&mut self) {
        if self.gpu_baker.mode() != crate::gpu_lightmap::GpuLightmapMode::Off { return; }
        for light in &mut self.frame_lights { light.shadows = false; }
    }

    /// Contact-hardening sun shadows ([`makepad_scene::PcssConfig`]) on the
    /// soft receive path: a shadow's edge widens with its distance from the
    /// caster. `None` (the default) keeps the fixed 2.5 cm filter. While the
    /// temporal resolve runs, its frame turns the filter's taps; without it
    /// they hold still on the world's texel grid.
    pub fn set_pcss(&mut self, pcss: Option<makepad_scene::PcssConfig>) {
        self.gpu_baker.set_pcss(pcss);
    }

    /// How the world is lit ([`makepad_scene::LightingMode`]). `Settled`
    /// keeps the static play area `bounds` (`None`: the static casters'
    /// bounds) in one sun cascade tile drawn once, and the movers that can
    /// shadow it in a tile fitted around them each frame
    /// ([`crate::shadow_csm::CsmLayout::PlayArea`]): no cascade seam crosses
    /// the play area, and a mover's shadow darkens only the direct sun.
    pub fn set_lighting_mode(&mut self, mode: makepad_scene::LightingMode, bounds: Option<(Vec3f, Vec3f)>) {
        self.gpu_baker.set_sun_play_area(mode, bounds);
    }

    /// The whole final rig of [`Self::frame_sun_dir`] (direction, colour,
    /// hemisphere): for a host pass that shades next to the renderer's own
    /// (a ray-marched surface) under the same light.
    pub fn frame_sun(&self, world: &World) -> SunLight {
        crate::world_lights::apply_world_sun(world, self.lane_rig(world, self.frame_start_sun(world)))
    }

    pub(super) fn atlas_daylight_key(&self, sun: &SunLight) -> u32 {
        if self.clustered_enabled { 0 } else { self.lamp_daylight_key(sun) }
    }

    /// The frame's rig in its lane (HDR: `to_hdr` and the analytic fill
    /// first) with the environment's sun, fill and legacy exposure folded
    /// in, before the world's own Sun and Sky have the last word: what the
    /// exposure meters, and, after them, what the shaders, the GI, the
    /// cascades and the bake take.
    pub(super) fn lane_rig(&self, world: &World, sun: SunLight) -> SunLight {
        let sun = if self.hdr_output {
            let mut hdr = sun.to_hdr();
            self.hdr_fill_from_sky(world, &mut hdr);
            hdr
        } else {
            sun
        };
        self.env_sun_rig(world, sun)
    }

    /// The sun direction for all backgrounds and the analytic sky the frame
    /// draws and fogs with (`None` for a gradient), given the frame's final rig `sun`
    /// (the world's own Sun and Sky applied) and its daylight direction.
    /// - When the light is the sun (a world's own Sun, or an environment
    ///   whose key is its own sun: `env_key_is_its_sun`), the sky's sun is
    ///   the light's direction, wherever it is aimed: an authored
    ///   `SunConfig.dir` (a look, a host's eased clock) moves the disc and
    ///   the gradient with the light and its shadows, not on the map's bake
    ///   grid a preparation late.
    /// - Otherwise day or night is the daylight switches' (N1): under a
    ///   moonlit map, or between the sun's fade and the moon's rise, the sky
    ///   follows the map's own sun while the moon (or nothing) lights.
    /// Without an environment both are the rig's direction, as before.
    pub(super) fn frame_sky(&self, world: &World, sun: &SunLight, daylight: Vec3f, shows_environment: bool) -> (Vec3f, Option<crate::sky::SkyFrame>) {
        let light_is_the_sun = crate::world_lights::world_sun_dir(world).is_some() || self.env_key_is_its_sun(world);
        let dir = if light_is_the_sun { sun.dir } else { daylight };
        (dir, analytic_sky_frame(world, dir, shows_environment, self.hdr_output, self.sky_clock))
    }

    pub(super) fn dome_draw<'a>(
        &'a mut self, cx: &mut Cx, frame: Option<&'a crate::sky::SkyFrame>, control: Vec4f,
        gradient: &'a mut DrawSceneSky, analytic: Option<&'a mut DrawSceneSkyAnalytic>,
    ) -> DomeDraw<'a> {
        if let (Some(frame), Some(stock)) = (frame, analytic) {
            let (stars, gain) = self.star_binding(cx);
            let draw = self.sky_hook.as_mut().and_then(|h| h.analytic(cx, control)).unwrap_or(stock);
            draw.cube.draw_vars.set_texture(0, &stars);
            DomeDraw::Analytic(draw, frame, gain)
        } else {
            let draw = self.sky_hook.as_mut().and_then(|h| h.gradient(cx, control)).unwrap_or(gradient);
            DomeDraw::Gradient(draw)
        }
    }

    /// March this frame's slice of the world's clouds, lit by the last frame's rig.
    fn record_clouds(&mut self, cx: &mut Cx3d, world: &World, scene: &SceneState3D) {
        let layer = world.sky.as_ref().and_then(|s| s.clouds).filter(|l| l.visible() && self.stage.shows_sky() && cx.cx.gpu_info().float16_blend_targets);
        let (Some(layer), Some(sun)) = (layer, self.screen_ao_sun) else {
            if layer.is_none() && self.ibl.clouds.now().is_some() { self.ibl.clouds.release(cx.cx); }
            return;
        };
        let light = crate::cloud_dome::CloudLight { toward: sun.dir, sun: sun.color, sky: sun.sky, ground: sun.ground };
        let sky = crate::cloud_dome::CloudSky::new(layer, light, scene.camera_pos, scene.time);
        self.ibl.clouds.record(cx.cx, sky, self.fx.budget.tier.cloud_texels);
    }

    /// Encode the whole 3D scene for one view. `draw_list` is the host's
    /// scene draw list (begun/ended here, exactly as before the move).
    pub fn draw_scene(
        &mut self,
        cx: &mut Cx3d,
        draw_list: &mut DrawList,
        draws: &mut SceneDraws,
        world: &World,
        scene_state: SceneState3D,
    ) -> RenderStats {
        self.draw_scene_full(cx, draw_list, draws, world, scene_state, None, None)
    }

    /// [`draw_scene`] plus an optional skinned-character batch. This is the
    /// scene's own draw: its world's environment is the one the renderer
    /// prepares, binds and drops (see [`Self::draw_scene_aux`] for a draw of
    /// the same frame that is not the scene's), unless the renderer draws
    /// another renderer's environment (a fork: [`Self::mirror_environment_from`]),
    /// which it then draws as it was mirrored.
    pub fn draw_scene_full(
        &mut self,
        cx: &mut Cx3d,
        draw_list: &mut DrawList,
        draws: &mut SceneDraws,
        world: &World,
        scene_state: SceneState3D,
        skinned: Option<SkinnedBatch>,
        models_draw: Option<&mut DrawSceneSkinned>,
    ) -> RenderStats {
        self.draw_scene_scoped(cx, draw_list, draws, world, scene_state, skinned, models_draw, EnvScope::Scene)
    }

    /// A draw of the same frame that is not the scene's own: a map the scene
    /// reads (a contact or id map drawn from another camera with its own
    /// world), recorded between or before the scene's draws. It takes no part
    /// in the environment: `world.environment` is not resolved, so what the
    /// scene's draws prepared, are preparing or found unbuildable stays as it
    /// is (a world with the default environment resolved here would drop the
    /// scene's textures and cancel its preparation on every recording, and a
    /// host that waits for `environment_pending` would never see it land),
    /// and the draw shows whatever the scene's last draw bound. It fits and
    /// binds no sun cascades and takes the last scene's local lights. A
    /// world that is the scene's own with some items taken out (a mirror,
    /// the frame behind glass) goes through [`Self::draw_scene_view`].
    pub fn draw_scene_aux(
        &mut self,
        cx: &mut Cx3d,
        draw_list: &mut DrawList,
        draws: &mut SceneDraws,
        world: &World,
        scene_state: SceneState3D,
        models_draw: Option<&mut DrawSceneSkinned>,
    ) -> RenderStats {
        self.draw_scene_scoped(cx, draw_list, draws, world, scene_state, None, models_draw, EnvScope::Aux)
    }

    /// The frame's scene seen again: a mirror's view, or the frame behind
    /// glass, from a world that is the scene's with some items taken out.
    /// Record it after the scene's own draw ([`Self::draw_scene_full`]) in
    /// the same drawing: it resolves no environment and fits no sun
    /// cascades, it binds the ones that draw fitted (one sun, one set of
    /// shadows per frame) and declares that its pass reads their pass, so
    /// they paint before it whatever the passes' order. It shares the scene's
    /// local lights and shadow atlas, assigning the lights to its own camera's
    /// grid. A view recorded before its scene draw keeps the last scene's grid,
    /// binds no sun cascades and says so once. A renderer's first draw builds
    /// its initial local light set. Like an aux draw, a view takes no screen
    /// AO and keeps the GI fill for the scene's next draw.
    pub fn draw_scene_view(
        &mut self,
        cx: &mut Cx3d,
        draw_list: &mut DrawList,
        draws: &mut SceneDraws,
        world: &World,
        scene_state: SceneState3D,
        models_draw: Option<&mut DrawSceneSkinned>,
    ) -> RenderStats {
        self.draw_scene_scoped(cx, draw_list, draws, world, scene_state, None, models_draw, EnvScope::View)
    }

    /// A view draw's sun cascades: the ones this drawing's scene draw fitted,
    /// read from their pass, or none (and one log line per drawing) when no
    /// scene draw ran before it in this drawing. True when it binds them.
    pub(super) fn bind_view_cascades(&mut self, cx: &mut CxDraw) -> bool {
        let drawing = cx.cx.drawing_id();
        if self.gpu_baker.csm_fitted_in(drawing) {
            self.gpu_baker.set_csm_unbound(false);
            if let Some(pass) = self.gpu_baker.cascade_pass() {
                cx.read_pass_id(pass);
            }
            return true;
        }
        self.gpu_baker.ensure_csm_fallback(cx.cx);
        let stale = self.gpu_baker.csm_binding().is_some_and(|(frame, _, _)| frame.on);
        self.gpu_baker.set_csm_unbound(true);
        let previous_lights = self.clustered.active(self.clustered_enabled)
            && self.clustered.drawing != Some(drawing);
        if (stale || previous_lights) && self.view_unfitted_logged != Some(drawing) {
            self.view_unfitted_logged = Some(drawing);
            log!("render: a view drawn before its scene's draw (drawing {drawing}): using the last local light set with no sun cascades; record the scene's draw_scene_full first");
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_scene_scoped(
        &mut self,
        cx: &mut Cx3d,
        draw_list: &mut DrawList,
        draws: &mut SceneDraws,
        world: &World,
        scene_state: SceneState3D,
        skinned: Option<SkinnedBatch>,
        models_draw: Option<&mut DrawSceneSkinned>,
        scope: EnvScope,
    ) -> RenderStats {
        // Image-based lighting for the materials that ask for it (before
        // the items choose their materials), then whether shiny stock
        // models take the engine's IBL program this frame (installed here;
        // each list's diffuse pass decides again from the program's
        // variant for this frame's features, before any lane walks that
        // list), then the world's generic items ride the
        // placed models for this frame. An aux draw resolves nothing and a
        // fork's draws resolve nothing (they draw the live renderer's,
        // mirrored); the stock decision then reads the texture that is
        // bound, the scene's. First, after a live edit, what the renderer
        // derived from the shaders' defaults is derived again (variants.rs).
        self.follow_reload(cx.cx);
        self.apply_pending_sampler_clamp(cx.cx);
        self.restore_textures(cx.cx);
        if matches!(scope, EnvScope::Scene) { self.set_environment_clouds(cx.cx, world.sky.as_ref().and_then(|s| s.clouds)); }
        self.resolve_ibl_for(cx.cx, &world.environment, scope);
        if matches!(scope, EnvScope::Scene) {
            self.update_reflection_probes(cx.cx, &world.rooms, world.rooms_rev, scene_state.camera_pos);
        }
        let pass_id = cx.current_pass_id();
        self.prepare_stock_ibl(cx.cx, pass_id);
        self.push_item_instances(cx.cx, world, pass_id);
        // The trampled-grass field once per host update, for the scene's
        // own draw (an aux draw's camera never moves it).
        if matches!(scope, EnvScope::Scene) {
            self.record_trample(cx);
            self.record_clouds(cx, world, &scene_state);
            self.update_proxy_city(cx.cx, world);
        }
        // An aux draw (a contact or id map) takes no screen AO: the AO is made from the scene's
        // depth after these maps draw, so a map that bound it would read a texture written after
        // it, and be owed a paint in every repaint after a recording.
        let ssao = if matches!(scope, EnvScope::Aux | EnvScope::View) { self.ssao.take() } else { None };
        // An aux map reads no GI screen cache, and keeps the scene's fill and render origin for the
        // scene's next draw.
        let aux_view = if matches!(scope, EnvScope::Aux | EnvScope::View) {
            Some((self.gi.last_scene_origin, self.gi.take_screen_view()))
        } else { None };
        // The sun cascades are the scene's, fitted once in its own draw. An aux
        // map shades nothing with the sun: it runs none and binds none, so it
        // can be recorded before or after the scene's draw. A view runs none
        // and binds the scene's.
        let viewed = match scope {
            EnvScope::Scene => {
                self.gpu_baker.set_csm_unbound(false);
                false
            }
            EnvScope::Aux => {
                self.gpu_baker.ensure_csm_fallback(cx.cx);
                self.gpu_baker.set_csm_unbound(true);
                false
            }
            EnvScope::View => self.bind_view_cascades(cx.cx),
        };
        let mut stats = self.draw_scene_inner(cx, draw_list, draws, world, scene_state, skinned, models_draw, scope);
        self.gpu_baker.set_csm_unbound(false);
        self.clustered.unbind();
        if viewed {
            // the frame's shadows, as its scene draw left them
            stats.csm_whole = self.gpu_baker.csm_whole;
        }
        if let Some((scene_origin, view)) = aux_view {
            self.gi.last_scene_origin = scene_origin;
            self.gi.restore_screen_view(view);
        } else {
            // A fill answers just the next scene draw.
            self.gi.restore_screen_view(None);
        }
        if let Some(ssao) = ssao {
            self.ssao = Some(ssao);
        }
        self.pop_item_instances();
        stats
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_scene_inner(
        &mut self,
        cx: &mut Cx3d,
        draw_list: &mut DrawList,
        draws: &mut SceneDraws,
        world: &World,
        scene_state: SceneState3D,
        skinned: Option<SkinnedBatch>,
        mut models_draw: Option<&mut DrawSceneSkinned>,
        scope: EnvScope,
    ) -> RenderStats {
        let cascades = matches!(scope, EnvScope::Scene);
        // The first draw also establishes a light set for secondary draws that
        // precede the scene.
        let build_lights = cascades || self.clustered.drawing.is_none();
        self.blended_models.clear();
        self.glass_models.clear();
        let mut stats = RenderStats::default();
        // The placed list's static blocks for this frame (draw_models.rs):
        // the cascades' mover collection and the model lanes' cull read them.
        self.apply_model_lod_chains();
        self.placed_blocks.set_padded(self.custom_draws.iter().filter(|(_, d)| d.draws_apart()).map(|(name, _)| name.as_str()));
        self.placed_blocks.refresh(&self.static_models, &self.placed_models, self.placed_scene_signature);
        let camera_pos = scene_state.camera_pos;
        // Target pixels, including this pass's DPI or offscreen render scale, or
        // the output's where the temporal resolve rebuilds a smaller scene.
        // XR records one model list for both eyes; like eye_pos below, use
        // the left eye, with the runtime's actual projection and target size.
        let pass_id = cx.current_pass_id();
        let mut raster = (0, 0);
        let mut cull_projection = scene_state.projection;
        let lod_scale = if matches!(cx.passes[pass_id].parent, CxDrawPassParent::Xr) {
            cx.cx.xr_pass_eyes().map_or(1.0, |([(_, projection), _], size)| {
                crate::lod_view::lod_projection_scale(&projection, size.y as f32)
            })
        } else {
            // The recording stack may carry display DPI; the pass's own DPI
            // is the raster density (also handles hosts changing it after begin).
            let view_height_px = cx.passes[pass_id].dpi_factor.and_then(|dpi| {
                cx.cx.get_pass_rect(pass_id, dpi).map(|rect| {
                    let size = Cx::pass_pixel_size(rect.size, dpi);
                    if self.element_reach.is_none() && cx.passes[pass_id].pass_uniforms.msaa_samples <= 1.0
                        && scene_state.viewport_rect.size == rect.size
                    {
                        // TAA moves the sample relative to the scene. Only a
                        // known projection can reject subpixel footprints.
                        let projection = cx.passes[pass_id].pass_uniforms.camera_projection;
                        if projection == scene_state.projection || projection == crate::jittered_projection(
                            scene_state.projection, self.taa_jitter(), (size.0 as f32, size.1 as f32),
                        ) {
                            cull_projection = projection;
                            raster = size;
                        }
                    }
                    size.1 as f32
                })
            }).unwrap_or(0.0);
            let view_height_px = view_height_px * self.taa.upscale_of(cx.drawing_id(), pass_id);
            crate::lod_view::lod_projection_scale(&scene_state.projection, view_height_px)
        } * self.lod_bias / self.fx.budget.detail_distance_scale;
        // The stage the scene draw list carries (identity on an MR box stage, whose stage
        // rides in the XR eye views instead: shaders then see world coordinates).
        let stage_matrix = self.draw_stage_matrix();
        if self.stage.mode != StageMode::Flat {
            let scene_to_room = if self.stage.mode == StageMode::MrBox { self.stage.matrix() } else { Mat4f::identity() };
            cx.cx.xr_set_scene_to_room(scene_to_room);
        }
        let cluster_view = (self.stage.mode == StageMode::Flat).then(|| (
            Mat4f::mul(&scene_state.view, &stage_matrix), scene_state.projection,
        ));
        // CPU frustum for per-frame instance culling AND the Realtime
        // bake's visible-region scheduling, in the same world units the
        // instance transforms use (the stage rides inside the clip matrix).
        // In XR the runtime draws with its own eye matrices (see stage.rs),
        // not scene_state's camera: the frustum is then the union of the
        // eyes the next XR frame draws with (what either eye sees draws).
        // Static slabs keep all rows. Only the ranges drawn change with the view.
        // An MR box stage: what lies in the box draws (it is small; the eyes see all of it).
        let frustum_val = if let Some(clip) = self.clip_box_from_world() {
            Some(Frustum::from_clip_matrix(&clip))
        } else if self.stage.mode == StageMode::Flat {
            Some(Frustum::from_clip_matrix(&Mat4f::mul(
                &cull_projection,
                &Mat4f::mul(&scene_state.view, &stage_matrix),
            )).rasterized(raster.0, raster.1))
        } else {
            cx.cx.xr_eye_matrices().map(|[(view_l, projection_l), (view_r, projection_r)]| Frustum::from_clip_matrices(
                &Mat4f::mul(&projection_l, &Mat4f::mul(&view_l, &stage_matrix)),
                &Mat4f::mul(&projection_r, &Mat4f::mul(&view_r, &stage_matrix)),
            ))
        };
        let frustum = frustum_val.as_ref();
        // Where the eye really is in the world: the game camera, except on an MR box stage,
        // whose eye is the headset's, through the stage (far off at a small scale). Levels of
        // detail, impostors and grass are picked, and shading views from, there; shadow
        // scheduling, lights and streaming stay centred on the game camera (the followed
        // subject), while caster LODs share the drawn models' eye and scale.
        // (The left eye's view of the world: its view in the room times the stage.)
        let eye_view = match (self.stage.mode, cx.cx.xr_eye_matrices()) {
            (StageMode::MrBox, Some([(view, _), _])) => Some(Mat4f::mul(&view, &self.stage.matrix())),
            _ => None,
        };
        let eye_pos = eye_view.map_or(camera_pos, |v| {
            let w = v.invert().transform_vec4(vec4(0.0, 0.0, 0.0, 1.0));
            vec3f(w.x, w.y, w.z) * (1.0 / w.w)
        });
        // Which tier serves the DYNAMIC casters this frame — the ONE
        // decision point (gpu_lightmap::dynamic_shadow_tiers) both the
        // draw gates below and the mover collection consume, so the
        // settings/F8 mode switch flips the complete contract atomically.
        let tiers = crate::gpu_lightmap::dynamic_shadow_tiers(self.gpu_baker.mode());
        // A sun hour that moves makes this a clock-driven sky (`sky_clock`).
        let hour = world.sun.time_of_day.filter(|_| world.sun.dir.is_none());
        if hour.is_none() {
            self.sky_clock = false;
        } else if self.sky_hour.is_some() && self.sky_hour != hour {
            self.sky_clock = true;
        }
        self.sky_hour = hour;
        // The daylight switches and the lamps (N1, I1c), and the sun the
        // frame's rig starts from (frame_lamps also sets `lamp_level`).
        let (sun, daylight) = if build_lights {
            self.frame_lamps(world, camera_pos)
        } else {
            self.frame_sun_and_daylight(world)
        };
        if cascades {
            stats.stream_lights = self.frame_stream_lights;
            stats.vehicle_lamps = self.frame_vehicle_lamps;
        }
        // HDR output: every light below (sun, fill, lamps, fog) switches to
        // linear scene-referred values here, once, so shaders, the cluster
        // list and the GI relight all see the same convention.
        let env = self.env_lighting(world);
        // The lanes that take the environment's IBL lookups carry the
        // scale the rig's fill is made with below, and keep a fill the
        // world authors (renderer/stock_ibl.rs).
        self.resolve_ibl_lane(world, env.as_ref());
        let sun = if self.hdr_output {
            if build_lights { self.scale_frame_lights_hdr(); }
            // The environment's sun and fill (renderer/env_sun.rs; the lane
            // is HDR here, so nothing is exposed in the values).
            let hdr = self.lane_rig(world, sun);
            // Exposure. An environment meters ITSELF: the key is the map's
            // mean luminance (its sun included) in the lane's units, so
            // the dome, the fill and the sun it lights with land at
            // mid-grey together, and a script's dimmed sun stays dim.
            // Without one, exposure is metered on the UNAUTHORED rig for
            // this sun position: a script that dims its sun or ambient (a
            // moonlit arena) means dark, and metering its own dim light
            // would lift it back to mid-grey. `game.sky` exposure_ev biases
            // either.
            self.hdr_exposure = match env.as_ref() {
                Some(env) => crate::sun::env_exposure(env),
                None if world.sun.color.is_some() || world.sun.ambient.is_some() => {
                    let mut stock = world.sun.clone();
                    stock.color = None;
                    stock.ambient = None;
                    let mut metered = crate::sun::resolve_sun(&stock).to_hdr();
                    self.hdr_fill_from_sky(world, &mut metered);
                    metered.hdr_exposure()
                }
                None => hdr.hdr_exposure(),
            };
            if let Some(ev) = world.sky.as_ref().map(|s| s.exposure_ev).filter(|ev| ev.is_finite() && *ev != 0.0) {
                self.hdr_exposure *= 2.0f32.powf(ev.clamp(-8.0, 8.0));
            }
            if self.clustered_frames % 240 == 0 && std::env::var_os("MAKEPAD_HDR_STATS").is_some() {
                log!("hdr: exposure {:.3}, sun {:?} sky {:?} ground {:?} dir {:?} env {}", self.hdr_exposure, hdr.color, hdr.sky, hdr.ground, hdr.dir, env.is_some());
            }
            hdr
        } else {
            // Legacy lane: the environment's values carry its own exposure.
            let sun = self.lane_rig(world, sun);
            if self.clustered_frames % 240 == 0 && std::env::var_os("MAKEPAD_HDR_STATS").is_some() {
                log!("legacy: sun {:?} sky {:?} ground {:?} dir {:?} env {}", sun.color, sun.sky, sun.ground, sun.dir, env.is_some());
            }
            sun
        };
        // The world's own lights (documents, kits; none in a game world) are
        // in the lane's units already: they join after the rig's HDR gains,
        // and its Sun and Sky replace the rig's key and fill.
        let sun = crate::world_lights::apply_world_sun(world, sun);
        if build_lights {
            crate::world_lights::append_world_lights(world, &mut self.frame_lights);
            if let Some(lights) = &self.review_lights { self.frame_lights.clone_from(lights); }
        }
        self.apply_lighting(&world.lighting);
        self.prepare_ssr_camera(cx.current_pass_id(), camera_pos);
        self.clustered.lin_ctl = self.lin_ctl();
        // A view rebuilt at a higher resolution reads the mips that
        // resolution would.
        let upscale = self.taa.upscale_of(cx.drawing_id(), pass_id);
        self.clustered.lod_ctl = [-upscale.log2(), 1.0 / upscale];
        self.clustered.key_spec = self.key_spec(world, sun.dir);
        self.clustered.key_tint = self.ibl_key_tint();
        if build_lights { self.omit_lamp_shadows_when_off(); }
        let local_shadows = self.clustered_enabled && self.frame_lights.iter().any(|l| l.shadows);
        // Character palettes pack BEFORE the cascades encode: the skinned
        // depth passes bind the same texture the visible draw does.
        match &skinned {
            Some(batch) => self.pack_skin_palettes(cx.cx, &batch.items, &mut stats),
            None => { self.skin_joint_bases.clear(); self.skin_morph_bases.clear(); }
        }
        // The frame's caster lists reuse the renderer's buffers (taken here, put back below).
        let mut lm_movers = std::mem::take(&mut self.frame_movers);
        lm_movers.clear();
        // Only the scene's own draw fits the sun cascades (and collects their casters).
        let sun_casters = tiers.csm && cascades;
        if sun_casters || (local_shadows && build_lights) {
            self.ensure_entity_caster_geometries(cx.cx);
            let mut static_movers = std::mem::take(&mut self.frame_static_movers);
            self.collect_lm_movers(world, eye_pos, lod_scale, skinned.as_ref().map(|b| b.items.as_slice()), &mut static_movers, &mut lm_movers);
            self.frame_static_movers = static_movers;
            if !self.world_atlas_required() {
                self.append_unbaked_world_casters(cx.cx, world, &mut lm_movers);
            }
        }
        if cascades {
            let items = skinned.as_ref().map(|b| b.items.as_slice());
            self.collect_object_motion(cx.cx, pass_id, world, items, eye_pos, lod_scale, frustum);
        }
        // The camera slice the Realtime cascades fit to: the far-plane
        // corners of the host's stable projection or this view, unprojected
        // (far = clip z +w in every backend). Flat stage only — in XR the runtime owns
        // the eye matrices, and the baker falls back to eye-centered rings.
        let csm_view = (sun_casters && self.stage.mode == StageMode::Flat)
            .then(|| {
                let clip = Mat4f::mul(
                    self.csm_fit_projection.as_ref().unwrap_or(&scene_state.projection),
                    &Mat4f::mul(&scene_state.view, &stage_matrix),
                );
                let inv = clip.invert();
                let corner = |x: f32, y: f32, z: f32| {
                    let p = inv.transform_vec4(vec4(x, y, z, 1.0));
                    if p.w.abs() < 1.0e-9 {
                        None
                    } else {
                        Some(vec3f(p.x / p.w, p.y / p.w, p.z / p.w))
                    }
                };
                Some(crate::shadow_csm::CsmView {
                    cam: camera_pos,
                    near_corners: [
                        corner(-1.0, -1.0, 0.0)?,
                        corner(1.0, -1.0, 0.0)?,
                        corner(-1.0, 1.0, 0.0)?,
                        corner(1.0, 1.0, 0.0)?,
                    ],
                    far_corners: [
                        corner(-1.0, -1.0, 1.0)?,
                        corner(1.0, -1.0, 1.0)?,
                        corner(-1.0, 1.0, 1.0)?,
                        corner(1.0, 1.0, 1.0)?,
                    ],
                    focus_distance: self.csm_focus.unwrap_or(0.0),
                })
            })
            .flatten();
        // The GPU light bake + cascades: encode this frame's passes (they
        // render BEFORE this scene pass, so a delivered atlas / fresh
        // cascade set is never sampled stale — no readback, no upload).
        // The camera the pass draws with, a temporal resolve's offset included.
        let clip = (self.stage.mode == StageMode::Flat && self.clip_box_from_world().is_none()).then(|| Mat4f::mul(
            &cull_projection,
            &Mat4f::mul(&scene_state.view, &stage_matrix),
        ));
        self.prepare_occlusion(cx.cx, clip.as_ref(), camera_pos, &mut stats);
        // The streamed world: uploads, residency, selection, occlusion and
        // its shadow casters — before the cascades that draw them.
        if self.stream.is_some() {
            self.stream_prepare(cx.cx, camera_pos, frustum);
        }
        if local_shadows && build_lights {
            self.sync_local_static_casters(cx.cx, world);
        }
        if sun_casters || local_shadows && build_lights {
            crate::gpu_lightmap::ShadowRows::register(
                &mut self.gpu_baker.csm_rows, self.csm_static_casters.iter().chain(&self.csm_world_primitives),
                &mut self.clustered.shadows.static_rows, &self.frame_local_statics.meshes,
            );
        }
        if cascades {
            self.gpu_baker.set_grid_lod_scale(lod_scale);
            // Contact-hardening shadows turn with the temporal resolve's frame.
            self.gpu_baker.set_csm_temporal_phase(self.taa_active().then(|| self.taa_frame_index()));
            let sun_movers = if tiers.csm { lm_movers.as_slice() } else { &[] };
            self.run_gpu_lightmap(cx.cx, world, sun_movers, csm_view.as_ref(), camera_pos);
            let (csm_statics, csm_movers, csm_us) = self.gpu_baker.csm_frame_stats();
            stats.csm_static_casters = csm_statics as u64;
            stats.csm_movers = csm_movers as u64;
            stats.csm_encode_us = csm_us;
            stats.csm_draws = self.gpu_baker.csm_draws() as u64;
            stats.csm_kept = self.gpu_baker.csm_kept;
            stats.csm_whole = self.gpu_baker.csm_whole;
            stats.csm_gpu_ms = self.gpu_baker.csm_gpu_ms();
        }
        if self.clustered_enabled && build_lights {
            if local_shadows && self.world_atlas_required() {
                self.append_unbaked_world_casters(cx.cx, world, &mut lm_movers);
            }
            stats.clustered = self.clustered.update_with_shadows(cx.cx, &self.frame_lights, cluster_view,
                camera_pos, &self.frame_local_statics, &lm_movers);
        } else if self.clustered.active(self.clustered_enabled) {
            if matches!(scope, EnvScope::View) && self.clustered.drawing == Some(cx.drawing_id()) {
                stats.clustered = self.clustered.view(cx.cx, pass_id, cluster_view);
                if self.clustered.shadows.has_faces() {
                    if let Some(atlas) = self.clustered.shadows.pass_id() {
                        cx.read_pass_id(atlas);
                    }
                }
            } else {
                stats.clustered = self.clustered.view_stats();
            }
        } else if build_lights {
            // The legacy lane's list: the drawing's later draws take it.
            self.clustered.drawing = Some(cx.drawing_id());
        }
        // After the cluster list and its shadows are this frame's.
        self.prepare_volume_fog_lighting(cx.current_pass_id(), sun, camera_pos);
        self.screen_ao_sun = Some(sun);
        self.frame_movers = lm_movers;
        if !self.review_gi { self.update_settled_gi(world, &sun, camera_pos); }
        if !self.review_gi { self.gi.flush_retired(cx.cx); }
        if !self.review_gi && self.gi.mode()!=crate::GiMode::Off && self.clustered_enabled && cx.gpu_info().float_color_targets {
            self.run_fast_gi(cx, world, camera_pos, &scene_state, skinned.as_ref().map(|b| b.items.as_slice()), &sun, &mut stats);
        }
        // Glass and refracting water share the same opaque scene copy.
        let refract = draws.water.is_some() && super::water::reflective_water(world);
        let mut split = self.open_glass_view(cx, cascades, refract);
        if split.is_none() {
            draw_list.begin_always(cx);
        }
        let list_id = split.as_ref().map_or(draw_list.id(), |view| view.opaque_list.id());
        cx.begin_scene_3d(scene_state);
        // The environment as the background, first (a world that asks). It
        // replaces the dome below once its full-resolution map is up; the
        // legacy lane meters it with the sky's exposure compensation.
        let exposure_ev = world.sky.as_ref().map(|s| s.exposure_ev).filter(|ev| ev.is_finite()).unwrap_or(0.0);
        // MR puts the game on your real floor: the room supplies the
        // horizon, so the game's own environment would only paint over the
        // passthrough feed.
        let shows_environment = self.stage.shows_environment();
        // The analytic (Preetham) sky replaces the hand-painted gradient
        // wherever the script kept the DEFAULT dome colours — a script that
        // authored its own top/ground colours keeps its gradient. The
        // horizon colour stays customisable either way: it only ever tinted
        // the FOG, and in analytic mode the fog instead comes from the
        // model's own tone-mapped horizon so sky and haze agree.
        // Its sun sits where the light is when the light is the sun, else
        // where the daylight switches say (N1: `frame_sky`). A host's sky
        // hook reads that same direction.
        let (sky_sun, sky_frame) = self.frame_sky(world, &sun, daylight, shows_environment);
        let sky_control = self.sky_hook.as_ref().map_or(Vec4f::default(), |_| {
            let dir = sky_sun.normalize();
            vec4(dir.x, dir.y, dir.z, if self.hdr_output { 1.0 } else { 0.0 })
        });
        // Camera-relative rendering: world geometry shifts by the render
        // origin on the GPU (the pass view was rebuilt around it by the
        // host's `Renderer::set_pass_camera`); CPU-side culling, cascades
        // and clusters above keep working in true world space.
        let origin = self.render_origin_for(camera_pos);
        self.gi.last_scene_origin = origin;
        let scene_view_transform = if origin == Vec3f::default() { stage_matrix } else {
            let mut shift = Mat4f::identity();
            shift.v[12] = -origin.x;
            shift.v[13] = -origin.y;
            shift.v[14] = -origin.z;
            Mat4f::mul(&shift, &stage_matrix)
        };
        if cascades { self.gi.set_scene_view(cx, pass_id, scene_view_transform); }
        let previous_world = cx.set_scene_world_transform_3d(scene_view_transform);
        // The stage rides on the draw list's view transform: every game
        // shader computes `draw_list.view_transform * transform`, so one
        // uniform scales and anchors sky, terrain, cubes and characters
        // together. The instance transforms below stay in world units, which
        // is why the cached static slabs survive a stage change untouched.
        // (The view matrix cannot carry this — in XR the runtime overwrites
        // camera_view/_r with its own eye matrices every frame.)
        cx.cx.draw_lists[list_id]
            .draw_list_uniforms
            .view_transform = scene_view_transform;
        // An MR box stage clips the scene list to its box (the XR shader variant's depth_clip;
        // every other stage and the window variant never test it).
        {
            let uniforms = &mut cx.cx.draw_lists[list_id].draw_list_uniforms;
            match self.clip_box_from_world() {
                Some(clip) => {
                    uniforms.xr_clip_on = 1.0;
                    uniforms.xr_clip = clip;
                }
                None => uniforms.xr_clip_on = 0.0,
            }
        }
        // One sun for every shader this frame (sun.rs): the frame's rig from
        // above (its lane, the environment's sun, fill and legacy exposure,
        // the world's own lights last), the one the lamps, the cascades and
        // the bake took too. Written before any batch begins, because
        // instance fields are snapshotted per draw and uniforms are captured
        // when the draw item opens. C8 reads these three lines (frame,
        // shaders, bake) against each other: one sun at every site.
        if self.clustered_frames % 240 == 0 && std::env::var_os("MAKEPAD_HDR_STATS").is_some() {
            log!("rig: dir {:?} color {:?} sky {:?} ground {:?}", sun.dir, sun.color, sun.sky, sun.ground);
        }

        // SDF-atlas sun era: the sidecars bake against one sun elevation.
        // An EXPLICIT sun change (OnChange's only kind — the day cycle
        // forces Realtime, where the SDF tier is off) drops the caches and
        // re-tries the sidecars against the new sun; a caster whose sidecar
        // disagrees falls to the blob tier. No runtime re-bake exists.
        {
            let len = sun.shadow_len_per_unit();
            if (len - self.sdf_baked_sun_len).abs() > 1.0e-3 {
                self.sdf_baked_sun_len = len;
                self.sdf_atlas_tex.clear();
                self.model_sdf_tex.clear();
            }
        }

        // Fog only exists once the script asked for a sky.
        let (fog_color, fog_density) = match &world.sky {
            Some(sky) if shows_environment => {
                let c = if self.hdr_output {
                    // Linear horizon radiance; an authored gradient keeps
                    // its authored brightness through the exposure.
                    sky_frame.as_ref().map(|frame| frame.fog_linear * HDR_SKY_GAIN).unwrap_or_else(|| {
                        srgb_to_linear(vec3(sky.horizon.x, sky.horizon.y, sky.horizon.z))
                            * (1.0 / self.hdr_exposure)
                    })
                } else {
                    sky_frame
                        .as_ref()
                        .map(|frame| frame.fog_rgb)
                        .unwrap_or(vec3(sky.horizon.x, sky.horizon.y, sky.horizon.z))
                };
                (c, sky.fog)
            }
            _ => (vec3(0.75, 0.87, 0.96), 0.0),
        };
        // The world environment's fog, when it names one. Under `Fog::Host`
        // a prepared environment that is the background lends its horizon
        // band as the COLOUR (the haze, the water's horizon and the stock
        // lanes' `sky_env` horizon then agree with the dome); the density
        // stays the host's, and under the host's own sky so does the colour.
        let (fog_color, fog_density) = match crate::world_lights::world_fog(world) {
            Some(fog) => fog,
            None => (self.env_fog_color(world, shows_environment).unwrap_or(fog_color), fog_density),
        };
        // HDR lane: per-pixel exponential height fog (clustered.rs
        // scene_fog) with the game's density at the base height.
        // A world's linear or exp2 fog is fogged with distance as it says.
        // The post pass belongs to the host even when opaque draws are
        // currently recording into the refraction child.
        // A medium the effects quality thins hands its share back to this haze.
        let haze_share = if self.volume_fog_active_for(pass_id) { 1.0 - self.volume_fog.share } else { 1.0 };
        let fog_density = fog_density * haze_share;
        let fog_on = self.hdr_output && fog_density > 0.0;
        self.clustered.fog_ctl = match (fog_on, &world.environment.fog) {
            (false, _) => [0.0; 4],
            (true, makepad_scene::Fog::Linear { start, end, .. }) if world.environment.validate().is_ok() => [*start, *end, 1.0, 1.0],
            (true, makepad_scene::Fog::Exp2 { .. }) if world.environment.validate().is_ok() => [0.0, 0.0, 2.0, 1.0],
            (true, _) => [HDR_FOG_BASE, 1.0 / HDR_FOG_SCALE_HEIGHT, 0.0, 1.0],
        };
        // Under water: every shader already fogs, so the whole view turns
        // into the water's colour by swapping the fog for the water's own
        // (exp2, as far as the water is clear) — no extra pass.
        let underwater = world.water.as_deref()
            .filter(|_| shows_environment)
            .and_then(|w| super::water::eye_under_surface(w, eye_pos, world.water_time, Some(&world.water_pulses)));
        // An MR box: the world is seen from the room, not through the air of the world (the eye
        // stands kilometres off at a small scale): no fog.
        let fog_density = if self.stage.mode == StageMode::MrBox { 0.0 } else { fog_density };
        if self.stage.mode == StageMode::MrBox {
            self.clustered.fog_ctl = [0.0; 4];
        }
        let (fog_color, fog_density) = match &underwater {
            Some(v) => {
                let c = super::water::in_scatter(&v.look, &sun);
                if self.hdr_output {
                    self.clustered.fog_ctl = [0.0, 0.0, 2.0, 1.0];
                }
                (c, 0.6 / v.look.clarity.max(0.5) * haze_share)
            }
            None => (fog_color, fog_density),
        };
        // One fog model in this frame, including material families that
        // otherwise pick the underwater analytic override above.
        let fog_density = if haze_share <= 0.0 { 0.0 } else { fog_density };
        if haze_share <= 0.0 { self.clustered.fog_ctl = [0.0; 4]; }
        self.clustered.uw = if shows_environment && underwater.is_none() && !(refract && split.is_some()) {
            super::water::water_column(world.water.as_deref(), camera_pos, &sun)
        } else {
            [[0.0; 4]; 3]
        };
        self.clustered.fog_eye = [camera_pos.x, camera_pos.y, camera_pos.z, fog_density];
        // Aerial perspective (clustered.rs scene_fogged) for the HDR lane's
        // air; under water the water is the fog and scatters no sunlight.
        let hue = sun.color * (1.0 / sun.color.x.max(sun.color.y).max(sun.color.z).max(1e-4));
        (self.clustered.fog_sun, self.clustered.fog_glow) = if fog_on && underwater.is_none() {
            ([sun.dir.x, sun.dir.y, sun.dir.z, AERIAL_FORWARD], [hue.x, hue.y, hue.z, AERIAL_SPREAD])
        } else {
            ([0.0; 4], [0.0; 4])
        };
        apply_sun(cx.cx, draws, &sun, fog_color);
        // The ground light field for the cube family (statics AND dynamics —
        // a mover crossing a baked shadow should darken). Uniforms, not
        // instance lanes: the packed slab layout stays untouched.
        {
            let lm_tex = self.lightmap_texture(cx.cx);
            // The shadow-top plane: a raised slab or ramp top compares its
            // fragment height against the height the shadow was measured
            // at, instead of wearing the grass-level shadow under it.
            let (top_tex, top_base, top_range) = self.lm_top_binding(cx.cx);
            let (lm_rect, lm_world) = self.lm_ground.unwrap_or_default();
            let csm = self.gpu_baker.csm_binding();
            trace!(
                "csm",
                "bind rx0w={:.4} rz0w={:.4} tex={:?}",
                csm.as_ref().map_or(0.0, |(f, _, _)| f.cascades[0].rx.w),
                csm.as_ref().map_or(0.0, |(f, _, _)| f.cascades[0].rz.w),
                csm.as_ref().map(|(_, t, _)| t.texture_id())
            );
            for dv in [
                draws.cube.as_deref_mut().map(|d| &mut d.cube.draw_vars),
                draws.alpha.as_deref_mut().map(|d| &mut d.cube.cube.draw_vars),
            ].into_iter().flatten() {
                dv.set_texture(0, &lm_tex);
                dv.set_texture(1, &top_tex);
                Self::write_csm_uniforms(cx.cx, dv, &csm, &lm_tex, 2, self.shadow_debug);
                dv.set_uniform(
                    cx.cx,
                    id!(lm_rect),
                    &[lm_rect.x, lm_rect.y, lm_rect.z, lm_rect.w],
                );
                dv.set_uniform(
                    cx.cx,
                    id!(lm_world),
                    &[lm_world.x, lm_world.y, lm_world.z, lm_world.w],
                );
                dv.set_uniform(
                    cx.cx,
                    id!(lm_top_decode),
                    &[top_base, top_range, 0.0, 0.0],
                );
                dv.set_uniform(cx.cx, id!(lm_settled), &self.gpu_baker.settled_uniform());
            }
        }
        // This frame's dynamic light list (lamps + firework flashes + host
        // lights), then the TRANSIENT slice for the world-spanning shaders.
        // Cube slabs and terrain sum lights per PIXEL and receive only the
        // transients — their street-lamp light is already baked into the
        // atlas RGB, and adding it analytically would double-light every
        // static surface. Written before any of their draw items open.
        if self.clustered_enabled {
            self.clustered_frames += 1;
            if (self.clustered_frames == 1 && makepad_error_log::trace_enabled("render")) || (self.clustered_frames % 120 == 0 && std::env::var_os("MAKEPAD_CLUSTER_STATS").is_some()) {
                log!("clustered forward: {} lights, {} refs, {} occupied clusters, max {} lights/cluster, {} us build/upload, {} bytes; {} grid; world atlas {}",
                    stats.clustered.lights, stats.clustered.references, stats.clustered.occupied_clusters,
                    stats.clustered.max_lights_in_cluster, stats.clustered.build_us, stats.clustered.upload_bytes,
                    if stats.clustered.world_grid { "world/XR" } else { "frustum" }, self.world_atlas_required());
                let s = stats.clustered.shadows;
                if s.faces > 0 || s.omitted_lights > 0 {
                    log!("local shadows: {} lights, {} faces, {} omitted, {} caster draws, {} us CPU encode",
                        s.lights,s.faces,s.omitted_lights,s.caster_draws,s.encode_us);
                }
            }
        } else {
            let transients = self.frame_baked_count..self.frame_lights.len();
            select_lights_for_world(
                &self.frame_lights,
                transients,
                camera_pos,
                frustum,
                &mut self.light_rank,
                &mut self.light_sel,
            );
            for dv in [
                draws.cube.as_deref_mut().map(|d| &mut d.cube.draw_vars),
                draws.alpha.as_deref_mut().map(|d| &mut d.cube.cube.draw_vars),
                draws.terrain.as_deref_mut().map(|d| &mut d.draw_vars),
            ].into_iter().flatten() {
                write_light_uniforms(
                    cx.cx,
                    dv,
                    &self.frame_lights,
                    &self.light_sel,
                    self.light_sel.len(),
                );
            }
        }
        for dv in [
            draws.cube.as_deref_mut().map(|d| &mut d.cube.draw_vars),
            draws.alpha.as_deref_mut().map(|d| &mut d.cube.cube.draw_vars),
            draws.terrain.as_deref_mut().map(|d| &mut d.draw_vars),
        ].into_iter().flatten() {
            self.clustered.bind(cx.cx, dv, self.clustered_enabled);
            self.gi.bind(cx.cx, dv);
            self.bind_output_dither(cx.cx, dv);
        }
        // The level draws go through the shader variant for this frame's
        // features while the host keeps their stock programs (variants.rs).
        for (lane, dv) in [
            (super::variants::ModelLane::Cube, draws.cube.as_deref_mut().map(|d| &mut d.cube.draw_vars)),
            (super::variants::ModelLane::Alpha, draws.alpha.as_deref_mut().map(|d| &mut d.cube.cube.draw_vars)),
            (super::variants::ModelLane::Terrain, draws.terrain.as_deref_mut().map(|d| &mut d.draw_vars)),
        ] {
            let Some(dv) = dv else { continue };
            dv.refresh_after_reload(cx.cx);
            let held = dv.draw_shader_id;
            if let Some(full) = self.level_shader(cx.cx, lane, held) {
                dv.draw_shader_id = self.select_lane_shader(cx.cx, lane, Some(full), held, |id| cx.draw_shader_ready_here(id));
            }
        }
        // The screen AO on the level's opaque boxes and its terrain, as on the model lanes
        // (draw_models.rs), bound by name into the variant each lane draws with. The blended
        // lane takes none: the AO saw only opaque depth.
        for (dv, opaque) in [
            (draws.cube.as_deref_mut().map(|d| &mut d.cube.draw_vars), true),
            (draws.alpha.as_deref_mut().map(|d| &mut d.cube.cube.draw_vars), false),
            (draws.terrain.as_deref_mut().map(|d| &mut d.draw_vars), true),
        ] {
            let Some(dv) = dv else { continue };
            let strength = match (&self.ssao, opaque) {
                (Some((tex, strength)), true) => {
                    bind_texture_named(cx.cx, dv, id!(ssao_map), tex);
                    *strength
                }
                // Not sampled at strength 0, and not bound either: a draw keeps no AO texture
                // from an earlier frame (or the scene's draw, for an aux one) as an input.
                _ => {
                    unbind_texture_named(cx.cx, dv, id!(ssao_map));
                    0.0
                }
            };
            dv.set_uniform(cx.cx, id!(ssao_ctl), &self.ssao_ctl(strength));
        }

        // 2. The smooth terrain mesh, in CHUNK_SIZE tiles so the hills
        // behind the camera cost nothing. One draw item per visible tile —
        // the price of being able to skip the rest.
        // Terrain can be megabytes at 257². It is immutable for the whole
        // draw, so borrow it from the world; cloning here turned a steady
        // landscape into frame-rate-scaled memory bandwidth.
        if let (Some(terrain), Some(draw_terrain)) = (world.terrain.as_deref().filter(|_| shows_environment), draws.terrain.as_deref_mut()) {
            self.ensure_terrain_tiles(cx.cx, terrain, world.terrain_materials.as_deref());
            draw_terrain.transform = Mat4f::identity();
            draw_terrain.depth_clip = 1.0;
            draw_terrain.fog_color = fog_color;
            draw_terrain.fog_density = fog_density;
            draw_terrain.lm_debug = self.lm_debug;
            // One planar lightmap region serves every tile: tile uvs derive
            // from world xz, so all tiles share one rect pair.
            let (lm_rect, lm_world) = self.lm_ground.unwrap_or_default();
            draw_terrain.lm_rect = lm_rect;
            draw_terrain.lm_world = lm_world;
            draw_terrain.draw_vars.set_uniform(cx.cx, id!(lm_settled), &self.gpu_baker.settled_uniform());
            let lm_tex = self.lightmap_texture(cx.cx);
            draw_terrain.draw_vars.set_texture(0, &lm_tex);
            let csm = self.gpu_baker.csm_binding();
            Self::write_csm_uniforms(cx.cx, &mut draw_terrain.draw_vars, &csm, &lm_tex, 1, self.shadow_debug);
            for tile in &self.terrain_tiles {
                if let Some(frustum) = frustum {
                    if !frustum.intersects_aabb(tile.min, tile.max) || self.placed_blocks.occlusion.raster.occluded(tile.min, tile.max) {
                        stats.terrain_tiles_culled += 1;
                        continue;
                    }
                }
                draw_terrain.draw_vars.geometry_id = Some(tile.geometry.geometry_id());
                if draw_terrain.draw_vars.can_instance() {
                    let new_area = cx.add_instance(&mut draw_terrain.draw_vars);
                    draw_terrain.draw_vars.area =
                        cx.update_area_refs(draw_terrain.draw_vars.area, new_area);
                }
                stats.terrain_tiles_drawn += 1;
                stats.terrain_drawn = true;
            }
        }

        // 2b. Voxel terrain chunk meshes (mix.md T2/T3): the editable field's
        // surface, drawn through the SAME terrain shader and planar lightmap
        // region as the tiles — the render path the heightfield already
        // earned, reused rather than reinvented. One item per visible chunk.
        self.ensure_voxel_tiles(cx.cx, world.voxel.as_deref());
        if let Some(draw_terrain) = draws.terrain.as_deref_mut().filter(|_| !self.voxel_tiles.is_empty() && shows_environment) {
            draw_terrain.transform = Mat4f::identity();
            draw_terrain.depth_clip = 1.0;
            draw_terrain.fog_color = fog_color;
            draw_terrain.fog_density = fog_density;
            draw_terrain.lm_debug = self.lm_debug;
            let (lm_rect, lm_world) = self.lm_ground.unwrap_or_default();
            draw_terrain.lm_rect = lm_rect;
            draw_terrain.lm_world = lm_world;
            draw_terrain.draw_vars.set_uniform(cx.cx, id!(lm_settled), &self.gpu_baker.settled_uniform());
            let lm_tex = self.lightmap_texture(cx.cx);
            draw_terrain.draw_vars.set_texture(0, &lm_tex);
            let csm = self.gpu_baker.csm_binding();
            Self::write_csm_uniforms(cx.cx, &mut draw_terrain.draw_vars, &csm, &lm_tex, 1, self.shadow_debug);
            for tile in &self.voxel_tiles {
                if let Some(frustum) = frustum {
                    if !frustum.intersects_aabb(tile.min, tile.max) || self.placed_blocks.occlusion.raster.occluded(tile.min, tile.max) {
                        stats.terrain_tiles_culled += 1;
                        continue;
                    }
                }
                draw_terrain.draw_vars.geometry_id = Some(tile.geometry.geometry_id());
                if draw_terrain.draw_vars.can_instance() {
                    let new_area = cx.add_instance(&mut draw_terrain.draw_vars);
                    draw_terrain.draw_vars.area =
                        cx.update_area_refs(draw_terrain.draw_vars.area, new_area);
                }
                stats.terrain_tiles_drawn += 1;
                stats.terrain_drawn = true;
            }
        }

        // PERF: sections 3+4 batch per shape through many_instances. Statics
        // come from packed slabs rebuilt only when world.render_rev moves
        // (bump it — mark_render_dirty — or your static edit won't show);
        // dynamics (movers, their parts, beams, blob shadows) re-pack every
        // frame. One draw call per shape per pass; empty batches are skipped.
        // Immediate cubes carry their own density so blob shadows can turn
        // fog off. The retained slabs read this view's fog_eye.w instead.
        if let Some(draw) = draws.cube.as_deref_mut() {
            draw.fog_density = fog_density;
        }
        if let Some(draw) = draws.alpha.as_deref_mut() {
            draw.cube.fog_density = fog_density;
        }

        // Static slabs use baked occlusion. Moving sunlight only updates probes.
        if !self.atlas_borrowed && self.world_atlas_required() {
            self.bake.update(world, &sun);
        }
        stats.bake = self.bake.stats();

        let vars_ready = draws.cube.as_ref().is_some_and(|d| d.cube.draw_vars.can_instance())
            && draws.alpha.as_ref().is_some_and(|d| d.cube.cube.draw_vars.can_instance());
        let slab_key = static_slab_key(world, self.bake.generation());
        if vars_ready && self.slab_key != Some(slab_key) {
            let t0 = Cx::monotonic_now();
            self.rebuild_static_slabs(draws, world);
            stats.slab_us += perf_us(t0);
            stats.slab_rebuilds += 1;
            self.slab_key = Some(slab_key);
        }
        stats.static_instances = self.slab_instance_count;
        stats.dyn_instances = 0;
        stats.instance_floats = draws.cube.as_ref().map_or(0, |d| d.cube.draw_vars.as_slice().len() as u32);

        // Both primitive passes select ranges of the same visible chunks.
        // Camera motion never invalidates their instance streams.
        self.chunk_visible.clear();
        for chunk in &self.static_chunks {
            let visible = match frustum {
                Some(frustum) => frustum.intersects_aabb(chunk.min, chunk.max) && !self.placed_blocks.occlusion.raster.occluded(chunk.min, chunk.max),
                None => true,
            };
            self.chunk_visible.push(visible);
            if visible {
                stats.chunks_drawn += 1;
            } else {
                stats.chunks_culled += 1;
            }
        }

        // The dynamic shadow-mesh layer (entity hull drapes + pre-sidecar
        // blobs), OnChange only: in Realtime every caster is in the tiles.
        // Dropping projected_shadows demotes hulls to blobs — grounded but
        // cheaper — at a low effects quality.
        let shadow_mesh_enabled =
            draws.shadow.is_some() && self.fx.budget.projected_shadows && tiers.sdf_quads;
        let shadow_budget =
            ((self.shadow_budget as f32 * self.fx.budget.shadow_caster_scale).round() as usize).max(1);
        self.shadow_mesh.clear();
        // World-settle work, debounced: an edit burst pays ONE receiver-box
        // refresh + lightmap kick at rest. GENUINE world edits only — this
        // key never moves from routine mover/replication traffic, which is
        // what keeps OnChange at zero bake passes in steady state (the
        // two-mode invariant; gpu_lightmap.rs pins it).
        if self.world_atlas_required() {
            // Only legacy lamps contribute their daylight factor to atlas pixels.
            self.sync_csm_custom_casters();
            self.rekey_lm_remaps();
            self.gpu_baker.poll_caster_readiness(cx.cx);
            let day_key = self.atlas_daylight_key(&sun);
            let models = self.bake_models_revision()
                ^ self.gpu_baker.caster_bindings.key ^ self.settled_lightmap_key();
            let key = (
                world.render_rev,
                self.bake.generation().wrapping_add(self.gpu_baker.caster_ready_revision),
                models,
                day_key,
            );
            let sun_changed = !self.clustered_enabled
                && lightmap_sun_changed(self.lm_kick_sun, sun.dir, self.gpu_baker.mode());
            let rebuild = self.shadow_gate.should_rebuild(key, Cx::monotonic_now(), SHADOW_SETTLE);
            if rebuild || (sun_changed && self.shadow_gate.built == Some(key)) {
                if rebuild { self.refresh_shadow_receivers(world); }
                // Same settle cadence: the light bake becomes GPU render
                // passes on the next frame (gpu_lightmap.rs). In Realtime
                // the baker re-bakes visible regions per frame on its own —
                // only a WORLD change (or a sun change that moves the lamps)
                // re-schedules the whole job; OnChange re-kicks on every
                // settle, sun changes included.
                let world_key = lightmap_world_key(world, models, day_key);
                if self.lm_kick_key != Some(world_key)
                    || self.gpu_baker.caster_ready_kick || sun_changed
                {
                    // Name the cause in the bake's own log line: a blowout
                    // that pops in has to be attributable to the run that
                    // caused it, not guessed at from a screenshot.
                    let trigger = match self.lm_kick_key {
                        None => crate::gpu_lightmap::BakeTrigger::FirstBake,
                        Some((rev, models, _)) if (rev, models) != (world_key.0, world_key.1) => {
                            crate::gpu_lightmap::BakeTrigger::WorldEdit
                        }
                        Some(_) if self.gpu_baker.caster_ready_kick => crate::gpu_lightmap::BakeTrigger::CasterReady,
                        Some(_) => crate::gpu_lightmap::BakeTrigger::SunChange,
                    };
                    self.lm_kick_key = Some(world_key);
                    self.lm_kick_sun = Some(sun.dir);
                    // A kick also refreshes the settled sun pass when the
                    // world has no chart or planar receiver to bake.
                    if tiers.static_csm {
                        self.gpu_baker.csm_casters_changed();
                    }
                    self.kick_lightmap_bake(world, &sun, trigger);
                }
                self.shadow_gate.mark_built(key);
            }
        }

        // PERF: resolve dynamic parts and shape membership ONCE per frame —
        // the per-shape loops below must not re-scan entities per part.
        let mut dyn_parts: Vec<(usize, usize)> = Vec::new();
        for (part_index, part) in world.parts.iter().enumerate() {
            let Some(owner_index) = entity_index_sorted(&world.entities, part.owner) else {
                continue;
            };
            if world.entities[owner_index].kind != BodyKind::Static
                || part.animated
            {
                dyn_parts.push((part_index, owner_index));
            }
        }
        let mut dyn_entity_shapes = [false; 5];

        let mut dyn_sensor_shapes = [false; 5];
        for e in world
            .entities
            .iter()
            .filter(|e| e.kind != BodyKind::Static && !e.hidden)
        {
            match primitive_bucket(e) {
                Some(PrimitiveBucket::Opaque) => dyn_entity_shapes[e.shape.index()] = true,
                Some(PrimitiveBucket::Alpha) => dyn_sensor_shapes[e.shape.index()] = true,
                None => {}
            }
        }
        let mut dyn_part_shapes = [false; 5];
        let mut deferred_alpha = std::mem::take(&mut self.deferred_alpha);
        for (part_index, _) in &dyn_parts {
            dyn_part_shapes[world.parts[*part_index].shape.index()] = true;
        }

        // 3. Opaque pass. Each shape has a resident static batch and a
        // separate immediate batch when there are moving instances.
        if let Some(draw_cube) = draws.cube.as_deref_mut() {
            for shape in Shape::ALL {
                let shape_index = shape.index();
                let has_static = self.static_opaque[shape_index].select(&self.chunk_visible);
                let has_dynamic_entity = dyn_entity_shapes[shape_index];
                let has_dynamic_part = dyn_part_shapes[shape_index];
                let has_beams = shape == Shape::Box && !world.beams.is_empty();
                let has_loose_boxes = shape == Shape::Box && !self.loose_boxes.is_empty();
                let has_immediate = has_dynamic_entity || has_dynamic_part || has_beams || has_loose_boxes;
                if !has_static && !has_immediate {
                    continue;
                }
                let geometry_id = self.ensure_shape_geometry(cx.cx, shape);
                draw_cube.cube.draw_vars.geometry_id = Some(geometry_id);
                if has_static {
                    self.static_opaque[shape_index].draw(cx, &mut self.row_recordings, &mut draw_cube.cube.draw_vars);
                }
                if !has_immediate { continue; }
                draw_cube.cube.many_instances =
                    cx.begin_many_instances(&mut draw_cube.cube.draw_vars);
                // Dynamic entities: movers/kinematics/projectiles of this shape.
                for e in world
                    .entities
                    .iter()
                    .filter(|e| {
                        primitive_bucket(e) == Some(PrimitiveBucket::Opaque)
                            && !e.hidden
                            && e.kind != BodyKind::Static
                            && e.shape == shape
                    })
                {
                    // Every shape geometry spans [-0.5, 0.5] scaled by cube_size,
                    // so |half*scale| bounds the visual under ANY rotation. The
                    // entity's cast shadow is not tied to this instance — blobs
                    // and silhouettes draw from their own loops below.
                    if let Some(frustum) = frustum {
                        let r = vec3f(
                            e.half.x * e.scale.x,
                            e.half.y * e.scale.y,
                            e.half.z * e.scale.z,
                        )
                        .length();
                        if !frustum.intersects_sphere(e.pos, r) {
                            stats.dyn_culled += 1;
                            continue;
                        }
                    }
                    let mut transform = Self::entity_rotation(e);
                    transform.v[12] = e.pos.x;
                    transform.v[13] = e.pos.y;
                    transform.v[14] = e.pos.z;
                    let size = vec3(
                        e.half.x * 2.0 * e.scale.x,
                        e.half.y * 2.0 * e.scale.y,
                        e.half.z * 2.0 * e.scale.z,
                    );
                    // Movers sample the baked probe lattice, so a crate rolling
                    // under a bridge darkens without a shadow map or a pass.
                    let color = shade_color(e.color, self.bake.dynamic_shade(e.pos), e.glow);
                    if color.w < 0.999 {
                        deferred_alpha[shape_index].push(DeferredAlphaCube {
                            transform,
                            size,
                            color,
                            glow: e.glow,
                            color_adjust_ctl: e.color_adjust.instance(),
                        });
                        continue;
                    }
                    draw_cube.cube.transform = transform;
                    draw_cube.cube.cube_pos = vec3(0.0, 0.0, 0.0);
                    draw_cube.cube.cube_size = size;
                    draw_cube.cube.color = color;
                    draw_cube.cube.depth_clip = 1.0;
                    draw_cube.glow = e.glow;
                    draw_cube.color_adjust_ctl = e.color_adjust.instance();
                    draw_cube.cube.draw(cx);
                    stats.dyn_instances += 1;
                }
                // Parts that are NOT in the slab: dynamic owner, or mid-animation.
                for (part_index, owner_index) in dyn_parts.iter().copied() {
                    let part = &world.parts[part_index];
                    if part.shape != shape {
                        continue;
                    }
                    let owner = &world.entities[owner_index];
                    let transform = Self::part_transform(owner, part);
                    // Both frames are pure rotations, so the composed transform's
                    // translation is the part's world centre and |half*scale|
                    // bounds it, exactly as for the entity above.
                    if let Some(frustum) = frustum {
                        let center = vec3f(transform.v[12], transform.v[13], transform.v[14]);
                        let r = vec3f(
                            part.half.x * owner.scale.x,
                            part.half.y * owner.scale.y,
                            part.half.z * owner.scale.z,
                        )
                        .length();
                        if !frustum.intersects_sphere(center, r) {
                            stats.dyn_culled += 1;
                            continue;
                        }
                    }
                    let size = vec3(
                        part.half.x * 2.0 * owner.scale.x,
                        part.half.y * 2.0 * owner.scale.y,
                        part.half.z * 2.0 * owner.scale.z,
                    );
                    let color = shade_color(part.color, self.bake.dynamic_shade(owner.pos), part.glow);
                    if color.w < 0.999 {
                        deferred_alpha[shape_index].push(DeferredAlphaCube {
                            transform,
                            size,
                            color,
                            glow: part.glow,
                            color_adjust_ctl: owner.color_adjust.instance(),
                        });
                        continue;
                    }
                    draw_cube.cube.transform = transform;
                    draw_cube.cube.cube_pos = vec3(0.0, 0.0, 0.0);
                    draw_cube.cube.cube_size = size;
                    draw_cube.cube.color = color;
                    draw_cube.cube.depth_clip = 1.0;
                    draw_cube.glow = part.glow;
                    draw_cube.color_adjust_ctl = owner.color_adjust.instance();
                    draw_cube.cube.draw(cx);
                    stats.dyn_instances += 1;
                }
                if has_loose_boxes {
                    for b in &self.loose_boxes {
                        let center = vec3f(b.transform.v[12], b.transform.v[13], b.transform.v[14]);
                        if frustum.is_some_and(|f| !f.intersects_sphere(center, b.size.length() * 0.5)) {
                            stats.dyn_culled += 1;
                            continue;
                        }
                        let color = shade_color(b.color, self.bake.dynamic_shade(center), 0.);
                        let neutral = vec4(0., 1., 1., 0.);
                        if color.w < 0.999 {
                            deferred_alpha[shape_index].push(DeferredAlphaCube {
                                transform: b.transform, size: b.size, color, glow: 0., color_adjust_ctl: neutral,
                            });
                            continue;
                        }
                        draw_cube.cube.transform = b.transform;
                        draw_cube.cube.cube_pos = vec3(0., 0., 0.);
                        draw_cube.cube.cube_size = b.size;
                        draw_cube.cube.color = color;
                        draw_cube.cube.depth_clip = 1.;
                        draw_cube.glow = 0.;
                        draw_cube.color_adjust_ctl = neutral;
                        draw_cube.cube.draw(cx);
                        stats.dyn_instances += 1;
                    }
                }
                // Immediate-mode beams (box batch): a box stretched between two
                // points (grapple cables, lasers). Cable axis on local z.
                if has_beams {
                    for beam in &world.beams {
                        let d = beam.to - beam.from;
                        let len = d.length();
                        if len < 1.0e-4 {
                            continue;
                        }
                        // Sphere around the beam's midpoint; the box is size x
                        // size x len, so half the length plus the full cross
                        // section covers it under any orientation.
                        if let Some(frustum) = frustum {
                            let mid = beam.from + d * 0.5;
                            if !frustum.intersects_sphere(mid, len * 0.5 + beam.size) {
                                stats.dyn_culled += 1;
                                continue;
                            }
                        }
                        let f = d * (1.0 / len);
                        let upv = if f.y.abs() > 0.99 {
                            vec3f(1.0, 0.0, 0.0)
                        } else {
                            vec3f(0.0, 1.0, 0.0)
                        };
                        let r = Vec3f::cross(upv, f).normalize();
                        let u = Vec3f::cross(f, r);
                        let mid = beam.from + d * 0.5;
                        let mut m = Mat4f::identity();
                        m.v[0] = r.x;
                        m.v[1] = r.y;
                        m.v[2] = r.z;
                        m.v[4] = u.x;
                        m.v[5] = u.y;
                        m.v[6] = u.z;
                        m.v[8] = f.x;
                        m.v[9] = f.y;
                        m.v[10] = f.z;
                        m.v[12] = mid.x;
                        m.v[13] = mid.y;
                        m.v[14] = mid.z;
                        if beam.color.w < 0.999 {
                            deferred_alpha[shape_index].push(DeferredAlphaCube {
                                transform: m,
                                size: vec3(beam.size, beam.size, len),
                                color: beam.color,
                                glow: beam.glow,
                                color_adjust_ctl: vec4(0.0, 1.0, 1.0, 0.0),
                            });
                            continue;
                        }
                        draw_cube.cube.transform = m;
                        draw_cube.cube.cube_pos = vec3(0.0, 0.0, 0.0);
                        draw_cube.cube.cube_size = vec3(beam.size, beam.size, len);
                        draw_cube.cube.color = beam.color;
                        draw_cube.cube.depth_clip = 1.0;
                        draw_cube.glow = beam.glow;
                        draw_cube.color_adjust_ctl = vec4(0.0, 1.0, 1.0, 0.0);
                        draw_cube.cube.draw(cx);
                        stats.dyn_instances += 1;
                    }
                }
                if let Some(mi) = draw_cube.cube.many_instances.take() {
                    cx.end_many_instances(mi);
                }
            }
        }

        // 3.5 Skinned characters — after all opaque, before alpha blending.
        if let Some(batch) = skinned {
            // Sidecar resolution precedes the shadow loop below (it
            // consults the uploaded atlases). OnChange only: in Realtime
            // the SDF tier draws nothing, so there is nothing to resolve.
            if tiers.sdf_quads {
                self.seed_skinned_sdf(cx.cx, &batch.items, &sun);
            }
            // Character shadows: one SDF-silhouette quad each. Per
            // character per frame the CPU computes ONE anchor (ground
            // sample + lamp/height policy, character_shadow_anchor) and
            // pushes one five-vec4 instance record — the pixel stage
            // morphs the baked silhouette between the yaw/phase neighbour
            // cells by lerping DISTANCES (shadow_sdf.rs), so this loop's
            // cost is flat and tiny no matter how the crowd grows. The
            // anchor stays the single boss of placement: its landing point
            // positions the quad, its lean supplies the owning light's
            // azimuth (sun blended toward a dominant lamp), its size_mul
            // compresses the sprite under a near-overhead bulb, its alpha
            // darkens it. The blob survives only as the fallback for a rig
            // with no loadable sidecar (or a host with no SDF shader).
            // Realtime draws NONE of this — characters are in the tiles.
            if shadow_mesh_enabled {
                let t0 = Cx::monotonic_now();
                let ground = world
                    .terrain
                    .as_ref()
                    .and_then(|t| {
                        let p = batch.items.first()?;
                        t.height_at(p.transform.v[12], p.transform.v[14])
                    })
                    .unwrap_or(0.0);
                for item in batch.items.iter() {
                    let t = &item.transform;
                    // Footprint from the transform's own scale: characters
                    // are authored around a ~0.45-unit half footprint.
                    let sx = (t.v[0] * t.v[0] + t.v[1] * t.v[1] + t.v[2] * t.v[2]).sqrt();
                    let sz = (t.v[8] * t.v[8] + t.v[9] * t.v[9] + t.v[10] * t.v[10]).sqrt();
                    let receiver = Receiver {
                        base_y: ground,
                        terrain: world.terrain.as_deref(),
                        statics: &self.receiver_boxes,
                    };
                    let feet = vec3f(t.v[12], t.v[13], t.v[14]);
                    let Some(a) = self.character_shadow_anchor(feet, &receiver, &sun)
                    else {
                        continue;
                    };
                    if draws.shadow_sdf.is_some() {
                        if let Some((_, Some((_, meta)))) = self
                            .sdf_atlas_tex
                            .iter()
                            .find(|(r, _)| *r == item.rig)
                        {
                            let yaw = t.v[8].atan2(t.v[10]);
                            // Horizontal direction TOWARD the owning light:
                            // opposite the anchor's lean (the silhouette
                            // points down the lean); a lean too small to
                            // read (dead under a bulb, or a noon sun) falls
                            // back to the sun's azimuth.
                            let l = (a.lean.x * a.lean.x + a.lean.y * a.lean.y).sqrt();
                            let (gx, gz) = if l > 1.0e-3 {
                                (-a.lean.x / l, -a.lean.y / l)
                            } else {
                                let g = sun.dir_ground();
                                (g.x, g.y)
                            };
                            // The atlas is baked in a canonical light frame
                            // (azimuth +x); the cell index is the yaw
                            // RELATIVE to the light: world = M(alpha) *
                            // canonical(yaw - alpha), alpha from the axis.
                            let rel = yaw - (-gz).atan2(gx);
                            let band2 = 2.0 * meta.band_world.max(1.0e-4);
                            let scale = sx.max(sz) * a.size_mul;
                            // Sun-tolerant stretch: the window IS the sample
                            // map, so scaling its ALONG components by the
                            // current-vs-baked shadow-length ratio stretches
                            // the baked silhouette to today's sun.
                            let sun_len = sun.shadow_len_per_unit();
                            let stretch =
                                (sun_len / meta.len_per_unit.max(0.05)).clamp(0.2, 5.0);
                            // Ride the highest surface under the
                            // silhouette's run (see sdf_quad_ground) —
                            // rect.x is the window's down-sun edge.
                            let y_quad = sdf_quad_ground(
                                a.root,
                                &receiver,
                                gx,
                                gz,
                                (-meta.rect.x * stretch).max(0.0) * scale,
                            );
                            // The quad's window origin — the bake's ground
                            // anchor, the silhouette's FOOT end — sits at
                            // the pinned root: the shadow stays attached to
                            // the boots however hard a lamp leans its body.
                            self.sdf_instances.push(SdfInstance {
                                atlas: SdfAtlasKey::Rig(item.rig),
                                a: vec4(a.root.x, y_quad, a.root.z, a.lift),
                                b: vec4(gx, gz, scale, a.alpha),
                                c: vec4(
                                    rel,
                                    item.gait_phase,
                                    item.gait_blend,
                                    meta.rows as f32,
                                ),
                                d: vec4(
                                    meta.rect.x * stretch,
                                    meta.rect.y,
                                    meta.rect.z * stretch,
                                    meta.rect.w,
                                ),
                                e: vec4(
                                    SDF_SOFT_BASE / band2,
                                    SDF_SOFT_HARDEN / (sun_len.max(0.2) * band2),
                                    0.0,
                                    0.0,
                                ),
                            });
                            stats.shadows += 1;
                            stats.sdf_shadow_instances += 1;
                            continue;
                        }
                        // Atlas still baking (or the rig baked to
                        // nothing): fall through to the blob.
                    }
                    // Blob fallback. Same anchor policy; the lamp/height
                    // darkening rides a local sun copy the mesh builder
                    // reads its alpha from.
                    let mut shadow_sun = sun;
                    shadow_sun.shadow_alpha =
                        (sun.shadow_alpha * (1.0 + 0.7 * a.lamp_w)).min(0.6);
                    // A blob is a contact shadow — it sits at the pinned
                    // root (never displaced by a lamp lean).
                    let centre = vec3f(a.root.x, feet.y, a.root.z);
                    if crate::shadow_mesh::build_blob_shadow(
                        centre,
                        0.45 * sx * a.size_mul,
                        0.45 * sz * a.size_mul,
                        &shadow_sun,
                        &receiver,
                        &mut self.shadow_mesh,
                    ) {
                        stats.shadows += 1;
                    }
                }
                stats.dyn_shadow_us += perf_us(t0);
            }
            // Ground height under every character (one receiver sample each):
            // the shader projects its baked-shadow lookup along the sun ray
            // down to this plane, so the boundary slants across the body and
            // a jumping character exits shadow as they rise.
            self.char_ground.clear();
            for item in &batch.items {
                let (x, z) = (item.transform.v[12], item.transform.v[14]);
                let base = world
                    .terrain
                    .as_ref()
                    .and_then(|t| t.height_at(x, z))
                    .unwrap_or(0.0);
                let receiver = Receiver {
                    base_y: base,
                    terrain: world.terrain.as_deref(),
                    statics: &self.receiver_boxes,
                };
                self.char_ground.push(receiver.sample(x, z).0);
            }
            self.draw_skinned_inner(
                cx,
                batch,
                (fog_color, fog_density),
                &sun,
                frustum,
                &mut stats,
                eye_pos,
                lod_scale,
            );
        }

        // Dynamic prop instances — the driveable cars. Their shadow is the
        // same SDF-silhouette quad the characters draw, from a yaw-only
        // atlas loaded from the model's offline `.shadowsdf` sidecar
        // (shadow_sdf.rs, tools/ao_bake): per frame each car costs one
        // anchor + one five-vec4 instance record, gait inputs inert. The
        // same anchor policy owns placement — lean and compression under a
        // dominant lamp, height offset on ramps. The atlas bakes the car
        // FLAT, so a heavily tilted or airborne car falls back to the
        // plain blob, as does any instance whose model has no sidecar.
        // Realtime draws none of this — the cars are in the tiles.
        if shadow_mesh_enabled {
            let t0 = Cx::monotonic_now();
            let instances = std::mem::take(&mut self.placed_models);
            for (_, inst) in instances.live() {
                let Some(((mmin, mmax), sdf)) = self.dynamic_contact_shadow_input(cx.cx, inst, &sun)
                else {
                    continue;
                };
                let t = &inst.transform;
                let mid = vec3f(
                    (mmin.x + mmax.x) * 0.5,
                    mmin.y,
                    (mmin.z + mmax.z) * 0.5,
                );
                let feet = vec3f(
                    t.v[0] * mid.x + t.v[4] * mid.y + t.v[8] * mid.z + t.v[12],
                    t.v[1] * mid.x + t.v[5] * mid.y + t.v[9] * mid.z + t.v[13],
                    t.v[2] * mid.x + t.v[6] * mid.y + t.v[10] * mid.z + t.v[14],
                );
                let sx = (t.v[0] * t.v[0] + t.v[1] * t.v[1] + t.v[2] * t.v[2]).sqrt();
                let sz = (t.v[8] * t.v[8] + t.v[9] * t.v[9] + t.v[10] * t.v[10]).sqrt();
                let ground = world
                    .terrain
                    .as_ref()
                    .and_then(|tr| tr.height_at(feet.x, feet.z))
                    .unwrap_or(0.0);
                let receiver = Receiver {
                    base_y: ground,
                    terrain: world.terrain.as_deref(),
                    statics: &self.receiver_boxes,
                };
                // Tilt/air gates: body-up vs world-up from the transform's
                // y basis, clear air from the receiver under the footprint.
                let up_len =
                    (t.v[4] * t.v[4] + t.v[5] * t.v[5] + t.v[6] * t.v[6]).sqrt().max(1.0e-6);
                let up_y = t.v[5] / up_len;
                let air = feet.y - receiver.sample(feet.x, feet.z).0;
                let mut drawn = false;
                if draws.shadow_sdf.is_some() && car_sprite_allowed(up_y, air) {
                    if let Some(meta) = sdf {
                        if let Some(a) = character_shadow_anchor(
                            feet,
                            &receiver,
                            &sun,
                            &self.frame_lights,
                        ) {
                            let yaw = t.v[8].atan2(t.v[10]);
                            // Same owning-light frame math as the
                            // characters: axis toward the light, opposite
                            // the anchor's lean, sun azimuth when the lean
                            // is too small to read.
                            let l = (a.lean.x * a.lean.x + a.lean.y * a.lean.y).sqrt();
                            let (gx, gz) = if l > 1.0e-3 {
                                (-a.lean.x / l, -a.lean.y / l)
                            } else {
                                let g = sun.dir_ground();
                                (g.x, g.y)
                            };
                            let rel = yaw - (-gz).atan2(gx);
                            let band2 = 2.0 * meta.band_world.max(1.0e-4);
                            let scale = sx.max(sz) * a.size_mul;
                            // Sun-tolerant stretch, exactly as for rigs.
                            let sun_len = sun.shadow_len_per_unit();
                            let stretch =
                                (sun_len / meta.len_per_unit.max(0.05)).clamp(0.2, 5.0);
                            // Same raised-receiver guard as the characters:
                            // a car parked on grass beside a proud road
                            // slab must not bury its silhouette under it.
                            let y_quad = sdf_quad_ground(
                                a.root,
                                &receiver,
                                gx,
                                gz,
                                (-meta.rect.x * stretch).max(0.0) * scale,
                            );
                            // Window origin pinned at the root, exactly as
                            // for characters: the wheels' contact line
                            // never leaves the car.
                            self.sdf_instances.push(SdfInstance {
                                atlas: SdfAtlasKey::Model(inst.model.clone()),
                                a: vec4(a.root.x, y_quad, a.root.z, a.lift),
                                b: vec4(gx, gz, scale, a.alpha),
                                c: vec4(rel, 0.0, 0.0, meta.rows as f32),
                                d: vec4(
                                    meta.rect.x * stretch,
                                    meta.rect.y,
                                    meta.rect.z * stretch,
                                    meta.rect.w,
                                ),
                                e: vec4(
                                    SDF_SOFT_BASE / band2,
                                    SDF_SOFT_HARDEN / (sun_len.max(0.2) * band2),
                                    0.0,
                                    0.0,
                                ),
                            });
                            stats.shadows += 1;
                            stats.sdf_shadow_instances += 1;
                            drawn = true;
                        }
                    }
                }
                if !drawn {
                    crate::shadow_mesh::build_blob_shadow(
                        feet,
                        (mmax.x - mmin.x) * 0.55 * sx,
                        (mmax.z - mmin.z) * 0.55 * sz,
                        &sun,
                        &receiver,
                        &mut self.shadow_mesh,
                    );
                }
            }
            self.placed_models = instances;
            stats.dyn_shadow_us += perf_us(t0);
        }

        // Stock props: the same shader as the skinned path (both are textured
        // packed meshes), but with geometry uploaded once instead of per frame.
        if let Some(draw) = models_draw.as_deref_mut() {
            // Ground plane per DYNAMIC instance (cars), for the sun-ray
            // projected baked-shadow sample; statics never read it.
            self.model_ground.clear();
            self.model_ground.resize(self.placed_models.len(), 0.0);
            for (slot, inst) in self.placed_models.live() {
                if !inst.dynamic {
                    continue;
                }
                let (x, z) = (inst.transform.v[12], inst.transform.v[14]);
                let base = world
                    .terrain
                    .as_ref()
                    .and_then(|t| t.height_at(x, z))
                    .unwrap_or(0.0);
                let receiver = Receiver {
                    base_y: base,
                    terrain: world.terrain.as_deref(),
                    statics: &self.receiver_boxes,
                };
                self.model_ground[slot] = receiver.sample(x, z).0;
            }
            let instances = std::mem::take(&mut self.placed_models);
            // The view's focal length in pixels: the grass's density (and its
            // far carpet on the terrain) follows the image the view ends in.
            let focal_px = 0.5 * scene_state.projection.v[5].abs() * self.taa.upscale_of(cx.drawing_id(), pass_id)
                * (scene_state.viewport_rect.size.y * cx.current_dpi_factor()).max(1.0) as f32;
            self.prepare_foliage_lane(cx.cx);
            self.prepare_splat_lane(cx.cx);
            self.prepare_custom_lanes(cx.cx);
            self.collect_portals(pass_id, instances.view(), camera_pos, eye_pos, lod_scale, focal_px, frustum,
                &sun, (fog_color, fog_density), stage_matrix != Mat4f::identity());
            self.prepare_impostor_lane(cx.cx);
            self.draw_models_inner(
                cx,
                ModelDraw::Diffuse(draw),
                LayerPhase::Opaque,
                eye_pos,
                lod_scale,
                &instances,
                WorldModelLane::Placed,
                (fog_color, fog_density),
                &sun,
                frustum,
                &mut stats,
            );
            self.draw_pbr_models(
                cx,
                eye_pos,
                lod_scale,
                &instances,
                WorldModelLane::Placed,
                (fog_color, fog_density),
                &sun,
                frustum,
                &mut stats,
            );
            self.draw_splat_models(cx, eye_pos, lod_scale, &instances, WorldModelLane::Placed,
                (fog_color, fog_density), &sun, frustum, focal_px, &mut stats);
            // Cut-out crowns last: a tile GPU shades what is in front so far
            // before each one, so a wall drawn after them hides nothing.
            self.draw_custom_models(cx, eye_pos, lod_scale, &instances, WorldModelLane::Placed,
                (fog_color, fog_density), &sun, frustum, &mut stats);
            self.draw_foliage_models(cx, eye_pos, lod_scale, &instances, WorldModelLane::Placed,
                (fog_color, fog_density), &sun, frustum, &mut stats);
            self.placed_models = instances;
            let owner = cx.enter_draw_name("stream");
            self.draw_stream(cx, draw, camera_pos, (fog_color, fog_density), &sun);
            cx.exit_draw_label(owner);
            let owner = cx.enter_draw_name("grass");
            self.draw_grass(cx, eye_pos, focal_px, (fog_color, fog_density), &sun, frustum, &mut stats);
            cx.exit_draw_label(owner);

            // Actor-attached props share the world material/depth pass;
            // their blended layers join the deferred model stage. They
            // were absent from the lightmap/CSM mover and shadow-building
            // stages above. A receiver sample gives their shader the same
            // projected baked-shadow lookup as other moving geometry
            // without registering any receiver geometry of their own.
            self.world_attachment_ground.clear();
            for inst in &self.world_attachments {
                let (x, z) = (inst.transform.v[12], inst.transform.v[14]);
                let base = world
                    .terrain
                    .as_ref()
                    .and_then(|t| t.height_at(x, z))
                    .unwrap_or(0.0);
                let receiver = Receiver {
                    base_y: base,
                    terrain: world.terrain.as_deref(),
                    statics: &self.receiver_boxes,
                };
                self.world_attachment_ground
                    .push(receiver.sample(x, z).0);
            }
            let attachments = std::mem::take(&mut self.world_attachments);
            self.draw_models_inner(
                cx,
                ModelDraw::Diffuse(draw),
                LayerPhase::Opaque,
                eye_pos,
                lod_scale,
                &attachments,
                WorldModelLane::Attachment,
                (fog_color, fog_density),
                &sun,
                frustum,
                &mut stats,
            );
            self.draw_pbr_models(
                cx,
                eye_pos,
                lod_scale,
                &attachments,
                WorldModelLane::Attachment,
                (fog_color, fog_density),
                &sun,
                frustum,
                &mut stats,
            );
            self.draw_custom_models(cx, eye_pos, lod_scale, &attachments, WorldModelLane::Attachment,
                (fog_color, fog_density), &sun, frustum, &mut stats);
            self.world_attachments = attachments;
        }

        // 3e. The lit faces of the area lamps, part of the opaque world.
        if !matches!(scope, EnvScope::Aux) {
            let owner = cx.enter_draw_name("area emitters");
            self.draw_area_emitters(cx);
            cx.exit_draw_label(owner);
        }

        let owner = cx.enter_draw_name("sky");
        let env_dome = self.draw_environment_background(cx, world, &scene_state.projection, exposure_ev, sky_control);
        cx.exit_draw_label(owner);
        // 3d. The sky, after every opaque draw so it shades only the pixels nothing nearer
        // covers (far-plane depth, depth_write off), and before the glass split below so
        // refraction still captures it. Default-sky worlds and worlds on a running clock draw
        // the ANALYTIC dome (Preetham + setting sun + stars, tinted by an
        // authored palette); authored gradients under a fixed hour keep
        // DrawSceneSky.
        let owner = cx.enter_draw_name("sky dome");
        if let Some(sky) = world.sky.as_ref().filter(|_| self.stage.shows_sky() && !env_dome) {
            let mut transform = Mat4f::identity();
            transform.v[12] = camera_pos.x;
            transform.v[13] = camera_pos.y;
            transform.v[14] = camera_pos.z;
            let hdr = self.hdr_output;
            let exposure = self.hdr_exposure;
            match self.dome_draw(cx.cx, sky_frame.as_ref(), sky_control, draws.sky, draws.sky_analytic.as_deref_mut()) {
                DomeDraw::Analytic(sa, f, gain) => {
                    sa.cube.transform = transform;
                    sa.cube.cube_pos = vec3(0.0, 0.0, 0.0);
                    sa.cube.cube_size = vec3(800.0, 800.0, 800.0);
                    // rgb: the authored palette's tint of the day dome.
                    sa.cube.color = vec4(f.dome_tint.x, f.dome_tint.y, f.dome_tint.z, 1.0);
                    sa.cube.depth_clip = 1.0;
                    // The sun-dependent terms are the dome's uniforms (shaders.rs).
                    let vars = &mut sa.cube.draw_vars;
                    let lanes = |v: Vec4f| [v.x, v.y, v.z, v.w];
                    vars.set_uniform(cx.cx, id!(pz_y), &lanes(f.pz_y));
                    vars.set_uniform(cx.cx, id!(pz_x), &lanes(f.pz_x));
                    vars.set_uniform(cx.cx, id!(pz_yc), &lanes(f.pz_yc));
                    vars.set_uniform(cx.cx, id!(pz_e), &lanes(f.pz_e));
                    vars.set_uniform(cx.cx, id!(pz_f0), &lanes(f.pz_f0));
                    vars.set_uniform(cx.cx, id!(zenith), &lanes(f.zenith));
                    vars.set_uniform(cx.cx, id!(sun_e), &lanes(f.sun));
                    // w > 0: the HDR lane's linear radiance dome at this gain.
                    let sun_true = vec4(f.sun_true.x, f.sun_true.y, f.sun_true.z, if hdr { HDR_SKY_GAIN } else { 0.0 });
                    vars.set_uniform(cx.cx, id!(sun_true), &lanes(sun_true));
                    // The star dome: panorama texture (or the 1x1 black
                    // stand-in) plus the celestial rotation, derived from
                    // the SAME hour that placed the sun — no host has to
                    // drive it, so every path that sets a time of day gets
                    // a sky that wheels correctly. A world with no hour
                    // (an authored sun direction) keeps a fixed dome.
                    let rows = match world.sun.time_of_day {
                        Some(hours) => crate::sun::star_rows(hours, world.sun.latitude),
                        None => [
                            vec4(1.0, 0.0, 0.0, 0.0),
                            vec4(0.0, 1.0, 0.0, 0.0),
                            vec4(0.0, 0.0, 1.0, 0.0),
                        ],
                    };
                    vars.set_uniform(cx.cx, id!(star_r0), &[rows[0].x, rows[0].y, rows[0].z, gain]);
                    vars.set_uniform(cx.cx, id!(star_r1), &lanes(rows[1]));
                    vars.set_uniform(cx.cx, id!(star_r2), &lanes(rows[2]));
                    // The dome takes the world's height fog toward the
                    // horizon (HDR lane), so sky and haze meet without a seam.
                    let sky_fog = if fog_on {
                        fog_density * HDR_FOG_SCALE_HEIGHT
                            * ((HDR_FOG_BASE - camera_pos.y) / HDR_FOG_SCALE_HEIGHT).min(30.0).exp()
                    } else {
                        0.0
                    };
                    // y: one screen pixel's angle (radians), which sizes the
                    // point stars to a pixel at any resolution and lens.
                    let pixel_angle = 2.0
                        / (scene_state.projection.v[5].abs()
                            * (scene_state.viewport_rect.size.y * cx.current_dpi_factor()).max(1.0) as f32)
                            .max(1.0e-3);
                    sa.cube.draw_vars.set_uniform(cx.cx, id!(sky_fog), &[sky_fog, pixel_angle, 0.0, if fog_on { 1.0 } else { 0.0 }]);
                    sa.cube.draw_vars.set_uniform(cx.cx, id!(sky_fog_color), &[fog_color.x, fog_color.y, fog_color.z]);
                    sa.cube.draw(cx);
                }
                DomeDraw::Gradient(draw) => {
                    draw.cube.transform = transform;
                    draw.cube.cube_pos = vec3(0.0, 0.0, 0.0);
                    draw.cube.cube_size = vec3(800.0, 800.0, 800.0);
                    draw.cube.color = vec4(1.0, 1.0, 1.0, 1.0);
                    draw.cube.depth_clip = 1.0;
                    // An authored dome is art: the HDR lane shows it at its
                    // authored brightness (linear, pre-divided by exposure).
                    let dome = |c: Vec3f| {
                        if hdr { srgb_to_linear(c) * (1.0 / exposure) } else { c }
                    };
                    draw.sky_top = dome(vec3(sky.top.x, sky.top.y, sky.top.z));
                    draw.sky_horizon =
                        dome(vec3(sky.horizon.x, sky.horizon.y, sky.horizon.z));
                    draw.sky_ground = dome(vec3(sky.ground.x, sky.ground.y, sky.ground.z));
                    draw.sky_bottom =
                        dome(vec3(sky.ground_bottom.x, sky.ground_bottom.y, sky.ground_bottom.z));
                    draw.cube.draw(cx);
                }
            }
            stats.sky_drawn = true;
        }
        if env_dome {
            stats.sky_drawn = true;
        }
        if stats.sky_drawn && !self.ibl.without_clouds && !matches!(scope, EnvScope::Aux) {
            self.ibl.clouds.draw_over(cx, &scene_state.projection, self.hdr_output);
        }
        cx.exit_draw_label(owner);

        // 3s. The map's own sky surfaces, after the opaque world so they are
        // depth-rejected behind it rather than shading over it. Drawn even
        // when a host lends no models_draw: the sky lane owns its shader.
        let owner = cx.enter_draw_name("sky faces");
        self.draw_sky_faces(cx, eye_pos, frustum, &mut stats);
        cx.exit_draw_label(owner);

        if let Some(water) = world.water.as_deref().filter(|_| shows_environment && draws.water.is_some()) {
            self.water.sierra.prepare(cx.cx, water, &world.water_pulses);
        }

        // 3g. The split: the opaque world is complete. Blur it, copy it into
        // the host's pass and draw the glass over it.
        if let Some(mut view) = split.take() {
            self.close_glass_opaque(cx, &mut view);
            draw_list.begin_always(cx);
            {
                let lists = &mut cx.cx.draw_lists;
                let uniforms = &mut lists[draw_list.id()].draw_list_uniforms;
                uniforms.view_transform = scene_view_transform;
                uniforms.xr_clip_on = 0.0;
            }
            let owner = cx.enter_draw_name("glass");
            let shore = world.water.as_deref().filter(|_| refract && underwater.is_none());
            self.seed_glass(cx, &view, shore, eye_pos, sun.sky);
            if !self.glass_models.is_empty() {
                if let Some(draw) = models_draw.as_deref_mut() {
                    self.draw_deferred_models(super::draw_models::LayerPhase::Transmission, cx, draw, eye_pos, lod_scale, (fog_color, fog_density), &sun, frustum, &mut stats);
                }
            }
            cx.exit_draw_label(owner);
            split = Some(view);
        }

        let owner = cx.enter_draw_name("water");
        self.draw_water(cx, draws, world, &sun, sky_frame.as_ref(), (fog_color, fog_density), frustum,
            shows_environment, eye_pos, matches!(scope, EnvScope::Scene), underwater.is_some(), split.as_ref());
        cx.exit_draw_label(owner);

        // 4. Alpha pass, one batch per shape: static sensors from the slab,
        // then blob shadows (box batch) and dynamic sensors — drawn after all
        // opaque geometry so blending sees depth.
        if let Some(draw_alpha) = draws.alpha.as_deref_mut() {
            for shape in Shape::ALL {
                let shape_index = shape.index();
                let has_static = self.static_alpha[shape_index].select(&self.chunk_visible);
                let has_dynamic_sensor = dyn_sensor_shapes[shape_index];
                // Entity casters (crates, movers): runtime-spawned primitive
                // bodies with no offline atlas, so in OnChange their ONLY tier
                // is the hull drape / blob quad below. In Realtime they are in
                // the tiles (collect_lm_movers) and this tier is off.
                let has_shadows = shape == Shape::Box
                    && tiers.sdf_quads
                    && world.entities.iter().any(|e| {
                        matches!(e.kind, BodyKind::Mover | BodyKind::Rigid)
                            && !e.alpha_primitive
                            && !e.hidden
                            && e.parent == 0
                    });
                let has_deferred = !deferred_alpha[shape_index].is_empty();
                let has_immediate = has_dynamic_sensor || has_shadows || has_deferred;
                if !has_static && !has_immediate {
                    continue;
                }
                let geometry_id = self.ensure_shape_geometry(cx.cx, shape);
                draw_alpha.cube.cube.draw_vars.geometry_id = Some(geometry_id);
                if has_static {
                    self.static_alpha[shape_index].draw(cx, &mut self.row_recordings, &mut draw_alpha.cube.cube.draw_vars);
                }
                if !has_immediate { continue; }
                draw_alpha.cube.cube.many_instances =
                    cx.begin_many_instances(&mut draw_alpha.cube.cube.draw_vars);
                if has_shadows {
                    // Tiered cast shadows: the nearest casters get a real
                    // silhouette MESH (shadow_mesh.rs, accumulated below and
                    // drawn as one geometry); everything else falls back to a
                    // blob quad in this batch. So the budget buys fidelity, and
                    // the whole shadow layer is at most two draw calls.
                    for (e, ground, projected) in
                        Self::shadow_casters(world, camera_pos, shadow_budget)
                    {
                        let half = vec3f(
                            e.half.x * e.scale.x,
                            e.half.y * e.scale.y,
                            e.half.z * e.scale.z,
                        );
                        if projected && shadow_mesh_enabled {
                            // Silhouette tier: hull of the caster's own points,
                            // draped over whatever it lands on.
                            let mut transform = Self::entity_rotation(e);
                            transform.v[12] = e.pos.x;
                            transform.v[13] = e.pos.y;
                            transform.v[14] = e.pos.z;
                            caster_points(
                                e.shape,
                                &transform,
                                vec3f(half.x * 2.0, half.y * 2.0, half.z * 2.0),
                                &mut self.shadow_points,
                            );
                            let receiver = Receiver {
                                base_y: ground,
                                terrain: world.terrain.as_deref(),
                                statics: &self.receiver_boxes,
                            };
                            if crate::shadow_mesh::build_caster_shadow(
                                &self.shadow_points,
                                &sun,
                                &receiver,
                                &mut self.shadow_mesh,
                            ) {
                                stats.shadows += 1;
                                stats.projected_shadows += 1;
                            }
                            continue;
                        }
                        // Blob tier: the soft round contact blob in the shadow
                        // mesh. The box-batch quad below is a hard dark SQUARE,
                        // so every caster past the budget (or all of them once
                        // the thermometer drops projected shadows) cast a cube —
                        // a marble included. The quad stays only for a host
                        // with no shadow-mesh draw.
                        if draws.shadow.is_some() {
                            let receiver = Receiver {
                                base_y: ground,
                                terrain: world.terrain.as_deref(),
                                statics: &self.receiver_boxes,
                            };
                            if crate::shadow_mesh::build_blob_shadow(
                                vec3f(e.pos.x, e.pos.y - half.y, e.pos.z),
                                half.x * 1.1,
                                half.z * 1.1,
                                &sun,
                                &receiver,
                                &mut self.shadow_mesh,
                            ) {
                                stats.shadows += 1;
                            }
                            continue;
                        }
                        let quad = crate::shadow::blob_shadow(e.pos, half, ground, &sun);
                        let Some(quad) = quad else { continue };
                        // No fog on a shadow. It lies ON ground that is already
                        // fogged, so fogging it again mixes its RGB toward the
                        // bright horizon colour and a distant shadow comes out
                        // LIGHTER than the surface it darkens.
                        draw_alpha.cube.fog_density = 0.0;
                        draw_alpha.cube.cube.transform = quad.transform();
                        draw_alpha.cube.cube.cube_pos = vec3(0.0, 0.0, 0.0);
                        draw_alpha.cube.cube.cube_size = quad.size();
                        // The pipeline blends PREMULTIPLIED (src*1 + dst*(1-a)),
                        // so a shadow must be premultiplied black: RGB 0 leaves
                        // exactly ground*(1-a) — a true multiplicative shadow.
                        // Unpremultiplied dark RGB adds light instead of removing
                        // it, which is why the old blob shadows read as pale.
                        draw_alpha.cube.cube.color = vec4(0.0, 0.0, 0.0, quad.alpha);
                        draw_alpha.cube.cube.depth_clip = 1.0;
                        draw_alpha.cube.glow = 0.0;
                        draw_alpha.cube.color_adjust_ctl = vec4(0.0, 1.0, 1.0, 0.0);
                        draw_alpha.cube.cube.draw(cx);
                        stats.dyn_instances += 1;
                        stats.shadows += 1;
                    }
                    draw_alpha.cube.fog_density = fog_density;
                }
                for e in world
                    .entities
                    .iter()
                    .filter(|e| e.alpha_primitive && !e.hidden && e.kind != BodyKind::Static && e.shape == shape)
                {
                    if let Some(frustum) = frustum {
                        let r = vec3f(
                            e.half.x * e.scale.x,
                            e.half.y * e.scale.y,
                            e.half.z * e.scale.z,
                        )
                        .length();
                        if !frustum.intersects_sphere(e.pos, r) {
                            stats.dyn_culled += 1;
                            continue;
                        }
                    }
                    let mut transform = Self::entity_rotation(e);
                    transform.v[12] = e.pos.x;
                    transform.v[13] = e.pos.y;
                    transform.v[14] = e.pos.z;
                    draw_alpha.cube.cube.transform = transform;
                    draw_alpha.cube.cube.cube_pos = vec3(0.0, 0.0, 0.0);
                    draw_alpha.cube.cube.cube_size = vec3(
                        e.half.x * 2.0 * e.scale.x,
                        e.half.y * 2.0 * e.scale.y,
                        e.half.z * 2.0 * e.scale.z,
                    );
                    let mut color = e.color;
                    if color.w >= 0.99 {
                        // Sensors are see-through by default; explicit alpha wins.
                        color.w = 0.35;
                    }
                    draw_alpha.cube.cube.color = color;
                    draw_alpha.cube.cube.depth_clip = 1.0;
                    draw_alpha.cube.glow = e.glow;
                    draw_alpha.cube.color_adjust_ctl = e.color_adjust.instance();
                    draw_alpha.cube.cube.draw(cx);
                    stats.dyn_instances += 1;
                }
                // Dynamic entities, parts and beams with fractional alpha, held
                // back from the opaque batch above.
                for deferred in deferred_alpha[shape_index].drain(..) {
                    draw_alpha.cube.cube.transform = deferred.transform;
                    draw_alpha.cube.cube.cube_pos = vec3(0.0, 0.0, 0.0);
                    draw_alpha.cube.cube.cube_size = deferred.size;
                    draw_alpha.cube.cube.color = deferred.color;
                    draw_alpha.cube.cube.depth_clip = 1.0;
                    draw_alpha.cube.glow = deferred.glow;
                    draw_alpha.cube.color_adjust_ctl = deferred.color_adjust_ctl;
                    draw_alpha.cube.cube.draw(cx);
                    stats.dyn_instances += 1;
                }
                if let Some(mi) = draw_alpha.cube.cube.many_instances.take() {
                    cx.end_many_instances(mi);
                }
            }
        }

        // Hosts may omit the alpha draw. Release those entries as well.
        for list in &mut deferred_alpha { list.clear(); }
        self.deferred_alpha = deferred_alpha;

        if !self.blended_models.is_empty() {
            if let Some(draw) = models_draw.as_deref_mut() {
                let owner = cx.enter_draw_name("blended models");
                self.draw_deferred_models(super::draw_models::LayerPhase::Blended, cx, draw, eye_pos, lod_scale, (fog_color, fog_density), &sun, frustum, &mut stats);
                cx.exit_draw_label(owner);
            }
        }

        // the camera's right and up for camera-facing sprites: the headset eye's on an MR box
        let cam_axes = match &eye_view {
            Some(e) => (vec3f(e.v[0], e.v[4], e.v[8]).normalize(), vec3f(e.v[1], e.v[5], e.v[9]).normalize()),
            None => {
                let v = &scene_state.view.v;
                (vec3f(v[0], v[4], v[8]), vec3f(v[1], v[5], v[9]))
            }
        };
        let owner = cx.enter_draw_name("late layers");
        self.draw_late_layers(cx, draws, world, frustum, eye_pos, shows_environment, &mut stats, (sun, (fog_color, fog_density), cam_axes));
        cx.exit_draw_label(owner);
        // Particles and VFX decals, after every other transparent. Particles
        // are pure decoration and an effect the quality thins
        // (FxBudget::particle_scale): each burst keeps a prefix, so an effect
        // gets sparser instead of going missing.
        let vfx_light = crate::vfx::VfxLight {
            dir: sun.dir,
            sun: sun.color,
            sky: sun.sky,
            fog: fog_color,
            fog_density,
            lin: self.lin_ctl(),
        };
        let owner = cx.enter_draw_name("vfx");
        self.draw_vfx_layer(cx, &SceneState3D { camera_pos: eye_pos, ..scene_state }, stage_matrix, frustum, vfx_light, self.fx.budget.particle_scale, &mut stats);
        cx.exit_draw_label(owner);

        // 7. View-local held meshes, after the complete world. The dedicated
        // shader maps them into a portable near-depth band, while their queue
        // never visited any world bake/caster path above.
        if let Some(draw) = draws.view_model.as_deref_mut() {
            let owner = cx.enter_draw_name("view model");
            self.draw_view_models_inner(cx, draw, &sun, fog_color, &mut stats);
            cx.exit_draw_label(owner);
        }

        if let Some(previous_world) = previous_world {
            let _ = cx.set_scene_world_transform_3d(previous_world);
        }
        cx.end_scene_3d();
        draw_list.end(cx);
        if let Some(view) = split {
            self.close_glass_view(view);
        }
        stats
    }
}

/// Binds `texture` to the texture input `name` of the shader `vars` draws with (no slot number:
/// a lane's inherited textures fix the others).
pub(super) fn bind_texture_named(cx: &Cx, vars: &mut DrawVars, name: LiveId, texture: &Texture) {
    if let Some(id) = vars.draw_shader_id {
        if let Some(slot) = cx.draw_shaders[id.index].mapping.textures.iter().position(|t| t.id == name) {
            vars.set_texture(slot, texture);
        }
    }
}

pub(super) fn unbind_texture_named(cx: &Cx, vars: &mut DrawVars, name: LiveId) {
    if let Some(id) = vars.draw_shader_id {
        if let Some(slot) = cx.draw_shaders[id.index].mapping.textures.iter().position(|t| t.id == name) {
            vars.empty_texture(slot);
        }
    }
}
