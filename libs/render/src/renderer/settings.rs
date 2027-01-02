//! Star map, lighting-tier, GI, cluster, CSM and material settings.

use super::*;

/// Emission gain in the HDR lane: a glowing window or beacon is a light
/// source, several times brighter than a lit wall once night exposure opens.
const HDR_GLOW_GAIN: f32 = 3.0;
/// Auto-exposure: the mean scene luminance maps to this after exposure (its
/// band around the metered exposure is the grade's, see [`Renderer::set_grade`]).
const AUTO_EXPOSURE_KEY: f32 = 0.2;

/// Find the star panorama by the standard search order:
/// the `MAKEPAD_STAR_MAP` env override, then — walking up from the
/// working directory — the repo-local cache `local/sky/` that
/// `tools/download_stars.sh` fills (NASA/GSFC SVS "Deep Star Maps
/// 2020", public domain, credit NASA/GSFC SVS; the ATTRIBUTION.txt
/// sits beside it), then the sandbox's bundled copy. Without a hit the
/// analytic point stars stay and one hint is logged. Call from a worker.
pub fn star_map_path() -> Option<std::path::PathBuf> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(path) = std::env::var("MAKEPAD_STAR_MAP") {
        if !path.is_empty() {
            candidates.push(path.into());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let mut dir = Some(cwd.as_path());
        while let Some(d) = dir {
            candidates.push(d.join("local/sky/starmap_2020_4k.png"));
            candidates
                .push(d.join("apps/commercial/sandbox/resources/sky/starmap_2020_4k.png"));
            dir = d.parent();
        }
    }
    for path in candidates {
        if path.is_file() {
            log!("star map: {}", path.display());
            return Some(path);
        }
    }
    log!(
        "star map: none found — analytic stars only (run tools/download_stars.sh, or set MAKEPAD_STAR_MAP)"
    );
    None
}

impl Renderer {
    /// Detail factor on every view's LOD distances: above 1 coarser levels are drawn
    /// nearer, below 1 detail is kept further; 1 is the screen-error rule (lod_view.rs).
    pub fn set_lod_bias(&mut self, bias: f32) {
        self.lod_bias = if bias.is_finite() && bias > 0.0 { bias } else { 1.0 };
    }

    pub fn lod_bias(&self) -> f32 {
        self.lod_bias
    }

    /// Opt into the linear HDR lighting convention. The HOST must then
    /// render the scene pass into an RGBA16F colour target
    /// (`TextureFormat::RenderRGBAf16`, see `GpuInfo::float16_blend_targets`)
    /// and composite it with `DrawSceneTexture::post = composite_post()`.
    /// On: texels and vertex colours are decoded sRGB -> linear, the sun,
    /// fill, fog and lights are scene-referred (unclamped), no lane tone
    /// maps, and the composite applies exposure, AgX and dither. Off
    /// (the default) is the display-space lane. Both support FXAA.
    pub fn set_hdr_output(&mut self, on: bool) {
        if self.hdr_output != on { self.volume_fog.reset(); self.ssr.reset(); self.taa.reset(); self.shutter_camera = None; }
        self.hdr_output = on;
        // GI traces the same scene: its albedo decodes with the lanes'.
        self.set_gi_linear_albedo(on);
    }

    pub fn hdr_output(&self) -> bool {
        self.hdr_output
    }

    /// Display dither on 8-bit targets (on by default): in the draws themselves on the legacy 8-bit
    /// target (`bind_output_dither`), and in the HDR composite (`bind_composite`, `bind_live_look`).
    /// Off for exact comparisons.
    pub fn set_output_dither(&mut self, on: bool) {
        self.output_dither = on;
    }

    /// Bind display dither for a lane or a host's own receiver, inside its colour pass.
    pub fn bind_output_dither(&self, cx: &mut CxDraw, draw: &mut DrawVars) {
        let pass_id = cx.current_pass_id();
        let target = cx.passes[pass_id].color_textures.first().map(|t| t.texture.clone());
        let size = match target.as_ref().map(|t| t.get_format(cx.cx).clone()) {
            Some(TextureFormat::RenderBGRAu8 { size, .. }) | Some(TextureFormat::RenderCubeBGRAu8 { size, .. }) => match size {
                TextureSize::Fixed { width, height } => Some((width, height)),
                TextureSize::Auto => {
                    // Raster density can differ from the density used for layout.
                    let dpi = cx.passes[pass_id].dpi_factor.unwrap_or_else(|| cx.current_dpi_factor());
                    cx.cx.get_pass_rect(pass_id, dpi).map(|rect| Cx::pass_pixel_size(rect.size, dpi))
                }
            },
            _ => None,
        };
        let mut ctl = [1.0, 1.0, 0.0];
        if let Some((width, height)) = size {
            ctl[0] = width as f32;
            ctl[1] = height as f32;
            if self.output_dither && width > 0 && height > 0 && !self.hdr_output && self.lm_debug <= 0.5
                && !self.shadow_debug && matches!(self.gi.debug(), crate::fast_gi::GiDebug::Off)
            {
                ctl[2] = 1.0;
            }
        }
        draw.set_uniform(cx.cx, id!(output_dither_ctl), &ctl);
    }

    /// FXAA in the SDR or HDR composite (on by default). With HDR a tier
    /// above Low also resolves temporally (`TaaMode::Auto`, [`Renderer::set_taa`])
    /// and FXAA keeps to the pixels whose history is young.
    pub fn set_fxaa(&mut self, on: bool) {
        self.fxaa = on;
    }

    /// Last frame's metered exposure (1 when HDR output is off).
    pub fn exposure(&self) -> f32 {
        if self.hdr_output { self.hdr_exposure } else { 1.0 }
    }

    /// The composite's post-chain control for `DrawSceneTexture::post`.
    pub fn composite_post(&self) -> Vec4f {
        self.composite_post_metered(&self.post)
    }

    fn composite_post_metered(&self, chain: &makepad_render_graph::BloomPass) -> Vec4f {
        let fxaa = if self.fxaa { 1.0 } else { 0.0 };
        if self.hdr_output {
            vec4(1.0, self.hdr_exposure, fxaa, if self.auto_exposure && self.grade.auto && chain.exposure().1 { 1.0 } else { 0.0 })
        } else {
            vec4(0.0, 1.0, fxaa, 0.0)
        }
    }

    /// Bloom share mixed into the HDR composite (0 = off).
    pub fn set_bloom(&mut self, share: f32) {
        self.bloom = share.max(0.0);
    }

    /// The bloom share mixed into the HDR composite.
    pub fn bloom(&self) -> f32 {
        self.bloom
    }

    /// The share the composite mixes at the effects quality in force.
    pub(super) fn bloom_share(&self) -> f32 {
        self.bloom * self.fx.budget.bloom_strength
    }

    /// Adapt exposure to the rendered scene (HDR output; on by default),
    /// within a band around the metered exposure.
    pub fn set_auto_exposure(&mut self, on: bool) {
        self.auto_exposure = on;
    }

    /// The game's colour grade (exposure bias, contrast, saturation, fixed
    /// or auto exposure and its band); applied in the HDR composite.
    pub fn set_grade(&mut self, grade: makepad_scene::ColorGrade) {
        self.grade = grade;
    }

    /// Set the scene clock for every retained pass, including passes allocated on a later draw.
    pub fn set_scene_time(&mut self, cx: &mut Cx, time: Option<f32>) {
        if time.is_none() && self.scene_time.is_none() { return; }
        if time < self.scene_time { self.last_post_time = None; self.taa.reset(); }
        self.scene_time = time;
        self.gpu_baker.set_scene_time(cx, time);
        self.clustered.shadows.set_scene_time(cx, time);
        self.gi.set_scene_time(cx, time);
        self.trample.set_scene_time(cx, time);
        if let Some((pass, _)) = &self.vfx.pass { pass.set_own_time(cx, time); }
        self.ssr.pass.set_scene_time(cx, time);
        self.ibl.clouds.set_scene_time(cx, time);
        self.glass.portals.set_scene_time(cx, time);
        self.radiance.set_scene_time(cx, time);
        self.volume_fog.pass.set_scene_time(cx, time);
        self.taa.set_scene_time(cx, time);
        self.post.set_scene_time(cx, time);
    }

    /// Secondary cameras present the same instant as their source.
    pub fn scene_time(&self) -> Option<f32> { self.scene_time }

    /// Whether lighting, models and the passes that produced the last picture have settled.
    pub fn scene_settled(&self) -> bool {
        let bake_done = !self.gpu_baker.has_state() || self.gpu_baker.is_idle();
        let post_done = !self.hdr_output || (
            // Reflections a glass view suppresses never apply.
            (self.glass.no_reflections || self.ssr.settled())
            && (!self.volume_fog.shown().active() || self.volume_fog.unsupported || self.volume_fog.pass.applied().is_some())
            && ((self.bloom_share() <= 0.0 && !self.auto_exposure && self.local_tone() <= 0.0) || self.post.draws_ready())
            && self.taa.settled()
        );
        bake_done && post_done && !self.drew_fallback()
            && !self.gi_wants_frames() && !self.screen_ao_pending() && !self.environment_pending()
            && self.stream_stats().is_none_or(|s| s.queued == 0 && s.ready == 0)
    }

    /// Make a host scene or pane pass follow its renderer's clock.
    pub fn apply_scene_time(&self, cx: &mut Cx, pass: &DrawPass) {
        pass.set_own_time(cx, self.scene_time);
    }

    pub fn post_apply_counts(&self) -> PostApplyCounts { self.post_apply_counts }

    fn post_apply_mismatch(ssr: &crate::ssr::SsrApply, fog: &crate::volume_fog::FogApply) -> Option<&'static str> {
        if ssr.pixels != fog.pixels { return Some("pixel grid"); }
        if ssr.depth.texture_id() != fog.depth.texture_id() { return Some("depth texture"); }
        let (a, b) = (&ssr.uniforms.camera, &fog.uniforms.camera);
        if a == b { return None; }
        Some(if a.general.world_from_clip != b.general.world_from_clip { "camera world_from_clip" }
            else if a.general.clip_from_world != b.general.clip_from_world { "camera clip_from_world" }
            else if a.eye != b.eye { "camera eye" }
            else if a.axis != b.axis { "camera axis" }
            else if a.reference != b.reference { "camera reference" }
            else { "camera" })
    }

    /// Record the HDR post chain (rooms behind glass, reflections, volume fog, the temporal resolve, bloom +
    /// auto-exposure) for this frame.
    /// `scene` is the host's RGBA16F scene target of logical `size`,
    /// `parent` the pass that composites it. Returns the pass the host must
    /// parent its scene pass under, so the scene renders before the chain.
    pub fn run_post(&mut self, cx: &mut Cx2d, size: DVec2, scene: &Texture, parent: DrawPassId) -> Option<DrawPassId> {
        let first = self.run_post_passes(cx, size, scene, parent);
        // The rooms join the scene before anything reads it.
        self.record_portals(cx, first.unwrap_or(parent)).or(first)
    }

    fn run_post_passes(&mut self, cx: &mut Cx2d, size: DVec2, scene: &Texture, parent: DrawPassId) -> Option<DrawPassId> {
        let first = self.run_post_chain(cx, size, scene, parent);
        // The radiance pyramid reads the finished scene before the chain runs: the
        // scene goes under it, it under the chain (or the composite).
        if self.radiance_wanted(self.ssr.pass.applied().is_some()) {
            if let Some(pyramid) = self.radiance.record(cx, scene, size, first.unwrap_or(parent)) {
                return Some(pyramid);
            }
        } else {
            self.radiance.release(cx.cx);
        }
        first
    }

    /// Only a live near-field bounce or a recorded cone trace needs next
    /// frame's pyramid. A host may request reflections without the attachments.
    fn radiance_wanted(&self, ssr_applied: bool) -> bool {
        self.hdr_output && ((self.ssao.is_some() && self.screen_bounce_wanted())
            || (ssr_applied && self.fx.budget.tier.ssr_rough_cone))
    }

    fn run_post_chain(&mut self, cx: &mut Cx2d, size: DVec2, scene: &Texture, parent: DrawPassId) -> Option<DrawPassId> {
        // Reflections and the resolve follow what moves by itself: its motion is drawn first.
        let (motion, movers) = self.record_object_motion(cx, parent);
        let ssr = self.record_ssr(cx, scene, parent);
        let fog = self.record_volume_fog(cx, scene, parent);
        let ssr_first = ssr.as_ref().map(|s| s.first);
        let fog_first = fog.as_ref().map(|f| f.first);
        let both = ssr.as_ref().zip(fog.as_ref());
        let mismatch = both.and_then(|(s, f)| Self::post_apply_mismatch(s, f));
        if let Some((s, f)) = both.filter(|_| mismatch.is_none()) {
            self.volume_fog.pass.apply(cx, f, scene, Some(s));
            self.ssr.pass.applied_by_fog(cx.cx, s, f.first);
            self.post_apply_counts.merged += 1;
        } else {
            if let Some(reason) = mismatch {
                if self.post_apply_counts.apart == 0 && first_report(id!(post_apply_mismatch).0) {
                    log!("reflections and fog ran apart because the {reason} differs");
                }
                self.post_apply_counts.apart += 1;
                self.post_apply_counts.last_reason = Some(reason);
            }
            if let Some(s) = &ssr {
                self.ssr.pass.apply(cx, s, fog_first.unwrap_or(parent));
            }
            if let Some(f) = &fog {
                self.volume_fog.pass.apply(cx, f, self.ssr.pass.applied().unwrap_or(scene), None);
            }
        }
        // The resolve reads what reflections and fog made of the scene; their
        // last apply goes under it.
        let producers = ssr_first.or(fog_first);
        let applied = self.volume_fog.pass.applied().or_else(|| self.ssr.pass.applied()).unwrap_or(scene).clone();
        let taa = self.taa.record(cx, &applied, [movers[0].as_ref(), movers[1].as_ref()], self.glass.portals.depth(), parent);
        if let Some((motion, next)) = motion.zip(producers.or(taa)) { cx.cx.set_pass_parent(motion, next); }
        if let Some(taa) = taa { self.parent_post_apply(cx.cx, fog_first.is_some(), ssr_first.is_some(), taa); }
        let first = motion.or(producers).or(taa);
        let local_tone = self.local_tone() > 0.0;
        if !self.hdr_output || (self.bloom_share() <= 0.0 && !self.auto_exposure && !local_tone) {
            return first;
        }
        // Everything after an upscaling resolve runs at the output's size.
        let size = match self.taa.output_size().filter(|_| self.taa.upscale() > 1.0) {
            Some((w, h)) => dvec2(w as f64, h as f64) / cx.current_dpi_factor(),
            None => size,
        };
        let source = self.taa.output().unwrap_or(&applied).clone();
        let dt = match self.scene_time {
            Some(now) => self.last_post_time.map_or(0.0, |last| (now - last).max(0.0)),
            None => self.post.frame_clock_dt(cx),
        };
        let spill = self.bloom_spill();
        self.post.selection = (spill.x > 0.0).then_some((spill.x, spill.y));
        Self::meter_chain(self.grade.meter, &mut self.post);
        self.post.local_tone = local_tone;
        if self.post.run(cx, size, &source, parent, dt) {
            self.last_post_time = self.scene_time;
        }
        let post_first = self.post.first_pass_id();
        if let Some(first) = post_first {
            match taa.or(motion.filter(|_| producers.is_none())) {
                Some(last) => cx.cx.set_pass_parent(last, first),
                None => self.parent_post_apply(cx.cx, fog_first.is_some(), ssr_first.is_some(), first),
            }
        }
        first.or(post_first)
    }

    /// The grade's local tone mapping, which needs the HDR chain.
    fn local_tone(&self) -> f32 {
        let v = self.grade.local_tone;
        if self.hdr_output && v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }
    }

    /// Put the last of this frame's reflection and fog applies under `parent`.
    fn parent_post_apply(&self, cx: &mut Cx, fog: bool, ssr: bool, parent: DrawPassId) {
        if fog { self.volume_fog.pass.parent_apply(cx, parent); }
        else if ssr { self.ssr.pass.parent_apply(cx, parent); }
    }

    /// Bloom and exposure metering of a host's own linear HDR picture (a
    /// traced still), with this renderer's bloom share, threshold curve and
    /// exposure band, on the host's own chain: nothing of this renderer's
    /// post state changes. `parent` is the pass that composites it; `size` is
    /// in points. `dt` drives the exposure adaptation; a very large one meters
    /// instantly. False when the chain could not be recorded this draw.
    pub fn run_linear_post(&self, cx: &mut Cx2d, chain: &mut makepad_render_graph::BloomPass, linear: &Texture, size: DVec2, parent: DrawPassId, dt: f32) -> bool {
        let local_tone = self.local_tone() > 0.0;
        if !self.hdr_output || (self.bloom_share() <= 0.0 && !self.auto_exposure && !local_tone) {
            return true;
        }
        chain.local_tone = local_tone;
        let spill = self.bloom_spill();
        chain.selection = (spill.x > 0.0).then_some((spill.x, spill.y));
        Self::meter_chain(self.grade.meter, chain);
        chain.max_levels = Some(self.fx.budget.tier.bloom_levels);
        chain.run(cx, size, linear, parent, dt)
    }

    /// The composite of [`Self::run_linear_post`]'s picture: the same grade,
    /// tone map and dither as `bind_composite`, over `linear` itself, with no
    /// reflections, fog, shutter or screen lens. `texels` is its size.
    pub fn bind_linear_composite(&self, cx: &Cx, draw: &mut makepad_render_graph::DrawSceneTexture, chain: &makepad_render_graph::BloomPass, linear: &Texture, texels: Vec2f) {
        for slot in 1..4 {
            draw.draw_vars.empty_texture(slot);
        }
        draw.draw_vars.set_texture(0, linear);
        draw.shutter = Vec4f::default();
        draw.dof = Vec4f::default();
        draw.draw_vars.set_uniform(cx, id!(shockwave), &[0.0; 4]);
        self.bind_composite_chain(cx, draw, chain, texels);
        self.bind_lens(cx, draw);
    }

    // Keep extraction on the scene pass and subtraction in the composite
    // on exactly the same curve, including when a native host supplied it.
    fn bloom_spill(&self) -> Vec4f {
        let g = self.grade;
        if self.bloom_share() <= 0.0 || g.bloom <= 0.0 { return Vec4f::default(); }
        let finite = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
        vec4(finite(g.bloom_threshold, 0.0).clamp(0.0, 65504.0),
            finite(g.bloom_knee, 0.5).clamp(0.0, 1.0), finite(g.halation, 0.0).clamp(0.0, 1.0), 0.0)
    }

    /// GPU ms of the post chain (a frame or two behind).
    pub fn post_gpu_ms(&self) -> f64 {
        self.post.gpu_ms + self.glass.portals.gpu_ms + if self.taa.resolving() { self.taa.gpu_ms + self.taa.objects.gpu_ms } else { 0.0 }
    }

    /// Bind after the host sets scene texture slot 0: reflections and fog, or
    /// the temporal resolve over them, replace it with their HDR scene. Also
    /// binds post controls, texel, the bloom and exposure textures, the lens,
    /// and the strongest blast pressure wave the latest scene draw saw.
    /// `texels` is the scene target in pixels; an upscaling resolve replaces
    /// them with its own.
    pub fn bind_composite(&self, cx: &Cx, draw: &mut makepad_render_graph::DrawSceneTexture, texels: Vec2f) {
        draw.shutter.x = 0.0;
        draw.dof = Vec4f::default();
        let shock = if self.hdr_output { self.vfx.shockwave } else { Vec4f::default() };
        draw.draw_vars.set_uniform(cx, id!(shockwave), &[shock.x, shock.y, shock.z, shock.w]);
        draw.draw_vars.empty_texture(3);
        if self.hdr_output {
            if let Some(fogged) = self.volume_fog.pass.applied().or_else(|| self.ssr.pass.applied()) {
                draw.draw_vars.set_texture(0, fogged);
            }
        }
        let texels = match self.taa.output_size().filter(|_| self.hdr_output && self.taa.upscale() > 1.0) {
            Some((w, h)) => vec2(w as f32, h as f32),
            None => texels,
        };
        // The HDR composite writes alpha 1 everywhere (tone-mapped colour,
        // dithered): premultiplied-over then IS a plain write. Drawn without
        // blending it is an opaque draw, so a tile GPU's hidden-surface
        // removal skips whatever the window drew under it (its ground).
        self.bind_composite_chain(cx, draw, &self.post, texels);
        if let Some(resolved) = self.taa.output().filter(|_| self.hdr_output) {
            draw.draw_vars.set_texture(0, resolved);
            // FXAA only where the resolve's history is young.
            draw.post.z = if self.fxaa { 2.0 } else { 0.0 };
        }
        self.bind_lens(cx, draw);
    }

    fn bind_composite_chain(&self, cx: &Cx, draw: &mut makepad_render_graph::DrawSceneTexture, chain: &makepad_render_graph::BloomPass, texels: Vec2f) {
        draw.post = self.composite_post_metered(chain);
        draw.draw_vars.options.alpha_blend = !self.hdr_output;
        draw.texel = vec2(1.0 / texels.x.max(1.0), 1.0 / texels.y.max(1.0));
        let bloom = chain.bloom().filter(|_| self.hdr_output && self.bloom_share() > 0.0);
        draw.post2 = vec4(
            if bloom.is_some() { self.bloom_share() } else { 0.0 },
            0.0, 0.0, 1.0 / chain.levels().max(1) as f32,
        );
        if let Some(bloom) = bloom { draw.draw_vars.set_texture(1, bloom); }
        let tone = chain.tone().filter(|_| self.local_tone() > 0.0);
        match tone {
            Some(tone) => draw.draw_vars.set_texture(4, tone),
            None => draw.draw_vars.empty_texture(4),
        }
        draw.draw_vars.set_uniform(cx, id!(tone_ctl), &[if tone.is_some() { self.local_tone() } else { 0.0 }, 0.0, 0.0, 0.0]);
        self.bind_exposure_of(draw, chain);
        self.bind_grade_look(draw);
    }

    /// Use another camera's current exposure and grade after binding this
    /// camera's own scene/fog/bloom. The adapted luminance lives on the GPU;
    /// copying only `exposure()` would silently meter the new view instead.
    pub fn bind_live_look(&self, draw: &mut makepad_render_graph::DrawSceneTexture) {
        self.bind_live_exposure(draw);
        self.bind_grade_look(draw);
    }

    fn bind_grade_look(&self, draw: &mut makepad_render_graph::DrawSceneTexture) {
        let g = self.grade;
        let finite = |v: f32, d: f32| if v.is_finite() { v } else { d };
        draw.post2.y = AUTO_EXPOSURE_KEY;
        draw.post2.z = 2.0f32.powf(finite(g.auto_min_ev, -0.415).clamp(-8.0, 0.0));
        draw.grade = vec4(finite(g.contrast, 1.0).clamp(0.25, 4.0), finite(g.saturation, 1.0).clamp(0.0, 4.0),
            2.0f32.powf(finite(g.auto_max_ev, 0.678).clamp(0.0, 8.0)), 2.0f32.powf(finite(g.exposure_ev, 0.0).clamp(-8.0, 8.0)));
        // The SDR composite has no blurred image for tilt-shift.
        let tilt = if self.hdr_output { finite(g.tilt, 0.0).clamp(0.0, 1.0) } else { 0.0 };
        draw.tilt = vec4(tilt, finite(g.tilt_center, 0.6).clamp(0.0, 1.0), finite(g.tilt_width, 0.2).clamp(0.0, 1.0), 0.0);
        draw.spill = self.bloom_spill();
        draw.toning = vec4(
            finite(g.shadow_warmth, 0.0).clamp(-1.0, 1.0),
            finite(g.highlight_warmth, 0.0).clamp(-1.0, 1.0),
            finite(g.vignette, 0.0).clamp(0.0, 1.0),
            finite(g.bloom, 1.0).max(0.0),
        );
    }

    /// Share the metered frame and display settings with a second camera
    /// after its own composite bind. Keep its grade, bloom curve and EV bias.
    pub fn bind_live_exposure(&self, draw: &mut makepad_render_graph::DrawSceneTexture) {
        self.bind_exposure_of(draw, &self.post);
    }

    fn bind_exposure_of(&self, draw: &mut makepad_render_graph::DrawSceneTexture, chain: &makepad_render_graph::BloomPass) {
        let mut post = self.composite_post_metered(chain);
        // A temporal resolve the draw's own renderer bound keeps FXAA to its
        // young pixels.
        if draw.post.z > 1.5 && post.z > 0.5 { post.z = 2.0; }
        draw.post = post;
        draw.dither = if self.output_dither { 1.0 } else { 0.0 };
        if let (Some(exposure), true) = chain.exposure() { draw.draw_vars.set_texture(2, exposure); }
    }

    /// What each stateful subsystem of this renderer is doing
    /// (KERNELS.md §3.4.3), for `makepad_render_graph::locked::check`
    /// before a locked-time frame: a subsystem that carries history refuses
    /// the frame with a diagnostic naming it.
    pub fn locked_time_usage(&self) -> Vec<(makepad_render_graph::locked::Subsystem, makepad_render_graph::locked::Usage)> {
        use makepad_render_graph::locked::{Subsystem, Usage};
        let exposure = if !self.hdr_output {
            Usage::Off
        } else if self.auto_exposure && self.grade.auto {
            Usage::History
        } else {
            Usage::Analytic
        };
        let bake = if !self.lightmap_enabled {
            Usage::Off
        } else if self.gpu_baker.is_idle() {
            Usage::Synchronous
        } else {
            Usage::Pending
        };
        vec![
            (Subsystem::AutoExposure, exposure),
            (Subsystem::RenderScale, if self.fx.budget.quality >= 1.0 { Usage::Analytic } else { Usage::History }),
            (Subsystem::LightmapBake, bake),
            // Even without CORTAO's temporal resolve, screen AO reads previous-frame depth.
            (Subsystem::Ssao, if self.ssao.is_some() { Usage::History } else { Usage::Off }),
            (Subsystem::PassHistory, if self.hdr_output && (self.volume_fog.shown().active() || self.ssr.active() || self.ssr.pass.applied().is_some() || self.grade.motion_blur > 0.0) { Usage::History } else { Usage::Off }),
            (Subsystem::FastGi, if self.gi.mode() == crate::fast_gi::GiMode::Off { Usage::Off } else { Usage::History }),
            (Subsystem::VfxParticles, if self.vfx.records.is_empty() { Usage::Off } else { Usage::History }),
            (Subsystem::OccluderDither, Usage::Stateless),
            (Subsystem::Fxaa, if self.fxaa { Usage::Stateless } else { Usage::Off }),
            (Subsystem::Taa, if self.taa.resolving() { Usage::History } else { Usage::Off }),
        ]
    }

    /// Whether this renderer can draw a locked-time frame now (see
    /// [`Renderer::locked_time_usage`]).
    pub fn check_locked_time(&self) -> Result<(), makepad_render_graph::locked::Refusal> {
        makepad_render_graph::locked::check(&self.locked_time_usage())
    }

    /// The lanes' `lin_ctl` uniform: (linear on, exposure, 1/exposure,
    /// emission gain).
    pub(super) fn lin_ctl(&self) -> [f32; 4] {
        if self.hdr_output {
            [1.0, self.hdr_exposure, 1.0 / self.hdr_exposure, HDR_GLOW_GAIN]
        } else {
            [0.0, 1.0, 1.0, 1.0]
        }
    }

    /// Install a worker-prepared panorama with its complete mip chain.
    pub fn set_star_map_texture(&mut self, texture: Texture) {
        self.star_map_loaded = true;
        self.star_texture = Some(texture);
    }

    /// The bound star texture + gain: the uploaded panorama, or a 1x1 black
    /// stand-in (gain 0) so the sky shader samples unconditionally.
    pub(super) fn star_binding(&mut self, cx: &mut Cx) -> (Texture, f32) {
        if let Some(tex) = &self.star_texture {
            return (tex.clone(), if self.star_map_loaded { 1.0 } else { 0.0 });
        }
        let mut black = ImageBuffer::default();
        black.width = 1;
        black.height = 1;
        black.data = vec![0xFF00_0000];
        let tex = black.into_new_texture(cx);
        self.star_texture = Some(tex.clone());
        (tex, 0.0)
    }

    /// Live GPU-lightmap scheduling policy switch (OnChange <-> Realtime).
    /// Takes effect immediately: Realtime -> OnChange re-dirties every
    /// region so mover shadows stamped into the tiles are baked away.
    /// A low effects quality renders Realtime as OnChange ([`FxBudget::realtime_sun`]): the
    /// static cascades then stay until the view crosses a cell or the sun turns, and movers cast
    /// silhouettes. A settled world keeps Realtime, whose static tile is drawn once already and
    /// whose OnChange would bake a lightmap.
    pub fn set_gpu_lightmap_mode(&mut self, mode: crate::gpu_lightmap::GpuLightmapMode) {
        self.fx.sun_asked = Some(mode);
        self.sync_sun_mode();
    }

    pub(super) fn sync_sun_mode(&mut self) {
        use crate::gpu_lightmap::GpuLightmapMode::{OnChange, Realtime};
        let Some(asked) = self.fx.sun_asked else { return };
        let lean = asked == Realtime && !self.fx.budget.realtime_sun && !self.lighting.settled();
        let mode = self.gpu_baker.runnable_mode(if lean { OnChange } else { asked });
        if self.gpu_baker.mode() == mode { return; }
        self.shadow_gate = ShadowRebuildGate::default();
        self.lm_kick_sun = None;
        if self.clustered_enabled { self.clear_world_atlas(); }
        self.gpu_baker.set_mode(mode);
        self.rebuild_csm_static_casters();
    }

    /// Runtime A/B switch; clustering is on by default. The old eight-light
    /// path and lamp atlas remain available with MAKEPAD_CLUSTERED=off.
    pub fn set_clustered_lighting(&mut self, enabled: bool) {
        if self.clustered_enabled == enabled { return; }
        self.clustered_enabled = enabled;
        self.gi.reset();
        self.clear_world_atlas();
        self.lamp_cache_rev = None;
        self.clustered_frames = 0;
        self.rebuild_csm_static_casters();
    }

    pub fn clustered_lighting(&self) -> bool { self.clustered_enabled }
    pub fn gi_mode(&self)->crate::GiMode{self.gi.mode()}
    pub fn gi_debug(&self)->crate::GiDebug{self.gi.debug()}
    pub fn set_gi_debug(&mut self,debug:crate::GiDebug){self.gi.set_debug(debug);}
    pub fn gi_config(&self)->crate::GiConfig{self.gi.config()}
    pub fn set_gi_mode(&mut self,mode:crate::GiMode){self.fx.gi_asked=None;self.gi.set_mode(mode);}
    pub fn set_gi_config(&mut self,config:crate::GiConfig){self.gi.set_config(config);}
    pub fn gi_stats(&self)->crate::GiStats{self.gi.stats}
    /// What the light field still owes this view before its light is in place (see the fast GI field's `owes`).
    pub fn gi_owes(&self)->Option<&'static str>{self.gi.owes()}
    pub fn set_cluster_config(&mut self, config: crate::clustered::ClusterConfig) {
        self.clustered.set_config(config);
    }
    pub fn cluster_config(&self) -> crate::clustered::ClusterConfig {
        self.clustered.config()
    }
    pub fn cluster_stats(&self) -> crate::clustered::ClusterStats {
        if self.clustered_enabled { self.clustered.stats() } else { Default::default() }
    }

    /// A host averaging still recordings draws each toward a different
    /// point of the key light's disc, so the average has the key's penumbra.
    /// Only the shadow cascades move: shading, the sky, the lightmap bake
    /// and every other use of the sun keep its centre. Moving the point
    /// refits and redraws the cascades once per recording. `None` keeps
    /// today's centre fit bit for bit; see [`crate::sun_disc_direction`].
    pub fn set_sun_disc_sample(&mut self, point: Option<[f32; 2]>) {
        self.sun_disc_sample = point;
    }

    /// The host's sample for the next recording's shadow cascades, or
    /// `None` for the centre; see [`Self::set_sun_disc_sample`].
    pub fn sun_disc_sample(&self) -> Option<[f32; 2]> {
        self.sun_disc_sample
    }

    pub fn set_local_shadow_config(&mut self, config: crate::local_shadows::LocalShadowConfig) {
        self.clustered.shadows.set_config(config);
    }
    /// Optional wider PCF. Kept independent of GI for fair lighting A/Bs.
    pub fn set_soft_local_shadows(&mut self,enabled:bool){self.clustered.shadows.soft_filter=enabled;}
    /// Apparent emitter radius in world units. Only the optional soft filter
    /// uses it; individual light energy/range and the Quest baseline are unchanged.
    pub fn set_local_shadow_source_radius(&mut self,radius:f32){
        self.clustered.shadows.source_radius=if radius.is_finite(){radius.clamp(0.0,2.0)}else{0.4};
    }

    pub(super) fn world_atlas_required(&self) -> bool {
        // Clustered lamps and the settled cascades already light charted meshes.
        // Only a settled world's sky and bounce still need the atlas.
        !self.clustered_enabled || (self.lighting.settled()
            && self.gpu_baker.mode() == crate::gpu_lightmap::GpuLightmapMode::OnChange)
    }

    /// Whether this renderer uses the baked world atlas for static lighting.
    pub fn shadows_baked(&self) -> bool {
        self.world_atlas_required()
    }

    pub(super) fn clear_world_atlas(&mut self) {
        self.csm_world_primitives.clear();
        self.frame_local_statics.key = None;
        self.gpu_baker.enter_realm();
        // The old CPU sun/probe colours must not survive a mode switch:
        // clustered realtime uses CSM for visibility, not a second sun bake.
        self.bake.enter_realm();
        self.clear_delivered_lightmap();
        self.lm_kick_key = None;
        self.lm_kick_sun = None;
        self.shadow_gate = ShadowRebuildGate::default();
    }

    pub(super) fn clear_delivered_lightmap(&mut self) {
        self.lightmap = None;
        self.lm_remaps.clear();
        self.lm_remap_owners.clear();
        self.lm_remaps_rev = None;
        self.lm_remaps_generation = self.lm_remaps_generation.wrapping_add(1);
        self.copied_lm_remaps_generation = None;
        self.lm_ground = None;
        self.lm_top = None;
    }

    pub fn gpu_lightmap_mode(&self) -> crate::gpu_lightmap::GpuLightmapMode {
        self.gpu_baker.mode()
    }

    /// `(regions done, regions in the kick)` while the static lighting is
    /// still filling in over successive frames, `None` once it has settled.
    /// A big world is playable from its first frame in flat light; this is
    /// what lets an app say so instead of leaving the player wondering why
    /// the shadows are missing.
    pub fn lightmap_bake_progress(&self) -> Option<(usize, usize)> {
        self.gpu_baker.bake_progress()
    }

    /// Configure the device-local Realtime cascaded-shadow budget. This is
    /// presentation-only and cannot affect the shared simulation. Explicit
    /// `MAKEPAD_CSM_RES` / `MAKEPAD_CSM_FAR` launch overrides take final
    /// precedence; the returned value is the effective configuration.
    /// Camera-relative rendering (see [`crate::scene::render_origin`]):
    /// the scene draw list shifts world geometry by the render origin. The
    /// host must set its pass camera with [`Self::set_pass_camera`] (which
    /// applies the same origin). Opt-in per host; off, nothing changes.
    pub fn set_camera_relative(&mut self, on: bool) { self.camera_relative = on; }
    pub fn camera_relative(&self) -> bool { self.camera_relative }
    /// The render origin this renderer uses for a camera (zero when
    /// camera-relative rendering is off or the stage is not flat).
    pub fn render_origin_for(&self, camera: Vec3f) -> Vec3f {
        if self.camera_relative && self.stage.mode == StageMode::Flat { crate::scene::render_origin(camera) } else { Vec3f::default() }
    }
    /// The pass camera for this renderer's scene draw: absolute, or rebuilt
    /// around the render origin when camera-relative; with temporal
    /// anti-aliasing, its projection moved by this frame's sub-pixel sample
    /// ([`Renderer::set_taa`]). Pixel coverage follows that sample. The sun
    /// cascades keep `scene`'s own projection.
    pub fn set_pass_camera(&mut self, cx: &mut Cx, pass: &DrawPass, scene: &SceneState3D) {
        let origin = self.render_origin_for(scene.camera_pos);
        let view = crate::scene::relative_view(&scene.view, scene.camera_pos, origin);
        self.set_scene_camera(cx, pass, view, scene.projection, origin);
    }

    /// The noise seed of the recordings that follow: 0 (the default) keeps
    /// every stochastic filter's stable pattern; a host averaging several
    /// recordings of a still view ([`crate::StillAa`]) passes each one's
    /// sample index, so the patterns differ and average out (the sun
    /// cascades' penumbra disk).
    pub fn set_noise_seed(&mut self, seed: u32) {
        self.gpu_baker.set_csm_seed(seed as f32);
    }

    /// Stretch the far sun cascade to `metres` (0 = default); see
    /// [`crate::shadow_csm::fit_cascades_reach`]. A streamed city sets this
    /// so distant towers keep their shadows.
    pub fn set_csm_far_reach(&mut self, metres: f32) {
        self.gpu_baker.set_csm_far_reach(metres);
    }

    /// The region the near sun cascade holds when that is tighter than its own slice (or, in XR,
    /// its ring around the eye): a work surface whose millimetre parts need fine shadows. World
    /// bounds; `None`: the ladder alone. See [`crate::shadow_csm::fit_near`].
    pub fn set_csm_near_bounds(&mut self, bounds: Option<(Vec3f, Vec3f)>) {
        self.gpu_baker.set_csm_near_bounds(bounds.filter(|(lo, hi)| lo.x.is_finite() && lo.y.is_finite() && lo.z.is_finite() && hi.x.is_finite() && hi.y.is_finite() && hi.z.is_finite() && lo.x <= hi.x && lo.y <= hi.y && lo.z <= hi.z));
    }

    /// Spend what `tier` allows (quality_tier.rs): impostor distances,
    /// the grass's screen density, the trampled-grass field, the sun cascades. Screen-space occlusion and
    /// the render scale are the host's passes: it reads them from
    /// [`Self::fx_budget`]. The effects quality stays.
    pub fn set_graphics_tier(&mut self, tier: crate::quality_tier::GraphicsTier) {
        let b = tier.budget();
        self.graphics_tier = tier;
        self.pending_max_anisotropy = Some(b.max_anisotropy as u8);
        self.gi.set_receivers(b.gi_receivers);
        self.fx.budget = self.fx.budget.at(b, self.fx.budget.quality);
        self.apply_fx();
        self.set_csm_config(self.fx.budget.tier.csm_resolution, self.fx.budget.tier.csm_range);
    }

    /// Thin the tier's effects to `quality`, 1 (as authored) to 0 (the least that still draws the
    /// whole world), at the resolution the host renders at ([`crate::fx_budget`]). A host hands in
    /// its governor's quality every frame ([`Thermometer::fx_quality`]); an unchanged one costs
    /// nothing, and none makes the scene's colour or depth target anew.
    pub fn set_fx_quality(&mut self, quality: f32) {
        let next = self.fx.budget.at(self.graphics_tier.budget(), quality);
        if next == self.fx.budget { return; }
        let before = std::mem::replace(&mut self.fx.budget, next);
        self.apply_fx();
        // A host's own cascades stand until the quality moves their reach.
        if next.tier.csm_range != before.tier.csm_range { self.set_csm_config(next.tier.csm_resolution, next.tier.csm_range); }
        if next.realtime_sun != before.realtime_sun { self.sync_sun_mode(); }
    }

    /// What the effects quality in force spends.
    pub fn fx_budget(&self) -> &FxBudget {
        &self.fx.budget
    }

    /// Hand the budget in force to what keeps its own copy.
    fn apply_fx(&mut self) {
        let b = self.fx.budget.tier;
        self.gpu_baker.set_impostor_scale(b.impostor_scale);
        self.grass_pixels = b.grass_pixels;
        self.ssr.gloss_floor = b.reflection_gloss_floor;
        self.ssr.share = self.fx.budget.reflection_strength;
        self.volume_fog.share = self.fx.budget.fog_strength;
        self.terrain_blend_reach = b.terrain_blend_reach;
        self.relief_steps = b.relief_steps;
        self.gpu_baker.set_pcss_allowed(b.pcss_shadows);
        self.clustered.set_tier_lights_per_cluster(b.lights_per_cluster);
        self.post.max_levels = Some(b.bloom_levels);
        self.fog_steps = b.fog_steps;
        self.gi_budget_ms = b.gi_budget_ms;
        let gi = self.gi_config();
        if gi.gpu_budget_ms != b.gi_budget_ms { self.set_gi_config(crate::GiConfig { gpu_budget_ms: b.gi_budget_ms, ..gi }); }
        if self.fx.gi_asked.is_some() { self.set_gi_settings(self.fx.gi_asked); }
        self.trample.set_budget(b.trample);
    }

    pub(super) fn apply_pending_sampler_clamp(&mut self, cx: &mut Cx) -> usize {
        self.pending_max_anisotropy.take().map_or(0, |n| cx.set_max_sampler_anisotropy(n))
    }

    pub fn graphics_tier(&self) -> crate::quality_tier::GraphicsTier {
        self.graphics_tier
    }

    pub fn set_csm_config(
        &mut self,
        tile_resolution: usize,
        far_range: f32,
    ) -> crate::gpu_lightmap::CsmConfig {
        self.gpu_baker
            .set_csm_config(tile_resolution, far_range)
    }

    pub fn csm_config(&self) -> crate::gpu_lightmap::CsmConfig {
        self.gpu_baker.csm_config()
    }

    /// The cascades the sun's shadows are received through, while they are on: each
    /// cascade's world-to-map rows and the world size of its shadow texel. A host that checks
    /// what a receiver's filter can reach reads them here.
    pub fn csm_frame(&self) -> Option<crate::shadow_csm::CsmFrame> {
        self.gpu_baker.csm_binding().map(|(frame, _, _)| frame).filter(|frame| frame.on)
    }

    /// Set the orbit-camera look-at depth the Realtime cascades tighten
    /// around. Pass `None` for first-person walk (village-scale ladder).
    pub fn set_csm_focus_distance(&mut self, focus: Option<f32>) {
        self.csm_focus = focus.filter(|d| d.is_finite() && *d > 0.0);
    }

    /// Fit cascades to this projection instead of the pass's. A host averaging
    /// jittered recordings supplies the unjittered projection; `None` uses the pass's.
    pub fn set_csm_fit_projection(&mut self, projection: Option<Mat4f>) {
        self.csm_fit_projection = projection;
    }

    /// Casters the host draws into the Realtime cascades itself.
    pub fn set_cascade_casters(&mut self, casters: Option<std::rc::Rc<std::cell::RefCell<dyn crate::gpu_lightmap::CascadeCasters>>>) {
        self.gpu_baker.set_cascade_casters(casters);
    }

    /// Supply the complete caster/receiver bound for Realtime cascade
    /// fitting. This is presentation state and is especially useful for an
    /// imported editor model that is intentionally submitted as a dynamic
    /// caster so its first frame already has shadows.
    pub fn set_csm_scene_bounds(&mut self, bounds: Option<(Vec3f, Vec3f)>) {
        self.csm_scene_bounds = bounds.filter(|(min, max)| {
            min.x.is_finite()
                && min.y.is_finite()
                && min.z.is_finite()
                && max.x.is_finite()
                && max.y.is_finite()
                && max.z.is_finite()
                && min.x <= max.x
                && min.y <= max.y
                && min.z <= max.z
        });
    }

    /// Select whether loaded metallic/roughness materials use the renderer's
    /// PBR lane. This is presentation-only and defaults to `true`.
    pub fn set_pbr_materials_enabled(&mut self, enabled: bool) {
        self.pbr_materials_enabled = enabled;
    }

    /// The per-element lookup the static draw takes (`elem_map`, slot 6, and
    /// `elem_ctl` = (width, height, texels per element: 1 or 4, enable)), applied to the PBR lane too
    /// and the sun cascades' casters so hidden, offset and moved elements agree across lanes and
    /// shadows. `None` turns it off.
    ///
    /// `casters` is the host's key of what the cascades' casters read in it (each element's
    /// shown or hidden, and its pose), changed whenever that changes. The cascades are drawn
    /// again only when it, or anything else they draw, changes: a change of the lookup the
    /// casters do not see (a selection, an element drawn by other means moving) keeps them.
    pub fn set_element_lookup(&mut self, lookup: Option<(Texture, [f32; 4])>, casters: u64) {
        self.gpu_baker.set_element_lookup(lookup.clone(), casters);
        self.element_lookup = lookup;
    }

    /// A world half-space the model lanes keep (`host_clip`: a fragment where
    /// dot(xyz, p) + w < 0 is cut away), for the draws recorded from now on. `None` keeps
    /// everything. A model drawn while a plane is set takes its lane's discarding shader.
    pub fn set_clip_plane(&mut self, plane: Option<[f32; 4]>) {
        self.clip_plane = plane;
    }

    /// A world box the model lanes keep, turned as it likes (`host_box0..2`: a fragment where
    /// abs(dot(row, (p, 1))) > 1 on any of the three rows is cut away), for the draws recorded
    /// from now on. `None` keeps everything. A model drawn while a box is set takes its lane's
    /// discarding shader.
    pub fn set_host_box(&mut self, rows: Option<[[f32; 4]; 3]>) {
        self.host_box = rows;
    }

    /// Moves the clip plane in the draws already recorded into `list` and the lists it holds:
    /// each call whose shader takes `host_clip` gets the new plane in place and its pass paints
    /// again; nothing records. The plane must have been set when they recorded (or the calls
    /// may have no discard).
    pub fn move_clip_plane(&mut self, cx: &mut Cx, list: DrawListId, plane: [f32; 4]) {
        self.clip_plane = Some(plane);
        cx.set_uniform_in_draw_lists(list, id!(host_clip), &plane);
    }

    /// World bounds the lookup's moved elements reach past their model's own bounds, so a
    /// cascade does not cull a model whose moved element still casts into it. `None`: at rest.
    pub fn set_element_reach(&mut self, reach: Option<(Vec3f, Vec3f)>) {
        if self.element_reach != reach {
            self.element_reach = reach;
            self.rebuild_csm_static_casters();
        }
    }

    /// Binds the sun cascades to a host's own draw that spreads `mod.draw.SunCascades` and
    /// declares `csm_map` (a surface the renderer does not draw, receiving its shadows). Valid
    /// after this frame's `draw_scene_full`.
    pub fn bind_sun_cascades(&self, cx: &mut Cx, vars: &mut DrawVars) {
        let slot = vars.texture_slot(cx, id!(csm_map));
        let binding = self.gpu_baker.csm_binding();
        if let (Some(slot), Some(fallback)) = (slot, binding.as_ref().map(|b| b.1.clone())) {
            Self::write_csm_uniforms(cx, vars, &binding, &fallback, slot, false);
        }
    }

    pub fn pbr_materials_enabled(&self) -> bool {
        self.pbr_materials_enabled
    }

    /// Bind a screen-space AO target (x = visibility, 1 = unoccluded)
    /// for this view's model lanes, with its
    /// strength.
    /// The factor multiplies the AMBIENT fill only — the shaders never
    /// apply it to the direct sun or the shadow-mapped light. `None`
    /// switches it off; a host must call this every frame it wants it.
    pub fn set_ssao(&mut self, ssao: Option<(Texture, f32)>) {
        self.ssao = ssao;
        self.ssao_terms = [0.0; 3];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pyramid is built only for a reader: an HDR view with GI off, bloom on and no
    /// reflections (no screen AO bound, as the game viewport draws) builds none; the screen AO's
    /// near bounce or rough reflections each want it, and only in HDR on a tier that allows them.
    #[test]
    fn the_radiance_pyramid_is_wanted_only_by_its_readers() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut renderer = Renderer::default();
        renderer.set_graphics_tier(crate::quality_tier::GraphicsTier::Ultra);
        renderer.set_hdr_output(true);
        renderer.set_gi_mode(crate::GiMode::Off);
        renderer.set_bloom(1.0);
        assert!(!renderer.ssr.settings.active() && renderer.ssao.is_none());
        assert!(!renderer.radiance_wanted(false), "GI off, bloom on, no reflections and no screen AO: nothing reads it");
        renderer.set_ssao(Some((Texture::new(&mut cx), 1.0)));
        assert!(renderer.radiance_wanted(false), "the screen AO's near bounce reads it");
        renderer.set_ssao(None);
        renderer.set_ssr(crate::ssr::SsrSettings { strength: 0.5, max_distance: 30.0 });
        assert!(!renderer.radiance_wanted(false), "requested reflections without a recorded pass have no reader");
        assert!(renderer.radiance_wanted(true), "rough reflections read it");
        renderer.set_graphics_tier(crate::quality_tier::GraphicsTier::Medium);
        assert!(!renderer.radiance_wanted(true), "a tier without either reads none");
        renderer.set_graphics_tier(crate::quality_tier::GraphicsTier::Ultra);
        renderer.set_hdr_output(false);
        assert!(!renderer.radiance_wanted(true), "the display-space lane has no pyramid");
    }
}
