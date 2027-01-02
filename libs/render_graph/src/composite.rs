//! DrawSceneTexture: composites the offscreen 3D pass into the host pane.
//!
//! A display-space BGRA8 scene is blitted directly or filtered with FXAA.
//! A host that opted into HDR output (`Renderer::set_hdr_output`)
//! renders linear, scene-referred light into RGBA16F; the post chain here is
//! exposure -> AgX tone map (display-encoded) -> FXAA on the tone-mapped
//! image -> dither and grain to the 8-bit swapchain. A view whose renderer
//! resolved the frame temporally (`makepad_render::taa`) hands in the
//! resolve: its alpha is each pixel's sample age, and FXAA then runs only
//! where that history is young (a disocclusion, the first frame).

use super::*;

/// A temporal resolve's alpha is its sample age over this (one sample is
/// 1/32, a converged still pixel 1).
pub const TAA_AGE_SCALE: f64 = 32.0;
/// With `post.z` 2 FXAA runs where the resolve averages fewer samples than
/// this: a fresh pixel is one jittered sample, which FXAA smooths as it would
/// an unresolved frame.
pub const TAA_FXAA_BELOW_AGE: f64 = 2.5;
/// The exposure gain, in EV of the final exposure over unity, at which the
/// lens's grain and shutter reach full: they rise from none at a clear noon
/// (which meters under unity) to full in a night scene opened up by
/// auto-exposure.
pub const LENS_GAIN_EV: f64 = 2.0;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    mod.draw.DrawSceneTexture = mod.std.set_type_default() do #(DrawSceneTexture::script_shader(vm)){
        ..mod.draw.DrawQuad,
        ..mod.draw.ToneCurves,
        ..mod.draw.BloomKnee,
        scene_texture: texture_2d(float)
        // HDR lane post inputs (post.rs BloomPass): the half-res bloom and
        // the 1x1 adapted mean luminance.
        bloom_texture: texture_2d(float)
        exposure_texture: texture_2d(float)
        shutter_depth: texture_2d(float)
        // The local tone base (bloom.rs DrawToneBase).
        tone_texture: texture_2d(float)
        // Local tone mapping (`ColorGrade::local_tone`): x = strength, 0 is off.
        tone_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // A pressure wave bending the HDR picture (`Renderer::bind_composite`):
        // xy its centre in uv, z its ring radius and w the picture shift across
        // it, both in view heights; w 0 is none. A uniform: the draw's instance
        // record already fills the vertex inputs GL and Vulkan guarantee.
        shockwave: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // Auto-exposure's partial adaptation (`ColorGrade::meter`): x = the
        // share of a dark scene's shortfall made up, y = of a bright scene's
        // excess taken away (1, 1 adapt fully). Uniforms for the reason above.
        meter_ctl: uniform(vec4(1.0, 1.0, 0.0, 0.0))
        // The lens (`ColorGrade::lens`): x = grain at full gain (0 = none), y =
        // the grain's frame (it moves every frame), z = how much longer the
        // shutter stays open at full gain.
        lens_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))

        // ToneCurves' AgX look with the game's contrast (grade.x) and
        // saturation (grade.y), its punch kept inside the display gamut so a
        // saturated lit face keeps its hue instead of clipping a channel flat.
        // Output is display-encoded.
        agx_graded: fn(c: vec3) -> vec3 {
            return self.agx_look_fit(c, self.grade.x, self.grade.y)
        }
        // One tone-mapped scene texel at exposure `e`, bloom mixed in
        // (energy-conserving: a few percent of the blurred image replaces
        // the same share of the sharp one).
        mapped_color: fn(uv: vec2, e: float, color: vec3) -> vec3 {
            var c = color
            if self.post2.x > 0.0 {
                // Tilt-shift: away from the sharp band the frame softens
                // further toward the same blurred image (a diorama's
                // shallow focus, free: the bloom chain already made it).
                let soft = self.tilt.x * smoothstep(self.tilt.z, self.tilt.z + self.tilt_feather(), abs(uv.y - self.tilt.y))
                let blur = self.bloom_texture.sample(uv) * self.post2.w
                let mix_amount = min(self.post2.x * self.toning.w + soft, 1.0)
                if self.spill.x > 0.0 || self.spill.z > 0.0 {
                    // Carry the hue of nearby lights. Only the energy selected
                    // before the blur is scattered, and lost at its source.
                    let luma = vec3(0.2126, 0.7152, 0.0722)
                    let brightness = dot(blur.xyz, luma)
                    var spread = blur.xyz
                    if self.spill.x > 0.0 {
                        spread = spread * clamp(blur.w / max(brightness, 0.00001), 0.0, 1.0)
                    }
                    let source = c * self.bloom_fraction(c, self.spill.x, self.spill.y)
                    let fringe = max(dot(spread - source, luma), 0.0) * self.spill.z
                    let halo = spread - source + vec3(1.0, 0.18, 0.05) * fringe
                    c = mix(c, blur.xyz, soft) + halo * (mix_amount - soft)
                } else {
                    c = mix(c, blur.xyz, mix_amount)
                }
            }
            if self.tone_ctl.x > 0.0 { return self.agx_graded(c * (e * self.tone_gain(uv, e, c))) }
            return self.agx_graded(c * e)
        }
        // Local tone mapping: a pixel whose surroundings lie below the scene's
        // mean luminance is opened up, one above it held back, by half the
        // difference and never more than a stop. The base keeps the picture's
        // own edges, so a shaded street lifts right up to the lit tower beside
        // it. The bright side takes a third of it: a lit front stays bright.
        tone_gain: fn(uv: vec2, e: float, c: vec3) -> float {
            let l = log2(clamp(dot(c, vec3(0.2126, 0.7152, 0.0722)), 0.00001, 60000.0))
            let fit = self.tone_texture.sample(uv)
            var mean = 0.18 / max(e, 0.000001)
            if self.post.w > 0.5 {
                let adapted = self.exposure_texture.sample_nearest(vec2(0.5, 0.5)).x
                if adapted > 0.0 && adapted < 60000.0 { mean = adapted }
            }
            let x = (log2(max(mean, 0.00001)) - fit.x * l - fit.y) * 0.5
            var ev = x / (1.0 + abs(x))
            if ev < 0.0 { ev = ev * 0.35 }
            return exp2(ev * self.tone_ctl.x)
        }
        // FXAA combines display-space taps, including coverage on SDR edges.
        mapped: fn(uv: vec2, e: float) -> vec4 {
            let color = self.scene_texture.sample(uv)
            if self.post.x < 0.5 {
                // A tilt-shift source is already premultiplied.
                if self.tilt.x > 0.0 { return color }
                return Pal.premul(color)
            }
            return vec4(self.mapped_color(uv, e, color.xyz), 1.0)
        }
        // Camera motion from the current depth and the previous clip transform.
        // The soft centre tracks a near subject in units of viewport height.
        shutter_line: fn(uv: vec2, gain: float) -> vec3 {
            let raw = self.shutter_depth.sample_nearest(uv).x
            if raw <= 0.0 || raw >= 0.99999 { return vec3(0.0) }
            let clip = vec4(uv.x*2.0-1.0, 1.0-uv.y*2.0, raw, 1.0)
            let w = dot(self.shutter_w, clip)
            if w <= 0.0 { return vec3(0.0) }
            let prev = vec2(dot(self.shutter_x, clip), dot(self.shutter_y, clip)) / w
            let iz = (raw + self.shutter.y) * self.shutter.z
            let offset = abs(uv - vec2(0.5, 0.69))
            let edge = max(offset.x*self.shutter.w*0.68, offset.y)
            let stable = (1.0 - smoothstep(0.18, 0.28, edge))*smoothstep(0.073, 0.111, iz)
            let delta = (prev - clip.xy)*vec2(0.5,-0.5)*self.shutter.x*(1.0 - stable)*(1.0 + self.lens_ctl.z*gain)
            let pixels = length(delta / self.texel)
            if pixels < 0.8 { return vec3(0.0) }
            // Bound the tap spacing as speed rises, preserving the direction.
            return vec3(delta * min(1.0, 22.0 / pixels), iz)
        }
        // Integrate the HDR image before the display curve, discarding samples
        // across depth breaks. A subpixel step uses the ordinary FXAA path.
        shutter_color: fn(uv: vec2, line: vec3) -> vec3 {
            var sum = self.scene_texture.sample(uv).xyz
            var weight = 1.0
            for i in 0..10 {
                let t = float(i) - 4.5
                let at = uv + line.xy*((t + sign(t)*0.5)*0.1)
                let raw = self.shutter_depth.sample_nearest(at).x
                let iz = (raw + self.shutter.y)*self.shutter.z
                let gap = abs(iz - line.z)
                let k = 1.0 - smoothstep(0.08*line.z, 0.22*line.z, gap)
                sum = sum + self.scene_texture.sample(at).xyz*k
                weight = weight + k
            }
            return sum / weight
        }
        // Reciprocal view depth of a sampled hardware depth; both background
        // sentinels are infinitely far.
        lens_iz: fn(raw: float) -> float {
            if raw <= 0.0 || raw >= 0.99999 { return 0.0 }
            return max(0.0, (raw + self.shutter.y) * self.shutter.z)
        }
        // Thin lens gather in linear HDR over a disk of the centre's circle of
        // confusion (`coc`, signed pixel radius, positive nearer than focus).
        // Nearest taps of one texel's colour and depth; a tap across a depth
        // break, in focus or on the other side of focus adds nothing, so a
        // sharp foreground stays out of a far blur.
        lens_color: fn(uv: vec2, iz: float, coc: float) -> vec3 {
            let center = self.scene_texture.sample(uv).xyz
            var sum = center
            var weight = 1.0
            for i in 0..12 {
                let r = sqrt((float(i) + 0.5) / 12.0) * abs(coc)
                let theta = float(i) * 2.39996323
                let tap = uv + vec2(cos(theta), sin(theta)) * (self.texel * r)
                let inside = clamp(tap, self.texel * 0.5, vec2(1.0, 1.0) - self.texel * 0.5)
                let at = (floor(inside / self.texel) + vec2(0.5, 0.5)) * self.texel
                let iz_i = self.lens_iz(self.shutter_depth.sample_nearest(at).x)
                let coc_i = self.dof.x * (iz_i - self.dof.y)
                let gap = abs(iz_i - iz) / max(max(iz_i, iz), 0.000001)
                if coc_i * coc > 0.0 && abs(coc_i) > 0.5 && gap <= 0.1 {
                    let d = length((at - uv) / self.texel)
                    let w = (1.0 - smoothstep(0.04, 0.10, gap)) * (1.0 - smoothstep(abs(coc_i) - 0.5, abs(coc_i) + 0.5, d))
                    sum = sum + self.scene_texture.sample_nearest(at).xyz * w
                    weight = weight + w
                }
            }
            return mix(center, sum / weight, smoothstep(0.5, 1.5, abs(coc)))
        }
        // The width of the tilt band's soft edge: `tilt.w`, or 0.3 when unset.
        tilt_feather: fn() -> float {
            if self.tilt.w > 0.0 { return self.tilt.w }
            return 0.3
        }
        // SDR already carries display luma. Approximate it for HDR without
        // paying the full tone map per tap.
        edge_luma: fn(uv: vec2, e: float) -> float {
            let color = self.scene_texture.sample(uv)
            if self.post.x < 0.5 {
                let luma = dot(color.xyz, vec3(0.299, 0.587, 0.114))
                if self.tilt.x > 0.0 { return luma }
                return luma * color.w
            }
            let l = dot(color.xyz, vec3(0.2126, 0.7152, 0.0722)) * e
            return sqrt(l / (1.0 + l))
        }
        // The exposure this frame: the host's metered value, or with
        // auto-exposure the adapted scene mean mapped to the key, of which a
        // dark scene makes up only part of its shortfall and a bright one
        // gives up part of its excess (meter_ctl: a dim room stays dim),
        // held within a band around the metered value (night stays night);
        // the game's bias (grade.w) on top.
        adapted_exposure: fn() -> float {
            if self.post.w < 0.5 { return self.post.y }
            let raw = self.exposure_texture.sample_nearest(vec2(0.5, 0.5)).x
            // A non-finite adapted mean falls back to the metered exposure
            // instead of blacking out the frame (false for NaN and Inf).
            if raw > 0.0 && raw < 60000.0 {
                let mean = max(raw, 0.00001)
                let metered = max(self.post.y, 0.000001)
                let ev = log2(self.post2.y / (mean * metered))
                var share = self.meter_ctl.y
                if ev > 0.0 { share = self.meter_ctl.x }
                return clamp(metered * exp2(ev * share), self.post.y * self.post2.z, self.post.y * self.grade.z)
            }
            return self.post.y
        }
        exposure: fn() -> float {
            return self.adapted_exposure() * self.grade.w
        }
        // How far exposure `e` has opened the picture past a clear noon's,
        // 0..1 up to LENS_GAIN_EV: what the grain and the shutter follow.
        lens_gain: fn(e: float) -> float {
            return clamp(log2(max(e, 0.000001)) * #(1.0 / LENS_GAIN_EV), 0.0, 1.0)
        }
        // A blast's pressure wave (`shockwave`): the picture across its
        // ring pushed outward, a thin band of refraction that grows and
        // fades with the ring.
        shock_uv: fn(uv: vec2) -> vec2 {
            let aspect = self.texel.y / self.texel.x
            let d = (uv - self.shockwave.xy) * vec2(aspect, 1.0)
            let dist = length(d)
            let r = self.shockwave.z
            let w = max(r * 0.3, 0.004)
            let band = smoothstep(r - w, r, dist) * (1.0 - smoothstep(r, r + w, dist))
            let push = d * (band * self.shockwave.w / max(dist, 0.00001))
            return uv - vec2(push.x / aspect, push.y)
        }

        // FXAA (Lottes, the console/lite variant): one directional blur
        // along the local edge, rejected when it overshoots.
        fxaa: fn(uv: vec2, ex: float) -> vec4 {
            let t = self.texel
            let nw = self.edge_luma(uv + vec2(0.0 - t.x, 0.0 - t.y), ex)
            let ne = self.edge_luma(uv + vec2(t.x, 0.0 - t.y), ex)
            let sw = self.edge_luma(uv + vec2(0.0 - t.x, t.y), ex)
            let se = self.edge_luma(uv + vec2(t.x, t.y), ex)
            let m = self.edge_luma(uv, ex)
            let lmin = min(m, min(min(nw, ne), min(sw, se)))
            let lmax = max(m, max(max(nw, ne), max(sw, se)))
            if lmax - lmin < max(0.0312, lmax * 0.125) {
                return self.mapped(uv, ex)
            }
            var dir = vec2(0.0 - ((nw + ne) - (sw + se)), (nw + sw) - (ne + se))
            let reduce = max((nw + ne + sw + se) * 0.03125, 0.0078125)
            let rcp = 1.0 / (min(abs(dir.x), abs(dir.y)) + reduce)
            dir = clamp(dir * rcp, vec2(-8.0, -8.0), vec2(8.0, 8.0)) * t
            let a = (self.mapped(uv + dir * (1.0 / 3.0 - 0.5), ex) + self.mapped(uv + dir * (2.0 / 3.0 - 0.5), ex)) * 0.5
            let b = a * 0.5 + (self.mapped(uv - dir * 0.5, ex) + self.mapped(uv + dir * 0.5, ex)) * 0.25
            let lb = dot(b.xyz, vec3(0.299, 0.587, 0.114))
            if lb < lmin - 0.02 || lb > lmax + 0.02 { return a }
            return b
        }

        pixel: fn() {
            if self.post.x < 0.5 {
                var color = vec4(0.0)
                if self.post.z > 0.5 {
                    color = self.fxaa(self.pos, 1.0)
                } else {
                    color = self.mapped(self.pos, 1.0)
                }
                if self.tilt.x > 0.0 {
                    let soft = self.tilt.x * smoothstep(self.tilt.z, self.tilt.z + self.tilt_feather(), abs(self.pos.y - self.tilt.y))
                    return mix(color, self.bloom_texture.sample(self.pos), clamp(soft, 0.0, 1.0))
                }
                return color
            }
            var uv = self.pos
            if self.shockwave.w > 0.0 {
                uv = self.shock_uv(uv)
            }
            let ex = self.exposure()
            let gain = self.lens_gain(ex)
            var c = vec3(0.0, 0.0, 0.0)
            var line = vec3(0.0)
            var iz = 0.0
            var coc = 0.0
            if self.dof.x > 0.0 {
                iz = self.lens_iz(self.shutter_depth.sample_nearest(uv).x)
                coc = self.dof.x * (iz - self.dof.y)
            }
            // A pixel out of focus takes the lens gather in place of the
            // shutter and FXAA paths.
            let defocused = abs(coc) > 0.5
            if !defocused && self.shutter.x > 0.0 { line = self.shutter_line(uv, gain) }
            if defocused {
                c = self.mapped_color(uv, ex, self.lens_color(uv, iz, coc))
            } else if line.z > 0.0 {
                c = self.mapped_color(uv, ex, self.shutter_color(uv, line))
            } else if self.post.z > 0.5 && (self.post.z < 1.5 || self.scene_texture.sample_nearest(uv).w < #(TAA_FXAA_BELOW_AGE / TAA_AGE_SCALE)) {
                // Over a temporal resolve only filter pixels with young history.
                c = self.fxaa(uv, ex).xyz
            } else {
                c = self.mapped(uv, ex).xyz
            }
            // Split tone once after edge resolution. The warm/cool axis is
            // orthogonal to Rec.709 luma and rolls off at both endpoints.
            let y = clamp(dot(c, vec3(0.2126, 0.7152, 0.0722)), 0.0, 1.0)
            let warmth = mix(self.toning.x, self.toning.y, smoothstep(0.18, 0.8, y))
            let offset = vec3(0.36, -0.0576, -0.49) * (warmth * y * (1.0 - y))
            let radius = uv * 2.0 - vec2(1.0, 1.0)
            let falloff = smoothstep(0.22, 2.0, dot(radius, radius))
            c = (c + offset) * (1.0 - self.toning.z * falloff)
            // Half-LSB triangular dither in screen space: breaks the 8-bit
            // banding of night skies and fog without drifting in world space.
            // Film grain rides the same noise, moving every frame: it follows
            // the exposure gain (none in daylight) and the tone, like a
            // sensor's shot noise (the square root of the signal), and fades
            // to nothing in black so it never lifts the blacks.
            let q = floor(uv / self.texel) + vec2(37.0, 61.0) * self.lens_ctl.y
            let n1 = fract(sin(dot(q, vec2(12.9898, 78.233))) * 43758.5453)
            let n2 = fract(sin(dot(q, vec2(39.3468, 11.1352))) * 24634.6345)
            let grain = self.lens_ctl.x * gain * 0.156 * sqrt(y) * (1.0 - y)
            let d = (n1 + n2 - 1.0) / 255.0 * self.dither + (n1 + n2 - 1.0) * grain * self.dither
            return vec4(c + vec3(d, d, d), 1.0)
        }
    }
}

#[derive(Script, ScriptHook, Debug)]
#[repr(C)]
pub struct DrawSceneTexture {
    #[deref]
    pub draw_super: DrawQuad,
    /// The composite's post chain, set by the host from
    /// `makepad_render::Renderer::composite_post`: x = 1 when the scene texture is
    /// linear HDR (exposure + tone map + sRGB encode here), y = exposure,
    /// z = 1 for FXAA in SDR or HDR (2: only where a temporal resolve's
    /// sample age is young, see [`TAA_FXAA_BELOW_AGE`]), w = 1 for auto-exposure.
    /// The default is a plain blit.
    #[live(vec4(0.0, 1.0, 0.0, 0.0))]
    pub post: Vec4f,
    /// One scene-texture texel in uv (1/width, 1/height), for FXAA.
    #[live(vec2(0.001, 0.001))]
    pub texel: Vec2f,
    /// HDR post, set from `makepad_render::Renderer::bind_composite`: x = bloom
    /// share, y = auto-exposure key, z = auto-exposure floor as a factor of
    /// the metered exposure, w = bloom level normalisation.
    #[live(vec4(0.0, 0.18, 0.5, 1.0))]
    pub post2: Vec4f,
    /// The game's grade, from `makepad_render::Renderer::set_grade`: x = contrast,
    /// y = saturation, z = auto-exposure ceiling as a factor of the metered
    /// exposure, w = exposure bias factor. The default is the stock look.
    #[live(vec4(1.0, 1.0, 1.6, 1.0))]
    pub grade: Vec4f,
    /// Tilt-shift: x = strength (0 = off), y = the sharp band's centre in
    /// uv (0 = top), z = its half-height, w = the width of its soft edge in
    /// uv (0 = 0.3). Needs the bloom texture (the blurred image it softens
    /// toward). With the post chain off (`post.x` 0) a non-zero strength
    /// draws the tilt-shift alone, over premultiplied textures.
    #[live(vec4(0.0, 0.6, 0.2, 0.0))]
    pub tilt: Vec4f,
    /// Shadow and highlight warmth, vignette and bloom multiplier.
    #[live(vec4(0.0, 0.0, 0.0, 1.0))]
    pub toning: Vec4f,
    /// Selective bloom threshold, relative knee and warm halation.
    #[live(vec4(0.0, 0.5, 0.0, 0.0))]
    pub spill: Vec4f,
    /// Shutter duration in frames, projection z coefficients for reciprocal
    /// view depth, and viewport aspect. Zero shutter leaves FXAA unchanged.
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub shutter: Vec4f,
    /// Current clip to previous clip, omitting the unused depth row.
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub shutter_x: Vec4f,
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub shutter_y: Vec4f,
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub shutter_w: Vec4f,
    /// The HDR lane's display dither: 1 = on (the default), 0 = off, from
    /// `makepad_render::Renderer::set_output_dither`.
    #[live(1.0)]
    pub dither: f32,
    /// Depth of field: x = circle of confusion radius in pixels per unit of
    /// reciprocal depth (0 = off), y = reciprocal focus distance. Needs the
    /// depth in slot 3 and `shutter.yz`.
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub dof: Vec4f,
}
