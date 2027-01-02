//! The temporal resolve on the HDR post chain (taa.rs), and the grade's
//! exposure meter and lens on the chain and the composite.

use super::*;
use crate::taa::{TaaMode, TaaSettings, TaaView};

impl Renderer {
    /// Temporal anti-aliasing of this renderer's HDR view (`TaaMode::Auto`
    /// by default): see [`crate::taa`]. A host whose camera comes through
    /// [`Renderer::set_pass_camera`] needs nothing else; the composite
    /// (`bind_composite`) shows the resolve.
    pub fn set_taa(&mut self, settings: TaaSettings) {
        self.taa.set_settings(settings);
    }

    pub fn taa(&self) -> TaaSettings {
        self.taa.settings()
    }

    /// The pixels the view fills on screen, when the host draws its scene
    /// smaller (a render scale below 1): the temporal resolve then rebuilds
    /// the picture at this size, and bloom, tone mapping and the composite run
    /// at it. Set before [`Renderer::set_pass_camera`]; None, or no larger
    /// than the scene, resolves at the scene's own size.
    pub fn set_output_pixels(&mut self, pixels: Option<(usize, usize)>) {
        self.taa.set_output_pixels(pixels);
    }

    /// Output pixels per scene pixel along one axis: 1 unless this frame is
    /// rebuilt at a higher resolution than it is drawn at.
    pub fn taa_upscale(&self) -> f32 {
        self.taa.upscale()
    }

    /// Whether frames are folding into a temporal history (the scene
    /// camera jitters).
    pub fn taa_active(&self) -> bool {
        self.taa.resolving()
    }

    /// The latest frame's jitter sample: an effect that dithers per frame
    /// can step with it, so the resolve averages its noise away.
    pub fn taa_frame_index(&self) -> u64 {
        self.taa.frame_index()
    }

    /// The latest frame's sub-pixel camera offset in pixels (x right, y down).
    pub fn taa_jitter(&self) -> (f32, f32) {
        self.taa.jitter()
    }

    /// A blue-noise offset (each 0..1) for the latest frame, cycling with
    /// the jitter.
    pub fn blue_noise_phase(&self) -> [f32; 2] {
        crate::taa::taa_blue_noise_phase(self.taa.frame_index(), self.taa.settings().samples)
    }

    /// Whether scene pass `pass` resolves temporally this frame: the mode
    /// asks for it (Auto: FXAA on and a tier that spends on it), HDR output
    /// on a device with float targets, a flat stage, the renderer's own
    /// camera (a host jittering its own sets `set_csm_fit_projection`), and
    /// no headset.
    pub(super) fn taa_live(&self, cx: &Cx, pass: DrawPassId) -> bool {
        let wanted = match self.taa.settings().mode {
            TaaMode::Off => false,
            TaaMode::On => true,
            TaaMode::Auto => self.fxaa && self.fx.budget.tier.temporal_aa,
        };
        wanted && self.hdr_output && cx.gpu_info().float_color_targets && self.stage.mode == StageMode::Flat
            && self.csm_fit_projection.is_none() && !cx.xr_display()
            && !matches!(cx.passes[pass].parent, CxDrawPassParent::Xr)
    }

    /// The scene camera `view` (camera-relative around `origin`) on `pass`,
    /// with this frame's temporal sample.
    pub(super) fn set_scene_camera(&mut self, cx: &mut Cx, pass: &DrawPass, view: Mat4f, projection: Mat4f, origin: Vec3f) {
        let live = self.taa_live(cx, pass.draw_pass_id());
        let projection = self.taa.begin_camera(cx, pass.draw_pass_id(), TaaView { view, projection, origin }, live);
        pass.set_camera(cx, view, projection);
    }

    /// The grade's meter on a bloom chain's exposure adaptation.
    pub(super) fn meter_chain(meter: makepad_scene::ExposureSettings, chain: &mut makepad_render_graph::BloomPass) {
        let m = meter.sanitized();
        chain.adapt_rates = Some((m.darken_rate, m.brighten_rate));
        chain.highlight_protection = m.highlight_protection;
    }

    /// The composite's partial adaptation and lens from the grade. Grain
    /// rides the display dither (off with it, and on the legacy lane).
    pub(super) fn bind_lens(&self, cx: &Cx, draw: &mut makepad_render_graph::DrawSceneTexture) {
        let meter = self.grade.meter.sanitized();
        let lens = self.grade.lens.sanitized();
        draw.draw_vars.set_uniform(cx, id!(meter_ctl), &[meter.dark_compensation, meter.bright_compensation, 0.0, 0.0]);
        let grain = if self.hdr_output && self.output_dither { lens.grain } else { 0.0 };
        // The grain moves every frame: with the scene clock when there is
        // one (a replay grains alike), else with the drawing.
        let frame = match self.scene_time {
            _ if grain <= 0.0 => 0.0,
            Some(t) if t.is_finite() => (t * 60.0).floor().rem_euclid(64.0),
            _ => (cx.drawing_id() % 64) as f32,
        };
        draw.draw_vars.set_uniform(cx, id!(lens_ctl), &[grain, frame, lens.shutter_gain, 0.0]);
    }
}
