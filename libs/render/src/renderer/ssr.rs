//! Per-view scheduling; hosts own the two optional scene attachments.
use super::*;
use crate::proxy_city::CityLight;
use crate::ssr::{SsrApply, SsrFar, SsrFrame, SsrPass, SsrSettings};

struct PendingSsr {
    scene: DrawPassId, depth: Texture, surface: Texture, envspec: Texture, size: DVec2,
}
pub(super) struct SsrState {
    pub settings: SsrSettings,
    /// The effects quality's share of the strength ([`FxBudget::reflection_strength`]).
    pub share: f32,
    pub gloss_floor: f32,
    pub pass: SsrPass,
    /// What the rays that leave the screen meet (proxy_city.rs).
    pub city: crate::proxy_city::CityState,
    pending: Option<PendingSsr>,
    origin: Vec3f,
    warned_capability: bool,
}
impl Default for SsrState {
    fn default() -> Self {
        Self {
            settings: SsrSettings::default(),
            share: 1.0,
            gloss_floor: crate::quality_tier::PLAIN_REFLECTION_GLOSS_FLOOR,
            pass: SsrPass::default(),
            city: Default::default(),
            pending: None,
            origin: Vec3f::default(),
            warned_capability: false,
        }
    }
}
impl SsrState {
    /// The host's settings at the share in force.
    pub fn shown(&self) -> SsrSettings { SsrSettings { strength: self.settings.strength * self.share, ..self.settings } }
    pub fn reset(&mut self) { self.pending = None; self.pass.reset_history(); }
    pub(super) fn settled(&self) -> bool {
        !self.shown().active() || self.warned_capability || self.pass.applied().is_some()
    }
    pub fn active(&self) -> bool { self.shown().active() && self.pending.is_some() }
}
impl Renderer {
    pub fn set_ssr(&mut self, settings: SsrSettings) {
        let settings = settings.sanitized();
        if self.ssr.settings != settings { self.ssr.reset(); }
        self.ssr.settings = settings;
    }

    /// Hosts use the same gate before allocating/attaching SURFACE and ENVSPEC.
    /// Off, non-HDR, and unsupported devices bind no extra shader outputs. The effects quality
    /// does not change it: without the attachments every draw in the pass needs another pipeline,
    /// and the picture stands still until they compile.
    pub fn ssr_available(&mut self, cx: &Cx) -> bool {
        if self.ssr.settings.active() && !cx.gpu_info().mixed_output_passes && !self.ssr.warned_capability {
            log!("reflections unavailable: this GPU cannot mix draws with different outputs in one pass");
            self.ssr.warned_capability = true;
        }
        self.hdr_output && self.ssr.settings.active() && cx.gpu_info().mixed_output_passes
            && !self.glass.no_reflections
    }

    /// Schedule beside volume fog before the scene draws. Attachments 1/2
    /// are the host's zero-cleared SURFACE (eight-bit RGBA) and ENVSPEC (16F).
    /// `run_post` records the chain after the scene camera has been supplied.
    /// XR hosts call `skip_ssr` instead.
    pub fn run_ssr(&mut self, cx: &mut Cx2d, scene_pass: &DrawPass, depth: &Texture, size: DVec2) {
        self.ssr.pending = None;
        self.ssr.pass.begin_frame();
        if !self.ssr_available(cx.cx) || !self.ssr.shown().active() || !size.x.is_finite() || !size.y.is_finite() || size.x < 2.0 || size.y < 2.0 {
            self.ssr.pass.disable(cx.cx);
            return;
        }
        let scene = scene_pass.draw_pass_id();
        let attachments = &cx.passes[scene].color_textures;
        let (Some(surface), Some(envspec)) = (attachments.get(1), attachments.get(2)) else {
            self.ssr.pass.disable(cx.cx);
            return;
        };
        let (surface, envspec) = (surface.texture.clone(), envspec.texture.clone());
        if self.ssr.pass.ensure(cx.cx) {
            self.ssr.pending = Some(PendingSsr { scene, depth: depth.clone(), surface, envspec, size });
        }
    }

    /// The scene with its reflections, once [`Self::run_post`] has recorded them alone.
    pub fn reflected(&self) -> Option<&Texture> { self.ssr.pass.applied() }

    pub fn skip_ssr(&mut self, cx: &mut Cx) {
        self.ssr.reset();
        self.ssr.pass.disable(cx);
    }

    pub(super) fn prepare_ssr_camera(&mut self, scene: DrawPassId, eye: Vec3f) {
        if self.ssr.pending.as_ref().is_some_and(|p| p.scene == scene) {
            self.ssr.origin = self.render_origin_for(eye);
        }
    }

    pub(super) fn record_ssr(&mut self, cx: &mut Cx2d, scene: &Texture, parent: DrawPassId) -> Option<SsrApply> {
        let pending = self.ssr.pending.take();
        let Some(pending) = pending.filter(|_| self.ssr_available(cx.cx)) else {
            self.ssr.pass.disable(cx.cx);
            return None;
        };
        let camera = Self::post_camera(cx.cx, pending.scene, self.ssr.origin);
        // Before this frame's pyramid records: the set it reads is the
        // previous frame's, as the trace's scene is.
        let radiance = self.fx.budget.tier.ssr_rough_cone.then(|| self.radiance.latest()).flatten();
        let light = self.screen_ao_sun.map(|s| CityLight { toward: s.dir, sun: s.color, sky: s.sky, ground: s.ground });
        let city = self.ssr.city.texture().zip(light);
        // Half resolution: two of the picture's pixels.
        let pixel = 4.0 / (cx.cx.passes[pending.scene].pass_uniforms.camera_projection.v[5].abs().max(0.01) * pending.size.y as f32);
        let far = (city.is_some() || self.ibl.clouds.ready()).then(|| SsrFar { city, clouds: &self.ibl.clouds, pixel });
        self.ssr.pass.record(cx, SsrFrame {
            settings: self.ssr.shown(), gloss_floor: self.ssr.gloss_floor, camera, depth: &pending.depth, scene,
            surface: &pending.surface, envspec: &pending.envspec, size: pending.size, parent, radiance, far,
            movers: self.taa.objects.last_movers(),
        })
    }
}
