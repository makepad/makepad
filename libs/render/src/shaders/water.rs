//! The water surface: one radial mesh around the
//! eye, displaced by the swell, shaded in one pass.
//!
//! Sierra water (`SierraWater` below) is a mode of the same surface: a
//! river's flow field sets the stage, standing waves and current, wakes and
//! splashes displace it, and the pixel stage shades it with the Sierra
//! optics.
//!
//! Adapted from Sierra Water by Rehan, MIT License — https://patch.gg/rehan/sierra-water

use super::*;

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSeaFoam {
    #[deref] pub quad: DrawQuad,
}

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    // Geometry and foam use the same waves, group envelope and seabed.
    mod.draw.WaterWaves = {
        // Per-volume swell: wave_aN = (dir_x, dir_z, k, omega), wave_bN =
        // (amp, phase, group, 0) — the sim's WaterWave fields unmodified.
        wave_a0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        wave_b0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        wave_a1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        wave_b1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        wave_a2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        wave_b2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        wave_a3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        wave_b3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        wave_a4: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        wave_b4: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        wave_a5: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        wave_b5: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        wave_a6: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        wave_b6: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        wave_a7: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        wave_b7: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // (centre x, level, centre z, 1 / amplitude sum)
        water_center: uniform(vec4(0.0, 0.0, 0.0, 1.0))
        // Seabed: (x0, z0, 1/width, 1/depth) of the height texture, and
        // (lowest height, height range, has seabed, 0).
        bed_rect: uniform(vec4(0.0, 0.0, 1.0, 1.0))
        bed_decode: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        // Seabed height, 16 bits: high byte in G, low byte in A.
        bed_tex: texture_2d(float)

        // THE swell term, mirrored from sim::water::wave_terms: returns
        // (height, dh/dx, dh/dz). The envelope's derivative is omitted from
        // the slope exactly as it is CPU-side.
        wave_term: fn(p: vec2, wa: vec4, wb: vec4, t: float) -> vec3 {
            let phase = wa.z * (wa.x * p.x + wa.y * p.y) - wa.w * t + wb.y
            var env = 1.0
            if wb.z > 0.0 {
                let e = 0.5 + 0.5 * cos(phase / wb.z)
                env = e * e
            }
            let slope = wb.x * env * cos(phase) * wa.z
            return vec3(wb.x * env * sin(phase), slope * wa.x, slope * wa.y)
        }

        // 1 while a wave's wavelength spans 8+ vertex spacings, 0 at 4.
        wave_fade: fn(k: float, f: float) -> float {
            return clamp(2.0 - k * f / 0.7853982, 0.0, 1.0)
        }

        swell: fn(p: vec2, t: float, f: float) -> vec3 {
            var acc = self.wave_term(p, self.wave_a0, self.wave_b0, t) * self.wave_fade(self.wave_a0.z, f)
            acc = acc + self.wave_term(p, self.wave_a1, self.wave_b1, t) * self.wave_fade(self.wave_a1.z, f)
            acc = acc + self.wave_term(p, self.wave_a2, self.wave_b2, t) * self.wave_fade(self.wave_a2.z, f)
            acc = acc + self.wave_term(p, self.wave_a3, self.wave_b3, t) * self.wave_fade(self.wave_a3.z, f)
            acc = acc + self.wave_term(p, self.wave_a4, self.wave_b4, t) * self.wave_fade(self.wave_a4.z, f)
            acc = acc + self.wave_term(p, self.wave_a5, self.wave_b5, t) * self.wave_fade(self.wave_a5.z, f)
            acc = acc + self.wave_term(p, self.wave_a6, self.wave_b6, t) * self.wave_fade(self.wave_a6.z, f)
            acc = acc + self.wave_term(p, self.wave_a7, self.wave_b7, t) * self.wave_fade(self.wave_a7.z, f)
            return acc
        }

        // Seabed height under p and whether it is known there (1 / 0).
        bed_at: fn(p: vec2) -> vec2 {
            let uv = (p - self.bed_rect.xy) * self.bed_rect.zw
            let s = self.bed_tex.sample_lod(uv, 0.0)
            let h = self.bed_decode.x + (s.y * 255.0 * 256.0 + s.w * 255.0) / 65535.0 * self.bed_decode.y
            let inside = step(0.0, uv.x) * step(uv.x, 1.0) * step(0.0, uv.y) * step(uv.y, 1.0) * self.bed_decode.z
            return vec2(mix(self.water_center.y - 1000.0, h, inside), inside)
        }

    }

    // Sierra water: the textures, uniforms and CPU-twin expressions of the
    // Sierra mode of DrawSceneWater (makepad_scene::water::sierra holds the
    // CPU side of every expression here, renderer/water_tests.rs pins them).
    mod.draw.SierraWater = {
        // Flow field, RGBA32F, nx wide and 2·nz tall: rows 0..nz hold
        // (stage, ux, uz, depth), rows nz..2nz (bow, wake, rough, grain).
        sierra_field: texture_2d(float)
        // Wakes and splashes, RGBA32F: one row of three texels per packet
        // (x, z, t0, amp), (k, omega, ring, width), (drift x, drift z,
        // life, foam).
        sierra_pulse_tex: texture_2d(float)
        // Wind-ripple bands: long (R, G) sampled at p / 26.4, short (B, A)
        // at p / 5.82, each 0.5 + 2.2 · slope.
        sierra_ripple: texture_2d(float)
        // Foam atlas: (R, G) slopes, B intensity, A Worley lace.
        sierra_atlas: texture_2d(float)
        // The opaque child pass, when available (water_eye.w).
        sierra_opaque: texture_2d(float)
        sierra_depth: texture_2d(float)
        // (on, has a flow field, polarising filter, discharge / design)
        sierra_ctl: uniform(vec4(0.0, 0.0, 0.0, 1.0))
        // (clarity, wind, foam, caustics)
        sierra_look: uniform(vec4(1.0, 1.0, 1.0, 1.0))
        // Field corner x, z and cell metres; then (nx, nz).
        sierra_grid: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        sierra_size: uniform(vec4(2.0, 2.0, 0.0, 0.0))
        // (first packet row, packet count, 0, 0) and (current x,z, floor, 0).
        sierra_pulse: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        sierra_current: uniform(vec4(0.0, 0.0, 0.0, 0.0))

        // One field texel. Nearest at texel centres: RGBA32F is not
        // linearly filterable everywhere, and the vertex stage has no
        // implicit gradients.
        sierra_texel: fn(i: float, j: float) -> vec4 {
            let dim = vec2(self.sierra_size.x, self.sierra_size.y * 2.0)
            return self.sierra_field.sample_nearest(vec2((i + 0.5) / dim.x, (j + 0.5) / dim.y), 0.0)
        }

        // FlowField::raw: the bilinear blend of block 0 (stage, ux, uz,
        // depth) or block 1 (bow, wake, rough, grain), clamped to the grid.
        sierra_raw: fn(p: vec2, block: float) -> vec4 {
            let n = self.sierra_size.xy
            let f = clamp((p - self.sierra_grid.xy) / self.sierra_grid.z - vec2(0.5, 0.5), vec2(0.0, 0.0), n - vec2(1.0, 1.0))
            let i = min(floor(f.x), n.x - 2.0)
            let j = min(floor(f.y), n.y - 2.0)
            let s = f - vec2(i, j)
            let o = j + block * n.y
            let a = self.sierra_texel(i, o)
            let b = self.sierra_texel(i + 1.0, o)
            let c = self.sierra_texel(i, o + 1.0)
            let d = self.sierra_texel(i + 1.0, o + 1.0)
            return a * ((1.0 - s.x) * (1.0 - s.y)) + b * (s.x * (1.0 - s.y))
                + c * ((1.0 - s.x) * s.y) + d * (s.x * s.y)
        }

        // FlowField::sample's derived terms: (vx, vz, rapid, stand) at the
        // live discharge (rapid_of, stand_of, wet_of).
        sierra_derive: fn(a: vec4, b: vec4) -> vec4 {
            let scale = self.sierra_ctl.w
            let intensity = min(scale, 1.7)
            let wet = smoothstep(0.0, 0.18, a.w)
            let v = a.yz * scale * wet
            let speed = length(v)
            let rough = b.z + (0.58 * b.y + 0.48 * b.x) * intensity
            let froude2 = speed * speed / (9.81 * max(a.w, 0.18))
            let rapid = clamp(0.39 * min(0.36 * froude2, 1.0) + rough, 0.0, 1.0) * wet
            let stand = clamp((0.10 * b.x - 0.045 * b.y) * intensity + rapid * 0.072 * b.w, 0.0 - 0.21, 0.32) * wet
            return vec4(v.x, v.y, rapid, stand)
        }

        sierra_pulse_texel: fn(x: float, row: float) -> vec4 {
            let dim = self.sierra_pulse_tex.size()
            return self.sierra_pulse_tex.sample_nearest(vec2((x + 0.5) / dim.x, (row + 0.5) / dim.y), 0.0)
        }

        // WaterPulse::eval: one packet's (height, dh/dx, dh/dz, foam).
        sierra_pulse_term: fn(p: vec2, t: float, a: vec4, b: vec4, c: vec4) -> vec4 {
            let age = t - a.z
            if a.w <= 0.0 || age < 0.0 { return vec4(0.0, 0.0, 0.0, 0.0) }
            let life = max(c.z, 0.05)
            let d = p - (a.xy + c.xy * age)
            let r = length(d)
            let ring = b.z * age
            let width = b.w * (1.0 + 0.25 * age)
            let u = (r - ring) / width
            var foam = 0.0
            if c.w > 0.0 {
                let fr = r / (b.w * 0.6 + 0.35 * age)
                if fr < 3.0 { foam = c.w * exp(0.0 - age / (0.8 * life)) * exp(0.0 - fr * fr) }
            }
            if u * u >= 9.0 { return vec4(0.0, 0.0, 0.0, foam) }
            let amp = a.w * exp(0.0 - age / life) * sqrt(b.w / (b.w + ring)) * exp(0.0 - u * u)
            let ph = b.x * r - b.y * age
            let cs = cos(ph)
            let sn = sin(ph)
            var g = vec2(0.0, 0.0)
            if r > 0.0001 { g = d * (amp * (0.0 - b.x * sn - 2.0 * u / width * cs) / r) }
            return vec4(amp * cs, g.x, g.y, foam)
        }

        // WaterPulses::eval over this volume's packets, each faded where
        // the vertex spacing f cannot show its wavelength (wave_fade).
        sierra_pulses_at: fn(p: vec2, t: float, f: float) -> vec4 {
            var acc = vec4(0.0, 0.0, 0.0, 0.0)
            var row = self.sierra_pulse.x
            let end = row + self.sierra_pulse.y
            while row < end {
                let b = self.sierra_pulse_texel(1.0, row)
                let term = self.sierra_pulse_term(p, t, self.sierra_pulse_texel(0.0, row), b, self.sierra_pulse_texel(2.0, row))
                acc = acc + vec4(term.xyz * self.wave_fade(b.x, f), term.w)
                row = row + 1.0
            }
            return vec4(acc.xyz, min(acc.w, 1.0))
        }
    }

    mod.draw.DrawSeaFoam = mod.std.set_type_default() do #(DrawSeaFoam::script_shader(vm)){
        ..mod.draw.DrawQuad,
        ..mod.draw.WaterWaves,
        color_format: @Rgba16F
        alpha_blend: false
        previous: texture_2d(float)
        // World corner, width and simulation time.
        patch: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        // Backtrace into the last patch, retained fraction and texel width.
        carry: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.pos.x, self.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(self.pos.x * 2.0 - 1.0, 1.0 - self.pos.y * 2.0, 0.0, 1.0)
        }
        pixel: fn() -> vec4 {
            let at = self.patch.xy + self.pos * self.patch.z
            let wave = self.swell(at, self.patch.w, self.carry.w)
            let bed = self.bed_at(at)
            let depth = self.water_center.y - bed.x
            let wet = smoothstep(0.0 - 0.06, 0.08, depth + wave.x)
            // Steep, high waves break in the open. On the shoal, even a
            // low wave spills once its height is a large fraction of depth.
            let high = max(0.0, wave.x * self.water_center.w)
            let crest = smoothstep(0.18, 0.64, high) * smoothstep(0.04, 0.28, length(wave.yz) + high * 0.14)
            let breaker = smoothstep(0.16, 0.52, wave.x / max(0.16, depth))
            let wash = max(breaker, 1.0 - smoothstep(0.0, 0.34, abs(depth))) * wet
            let uv = self.pos + self.carry.xy
            let inside = step(0.0, min(uv.x, uv.y)) * step(max(uv.x, uv.y), 1.0)
            let previous = self.previous.sample_lod(uv, 0.0).xy * (self.carry.z * inside)
            return vec4(max(previous, vec2(crest * wet, wash)), 0.0, 1.0)
        }
        fragment: fn() { self.fb0 = self.pixel() }
    }

    // The water surface. One mesh for every water: rings of vertices around
    // a centre (the eye for a sea, the point of a box nearest the eye for a
    // bounded volume), so detail falls off with distance by construction and
    // the last ring reaches the horizon. Box volumes clamp the vertices into
    // their rectangle.
    //
    // The SWELL displaces it in the vertex stage: the same Gerstner-free
    // sine sum the sim evaluates CPU-side (`sim::water::wave_terms`, pinned
    // by renderer/water_tests.rs), with the sim's raw coefficients as
    // uniforms, so a floating crate rides exactly the surface you see. Each
    // wave fades out where the rings sample it too sparsely to show it.
    //
    // The pixel stage adds ripples from a tiling detail normal map (made on
    // the CPU from the same wind spectrum, SeaLook::detail_map) scrolled in
    // two layers, and shades: Fresnel against scene and sky reflections,
    // absorption through the water column down to the seabed (a terrain
    // height texture), in-scatter, sun glint, crest and shore foam and
    // seabed caustics. Output is premultiplied over the opaque scene.
    //
    // Not culled: a trough seen flat-on, and the whole surface seen from
    // under water, show the mesh's underside.
    mod.draw.DrawSceneWater = mod.std.set_type_default() do #(DrawSceneWater::script_shader(vm)){
        ..mod.draw.WaterWaves,
        ..mod.draw.SierraWater,
        csm_map: texture_depth(float),
        ..mod.draw.SunCascades,
        ..mod.draw.KeyLobe,
        detail_map: texture_2d(float)
        ibl_ctl: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        mat_ibl_meta: mod.draw.mat_ibl_meta
        mat_ibl_dir: mod.draw.mat_ibl_dir
        mat_ibl_level: mod.draw.mat_ibl_level
        mat_ibl_lookup: mod.draw.mat_ibl_lookup
        mat_ibl_lane_sky_env_lit: mod.draw.mat_ibl_lane_sky_env_lit
        mat_local_probe_texel: mod.draw.mat_local_probe_texel
        mat_local_probe_level: mod.draw.mat_local_probe_level
        mat_local_probe_sample: mod.draw.mat_local_probe_sample
        mat_local_probe_lookup: mod.draw.mat_local_probe_lookup
        mat_ibl_lane_sky_env_local: mod.draw.mat_ibl_lane_sky_env_local
        ibl_active_probes: uniform(vec4(-1.0, -1.0, -1.0, -1.0))
        foam_tex: texture_2d(float)
        // World corner, inverse width, enabled.
        foam_rect: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        alpha_blend: true
        cull_mode: @None
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.PbrVertex, geom.PbrGeom)
        world: varying(vec4f)
        v_wp: varying(vec3f)
        // Swell slope (dh/dx, dh/dz) and height above level / amplitude sum.
        v_swell: varying(vec4f)
        v_fog: varying(float)
        // Sierra: (current x, current z, turbulence, base height) and
        // (wake foam, standing-wave height).
        v_flow: varying(vec4f)
        v_pulse: varying(vec2f)
        // (min x, min z, max x, max z): the box; a sea is unbounded.
        water_rect: uniform(vec4(0.0 - 1000000.0, 0.0 - 1000000.0, 1000000.0, 1000000.0))
        // (eye under water 0/1, t = the sim's f32 tick-time, 1 = the scene
        // under this surface absorbs through it itself (uw_*), 1 = drawn
        // from a mesh of world positions instead of rings)
        water_params: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // Look: shallow rgb + clarity (m); deep rgb + caustics.
        sea_shallow: uniform(vec4(0.06, 0.32, 0.30, 7.0))
        sea_deep: uniform(vec4(0.006, 0.05, 0.09, 0.7))
        // (crest foam, shore foam, ripple strength, ripple tile metres)
        sea_foam: uniform(vec4(0.5, 0.5, 1.0, 12.0))
        // Light the liquid gives off (lava), linear rgb.
        sea_glow: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // (wind dir x, wind dir z, ripple drift m/s, 0)
        sea_wind: uniform(vec4(0.0, 1.0, 0.6, 0.0))
        lin_ctl: uniform(vec4(0.0, 1.0, 1.0, 1.0))
        water_eye: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        fog_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        fog_eye: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        fog_sun: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        fog_glow: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        scene_fog: mod.draw.ClusteredLighting.scene_fog
        air_fogged: mod.draw.ClusteredLighting.air_fogged
        water_projection: uniform(vec2(-1.0, -0.1))
        water_unproject: uniform(mat4x4f(1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0))
        // Upper-hemisphere sky radiance, equirect, RGBM (rgb · a · 8).
        sky_tex: texture_2d(float)
        // Ripple slopes (x in R, z in G, 0.5 = flat).
        detail_tex: texture_2d(float),
        // The planar mirror (planar_mirror.rs), on for the water the view
        // draws one for: its colour and depth take slots 12 and 13.
        ..mod.draw.PlanarMirror,
        vertex: fn() {
            let t = self.water_params.y
            let c = self.water_center
            let r = self.water_rect
            // Ring vertex around the centre, clamped into the box; or, for a
            // mesh-drawn surface (water_params.w = 1), the mesh's own world
            // position and height.
            let g = self.geom.pos_nx.xyz
            let mesh = self.water_params.w
            let xz = mix(clamp(c.xz + g.xz, r.xy, r.zw), g.xz, mesh)
            var base = mix(c.y, g.y, mesh)
            // Ring spacing at this vertex (metres), from the mesh.
            let spacing = max(self.geom.pos_nx.w, 0.05)
            var acc = self.swell(xz, t, spacing)
            var flow = vec4(0.0, 0.0, 0.0, 0.0)
            var pulse = vec2(0.0, 0.0)
            if self.sierra_ctl.x > 0.5 {
                // Sierra water: a river's stage and standing waves from its
                // field (else the level and a lake's current), then the
                // wakes and splashes.
                var stand = 0.0
                flow = vec4(self.sierra_current.xy, 0.0, base)
                if self.sierra_ctl.y > 0.5 {
                    let fa = self.sierra_raw(xz, 0.0)
                    let fd = self.sierra_derive(fa, self.sierra_raw(xz, 1.0))
                    stand = fd.w
                    base = fa.x + stand
                    flow = vec4(fd.xy + self.sierra_current.xy, fd.z, base)
                }
                let wake = self.sierra_pulses_at(xz, t, spacing)
                acc = acc + wake.xyz
                pulse = vec2(wake.w, stand)
            }
            self.v_flow = flow
            self.v_pulse = pulse
            let pos = vec3(xz.x, base + acc.x, xz.y)
            self.v_swell = vec4(acc.y, acc.z, acc.x * c.w, spacing)
            self.v_wp = pos
            self.world = self.draw_list.view_transform * vec4(pos.x, pos.y, pos.z, 1.0)
            let view_pos = self.draw_pass.camera_view * self.world
            self.v_fog = 1.0 - exp(0.0 - length(view_pos.xyz) * self.fog_density)
            self.vertex_pos = self.draw_pass.camera_projection * view_pos
        }

        // Project a direction in scene units. The pass already contains the
        // camera-relative origin, so translations must not affect the ray.
        water_ray: fn(dir: vec3) -> vec4 {
            let d = self.draw_list.view_transform * vec4(dir, 0.0)
            return self.draw_pass.camera_projection * (self.draw_pass.camera_view * d)
        }
        water_screen: fn(h: vec4) -> vec4 {
            return vec4(vec2(0.5, 0.5) + h.xy * vec2(0.5, -0.5) / h.w, h.z / h.w, 1.0 / h.w)
        }
        water_edge: fn(uv: vec2) -> float {
            let e = min(uv, vec2(1.0, 1.0) - uv)
            return smoothstep(0.0, 0.035, min(e.x, e.y))
        }

        // Screen position, device z and reciprocal w are linear together.
        // Stride in that space so a grazing ray can reach the far bank
        // without skipping the nearby hull. Only refine the first crossing.
        water_ssr: fn(clip: vec4, dir: vec4) -> vec4 {
            let miss = vec4(0.0, 0.0, 0.0, 0.0)
            if dir.w <= 0.001 || clip.w <= 0.0 { return miss }
            let start = self.water_screen(clip)
            let end = self.water_screen(clip + dir * 400.0)
            let span = end - start
            let pixels = length(span.xy * self.sierra_depth.size())
            if pixels < 1.0 { return miss }
            var prev = start
            for i in 0..20 {
                let t = (float(i) + 1.0) / 20.0
                let at = start + span * (t * (1.45 - 0.45 * t))
                if self.water_edge(at.xy) <= 0.0 { return miss }
                let z = self.sierra_depth.sample_nearest(at.xy, 0.0).x
                if z <= at.z && z < 1.0 {
                    var lo = prev
                    var hi = at
                    var raw = z
                    for j in 0..5 {
                        let mid = (lo + hi) * 0.5
                        let d = self.sierra_depth.sample_nearest(mid.xy, 0.0).x
                        if d <= mid.z && d < 1.0 { hi = mid; raw = d }
                        else { lo = mid }
                    }
                    // A foreground silhouette crosses z discontinuously.
                    // Measure penetration in metres, allowing one refined
                    // step plus a footprint that grows with distance.
                    if raw <= start.z || hi.w <= 0.0 { return miss }
                    let scene_z = self.water_projection.y / min(raw + self.water_projection.x, -0.000001)
                    let ray_z = 1.0 / hi.w
                    let gap = ray_z - scene_z
                    let thickness = 0.08 + 0.012 * scene_z + (ray_z - 1.0 / lo.w)
                    if gap > thickness { return miss }
                    let confidence = self.water_edge(hi.xy) * (1.0 - smoothstep(thickness * 0.45, thickness, gap))
                        * smoothstep(0.015, 0.12, scene_z - clip.w)
                    return vec4(self.sierra_opaque.sample_lod(hi.xy, 0.0).xyz, confidence)
                }
                prev = at
            }
            return miss
        }

        // An on-screen sky sample includes a host's painted sky. Off screen,
        // or behind geometry, use the same rotated HDR atlas as the PBR
        // lanes. Its alpha separates the key in shadow.
        water_environment: fn(d: vec3, dir: vec4, vis: float) -> vec3 {
            var sky = self.sun_sky * 2.0 + self.fog_color * 0.5
            if self.ibl_ctl.x > 0.5 {
                sky = self.mat_ibl_lane_sky_env_local(self.v_wp, d, self.ibl_ctl.w, vis)
            } else if self.lin_ctl.x > 0.5 {
                let u = atan2(d.z, d.x) * 0.15915494 + 0.5
                let s = self.sky_tex.sample_lod(vec2(u, 1.0 - clamp(d.y, 0.0, 1.0)), 0.0)
                sky = s.xyz * (s.w * 8.0)
            }
            if self.water_eye.w > 0.5 && dir.w > 0.001 {
                let uv = self.water_screen(dir).xy
                let edge = self.water_edge(uv)
                if edge > 0.0 && self.sierra_depth.sample_nearest(uv, 0.0).x >= 1.0 {
                    let disc = smoothstep(0.997, 0.9998, dot(d, self.light_dir))
                    sky = mix(sky, self.sierra_opaque.sample_lod(uv, 0.0).xyz, edge * (1.0 - disc))
                }
            }
            return sky
        }

        // The planar mirror's reflection along `r` (its alpha how much of
        // it the picture holds), when the view draws one for this water.
        // The surface normal is the half vector of the eye and `r`.
        water_mirror: fn(p: vec3, r: vec3) -> vec4 {
            if self.mirror_ctl.x < 0.5 { return vec4(0.0, 0.0, 0.0, 0.0) }
            let v = normalize(self.water_eye.xyz - p)
            let n = normalize(r + v)
            return self.mirror_sample(p, n, max(dot(n, v), 0.0), 0.0)
        }

        // Only local radiance still needs air extinction. Scene samples
        // have already crossed the air, so remove the common foreground
        // haze before weighting them and restore it once at the end. The
        // planar mirror comes first, the screen trace fills what its
        // picture does not hold, the environment the rest.
        water_surface: fn(rgb: vec3, alpha: float, reflectance: float, r: vec3, vis: float, through: vec3, bed: vec3, boost: float) -> vec4 {
            let p = self.v_wp
            let f = self.scene_fog(self.v_fog, p, self.fog_density)
            let d = normalize(vec3(r.x, max(r.y, 0.001), r.z))
            let dir = self.water_ray(d)
            let mirror = self.water_mirror(p, r)
            var hit = vec4(0.0, 0.0, 0.0, 0.0)
            if self.water_eye.w > 0.5 && mirror.w < 0.999 && reflectance > 0.01 && f < 0.995 {
                let clip = self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
                hit = self.water_ssr(clip, dir)
            }
            let cover = mirror.w + hit.w * (1.0 - mirror.w)
            if mirror.w > 0.0 {
                hit = vec4((mirror.xyz * mirror.w + hit.xyz * (hit.w * (1.0 - mirror.w))) / cover, cover)
            }
            var local = rgb
            if hit.w < 1.0 {
                local = local + self.water_environment(d, dir, vis) * (reflectance * (1.0 - hit.w))
            }
            let haze = self.air_fogged(vec3(0.0, 0.0, 0.0), f, p)
            let surface = self.air_fogged(local, f, p)
            let reflected = max(hit.xyz - haze, vec3(0.0, 0.0, 0.0)) * (hit.w * reflectance)
            if self.water_eye.w < 0.5 {
                return vec4(surface - haze * (1.0 - alpha) + reflected, alpha)
            }
            let bed_rgb = max(bed - haze, vec3(0.0, 0.0, 0.0)) * (1.0 + boost * vis)
            return vec4(surface + reflected + bed_rgb * through, 1.0)
        }

        // Sample only behind the water and below its local surface. A
        // grazing ray can otherwise pick up the dry bank across the river.
        bed_sample: fn(uv: vec2, clip: vec4, fallback: vec3) -> vec3 {
            let raw = self.sierra_depth.sample_nearest(uv, 0.0).x
            if raw <= clip.z / clip.w || raw >= 1.0 { return fallback }
            let h = self.water_unproject * vec4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, raw, 1.0)
            let offset = self.draw_pass.camera_inv * vec4(h.xyz, 0.0)
            if offset.y >= (self.v_wp.y - self.water_eye.y) * h.w { return fallback }
            return self.sierra_opaque.sample_lod(uv, 0.0).xyz
        }
        sierra_bed: fn(ray: vec3, path: float) -> vec3 {
            let clip = self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
            let screen = self.water_screen(clip).xy
            let base = self.sierra_opaque.sample_nearest(screen, 0.0).xyz
            let h = clip + self.water_ray(ray) * path
            if h.w <= 0.000001 { return base }
            let uv = self.water_screen(h).xy
            let edge = self.water_edge(uv)
            if edge <= 0.0 { return base }
            let delta = uv - screen
            let center = self.bed_sample(uv, clip, base)
            // Bound dispersion to a subpixel fringe and validate both
            // wavelengths independently at depth discontinuities.
            let shift = delta * (0.008 / max(1.0, length(delta * self.sierra_depth.size()) * 0.012))
            let red = self.bed_sample(uv - shift, clip, center)
            let blue = self.bed_sample(uv + shift, clip, center)
            // Fade the sample itself. Pulling the UV back across the view
            // at a grazing angle folds the bottom rows of the riverbed.
            return mix(base, vec3(red.x, center.y, blue.z), edge)
        }

        pixel: fn() {
            if self.sierra_ctl.x > 0.5 {
                return self.sierra_pixel()
            }
            let p = self.v_wp
            let t = self.water_params.y
            // Pixel footprint on the water: ripples fade before they alias.
            let foot = max(length(dFdx(p)), length(dFdy(p)))
            let tile = self.sea_foam.w
            let wind = self.sea_wind.xy
            let drift = wind * (t * self.sea_wind.z)
            // Three scales of the ripple map, rotated against each other so
            // no tile repeat lines up; each fades out before it aliases, the
            // largest last, so the far sea keeps a texture that never reads
            // as tiles.
            let s0 = self.detail_tex.sample_repeat(vec2(p.z, 0.0 - p.x) / (tile * 3.1) + drift / (tile * 6.0)).xy - vec2(0.5, 0.5)
            let s1 = self.detail_tex.sample_repeat(vec2(p.x, p.z) / tile + drift / tile).xy - vec2(0.5, 0.5)
            let q = vec2(p.x * 0.8 - p.z * 0.6, p.x * 0.6 + p.z * 0.8)
            let s2 = self.detail_tex.sample_repeat(q / (tile * 0.37) - vec2(drift.y, drift.x) / (tile * 0.3)).xy - vec2(0.5, 0.5)
            let near = clamp(1.5 - foot / (tile * 0.04), 0.0, 1.0)
            let rip = (s0 * clamp(1.5 - foot / (tile * 0.15), 0.0, 1.0) * 0.8 + (s1 * 0.6 + s2 * 0.35) * near) * self.sea_foam.z * 0.3
            // The swell's slope comes from the vertices (dense near the eye,
            // each wave faded where the rings stop resolving it): the pixel
            // stage evaluates no wave at all.
            let sw = self.v_swell.xy
            let n = normalize(vec3(0.0 - sw.x - rip.x, 1.0, 0.0 - sw.y - rip.y))
            let eye = self.water_eye.xyz
            let v = normalize(eye - p)
            let l = normalize(self.light_dir)
            let under = self.water_params.x
            // Water column below this pixel, and the light path through it.
            let bed = self.bed_at(p.xz)
            var depth = max(self.water_center.y - bed.x, 0.0)
            if self.water_eye.w > 0.5 && bed.y < 0.5 {
                // Indoor pools and canals can have a model for a floor.
                let clip = self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
                let raw = self.sierra_depth.sample_nearest(self.water_screen(clip).xy, 0.0).x
                if raw < 1.0 {
                    let dist = self.water_projection.y / min(raw + self.water_projection.x, -0.000001)
                    depth = max(0.0, (eye.y - p.y) * (dist / max(clip.w, 0.001) - 1.0))
                }
            }
            let clarity = max(self.sea_shallow.w, 0.1)
            let ambient = self.sun_sky + self.sun_ground * 0.5
            let vis = self.csm_vis_fast(p, vec3(0.0, 1.0, 0.0), max(l.y, 0.0))
            let lit = ambient + self.sun_color * (max(l.y, 0.0) * vis)
            if under > 0.5 {
                return self.water_below(n, v, lit)
            }
            let ndv = clamp(dot(n, v), 0.0, 1.0)
            let fr = 0.02 + 0.98 * pow(1.0 - ndv, 5.0)
            let r = n * (2.0 * dot(n, v)) - v
            // Refracted path down to the seabed (cos of the refracted angle).
            let ct = sqrt(1.0 - (1.0 - ndv * ndv) * 0.5625)
            let ray = n * (ndv * 0.75 - ct) - v * 0.75
            let path = depth / max(0.0 - ray.y, 0.25)
            let trans = exp(0.0 - path / clarity)
            // In-scatter: shallow tint near the bed, deep colour beyond, lit
            // by the sky and sun; wave backs glow with the sun behind them.
            let deepness = 1.0 - exp(0.0 - depth / (clarity * 1.5))
            let body = mix(self.sea_shallow.xyz, self.sea_deep.xyz, deepness) * lit
            let back = pow(max(dot(v, vec3(0.0 - l.x, 0.0, 0.0 - l.z)), 0.0), 4.0)
            let sss = self.sea_shallow.xyz * self.sun_color * (back * clamp(self.v_swell.z + 0.3, 0.0, 1.0) * 0.5)
            // Caustics on the seabed seen through the water: where the two
            // ripple layers agree, light focuses.
            let caus = pow(clamp(1.0 - length(s1 - s2) * 2.4, 0.0, 1.0), 5.0)
                * self.sea_deep.w * clamp(1.0 - depth / (clarity * 2.0), 0.0, 1.0) * step(0.01, depth)
            // Glint: a tight GGX lobe the bloom picks up.
            let h = normalize(l + v)
            let ndh = max(dot(n, h), 0.0)
            let a2 = 0.00032 + 0.00128 * (1.0 - near)
            let den = ndh * ndh * (a2 - 1.0) + 1.0
            let glint = self.sun_color * (a2 / max(den * den, 0.000001) * 0.25 * fr * max(dot(n, l), 0.0))
            // Foam: whitecaps on the highest, steepest crests, broken up by
            // the ripples; surf bands running up the shallows.
            let fn1 = s1.x + s2.y
            let crest = smoothstep(0.3, 0.8, self.v_swell.z * 0.8 + length(sw) * 3.0 + fn1 * 0.8) * self.sea_foam.x
            let shore = (1.0 - smoothstep(0.0, 1.4, depth)) * self.sea_foam.y
            let band = 0.5 + 0.5 * sin(depth * 5.0 - t * 1.3 + fn1 * 4.0)
            var foam = clamp(max(crest, shore * smoothstep(0.35, 0.85, band) + shore * 0.25 * step(depth, 0.25)), 0.0, 1.0)
            if self.foam_rect.w > 0.5 {
                let uv = (p.xz - self.foam_rect.xy) * self.foam_rect.z
                let edge = min(min(uv.x, uv.y), min(1.0 - uv.x, 1.0 - uv.y))
                let cover = smoothstep(0.0, 0.12, edge)
                // Keep bubbles finer than the transported field. Use the
                // same filtered ripples that bend the surface highlights.
                let f = self.foam_tex.sample_lod(uv, 0.0).xy
                let thick = max(f.x * self.sea_foam.x, f.y * self.sea_foam.y)
                let cells = abs(s1.x - s2.y) + abs(s0.y - s1.y)
                let lace = smoothstep(0.25, 0.66, cells + thick * 0.32)
                let froth = mix(0.58, 0.12 + lace * 1.08, near)
                let spray = max(crest * smoothstep(0.12, 0.74, self.v_swell.z), shore * shore * 0.64)
                foam = mix(foam, clamp(max(spray, thick) * froth, 0.0, 1.0), cover)
            }
            // Premultiplied. Where the scene behind absorbs through this
            // water itself (water_params.z: the clustered mixin's uw_*, over
            // a known seabed) the surface only reflects; elsewhere the
            // column hides what is behind it by 1 - transmittance.
            let opacity = (1.0 - trans) * (1.0 - self.water_params.z * bed.y)
            var rgb = (body * opacity + sss * vis) * (1.0 - fr) + glint * (vis * self.key_lobe_gain(0.0))
            var a = opacity * (1.0 - fr) + fr
            rgb = mix(rgb, lit * 0.9, foam)
            a = mix(a, 1.0, foam)
            // A glowing liquid: brightest in the ripple troughs (cooling
            // crust on the crests).
            rgb = rgb + self.sea_glow.xyz * (a * (0.35 + 1.3 * (1.0 - smoothstep(0.0 - 0.25, 0.1, fn1))))
            var background = vec3(0.0, 0.0, 0.0)
            if self.water_eye.w > 0.5 && a < 0.999 {
                background = self.sierra_bed(ray, path)
            }
            let through = vec3(1.0, 1.0, 1.0) * (1.0 - a)
            return self.water_surface(rgb, a, fr * (1.0 - foam), r, vis, through, background, caus * max(l.y, 0.0) * 1.5)
        }

        // Seen from below: inside Snell's window the world above shows
        // through (already drawn, fogged by the water), a bright rim at its
        // edge; outside it total internal reflection mirrors the deep water.
        water_below: fn(n: vec3, v: vec3, lit: vec3) -> vec4 {
            let ndv = abs(dot(n, v))
            let win = smoothstep(0.62, 0.7, ndv)
            let rim = (1.0 - abs(win * 2.0 - 1.0)) * 0.6
            let a = 1.0 - win * 0.8
            let rgb = self.sea_deep.xyz * (lit * (1.0 - win)) + self.fog_color * (win * 0.25 + rim)
            return vec4(mix(rgb, self.fog_color * a, self.scene_fog(self.v_fog, self.v_wp, self.fog_density)), a)
        }

        // Sierra water: flow-mapped river texture and wind ripples, exact
        // Fresnel with the polarising filter, three-band absorption and the
        // column's veil over the scene behind, two bed caustic networks (the
        // short band's fine one, the long band's broad one), light through
        // thin crests, the sun's glint, and whitewater on rapids, wakes and
        // the waterline. Seen from below it is the plain surface's.
        sierra_pixel: fn() -> vec4 {
            let p = self.v_wp
            let t = self.water_params.y
            let flow = self.v_flow
            let look = self.sierra_look
            let eye = self.water_eye.xyz
            let v = normalize(eye - p)
            let l = normalize(self.light_dir)
            let foot = max(length(dFdx(p)), length(dFdy(p)))
            // Read the same wet boundary as the CPU at each pixel. Far
            // ring vertices can be metres apart, spanning a whole bank.
            var wet = 1.0
            var depth = p.y - self.sierra_current.z
            if self.sierra_ctl.y > 0.5 {
                let field = self.sierra_raw(p.xz, 0.0)
                wet = smoothstep(0.02, 0.04, field.w)
                depth = p.y - field.x + field.w
            } else {
                let bed = self.bed_at(p.xz)
                if bed.y > 0.5 { depth = p.y - bed.x }
            }
            depth = clamp(depth, 0.0, 60.0)
            let speed = length(flow.xy)
            let rapid = flow.z
            // Flow-mapped river texture: two phases half a period apart,
            // each hidden as its distortion resets (1.65 cycles a second),
            // over a slow drift so no reset replays the same eddies.
            let rate = 1.65
            let jitter = 0.112 * sin(dot(p.xz, vec2(0.19, 0.09))) + 0.063 * sin(dot(p.xz, vec2(0.0 - 0.071, 0.17)))
            let ph = fract(t * rate + 0.365 + jitter)
            let phb = fract(ph + 0.5)
            let kb = smoothstep(0.0, 1.0, abs(2.0 * ph - 1.0))
            let wind = self.sea_wind.xy
            let drift = wind * 0.35
            let travel = (flow.xy - drift) / rate
            let origin = p.xz - drift * t
            let ua = origin - travel * (ph - 0.5)
            let ub = origin - travel * (phb - 0.5)
            let wa = mix(self.sierra_atlas.sample_repeat(ua * vec2(0.075, 0.105)), self.sierra_atlas.sample_repeat(ub * vec2(0.075, 0.105)), kb)
            let sw = mix(self.sierra_atlas.sample_repeat(ua * vec2(0.168, 0.081) + vec2(0.37, 0.11)), self.sierra_atlas.sample_repeat(ub * vec2(0.168, 0.081) + vec2(0.37, 0.11)), kb)
            let amt = 0.76 * smoothstep(0.22, 0.64, rapid) * smoothstep(0.03, 0.44, dot(travel, travel))
            let gain = 1.0 + amt * (0.861892 / sqrt(1.0 - 2.0 * kb * (1.0 - kb)) - 1.0)
            let river = ((wa.xy - vec2(0.5, 0.5)) * 0.61 + (sw.xy - vec2(0.5, 0.5)) * 0.46) * (gain * (0.036 + 0.76 * rapid))
            // Wind ripples: the spectrum's long and short bands drifting
            // downwind, a rotated capillary octave near the eye, all
            // shoaling into the shallows and calmed by whitewater.
            let shoal = (0.34 + 0.66 * smoothstep(0.05, 0.35, depth)) * (1.0 + 0.35 * (1.0 - smoothstep(0.35, 2.5, depth)))
            let long_band = self.sierra_ripple.sample_repeat((p.xz - wind * (t * 1.34)) / 26.4).xy - vec2(0.5, 0.5)
            let qs = p.xz + long_band * 0.36 - wind * (t * 0.61)
            let micro = self.sierra_ripple.sample_repeat(qs / 5.82).zw - vec2(0.5, 0.5)
            let qr = vec2(qs.x * 0.891 + qs.y * 0.454, qs.y * 0.891 - qs.x * 0.454) + vec2(t * 0.17, 0.0 - t * 0.29)
            let fine = self.sierra_ripple.sample_repeat(qr / 1.719).zw - vec2(0.5, 0.5)
            let near = clamp(1.5 - foot / 0.12, 0.0, 1.0)
            let short_band = (micro * 0.468 + fine * (0.262 * near)) * clamp(1.5 - foot / 0.5, 0.0, 1.0)
            let windslope = (long_band * 0.385 + short_band) * (look.y * shoal * (1.0 - 0.61 * rapid) / 2.2)
            // The slope of the stage and its standing waves.
            let ds = vec2(dFdx(flow.w), dFdy(flow.w))
            let dpx = dFdx(p.xz)
            let dpy = dFdy(p.xz)
            let det = dpx.x * dpy.y - dpx.y * dpy.x
            var stand = vec2(0.0, 0.0)
            if abs(det) > 0.00000001 {
                stand = vec2(ds.x * dpy.y - ds.y * dpx.y, dpx.x * ds.y - dpy.x * ds.x) / det
            }
            let slope = self.v_swell.xy + stand + river + windslope
            let n = normalize(vec3(0.0 - slope.x, 1.0, 0.0 - slope.y))
            let ndv = clamp(dot(n, v), 0.0, 1.0)
            // Exact dielectric Fresnel at n = 1.333 and the polarising
            // filter (sierra::reflectance, sierra::polar_alignment).
            let ct = sqrt(0.43722 + 0.56278 * ndv * ndv)
            let rs = (ndv - 1.333 * ct) / (ndv + 1.333 * ct)
            let rp = (ct - 1.333 * ndv) / (ct + 1.333 * ndv)
            var fr = 0.5 * (rs * rs + rp * rp)
            var glint_gain = 1.0
            if self.sierra_ctl.z > 0.5 {
                let an = vec3(0.0, 1.0, 0.0) - v * v.y
                let sd = cross(v, n)
                let al = dot(an, sd)
                let span2 = dot(an, an) * dot(sd, sd)
                var s2 = 0.5
                if span2 > 0.000000000001 { s2 = clamp(al * al / span2, 0.0, 1.0) }
                let unfiltered = fr
                fr = fr + (mix(rp * rp, rs * rs, s2) - fr) * 0.94
                glint_gain = fr / unfiltered
            }
            fr = fr * (0.43 + 0.57 * smoothstep(0.0, 0.13, depth))
            let r = n * (2.0 * dot(n, v)) - v
            // Under the surface: three-band absorption along the refracted
            // view to the bed and the refracted sun's path down to it
            // (sierra::lake_transmittance), and the veil of light the column
            // scatters back toward the eye.
            let ambient = self.sun_sky + self.sun_ground * 0.5
            let vis = self.csm_vis_fast(p, vec3(0.0, 1.0, 0.0), max(l.y, 0.0))
            let sunlit = max(l.y, 0.0) * vis
            let lit = ambient + self.sun_color * sunlit
            if self.water_params.x > 0.5 {
                return self.water_below(n, v, lit) * wet
            }
            let clarity = max(look.x, 0.05)
            let ray = n * (ndv / 1.333 - ct) - v / 1.333
            let path = depth / max(0.0 - ray.y, 0.25)
            let ls = max(l.y, 0.02)
            let down = depth / sqrt(0.43722 + 0.56278 * ls * ls)
            let loss = 0.22 * path + 0.03 * depth
            let tau = vec3(0.298, 0.058, 0.044) * (path + down) + vec3(loss, loss, loss)
            let trans = exp((vec3(0.0, 0.0, 0.0) - tau) / clarity)
            let veil = vec3(1.0, 1.0, 1.0) - exp(vec3(0.0 - 0.518, 0.0 - 0.278, 0.0 - 0.264) * (path / clarity))
            let sunward = clamp(0.66 + 1.74 * dot(n.xz, l.xz), 0.22, 1.21)
            let open = smoothstep(0.43, 1.96, depth)
            let green = vec3(0.0015, 0.0098, 0.0068) + vec3(0.009, 0.026, 0.017) * exp(0.0 - 0.88 * min(depth, 7.0))
            let basin = (vec3(0.0023, 0.0167, 0.0144) + vec3(0.003, 0.012, 0.008) * sunward) * open
            // The authored water tint colours suspended light. Keep the
            // bed's transmission independent of the scattering colour.
            let tint = self.sea_shallow.xyz * (0.065 + 0.056 * open)
            let source = (green + basin + tint) * lit * (2.4 * (0.91 + 0.18 * rapid))
            // The bed is the opaque scene behind, dimmed by the column and
            // by the radiance lost crossing the surface once deep enough.
            let factor = mix(1.0, 0.5257, smoothstep(0.015, 0.35, depth))
            let through = trans * (factor * (1.0 - fr))
            // Bed caustics: the receiver Jacobian of the refracted short
            // band — where the surface focuses the sun the bed lights up.
            let invcos = 0.7502 / sqrt(0.4372 + 0.5628 * ls * ls)
            let rr = l.xz * invcos
            let lens = 0.412 * max(look.y, 0.15) * min(depth, 1.63) * (1.0 - ls * invcos)
            let still = p.xz + ray.xz * path + rr * depth - wind * (t * 1.34)
            let mm = vec2(0.5, 0.5) - self.sierra_ripple.sample_repeat(still / 26.4).xy
            let qc = still + wind * (t * 0.73) + (mm + rr * dot(mm, rr)) * lens + mm * 0.16
            let span = 0.058 + 0.011 * min(2.0, depth)
            let dx0 = self.sierra_ripple.sample_repeat((qc - vec2(span, 0.0)) / 5.82).zw - self.sierra_ripple.sample_repeat((qc + vec2(span, 0.0)) / 5.82).zw
            let dz0 = self.sierra_ripple.sample_repeat((qc - vec2(0.0, span)) / 5.82).zw - self.sierra_ripple.sample_repeat((qc + vec2(0.0, span)) / 5.82).zw
            let power = 0.5 * lens / span
            let fa = dx0 * power + rr * (dot(dx0, rr) * power)
            let fb = dz0 * power + rr * (dot(dz0, rr) * power)
            let tr = fa.x + fb.y
            let jac = 1.0 - tr + fa.x * fb.y - fa.y * fb.x
            let strain = dot(fa, fa) + dot(fb, fb)
            let sig = 0.377 + 0.12 * lens
            let vv = sig * sig
            let opening = (1.0 + vv) / sqrt(jac * jac + vv * (2.0 - 2.0 * tr + strain + vv + 0.35 * strain))
            // The long band's own, broader network: the second caustic layer.
            let wide = span * 4.5
            let lx0 = self.sierra_ripple.sample_repeat((still - vec2(wide, 0.0)) / 26.4).xy - self.sierra_ripple.sample_repeat((still + vec2(wide, 0.0)) / 26.4).xy
            let lz0 = self.sierra_ripple.sample_repeat((still - vec2(0.0, wide)) / 26.4).xy - self.sierra_ripple.sample_repeat((still + vec2(0.0, wide)) / 26.4).xy
            let lpower = 0.5 * lens / wide
            let la = lx0 * lpower + rr * (dot(lx0, rr) * lpower)
            let lb = lz0 * lpower + rr * (dot(lz0, rr) * lpower)
            let ltr = la.x + lb.y
            let ljac = 1.0 - ltr + la.x * lb.y - la.y * lb.x
            let lstrain = dot(la, la) + dot(lb, lb)
            let lvv = vv * 2.2
            let lopening = (1.0 + lvv) / sqrt(ljac * ljac + lvv * (2.0 - 2.0 * ltr + lstrain + lvv + 0.35 * lstrain))
            let visible = smoothstep(0.023, 0.309, depth) * (1.0 - smoothstep(1.92, 4.78, depth)) * smoothstep(0.115, 0.77, ls) * (1.0 - smoothstep(0.1, 0.8, foot))
            let deep_visible = smoothstep(0.2, 0.9, depth) * (1.0 - smoothstep(3.5, 9.0, depth)) * smoothstep(0.115, 0.77, ls) * (1.0 - smoothstep(0.4, 3.0, foot))
            let caustic = (max(mix(1.0, opening, visible) - 1.0, 0.0) + 0.55 * max(mix(1.0, lopening, deep_visible) - 1.0, 0.0)) * look.w
            // Sunlight through thin crests, toward an eye facing the sun.
            let thin = clamp(0.25 + self.v_swell.z * 0.5 + self.v_pulse.y * 3.0 + rapid * 0.3, 0.0, 1.0)
            let crest = vec3(0.026, 0.212, 0.158) * lit * (thin * smoothstep(0.09, 0.96, 0.0 - dot(v, l)))
            // The sun's glint: GGX, rougher on rapids and far away.
            let h = normalize(l + v)
            let ndh = max(dot(n, h), 0.0)
            let ra = 0.007 + 0.011 * rapid + 0.023 * smoothstep(8.0, 50.0, length(eye - p))
            let aa = ra * ra + min(0.0034, foot * foot * 0.02)
            let fs = 0.0204 + 0.9796 * pow(1.0 - max(dot(h, v), 0.0), 5.0)
            let den = ndh * ndh * (aa - 1.0) + 1.0
            let dd = aa / (3.14159265 * den * den)
            let glint = self.sun_color * (min(25.0, dd * fs * 0.183 / max(0.19, ndv)) * smoothstep(0.001, 0.09, dot(n, l)) * smoothstep(0.0, 0.047, ndv))
            var rgb = (source * veil + crest * vis) * (1.0 - fr) + glint * (glint_gain * vis * self.key_lobe_gain(0.0))
            var a = 1.0 - dot(through, vec3(0.2126, 0.7152, 0.0722))
            // Whitewater: rapids and jets (turbulence × speed), the wakes'
            // and splashes' foam, swash at the waterline, broken into lace
            // by the flow-advected atlas.
            let lace = mix(self.sierra_atlas.sample_repeat(ua * 0.31).w, self.sierra_atlas.sample_repeat(ub * 0.31).w, kb)
            let grain = mix(self.sierra_atlas.sample_repeat(ua * 0.93 + vec2(0.5, 0.2)).z, self.sierra_atlas.sample_repeat(ub * 0.93 + vec2(0.5, 0.2)).z, kb)
            // Jets entrain air at speed. The slower pillow and recirculating
            // wake by a rock retain it even near a stagnation point.
            let jet = smoothstep(0.064, 0.26, rapid) * smoothstep(1.7, 3.8, speed)
            let boil = smoothstep(0.13, 0.48, rapid) * smoothstep(0.0, 1.25, speed)
            let birth = max(jet, boil)
            let swash = (1.0 - smoothstep(0.0, 0.34, depth)) * step(0.001, depth) * (0.24 + 0.64 * rapid)
            // Compress overlapping packets before breaking them into foam.
            // Otherwise a group of hulls paints a solid white rectangle.
            let amount = max(max(birth, swash) * look.z, self.v_pulse.x)
            let cover = amount / (0.75 + amount)
            let froth = (wa.z + sw.z - 1.0) * (1.0 - smoothstep(0.08, 0.65, foot))
            let islands = 0.92 * cover + 0.63 * froth
                + 0.53 * (0.46 - lace) * (1.0 - smoothstep(0.025, 0.15, foot))
                + 0.44 * (grain - 0.5) * (1.0 - smoothstep(0.01, 0.06, foot))
            let bubbles = mix(self.sierra_atlas.sample_repeat(ua * 1.7).w, self.sierra_atlas.sample_repeat(ub * 1.7).w, kb)
            let pores = (0.5 - bubbles) * (1.0 - smoothstep(0.004, 0.045, foot))
            let dens = smoothstep(0.10, 0.67, islands + pores * 0.5) * smoothstep(0.04, 0.32, cover)
            let spume = lit * mix(vec3(0.141, 0.182, 0.209), vec3(0.966, 1.04, 1.02), clamp(0.7 + 0.3 * grain + pores * 0.24, 0.0, 1.0))
            rgb = mix(rgb, spume, dens)
            a = mix(a, 1.0, dens)
            var bed = vec3(0.0, 0.0, 0.0)
            if self.water_eye.w > 0.5 && a < 0.999 {
                bed = self.sierra_bed(ray, path)
            }
            return self.water_surface(rgb, a, fr * (1.0 - dens), r, vis, through * (1.0 - dens), bed, caustic) * wet
        }

        fragment: fn() {
            let colour = self.pixel()
            // Dry field cells must leave depth untouched as well. Clip
            // after shading so the derivatives stay in uniform control flow.
            if self.sierra_ctl.y > 0.5 && colour.w <= 0.0 { discard() }
            self.fb0 = depth_clip(self.world, colour, self.depth_clip)
        }
    }
}
