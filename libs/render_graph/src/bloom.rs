//! The HDR lane's post chain between the scene pass and its composite:
//! bloom and auto-exposure (see `makepad_render::Renderer::set_hdr_output`).
//!
//! [`BloomPass`] is a self-contained chain of offscreen passes, wired the way
//! `makepad_render::SsaoPass` is: the host parents its scene pass under
//! [`BloomPass::first_pass_id`] and hands [`BloomPass::run`] the pass that
//! composites (the window), so the pass sort runs scene -> bloom -> composite.
//!
//! * **Bloom** — the energy-conserving "physically based" kind (Jimenez,
//!   Call of Duty AW): by default no threshold, a 13-tap downsample chain to ~16 px and
//!   a 3x3 tent upsample chain back, each level added to the one above. The
//!   composite mixes a few percent of it into the scene, so only what is
//!   genuinely bright (sun disc, lamps, emissive windows at night) visibly
//!   glows. The first downsample weights by 1/(1+luma) (Karis) so a single
//!   hot texel cannot flicker as a blob.
//! * **Auto-exposure** — the geometric mean luminance of the smallest bloom
//!   level, pulled toward its luminance-weighted mean by
//!   [`BloomPass::highlight_protection`] (bright parts hold detail), adapted
//!   over time into a 1x1 target (ping-pong: the adapt pass reads last
//!   frame's value), darkening and brightening at their own speeds
//!   ([`BloomPass::adapt_rates`]). The composite divides a mid-grey key by it
//!   and clamps the result to a band around the host's metered exposure, so
//!   a dark interior opens up and a bright one closes down, but night stays
//!   night.
//! * **Local tone base** ([`BloomPass::local_tone`]) — how bright the
//!   surroundings of each pixel are, in log2 luminance, for the composite to
//!   lift shaded places and hold bright ones by. Two small passes over a bloom
//!   level fit the luminance of each neighbourhood to itself (a guided filter:
//!   `base = a * L + b`), so the composite recovers a base that keeps the
//!   picture's own edges at full resolution and no halo grows along them.
//!
//! Cost: at 1440p the chain is ~11 small full-screen draws, the first at
//! half resolution; each later one a quarter of the pixels of the one before.

use makepad_draw::*;

/// The local variance of log2 luminance, in stops squared, at which half of it
/// counts as an edge of the tone base.
const TONE_EDGE_STOPS2: f64 = 1.5;
/// The tone base is fitted over the first level no taller than this.
const TONE_LEVEL_PX: f64 = 96.0;

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw

    // One level down: the 13-tap filter (four overlapping 2x2 boxes around
    // the centre plus the centre box), weighted 0.5 / 0.125 x4.
    mod.draw.DrawBloomDown = mod.std.set_type_default() do #(DrawBloomDown::script_shader(vm)){
        ..mod.draw.DrawQuad,
        ..mod.draw.BloomDown13,
        ..mod.draw.BloomKnee,
        color_format: @Rgba16F
        src: texture_2d(float)
        // xy = one SOURCE texel in uv, z = 1 enables first-level Karis
        // weighting against fireflies, w = the first level's threshold
        // (0 = none): a soft knee on the largest channel, so only what is
        // brighter than it spills.
        u_src: uniform(vec4(0.001, 0.001, 0.0, 0.0))
        // For selective spill, carry the selected luminance in alpha with the
        // same filter weights. RGB still meters and blurs the complete scene.
        u_selection: uniform(vec2(0.0, 0.5))
        depth_clip: 0.0

        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(self.geom.pos.x * 2.0 - 1.0, 1.0 - self.geom.pos.y * 2.0, 0.0, 1.0)
        }

        bloom_tap: fn(uv: vec2) -> vec4 {
            let src = self.src.sample(uv)
            var rgb = max(src.xyz, vec3(0.0))
            // A non-finite texel (NaN from one bad shade, or an f16 overflow
            // to Inf) adds nothing: blurred, it would spread over the frame.
            // Both comparisons are false for NaN.
            let y0 = dot(rgb, vec3(0.2126, 0.7152, 0.0722))
            let finite = y0 >= 0.0 && y0 < 65000.0
            if !finite { rgb = vec3(0.0) }
            let c = self.bloom_knee(rgb, self.u_src.w)
            let y = dot(c, vec3(0.2126, 0.7152, 0.0722))
            var selected = src.w
            if self.u_selection.x > 0.0 {
                selected = y * self.bloom_fraction(c, self.u_selection.x, self.u_selection.y)
            }
            if self.u_src.z > 0.5 { return vec4(c, selected) / (1.0 + y) }
            return vec4(c, selected)
        }

        pixel: fn() -> vec4f {
            let uv = self.pos
            var o = self.bloom_down13(uv, self.u_src.xy)
            if self.u_src.z > 0.5 {
                // Undo the Karis weight on the (now averaged) result.
                o = o / max(1.0 - dot(o.xyz, vec3(0.2126, 0.7152, 0.0722)), 0.05)
            }
            if self.u_selection.x == 0.0 { return vec4(o.xyz, 1.0) }
            return o
        }
    }

    // One level up: 3x3 tent over the smaller level, added to this level's
    // own downsample.
    mod.draw.DrawBloomUp = mod.std.set_type_default() do #(DrawBloomUp::script_shader(vm)){
        ..mod.draw.DrawQuad,
        ..mod.draw.BloomTent,
        color_format: @Rgba16F
        small: texture_2d(float)
        same: texture_2d(float)
        // xy = one SMALL-level texel in uv, z = the weight of the smaller
        // levels (1 = the energy-conserving pyramid; less keeps the glow
        // tight, see `BloomPass::radius`), w > 0 preserves selected luminance.
        u_small: uniform(vec4(0.001, 0.001, 0.0, 0.0))
        depth_clip: 0.0

        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(self.geom.pos.x * 2.0 - 1.0, 1.0 - self.geom.pos.y * 2.0, 0.0, 1.0)
        }

        pixel: fn() -> vec4f {
            let uv = self.pos
            let sum = self.same.sample(uv) + self.bloom_tent(uv, self.u_small.xy) * self.u_small.z
            if self.u_small.w > 0.0 { return sum }
            return vec4(sum.xyz, 1.0)
        }
    }

    // The local tone base's coefficients (a, b) over a small level, then their
    // blur: base = a * log2(luminance) + b.
    mod.draw.DrawToneBase = mod.std.set_type_default() do #(DrawToneBase::script_shader(vm)){
        ..mod.draw.DrawQuad,
        color_format: @Rgba16F
        src: texture_2d(float)
        // xy = the tap spacing in uv, z = 1 fits the coefficients, 0 blurs them.
        u_tone: uniform(vec4(0.01, 0.01, 1.0, 0.0))
        depth_clip: 0.0

        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(self.geom.pos.x * 2.0 - 1.0, 1.0 - self.geom.pos.y * 2.0, 0.0, 1.0)
        }

        pixel: fn() -> vec4f {
            var m1 = vec2(0.0, 0.0)
            for i in 0..25 {
                let k = float(i)
                let row = floor((k + 0.5) / 5.0)
                let c = self.src.sample(self.pos + vec2(k - row * 5.0 - 2.0, row - 2.0) * self.u_tone.xy)
                if self.u_tone.z > 0.5 {
                    let l = log2(clamp(dot(c.xyz, vec3(0.2126, 0.7152, 0.0722)), 0.00001, 60000.0))
                    m1 = m1 + vec2(l, l * l)
                } else {
                    m1 = m1 + c.xy
                }
            }
            m1 = m1 / 25.0
            if self.u_tone.z < 0.5 { return vec4(m1.x, m1.y, 0.0, 1.0) }
            // Spreads well under this many stops squared are texture and
            // smooth into the base; past it they are an edge and stay in it.
            let spread = max(m1.y - m1.x * m1.x, 0.0)
            let a = spread / (spread + #(TONE_EDGE_STOPS2))
            return vec4(a, m1.x * (1.0 - a), 0.0, 1.0)
        }
    }

    // 1x1: the metered scene luminance from the smallest level, adapted
    // toward over time. r = adapted, g = this frame's meter.
    mod.draw.DrawExposureAdapt = mod.std.set_type_default() do #(DrawExposureAdapt::script_shader(vm)){
        ..mod.draw.DrawQuad
        color_format: @Rgba16F
        level: texture_2d(float)
        previous: texture_2d(float)
        // x = this frame's adaptation blend toward a darker scene (the
        // picture brightens), y = 1 when `previous` holds a valid value, z =
        // the blend toward a brighter scene (the picture darkens), w =
        // highlight protection (0 meters the geometric mean alone).
        u_adapt: uniform(vec4(1.0, 0.0, 1.0, 0.0))
        depth_clip: 0.0

        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(self.geom.pos.x * 2.0 - 1.0, 1.0 - self.geom.pos.y * 2.0, 0.0, 1.0)
        }

        pixel: fn() -> vec4f {
            // 8x8 samples of log luminance, centre-weighted (the subject is
            // rarely in the corners).
            var sum = 0.0
            var weight = 0.0
            var lit = 0.0
            var lit2 = 0.0
            var y = 0.0
            while y < 8.0 {
                var x = 0.0
                while x < 8.0 {
                    let uv = vec2((x + 0.5) / 8.0, (y + 0.5) / 8.0)
                    let c = self.level.sample(uv).xyz
                    let raw = dot(c, vec3(0.2126, 0.7152, 0.0722))
                    // A non-finite texel (NaN from one bad shade, or an
                    // f16 overflow to Inf) is skipped: folded in, it made
                    // the mean — and so the whole frame, sky included —
                    // black. Both comparisons are false for NaN.
                    if raw >= 0.0 && raw < 60000.0 {
                        let l = max(raw, 0.0001)
                        let d = length(uv - vec2(0.5, 0.5))
                        let w = 1.0 - d * 0.9
                        sum = sum + log2(l) * w
                        weight = weight + w
                        lit = lit + l * w
                        lit2 = lit2 + l * l * w
                    }
                    x = x + 1.0
                }
                y = y + 1.0
            }
            var current = 0.18
            if weight > 0.0 {
                current = exp2(sum / weight)
                // The luminance-weighted mean leans on the frame's bright
                // parts: where they outshine the rest it raises the meter, so
                // a window or a lamp keeps its detail.
                let bright = max(lit2 / max(lit, 0.0001), current)
                current = exp2(mix(log2(current), log2(bright), self.u_adapt.w))
            }
            let prev = self.previous.sample_nearest(vec2(0.5, 0.5)).x
            var adapted = current
            if self.u_adapt.y > 0.5 && prev > 0.0 && prev < 60000.0 {
                var blend = self.u_adapt.x
                if current > prev { blend = self.u_adapt.z }
                adapted = exp2(mix(log2(prev), log2(current), blend))
            }
            return vec4(adapted, current, 0.0, 1.0)
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawBloomDown {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawBloomUp {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawToneBase {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawExposureAdapt {
    #[deref]
    pub draw_super: DrawQuad,
}

struct Stage {
    pass: DrawPass,
    list: DrawList,
}

/// Smallest bloom level edge, in pixels: the chain stops above it.
const MIN_LEVEL_PX: f64 = 16.0;
/// The deepest bloom pyramid.
pub const MAX_BLOOM_LEVELS: usize = 8;

/// How many levels a picture whose shorter side is `short_px` pixels gets: each level halves
/// the one before and stops at [`MIN_LEVEL_PX`], and none passes `cap`.
fn level_count(short_px: f64, cap: usize) -> usize {
    let mut levels = 1usize;
    while levels < cap.clamp(1, MAX_BLOOM_LEVELS) && short_px / (1u32 << (levels + 1)) as f64 >= MIN_LEVEL_PX {
        levels += 1;
    }
    levels
}

/// The bloom level (of `levels`) the local tone base is fitted over, for a
/// picture whose shorter side is `short_px` pixels.
fn tone_level(short_px: f64, levels: usize) -> usize {
    (0..levels).find(|i| short_px / (1u32 << (i + 1)) as f64 <= TONE_LEVEL_PX).unwrap_or(levels.saturating_sub(1))
}

/// How fast the eye adapts without [`BloomPass::adapt_rates`]: e-folding
/// rate per second, both ways.
const ADAPT_RATE: f32 = 0.8;

/// This frame's adaptation blends `(toward a brighter scene, toward a darker
/// one)` for `dt` seconds at `rates` (the picture's darkening and brightening
/// speeds in e-folds per second, [`BloomPass::adapt_rates`]): 0 holds, 1
/// takes the new meter whole. A negative or NaN step holds.
pub fn adapt_blends(dt: f32, rates: (f32, f32)) -> (f32, f32) {
    let blend = |rate: f32| {
        let k = dt * rate;
        if k.is_finite() && k > 0.0 { 1.0 - (-k).exp() } else if k == f32::INFINITY { 1.0 } else { 0.0 }
    };
    (blend(rates.0), blend(rates.1))
}

/// The bloom + auto-exposure chain (see the module doc).
#[derive(Default)]
pub struct BloomPass {
    /// down[0..n], up[0..n-1] (up[i] has down[i]'s size), then the adapt pass.
    down: Vec<Stage>,
    up: Vec<Stage>,
    adapt: Option<Stage>,
    /// The local tone base: fitted, then blurred.
    tone: Vec<Stage>,
    tone_tex: Vec<Texture>,
    tone_valid: bool,
    down_tex: Vec<Texture>,
    up_tex: Vec<Texture>,
    exposure_tex: [Option<Texture>; 2],
    /// Which exposure texture the adapt pass writes this frame.
    flip: usize,
    /// Frames the adapted exposure has been valid for.
    valid_frames: u32,
    draw_down: Option<Box<DrawBloomDown>>,
    draw_up: Option<Box<DrawBloomUp>>,
    draw_adapt: Option<Box<DrawExposureAdapt>>,
    draw_tone: Option<Box<DrawToneBase>>,
    last_time: Option<f64>,
    scene_time: Option<f32>,
    levels: usize,
    /// The first level's brightness threshold (0 = none: the whole image
    /// feeds the pyramid): a soft knee on the largest channel.
    pub threshold: f32,
    /// Optional peak threshold and relative knee for a separate luminance
    /// mask in bloom alpha. Leaves RGB intact for exposure and tilt-shift.
    pub selection: Option<(f32, f32)>,
    /// Average the first level's light as it is, without the Karis weight, so
    /// the chain conserves energy and a host's glow share stays the share it
    /// asks for. A lone hot texel can flicker on a moving view. Default: false.
    pub flat_weights: bool,
    /// The weight of each smaller level in the upsample, 0..1 (`None` = 1,
    /// the energy-conserving pyramid; less keeps the glow tight). The
    /// composite normalises by [`BloomPass::levels`].
    pub radius: Option<f32>,
    /// How fast the adapted exposure follows the meter, in e-folds per
    /// second: `(darkening toward a brighter scene, brightening toward a
    /// darker one)`. `None` adapts both ways at the stock 0.8.
    pub adapt_rates: Option<(f32, f32)>,
    /// How far the frame's brightest parts pull the exposure meter, 0..1
    /// (0, the default, meters the geometric mean alone).
    pub highlight_protection: f32,
    /// Fit the local tone base ([`BloomPass::tone`]) this run. Default: false.
    pub local_tone: bool,
    /// The most levels the pyramid takes (`None`: [`MAX_BLOOM_LEVELS`]); each level is a down
    /// and an up pass, so a host short of fill rate trades the widest glow for them.
    pub max_levels: Option<usize>,
    /// Total GPU ms of the chain (a frame or two behind).
    pub gpu_ms: f64,
}

impl BloomPass {
    /// A retained level can repaint without being recorded again.
    pub fn set_scene_time(&mut self, cx: &mut Cx, time: Option<f32>) {
        self.scene_time = time;
        for stage in self.down.iter().chain(&self.up).chain(&self.tone).chain(&self.adapt) {
            stage.pass.set_own_time(cx, time);
        }
    }

    fn stage(cx: &mut Cx, name: &str, time: Option<f32>) -> Stage {
        let pass = DrawPass::new_with_name(cx, name);
        if time.is_some() { pass.set_own_time(cx, time); }
        pass.set_gpu_timing_enabled(cx, std::env::var_os("TMP_POST_TIMING").is_some());
        Stage { pass, list: DrawList::new(cx) }
    }

    fn rgba16f(cx: &mut Cx) -> Texture {
        Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true })
    }

    /// Create the passes, targets and draw structs for `levels` bloom levels.
    /// False while the script VM is held elsewhere (try again next frame).
    fn ensure(&mut self, cx: &mut Cx, levels: usize) -> bool {
        while self.down.len() < levels {
            self.down.push(Self::stage(cx, "bloom down", self.scene_time));
            self.down_tex.push(Self::rgba16f(cx));
        }
        while self.up.len() + 1 < levels {
            self.up.push(Self::stage(cx, "bloom up", self.scene_time));
            self.up_tex.push(Self::rgba16f(cx));
        }
        while self.local_tone && self.tone.len() < 2 {
            self.tone.push(Self::stage(cx, "tone base", self.scene_time));
            self.tone_tex.push(Self::rgba16f(cx));
        }
        if self.adapt.is_none() {
            self.adapt = Some(Self::stage(cx, "exposure adapt", self.scene_time));
        }
        for t in &mut self.exposure_tex {
            if t.is_none() {
                *t = Some(Self::rgba16f(cx));
            }
        }
        self.prepare_draws(cx)
    }

    /// Make the chain's draw structs (their shaders) before its first run, which made them
    /// otherwise; its passes and targets wait for that run. False while the script VM is held
    /// elsewhere.
    pub fn prepare_draws(&mut self, cx: &mut Cx) -> bool {
        if self.draw_down.is_none() {
            self.draw_down = cx.try_with_vm(|vm| Box::new(DrawBloomDown::script_new_with_default(vm)));
        }
        if self.draw_up.is_none() {
            self.draw_up = cx.try_with_vm(|vm| Box::new(DrawBloomUp::script_new_with_default(vm)));
        }
        if self.draw_adapt.is_none() {
            self.draw_adapt = cx.try_with_vm(|vm| Box::new(DrawExposureAdapt::script_new_with_default(vm)));
        }
        if self.local_tone && self.draw_tone.is_none() {
            self.draw_tone = cx.try_with_vm(|vm| Box::new(DrawToneBase::script_new_with_default(vm)));
        }
        self.draws_ready()
    }

    pub fn draws_ready(&self) -> bool {
        self.draw_down.is_some() && self.draw_up.is_some() && self.draw_adapt.is_some() && (!self.local_tone || self.draw_tone.is_some())
    }

    /// The deepest pass of the chain: the host parents its scene pass under
    /// it so the scene renders first. None until the first `run`.
    pub fn first_pass_id(&self) -> Option<DrawPassId> {
        self.down.first().map(|s| s.pass.draw_pass_id())
    }

    /// The chain's top (the adapt pass): attach it under the pass that
    /// composites the chain on every draw that uses it. None until the first run.
    pub fn last_pass_id(&self) -> Option<DrawPassId> {
        self.adapt.as_ref().map(|s| s.pass.draw_pass_id())
    }

    /// Bloom levels in the chain (the composite normalises by it).
    pub fn levels(&self) -> usize {
        self.levels
    }

    /// The bloom texture (half resolution) the composite adds.
    pub fn bloom(&self) -> Option<&Texture> {
        if self.levels < 2 { self.down_tex.first() } else { self.up_tex.first() }
    }

    /// The local tone base of the latest run ([`BloomPass::local_tone`]): the
    /// log2 luminance `L` of a pixel has the base `r * L + g`.
    pub fn tone(&self) -> Option<&Texture> {
        self.tone_tex.get(1).filter(|_| self.tone_valid)
    }

    /// The adapted-luminance texture (1x1, r = adapted mean luminance, g =
    /// this frame's) and whether it holds a settled value yet.
    pub fn exposure(&self) -> (Option<&Texture>, bool) {
        (self.exposure_tex[self.flip].as_ref(), self.valid_frames > 1)
    }

    /// Elapsed frame-clock seconds since the chain last recorded.
    pub fn frame_clock_dt(&self, cx: &CxDraw) -> f32 {
        self.last_time.map_or(0.0, |t| (cx.time() - t).clamp(0.0, 0.5)) as f32
    }

    /// Record with the owner's elapsed seconds. A deferred recording consumes no time.
    pub fn run(&mut self, cx: &mut Cx2d, size: DVec2, scene: &Texture, parent: DrawPassId, dt: f32) -> bool {
        let dpi = cx.current_dpi_factor();
        let px = size * dpi;
        let levels = level_count(px.x.min(px.y), self.max_levels.unwrap_or(MAX_BLOOM_LEVELS));
        if !self.ensure(cx.cx, levels) {
            return false;
        }
        if levels != self.levels {
            self.levels = levels;
        }

        // The chain order, deepest first: down0 .. down[n-1], up[n-2] .. up0,
        // adapt, then the host's composite pass.
        let mut order: Vec<DrawPassId> = Vec::new();
        for s in self.down.iter().take(levels) {
            order.push(s.pass.draw_pass_id());
        }
        for s in self.up.iter().take(levels - 1).rev() {
            order.push(s.pass.draw_pass_id());
        }
        if self.local_tone {
            order.extend(self.tone.iter().map(|s| s.pass.draw_pass_id()));
        }
        order.push(self.adapt.as_ref().unwrap().pass.draw_pass_id());
        for w in order.windows(2) {
            cx.cx.set_pass_parent(w[0], w[1]);
        }
        if let Some(last) = order.last() {
            cx.cx.set_pass_parent(*last, parent);
        }

        fn record(cx: &mut Cx2d, stage: &mut Stage, size: DVec2, target: &Texture, draw: &mut dyn FnMut(&mut Cx2d, Rect)) {
            stage.pass.set_size(cx, size);
            stage.pass.clear_color_textures(cx.cx);
            stage.pass.set_color_texture(cx, target, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 1.0)));
            stage.pass.clear_depth_texture(cx.cx);
            cx.begin_pass(&stage.pass, Some(1.0));
            stage.pass.set_size(cx, size);
            stage.list.begin_always(cx);
            let pass_size = cx.current_pass_size();
            cx.begin_root_turtle(pass_size, Layout::flow_overlay());
            draw(cx, Rect { pos: dvec2(0.0, 0.0), size });
            cx.end_pass_sized_turtle();
            stage.list.end(cx);
            cx.end_pass(&stage.pass);
        }

        // Level sizes in PIXELS (the passes run at dpi 1).
        let level_size = |i: usize| {
            let s = (1u32 << (i + 1)) as f64;
            dvec2((px.x / s).floor().max(1.0), (px.y / s).floor().max(1.0))
        };

        let (threshold, knee) = self.selection.unwrap_or((0.0, 0.5));
        // ---- down ----------------------------------------------------------
        for i in 0..levels {
            let (src, src_px) = if i == 0 { (scene.clone(), px) } else { (self.down_tex[i - 1].clone(), level_size(i - 1)) };
            let dst = self.down_tex[i].clone();
            let draw = self.draw_down.as_mut().unwrap();
            let dv = &mut draw.draw_super.draw_vars;
            dv.set_texture(0, &src);
            dv.options.alpha_blend = false;
            // A negative threshold propagates alpha from a preceding level.
            let select = if i > 0 && threshold > 0.0 { -1.0 } else { threshold };
            dv.set_uniform(cx.cx, id!(u_selection), &[select, knee]);
            dv.set_uniform(cx.cx, id!(u_src), &[1.0 / src_px.x as f32, 1.0 / src_px.y as f32, if i == 0 && !self.flat_weights { 1.0 } else { 0.0 }, if i == 0 { self.threshold.max(0.0) } else { 0.0 }]);
            record(cx, &mut self.down[i], level_size(i), &dst, &mut |cx, r| draw.draw_abs(cx, r));
        }
        // ---- up --------------------------------------------------------------
        for i in (0..levels.saturating_sub(1)).rev() {
            let small = if i + 2 == levels { self.down_tex[i + 1].clone() } else { self.up_tex[i + 1].clone() };
            let same = self.down_tex[i].clone();
            let dst = self.up_tex[i].clone();
            let small_px = level_size(i + 1);
            let draw = self.draw_up.as_mut().unwrap();
            let dv = &mut draw.draw_super.draw_vars;
            dv.set_texture(0, &small);
            dv.options.alpha_blend = false;
            dv.set_texture(1, &same);
            dv.set_uniform(cx.cx, id!(u_small), &[1.0 / small_px.x as f32, 1.0 / small_px.y as f32, self.radius.unwrap_or(1.0), threshold]);
            record(cx, &mut self.up[i], level_size(i), &dst, &mut |cx, r| draw.draw_abs(cx, r));
        }
        // ---- local tone base ---------------------------------------------------
        if self.local_tone {
            let level = tone_level(px.x.min(px.y), levels);
            let size = level_size(level);
            for i in 0..2 {
                let src = if i == 0 { &self.down_tex[level] } else { &self.tone_tex[0] };
                let draw = self.draw_tone.as_mut().unwrap();
                let dv = &mut draw.draw_super.draw_vars;
                dv.set_texture(0, src);
                dv.options.alpha_blend = false;
                // Between texels: each tap averages four.
                let step = 1.5;
                dv.set_uniform(cx.cx, id!(u_tone), &[step / size.x as f32, step / size.y as f32, 1.0 - i as f32, 0.0]);
                record(cx, &mut self.tone[i], size, &self.tone_tex[i], &mut |cx, r| draw.draw_abs(cx, r));
            }
        } else if self.tone_valid {
            for stage in &self.tone { stage.pass.withdraw(cx.cx); }
        }
        self.tone_valid = self.local_tone;
        // ---- adapt -------------------------------------------------------------
        {
            let read = self.flip;
            self.flip ^= 1;
            let previous = self.exposure_tex[read].clone().unwrap();
            let target = self.exposure_tex[self.flip].clone().unwrap();
            let smallest = self.down_tex[levels - 1].clone();
            let draw = self.draw_adapt.as_mut().unwrap();
            let dv = &mut draw.draw_super.draw_vars;
            dv.set_texture(0, &smallest);
            dv.set_texture(1, &previous);
            let (darken, brighten) = adapt_blends(dt, self.adapt_rates.unwrap_or((ADAPT_RATE, ADAPT_RATE)));
            let protection = if self.highlight_protection.is_finite() { self.highlight_protection.clamp(0.0, 1.0) } else { 0.0 };
            dv.set_uniform(cx.cx, id!(u_adapt), &[brighten, if self.valid_frames > 0 { 1.0 } else { 0.0 }, darken, protection]);
            record(cx, self.adapt.as_mut().unwrap(), dvec2(1.0, 1.0), &target, &mut |cx, r| draw.draw_abs(cx, r));
            self.valid_frames = self.valid_frames.saturating_add(1);
        }
        // ---- timing ------------------------------------------------------------
        let mut total = 0.0;
        let mut any = false;
        for s in self.down.iter().chain(self.up.iter()).chain(self.tone.iter()).chain(self.adapt.iter()) {
            if let Some(ms) = s.pass.gpu_times_ms(cx.cx).last() {
                total += ms;
                any = true;
            }
        }
        if any {
            self.gpu_ms = total;
        }
        // A deferred recording leaves the whole interval for the next exposure update.
        self.last_time = Some(cx.time());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The adapt pass's step (`DrawExposureAdapt`), in log luminance.
    fn adapt_step(previous: f32, current: f32, (darken, brighten): (f32, f32)) -> f32 {
        let blend = if current > previous { darken } else { brighten };
        (previous.log2() + (current.log2() - previous.log2()) * blend).exp2()
    }

    #[test]
    fn exposure_darkens_faster_than_it_opens_and_holds_on_bad_time() {
        let rates = (2.0, 0.8);
        let (darken, brighten) = adapt_blends(1.0 / 60.0, rates);
        assert!(darken > brighten && brighten > 0.0 && darken < 1.0);
        let stock = adapt_blends(1.0 / 60.0, (ADAPT_RATE, ADAPT_RATE));
        assert!(stock.0 == stock.1 && (stock.0 - (1.0 - (-ADAPT_RATE / 60.0f32).exp())).abs() < 1.0e-7, "the stock rate both ways");
        for dt in [0.0, -1.0, f32::NAN] {
            assert_eq!(adapt_blends(dt, rates), (0.0, 0.0), "dt {dt} holds");
        }
        assert_eq!(adapt_blends(f32::INFINITY, rates), (1.0, 1.0), "an unbounded step meters instantly");
        // Two stops each way for half a second at 60 Hz: walking into the
        // light the picture has closed most of the way; back into the dark
        // it has opened far less.
        let (mut up, mut down) = (1.0f32, 4.0f32);
        for _ in 0..30 {
            up = adapt_step(up, 4.0, (darken, brighten));
            down = adapt_step(down, 1.0, (darken, brighten));
        }
        let closed = up.log2() / 2.0;
        let opened = (4.0f32.log2() - down.log2()) / 2.0;
        assert!(closed > 0.6 && opened < 0.4 && closed > opened * 1.8, "closed {closed}, opened {opened}");
    }

    #[test]
    fn the_tone_base_is_fitted_over_a_small_level() {
        assert_eq!(tone_level(1080.0, 6), 3, "1080 / 16 is 67 px");
        assert_eq!(tone_level(1440.0, 6), 3, "1440 / 16 is 90 px");
        assert_eq!(tone_level(2160.0, 2), 1, "the smallest level of a capped pyramid");
        assert_eq!(tone_level(64.0, 1), 0);
    }

    #[test]
    fn the_pyramid_stops_at_the_cap_the_host_sets() {
        // 1080 p: 1080 / 2^(n+1) stays at or above 16 px through n = 6.
        assert_eq!(level_count(1080.0, MAX_BLOOM_LEVELS), 6);
        assert_eq!(level_count(1080.0, 4), 4);
        assert_eq!(level_count(1080.0, 0), 1, "never below one level");
        assert_eq!(level_count(4320.0, 99), MAX_BLOOM_LEVELS, "never above the deepest");
        assert_eq!(level_count(40.0, 4), 1, "a small picture takes what fits");
        assert_eq!(BloomPass::default().max_levels, None, "the full pyramid by default");
    }
}
