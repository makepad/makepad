//! Height fog: reduced-resolution march -> temporal resolve -> HDR fog apply.
//!
//! The march and resolve render the view scaled evenly down to the tier's
//! pixel budget (`TierBudget::fog_march_pixels`, at most half its side), so
//! a dense display costs no more than a plain one.
//! The march spends its steps quadratically in depth (the near metres, where
//! shafts are sharpest, get most of them), scatters the sun through a
//! two-lobe phase with a multiple-scattering term, the sky by how open the
//! point is (the GI field's open share, the medium above it), and lamps: the
//! flagged volumetric ones always, and on tiers that allow it every lamp of
//! the clustered table near the sample (flashes included). Where the table
//! lists every lamp wherever it reaches, a step finds the flagged lamps in
//! its own cluster's list, so it evaluates only those whose bounds hold it
//! (a spot's only inside its cone). The resolve
//! clamps the reprojected history to the current neighbourhood before it
//! blends, so a turn or a flash leaves no trail.
//! The resolve writes fog and endpoint depth to separate RGBA16F attachments,
//! ping-ponged together. The apply is the composite's depth-aware bilinear
//! upsample, before bloom, metering and tone mapping. No pass samples its own
//! output.
//! The sun samples the CSM atlas; a local lamp the clustered shadow atlas,
//! one comparison per step.
//! Targets/draws are lazy and released on disable. Steady-state CPU work is
//! fixed uniform writes plus selecting eight lights from the existing frame list;
//! no per-frame collections or payload allocations.

use makepad_draw::*;
use makepad_scene::VolumeFog;
use crate::ssr::{DrawSsrFogApply, SsrApply, SSR_APPLY_TEXTURES};

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw

    mod.draw.VolumeFogCamera = {
        u_world_from_clip: uniform(mat4x4f(1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0))
        u_eye: uniform(vec4(0.0, 0.0, 0.0, 1.0))
        u_axis: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        u_ref: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // density, height, falloff, max distance
        u_medium: uniform(vec4(0.0, 0.0, 0.0, 80.0))
        // Hardware depth -> clip z: (1, 0) on every backend, GL included (one 0..w clip z).
        u_depth_map: uniform(vec2(1.0, 0.0))

        unproject: fn(uv: vec2f, raw: float) -> vec3f {
            let h = self.u_world_from_clip * vec4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, raw * self.u_depth_map.x + self.u_depth_map.y, 1.0)
            var w = max(abs(h.w), 0.0000001)
            if h.w < 0.0 { w = 0.0 - w }
            return h.xyz / w
        }
        ray_origin: fn(uv: vec2f) -> vec3f {
            if self.u_eye.w > 0.5 { return self.u_eye.xyz }
            return self.unproject(uv, 0.0)
        }
        ray_dir: fn(uv: vec2f) -> vec3f {
            let ray = self.unproject(uv, 0.75) - self.unproject(uv, 0.25)
            return ray / max(length(ray), 0.000001)
        }
        // A zero depth is also treated as background; neither background
        // representation is ever divided by or unprojected at infinity.
        background: fn(raw: float) -> float {
            if raw <= 0.0 || raw >= 0.99999 { return 1.0 }
            return 0.0
        }
        march_distance: fn(uv: vec2f, raw: float) -> float {
            if self.background(raw) > 0.5 { return self.u_medium.w }
            return min(length(self.unproject(uv, raw) - self.ray_origin(uv)), self.u_medium.w)
        }
        fog_scene_depth: fn(p: vec3f, eye: vec4f, axis: vec4f, reference: vec4f) -> float {
            if eye.w > 0.5 { return length(p - eye.xyz) }
            return max(dot(reference.xyz - p, axis.xyz), 0.0)
        }
    }

    mod.draw.DrawVolumeFogMarch = mod.std.set_type_default() do #(DrawVolumeFogMarch::script_shader(vm)){
        ..mod.draw.DrawQuad,
        ..mod.draw.VolumeFogCamera,
        ..mod.draw.SunCascades,
        color_format: @Rgba16F
        depth_clip: 0.0
        alpha_blend: false
        depth_tex: texture_2d(float)
        csm_map: texture_depth(float)
        light_dir: uniform(vec3(0.0, 1.0, 0.0))
        sun_color: uniform(vec3(0.0, 0.0, 0.0))
        sun_sky: uniform(vec3(0.0, 0.0, 0.0))
        u_albedo: uniform(vec3(1.0, 1.0, 1.0))
        // g, sun gain, frame index, local count
        u_scatter: uniform(vec4(0.6, 1.0, 0.0, 0.0))
        // The look (FogLook): backward lobe weight and g, multiple
        // scattering gain and length (m).
        u_phase: uniform(vec4(0.28, -0.22, 0.5, 8.0))
        // Depth curve, sky in-scatter, wisp swing (0 off).
        u_shape: uniform(vec4(0.75, 0.18, 0.0, 0.0))
        // Per wisp octave: lattice cell (m) and period (cells, along x and z).
        u_wisp_cells: uniform(vec4(13.333333, 768.0, 4.5, 512.0))
        // Per wisp octave: how far the wind has carried it (x, z), m.
        u_wisp_drift: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // Clustered lamps: on, most per step, least source strength, core (m).
        u_cluster_fog: uniform(vec4(0.0, 6.0, 0.4, 0.25))
        // 1 when the cluster scan finds the flagged lamps (their slots then
        // scatter none): every slot is a table lamp and no cluster dropped one.
        u_cluster_slots: uniform(0.0)
        march_steps: uniform(24.0)
        // The fewest steps a march takes however short it is.
        march_floor: uniform(8.0)
        frag: fragment_position()
        u_local_pos0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_color0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_dir0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_pos1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_color1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_dir1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_pos2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_color2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_dir2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_pos3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_color3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_dir3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_pos4: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_color4: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_dir4: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_pos5: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_color5: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_dir5: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_pos6: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_color6: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_dir6: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_pos7: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_color7: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_local_dir7: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        cluster_data: texture_2d(float),
        ..mod.draw.ClusterTable,
        ..mod.draw.ClusterCells,
        ..mod.draw.LocalShadowSampling,
        ..mod.draw.FastGiSampling,
        // Each slot's shadow record, -1 for none.
        u_shadow_ids0: uniform(vec4(-1.0, -1.0, -1.0, -1.0))
        u_shadow_ids1: uniform(vec4(-1.0, -1.0, -1.0, -1.0))
        // Each slot's lamp in the clustered table, -1 for none: the
        // clustered lamps leave those to their slots.
        u_light_ids0: uniform(vec4(-1.0, -1.0, -1.0, -1.0))
        u_light_ids1: uniform(vec4(-1.0, -1.0, -1.0, -1.0))
        // The light cookie atlas (cookies.rs), after every slot above: the
        // sun's cookie and the water's caustics streak the shafts, a lamp's
        // gobo its beam.
        cookie_atlas: texture_2d(float),
        ..mod.draw.SceneCookies,

        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(self.geom.pos.x * 2.0 - 1.0, 1.0 - self.geom.pos.y * 2.0, 0.0, 1.0)
        }
        local_pos: fn(i: float) -> vec4f {
            if i < 0.5 { return self.u_local_pos0 }
            if i < 1.5 { return self.u_local_pos1 }
            if i < 2.5 { return self.u_local_pos2 }
            if i < 3.5 { return self.u_local_pos3 }
            if i < 4.5 { return self.u_local_pos4 }
            if i < 5.5 { return self.u_local_pos5 }
            if i < 6.5 { return self.u_local_pos6 }
            return self.u_local_pos7
        }
        shadow_id: fn(i: float) -> float {
            if i < 0.5 { return self.u_shadow_ids0.x }
            if i < 1.5 { return self.u_shadow_ids0.y }
            if i < 2.5 { return self.u_shadow_ids0.z }
            if i < 3.5 { return self.u_shadow_ids0.w }
            if i < 4.5 { return self.u_shadow_ids1.x }
            if i < 5.5 { return self.u_shadow_ids1.y }
            if i < 6.5 { return self.u_shadow_ids1.z }
            return self.u_shadow_ids1.w
        }
        light_id: fn(i: float) -> float {
            if i < 0.5 { return self.u_light_ids0.x }
            if i < 1.5 { return self.u_light_ids0.y }
            if i < 2.5 { return self.u_light_ids0.z }
            if i < 3.5 { return self.u_light_ids0.w }
            if i < 4.5 { return self.u_light_ids1.x }
            if i < 5.5 { return self.u_light_ids1.y }
            if i < 6.5 { return self.u_light_ids1.z }
            return self.u_light_ids1.w
        }
        // Table lamp `index`'s gobo at p (white for none, or no table lamp).
        lamp_cookie: fn(index: float, p: vec3, pos: vec4, color: vec4, direction: vec4) -> vec3 {
            if index < -0.5 { return vec3(1.0, 1.0, 1.0) }
            return self.cookie_lamp(index, p, pos, color, direction)
        }
        local_color: fn(i: float) -> vec4f {
            if i < 0.5 { return self.u_local_color0 }
            if i < 1.5 { return self.u_local_color1 }
            if i < 2.5 { return self.u_local_color2 }
            if i < 3.5 { return self.u_local_color3 }
            if i < 4.5 { return self.u_local_color4 }
            if i < 5.5 { return self.u_local_color5 }
            if i < 6.5 { return self.u_local_color6 }
            return self.u_local_color7
        }
        local_dir: fn(i: float) -> vec4f {
            if i < 0.5 { return self.u_local_dir0 }
            if i < 1.5 { return self.u_local_dir1 }
            if i < 2.5 { return self.u_local_dir2 }
            if i < 3.5 { return self.u_local_dir3 }
            if i < 4.5 { return self.u_local_dir4 }
            if i < 5.5 { return self.u_local_dir5 }
            if i < 6.5 { return self.u_local_dir6 }
            return self.u_local_dir7
        }

        // One Henyey-Greenstein lobe, per steradian.
        hg: fn(cosine: float, g: float) -> float {
            let den = max(1.0 + g * g - 2.0 * g * clamp(cosine, -1.0, 1.0), 0.01)
            let r = inverseSqrt(den)
            return (1.0 - g * g) * 0.07957747 * r * r * r
        }
        // The medium's own lobe at its anisotropy plus a weak backward one;
        // the weights sum to one, so the pair still integrates to one
        // (FogLook::phase is its CPU twin).
        phase: fn(cosine: float) -> float {
            let back = self.u_phase.x
            return (1.0 - back) * self.hg(cosine, clamp(self.u_scatter.x, 0.0, 0.9)) + back * self.hg(cosine, self.u_phase.y)
        }
        // The depth fraction `u` of the steps reaches along a march of
        // `distance`: u_shape.x of the curve quadratic, so the near metres,
        // where shafts are sharpest, get most of the steps
        // (FogLook::march_depth is its CPU twin).
        march_depth: fn(u: float, distance: float) -> float {
            return distance * u * (1.0 - self.u_shape.x + self.u_shape.x * u)
        }
        // The steps a march of `distance` takes: march_steps across the
        // whole fog distance, fewer as a nearer surface ends it, never under
        // march_floor (FogLook::march_count is its CPU twin).
        march_count: fn(distance: float) -> float {
            let share = sqrt(clamp(distance / max(self.u_medium.w, 0.001), 0.0, 1.0))
            return clamp(ceil(self.march_steps * share), self.march_floor, self.march_steps)
        }
        // A lattice point to 0..1: a hash without sine, as mod.shared's.
        wisp_hash: fn(c: vec3) -> float {
            var h = fract(c * 0.1031)
            let k = dot(h, vec3(h.y, h.z, h.x) + vec3(33.33, 33.33, 33.33))
            h = h + vec3(k, k, k)
            return fract((h.x + h.y) * h.z)
        }
        // Value noise in 0..1 on the unit lattice, repeating every `period`
        // cells along x and z (the wind's scroll wraps there).
        wisp_noise: fn(q: vec3, period: float) -> float {
            let i = floor(q)
            let f = q - i
            let s = f * f * (vec3(3.0, 3.0, 3.0) - f * 2.0)
            // Wrap each axis once for the whole cell, including negative cells.
            let x0 = i.x - floor(i.x / period) * period
            let z0 = i.z - floor(i.z / period) * period
            let x1 = x0 + 1.0 - step(period, x0 + 1.0) * period
            let z1 = z0 + 1.0 - step(period, z0 + 1.0) * period
            let a = mix(self.wisp_hash(vec3(x0, i.y, z0)), self.wisp_hash(vec3(x1, i.y, z0)), s.x)
            let b = mix(self.wisp_hash(vec3(x0, i.y + 1.0, z0)), self.wisp_hash(vec3(x1, i.y + 1.0, z0)), s.x)
            let c = mix(self.wisp_hash(vec3(x0, i.y, z1)), self.wisp_hash(vec3(x1, i.y, z1)), s.x)
            let d = mix(self.wisp_hash(vec3(x0, i.y + 1.0, z1)), self.wisp_hash(vec3(x1, i.y + 1.0, z1)), s.x)
            return mix(mix(a, b, s.y), mix(c, d, s.y), s.z)
        }
        // The density's drifting wisps at p: two octaves carried by the
        // world's wind, mean one, within 1 -+ u_shape.z / 2.
        wisps: fn(p: vec3) -> float {
            var n = 0.0
            for octave in 0..2 {
                let k = float(octave)
                let cells = mix(self.u_wisp_cells.xy, self.u_wisp_cells.zw, k)
                let drift = mix(self.u_wisp_drift.xy, self.u_wisp_drift.zw, k)
                let q = (p - vec3(drift.x, 0.0, drift.y)) / cells.x + vec3(0.0, k * 7.31, 0.0)
                n = n + self.wisp_noise(q, cells.y) * (0.6666667 - k * 0.3333333)
            }
            return 1.0 + self.u_shape.z * (n - 0.5)
        }
        // The GI field's open share looking up (how much sky reaches) at
        // three points of the march, placed with its jitter; 1 with GI off.
        sky_open: fn(origin: vec3, ray: vec3, distance: float, jitter: float) -> vec3 {
            var open = vec3(1.0, 1.0, 1.0)
            if self.gi_on <= 0.0 { return open }
            for k in 0..3 {
                let kf = float(k)
                let p = origin + ray * self.march_depth((kf + jitter) / 3.0, distance)
                let share = clamp(self.gi_gather_split(p, vec3(0.0, 1.0, 0.0), 0.0).w, 0.0, 1.0)
                let pick = vec3(1.0 - step(0.5, kf), step(0.5, kf) - step(1.5, kf), step(1.5, kf))
                open = mix(open, vec3(share, share, share), pick)
            }
            return open
        }
        // sky_open's share at step fraction u, linear between its points.
        open_at: fn(open: vec3, u: float, jitter: float) -> float {
            let x = u * 3.0 - jitter
            if x <= 1.0 { return mix(open.x, open.y, clamp(x, 0.0, 1.0)) }
            return mix(open.y, open.z, clamp(x - 1.0, 0.0, 1.0))
        }
        // The medium's optical depth from its base height up to y
        // (negative below the base).
        medium_column: fn(y: float) -> float {
            let above = max(y - self.u_medium.y, 0.0)
            let x = above * self.u_medium.z
            // (1 - e^-x) / x, by its series near zero.
            var slope = 1.0 - x * 0.5 + x * x * 0.1666667
            if x > 0.05 { slope = (1.0 - exp(0.0 - x)) / x }
            return self.u_medium.x * (min(y - self.u_medium.y, 0.0) + above * slope)
        }
        // The sky's share left at height y by the medium between it and
        // the viewer's height: a conservative medium's diffuse transmission
        // (two-stream, 1 / (1 + 3/4 (1 - g) tau)); 1 at and above the viewer.
        column_open: fn(y: float, eye_column: float) -> float {
            let tau = max(eye_column - self.medium_column(y), 0.0)
            return 1.0 / (1.0 + 0.75 * (1.0 - clamp(self.u_scatter.x, 0.0, 0.9)) * tau)
        }
        // A lamp's in-scatter at p toward the eye from its three table
        // texels (the lit lanes' decode; a rectangle or tube by its centre
        // proxy), shadow record `id` (-1 none) and table lamp `index`'s gobo
        // (-1 none), its falloff held at the core radius so a step beside
        // the bulb cannot flare. A step the lamp leaves dark reads neither
        // its shadow nor its gobo.
        lamp: fn(pos: vec4, color: vec4, direction: vec4, p: vec3, ray: vec3, id: float, index: float) -> vec3 {
            let delta = pos.xyz - p
            let reach2 = dot(delta, delta)
            if reach2 >= pos.w * pos.w { return vec3(0.0, 0.0, 0.0) }
            let reach = sqrt(reach2)
            let toward = delta / max(reach, 0.0001)
            // A spot (either cone mode cluster_falloff reads) is dark at or
            // past its outer cosine: its cone term is zero there.
            if (direction.w >= 0.0 || (direction.w < -2.5 && direction.w > -4.5)) && dot(direction.xyz, toward) >= 0.0 - color.w {
                return vec3(0.0, 0.0, 0.0)
            }
            let distance = max(reach, self.u_cluster_fog.w)
            var falloff = 0.0
            if direction.w < -4.5 && color.w > 3.5 {
                falloff = self.cluster_emitter_proxy(pos, color, direction, distance, toward)
            } else {
                falloff = self.cluster_falloff(pos, color, direction, distance, toward)
            }
            if falloff <= 0.0 { return vec3(0.0, 0.0, 0.0) }
            var seen = 1.0
            if self.local_shadow_on > 0.5 && id >= 0.0 { seen = self.local_shadow_point(id, p, pos.xyz, pos.w) }
            if seen <= 0.0 { return vec3(0.0, 0.0, 0.0) }
            return color.xyz * (falloff * seen * self.phase(dot(ray, toward))) * self.lamp_cookie(index, p, pos, color, direction)
        }
        // 1 when table lamp `index` scatters through its own slot.
        in_slot: fn(index: float) -> float {
            let a = abs(self.u_light_ids0 - vec4(index, index, index, index))
            let b = abs(self.u_light_ids1 - vec4(index, index, index, index))
            return step(min(min(min(a.x, a.y), min(a.z, a.w)), min(min(b.x, b.y), min(b.z, b.w))), 0.5)
        }
        // The clustered table's lamps at p (flashes included), its
        // cluster's list in order: the flagged ones when the scan carries
        // them (u_cluster_slots), and at most u_cluster_fog.y others, weak
        // fills (source below u_cluster_fog.z) skipped.
        cluster_glow: fn(p: vec3, ray: vec3) -> vec3 {
            var light = vec3(0.0, 0.0, 0.0)
            if self.u_cluster_fog.x < 0.5 { return light }
            let header = self.cluster_header(p)
            var taken = 0.0
            var i = 0.0
            // Four light indices per texel: fetched once per four lights.
            var packed = vec4(0.0, 0.0, 0.0, 0.0)
            while i < min(header.y, 64.0) {
                // A flagged lamp may still follow while the scan carries them.
                if taken >= self.u_cluster_fog.y && self.u_cluster_slots < 0.5 { break }
                let address = header.x + i
                let lane = address - floor(address * 0.25) * 4.0
                if i < 0.5 || lane < 0.5 {
                    packed = self.cluster_fetch(self.cluster_tex.z + floor(address * 0.25))
                }
                var index = packed.x
                if lane > 0.5 { index = packed.y }
                if lane > 1.5 { index = packed.z }
                if lane > 2.5 { index = packed.w }
                i = i + 1.0
                let slot = self.in_slot(index)
                var take = 0.0
                if slot > 0.5 { take = self.u_cluster_slots } else if taken < self.u_cluster_fog.y { take = 1.0 }
                if take > 0.5 {
                    let at = self.cluster_z.w + index * 3.0
                    let pos = self.cluster_fetch(at)
                    let delta = pos.xyz - p
                    if dot(delta, delta) < pos.w * pos.w {
                        let color = self.cluster_fetch(at + 1.0)
                        if slot > 0.5 || max(color.x, max(color.y, color.z)) >= self.u_cluster_fog.z {
                            if slot < 0.5 { taken = taken + 1.0 }
                            let direction = self.cluster_fetch(at + 2.0)
                            light = light + self.lamp(pos, color, direction, p, ray, index, index)
                        }
                    }
                }
            }
            return light
        }
        // Hardware 2x2 PCF at the medium point, with no surface-normal
        // offset (there is no surface). Outside the cascades is lit.
        sun_visibility: fn(p: vec3f) -> float {
            if self.csm_p.x < 0.5 { return 1.0 }
            for c in 0..4 {
                let ci = float(c)
                let q = self.csm_proj(ci, p)
                if self.csm_inside(q, 0.99) > 0.5 {
                    let z = q.z * self.csm_pick(self.csm_da, ci) + self.csm_pick(self.csm_db, ci)
                    return self.csm_tap(q.x * 0.5 + 0.5, 0.5 - q.y * 0.5, ci, z)
                }
            }
            return 1.0
        }
        // The clustered lamps and the flagged volumetric ones: through the
        // cluster scan when it carries them, else their u_scatter.w slots.
        local_light: fn(p: vec3f, ray: vec3f) -> vec3f {
            var light = self.cluster_glow(p, ray)
            if self.u_scatter.w > 0.0 {
                for i in 0..8 {
                    let k = float(i)
                    if k < self.u_scatter.w {
                        let pos = self.local_pos(k)
                        let color = self.local_color(k)
                        let direction = self.local_dir(k)
                        light = light + self.lamp(pos, color, direction, p, ray, self.shadow_id(k), self.light_id(k))
                    }
                }
            }
            return light
        }
        pixel: fn() -> vec4f {
            let uv = self.pos
            let raw = self.depth_tex.sample_nearest(uv).x
            let origin = self.ray_origin(uv)
            let ray = self.ray_dir(uv)
            let distance = self.march_distance(uv, raw)
            let steps = self.march_count(distance)
            let jitter = fract(52.9829189 * fract(dot(floor(self.frag.xy) + self.u_scatter.z * vec2(5.588238, 5.588238), vec2(0.06711056, 0.00583715))))
            let sun_dir = self.light_dir / max(length(self.light_dir), 0.000001)
            let phase = self.phase(dot(ray, sun_dir))
            let open = self.sky_open(origin, ray, distance, jitter)
            let eye_column = self.medium_column(origin.y)
            let spread = max(self.u_phase.w, 0.001)
            var trans = 1.0
            var scatter = vec3(0.0, 0.0, 0.0)
            // The sunlit share of the medium over the last `spread` metres;
            // negative before the first step.
            var lit = -1.0
            for i in 0..24 {
                let k = float(i)
                if k >= steps || trans <= 0.0 {break}
                // The step's span, and its sample at the jittered point inside it.
                let t0 = self.march_depth(k / steps, distance)
                let span = self.march_depth((k + 1.0) / steps, distance) - t0
                let u = (k + jitter) / steps
                let p = origin + ray * self.march_depth(u, distance)
                var extinction = self.u_medium.x
                // Uniform density needs no height arithmetic: even an
                // extreme finite height cannot produce infinity * zero.
                if self.u_medium.z > 0.0 {
                    extinction = extinction * exp(clamp(0.0 - max(p.y - self.u_medium.y, 0.0) * self.u_medium.z, -80.0, 0.0))
                }
                if self.u_shape.z > 0.0 { extinction = extinction * self.wisps(p) }
                let attenuation = exp(clamp(0.0 - extinction * span, -80.0, 0.0))
                // The sky reaches the medium as far as it is open: neither a
                // roof (the GI field) nor the medium above it hides it.
                var sky = self.u_shape.y * self.open_at(open, u, jitter)
                if p.y < origin.y { sky = sky * self.column_open(p.y, eye_column) }
                var illumination = self.sun_sky * sky + self.local_light(p, ray)
                if self.u_scatter.y > 0.0 {
                    let vis = self.sun_visibility(p)
                    if lit < 0.0 { lit = vis } else { lit = mix(lit, vis, 1.0 - exp(0.0 - span / spread)) }
                    // Light scattered more than once: isotropic, in
                    // proportion to the optical depth around the point and
                    // its sunlit share, so shadowed medium inside a dense
                    // lit shaft keeps a glow and a dark room gets none.
                    let multiple = self.u_phase.z * 0.0795775 * lit * (1.0 - exp(0.0 - extinction * spread))
                    // The sun's cookie and the water's caustics pattern the
                    // single scattering; the multiple glow stays even.
                    let tint = self.cookie_sun(p, vec3(0.0, 1.0, 0.0))
                    illumination = illumination + self.sun_color * (tint * (vis * phase) + vec3(multiple, multiple, multiple)) * self.u_scatter.y
                }
                // Exact constant-extinction integral of extinction * light
                // over the step, attenuated by all the preceding steps.
                scatter = scatter + self.u_albedo * illumination * (trans * (1.0 - attenuation))
                trans = trans * attenuation
            }
            return vec4(clamp(scatter, vec3(0.0, 0.0, 0.0), vec3(60000.0, 60000.0, 60000.0)), clamp(trans, 0.0, 1.0))
        }
        fragment: fn() { self.fb0 = self.pixel() }
    }

    mod.draw.DrawVolumeFogResolve = mod.std.set_type_default() do #(DrawVolumeFogResolve::script_shader(vm)){
        ..mod.draw.DrawQuad,
        ..mod.draw.VolumeFogCamera,
        color_format: @Rgba16F
        depth_clip: 0.0
        alpha_blend: false
        fb1: fragment_output(1, vec4f)
        march_tex: texture_2d(float)
        history_tex: texture_2d(float)
        history_depth: texture_2d(float)
        depth_tex: texture_2d(float)
        u_previous_clip: uniform(mat4x4f(1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0))
        u_previous_eye: uniform(vec4(0.0, 0.0, 0.0, 1.0))
        u_previous_axis: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        u_previous_ref: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        u_history: uniform(0.0)
        // History kept where its depth agrees, where it does not, and the
        // clamp's half width in neighbourhood standard deviations (FogLook).
        u_resolve: uniform(vec3(0.88, 0.35, 1.25))
        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(self.geom.pos.x * 2.0 - 1.0, 1.0 - self.geom.pos.y * 2.0, 0.0, 1.0)
        }
        // The history clamped into this frame's 3x3 march neighbourhood
        // (the march and this target share one grid): its mean -+
        // u_resolve.z standard deviations, inside its range. A turn or a
        // flash then cannot leave a trail of fog the march no longer sees.
        clamp_history: fn(history: vec4) -> vec4 {
            let texel = vec2(1.0, 1.0) / self.march_tex.size()
            var m1 = vec4(0.0, 0.0, 0.0, 0.0)
            var m2 = vec4(0.0, 0.0, 0.0, 0.0)
            var lo = vec4(1000000.0, 1000000.0, 1000000.0, 1000000.0)
            var hi = vec4(-1000000.0, -1000000.0, -1000000.0, -1000000.0)
            for i in 0..9 {
                let y = floor(float(i) / 3.0)
                let x = float(i) - y * 3.0
                let s = self.march_tex.sample_nearest(self.pos + (vec2(x, y) - vec2(1.0, 1.0)) * texel)
                m1 = m1 + s
                m2 = m2 + s * s
                lo = min(lo, s)
                hi = max(hi, s)
            }
            let mean = m1 * 0.11111111
            let sigma = sqrt(max(m2 * 0.11111111 - mean * mean, vec4(0.0, 0.0, 0.0, 0.0)))
            return clamp(history, max(mean - sigma * self.u_resolve.z, lo), min(mean + sigma * self.u_resolve.z, hi))
        }
        fragment: fn() {
            let raw = self.depth_tex.sample_nearest(self.pos).x
            let p = self.ray_origin(self.pos) + self.ray_dir(self.pos) * self.march_distance(self.pos, raw)
            let depth = self.fog_scene_depth(p, self.u_eye, self.u_axis, self.u_ref)
            let background = self.background(raw)
            self.fb1 = vec4(depth, background, 0.0, 1.0)
            var value = self.march_tex.sample_nearest(self.pos)
            let old = self.u_previous_clip * vec4(p.x, p.y, p.z, 1.0)
            if self.u_history > 0.0 && old.w > 0.000001 {
                let uv = vec2(old.x / old.w * 0.5 + 0.5, 0.5 - old.y / old.w * 0.5)
                if uv.x >= 0.0 && uv.x <= 1.0 && uv.y >= 0.0 && uv.y <= 1.0 {
                    let previous = self.history_depth.sample_nearest(uv)
                    let expected = self.fog_scene_depth(p, self.u_previous_eye, self.u_previous_axis, self.u_previous_ref)
                    // History that saw another surface (a disocclusion)
                    // keeps less weight; the clamp bounds it either way.
                    var keep = self.u_resolve.y
                    if abs(previous.y - background) < 0.5 && abs(previous.x - expected) <= max(expected, 0.001) * 0.1 {
                        keep = self.u_resolve.x
                    }
                    // Nearest history keeps the fog and its depth from
                    // the same texel on a disocclusion edge.
                    value = mix(value, self.clamp_history(self.history_tex.sample_nearest(uv)), keep * self.u_history)
                }
            }
            self.fb0 = value
        }
    }

    mod.draw.DrawVolumeFogApply = mod.std.set_type_default() do #(DrawVolumeFogApply::script_shader(vm)){
        ..mod.draw.DrawQuad,
        ..mod.draw.VolumeFogCamera,
        color_format: @Rgba16F
        depth_clip: 0.0
        alpha_blend: false
        scene_tex: texture_2d(float)
        fog_tex: texture_2d(float)
        fog_depth: texture_2d(float)
        depth_tex: texture_2d(float)
        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(self.geom.pos.x * 2.0 - 1.0, 1.0 - self.geom.pos.y * 2.0, 0.0, 1.0)
        }
        fog_apply: fn(scene: vec4f, raw: float) -> vec4f {
            // Perspective history stores radial depth, already the march length.
            var depth = self.march_distance(self.pos, raw)
            if self.u_eye.w < 0.5 {
                let p = self.ray_origin(self.pos) + self.ray_dir(self.pos) * depth
                depth = self.fog_scene_depth(p, self.u_eye, self.u_axis, self.u_ref)
            }
            let background = self.background(raw)
            let size = self.fog_tex.size()
            let pixel = self.pos * size - vec2(0.5, 0.5)
            let base = floor(pixel)
            let f = fract(pixel)
            var sum = vec4(0.0, 0.0, 0.0, 0.0)
            var weight = 0.0
            var closest = vec4(0.0, 0.0, 0.0, 1.0)
            var nearest_depth = depth
            var best = 1000000000.0
            for i in 0..4 {
                let y = floor(float(i) * 0.5)
                let x = float(i) - y * 2.0
                let uv = (clamp(base + vec2(x, y), vec2(0.0, 0.0), size - vec2(1.0, 1.0)) + vec2(0.5, 0.5)) / size
                let d = self.fog_depth.sample_nearest(uv)
                let fog = self.fog_tex.sample_nearest(uv)
                let gap = abs(d.x - depth) / max(depth, 0.001) + abs(d.y - background)
                if gap < best { best = gap; closest = fog; nearest_depth = d.x }
                let spatial = mix(1.0 - f.x, f.x, x) * mix(1.0 - f.y, f.y, y)
                let w = spatial * exp(clamp(0.0 - gap * 100.0, -80.0, 0.0))
                sum = sum + fog * w
                weight = weight + w
            }
            var fog = closest
            if weight > 0.000001 { fog = sum / weight }
            else if nearest_depth > depth {
                // A thin foreground edge can miss every march sample. Shorten
                // the closest ray's optical depth and its integrated scatter.
                let fraction = depth / max(nearest_depth, 0.001)
                let trans = pow(clamp(closest.w, 0.000001, 1.0), fraction)
                var scale = fraction
                if closest.w < 0.999 { scale = (1.0 - trans) / (1.0 - closest.w) }
                fog = vec4(closest.xyz * scale, trans)
            }
            return vec4(scene.xyz * fog.w + fog.xyz, scene.w)
        }
        pixel: fn() -> vec4f {
            return self.fog_apply(self.scene_tex.sample(self.pos), self.depth_tex.sample_nearest(self.pos).x)
        }
        fragment: fn() { self.fb0 = self.pixel() }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawVolumeFogMarch { #[deref] pub draw_super: DrawQuad }
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawVolumeFogResolve { #[deref] pub draw_super: DrawQuad }
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawVolumeFogApply { #[deref] pub draw_super: DrawQuad }

/// CPU camera state carried with the history, in absolute world coordinates.
#[derive(Clone, Copy, PartialEq)]
pub struct VolumeFogCamera {
    pub general: crate::SsaoGeneral,
    pub eye: [f32; 4],
    pub axis: [f32; 4],
    pub reference: [f32; 4],
}
impl VolumeFogCamera {
    pub fn from_clip(clip: Mat4f) -> Self {
        let general = crate::SsaoGeneral::from_clip(clip);
        let terms = general.terms();
        Self { general, eye: terms.eye, axis: terms.axis, reference: terms.reference }
    }
    pub(crate) fn bind(&self, cx: &Cx, dv: &mut DrawVars) {
        // A sampled depth is clip z/w: one 0..w clip-z convention on every backend (platform/script/tests/clip_z.rs), GL included.
        let depth_map = [1.0f32, 0.0];
        dv.set_uniform(cx, live_id!(u_world_from_clip), &self.general.world_from_clip);
        dv.set_uniform(cx, live_id!(u_eye), &self.eye);
        dv.set_uniform(cx, live_id!(u_axis), &self.axis);
        dv.set_uniform(cx, live_id!(u_ref), &self.reference);
        dv.set_uniform(cx, live_id!(u_depth_map), &depth_map);
    }
}

/// Pure per-frame uniform computation; committing happens only after recording.
#[derive(Default)]
pub struct VolumeFogHistory { previous: Option<VolumeFogCamera>, frame: u32 }
pub struct VolumeFogUniforms {
    pub fog: VolumeFog,
    pub camera: VolumeFogCamera,
    pub previous: VolumeFogCamera,
    pub history: bool,
    pub frame: u32,
}
impl VolumeFogUniforms {
    pub fn active(&self) -> bool { self.fog.active() }
    fn bind(&self, cx: &Cx, dv: &mut DrawVars) {
        self.camera.bind(cx, dv);
        let f = self.fog;
        dv.set_uniform(cx, live_id!(u_medium), &[f.density, f.height, f.falloff, f.max_distance]);
    }
}
impl VolumeFogHistory {
    pub fn uniforms(&self, fog: VolumeFog, camera: VolumeFogCamera) -> VolumeFogUniforms {
        VolumeFogUniforms { fog: fog.sanitized(), camera, previous: self.previous.unwrap_or(camera), history: self.previous.is_some(), frame: self.frame }
    }
    pub fn commit(&mut self, uniforms: &VolumeFogUniforms) {
        if uniforms.active() {
            self.previous = Some(uniforms.camera);
            self.frame = self.frame.wrapping_add(1);
        } else { *self = Self::default(); }
    }
}

/// The march's and resolve's look: the knobs a look-development pass on a
/// real GPU tunes, bound as uniforms every frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FogLook {
    /// The share of the depth curve that is quadratic (0: even steps): the
    /// near metres get more of the steps at the same count.
    pub march_curve: f32,
    /// The share of the tier's steps the shortest march keeps: a march takes
    /// the steps across the whole fog distance and fewer as a nearer surface
    /// ends it (by the square root of its share of that distance).
    pub short_march: f32,
    /// The backward phase lobe's weight and g, beside the medium's own lobe.
    pub back_lobe: f32,
    pub back_g: f32,
    /// Light scattered more than once: its gain over the isotropic phase,
    /// and the length (m) its optical depth and sunlit share are taken over.
    pub multiple_gain: f32,
    pub multiple_length: f32,
    /// Sky in-scatter per unit of the sun's sky colour where the sky is open.
    pub sky: f32,
    /// The wisps' density swing (1 -+ half of it), on tiers with wisps.
    pub wisps: f32,
    /// Clustered lamps evaluated per step, the least source strength (the
    /// colour's largest channel) one needs, and the distance (m) a lamp's
    /// falloff is held at inside it.
    pub cluster_lights: f32,
    pub cluster_min_strength: f32,
    pub lamp_core: f32,
    /// History weight where its depth agrees, where it does not, and the
    /// neighbourhood clamp's half width in standard deviations.
    pub history: f32,
    pub history_disoccluded: f32,
    pub history_sigma: f32,
}

pub(crate) const FOG_LOOK: FogLook = FogLook {
    march_curve: 0.75,
    short_march: 0.34,
    back_lobe: 0.28,
    back_g: -0.22,
    multiple_gain: 0.5,
    multiple_length: 8.0,
    sky: 0.18,
    wisps: 0.36,
    cluster_lights: 6.0,
    cluster_min_strength: 0.4,
    lamp_core: 0.25,
    history: 0.88,
    history_disoccluded: 0.35,
    history_sigma: 1.25,
};

/// The wisps' octaves: the world wind layer each rides and how many of
/// its lattice cells span one of that layer's cells. An integer split keeps
/// the lattice period a whole number of cells, so the wind's wrapped scroll
/// never shows.
const WISP_OCTAVES: [(usize, f32); 2] = [(0, 3.0), (1, 2.0)];

/// Per octave, (lattice cell in m, period in cells) and the wind's drift
/// (x, z) in m, from the wind clock's scroll (`WindClock::scroll`).
fn wisp_lattice(scroll: [f32; 4]) -> ([f32; 4], [f32; 4]) {
    use makepad_scene::wind::{WIND_CELLS, WIND_LAYERS};
    let (mut cells, mut drift) = ([0.0; 4], [0.0; 4]);
    for (k, (layer, split)) in WISP_OCTAVES.into_iter().enumerate() {
        let size = WIND_LAYERS[layer].0;
        cells[k * 2] = size / split;
        cells[k * 2 + 1] = WIND_CELLS * split;
        drift[k * 2] = scroll[layer * 2] * size;
        drift[k * 2 + 1] = scroll[layer * 2 + 1] * size;
    }
    (cells, drift)
}

/// A flagged lamp's slot: its table texels (`clustered::light_texels`), its
/// shadow record and, when the list is the clustered table's, its index there.
#[derive(Clone, Copy, Default)]
struct FogLight { texels: [f32; 12], shadow: Option<u32>, table: Option<u32> }

struct Stage { pass: DrawPass, list: DrawList }
impl Stage {
    fn new(cx: &mut Cx, name: &str, time: Option<f32>) -> Self {
        Self { pass: crate::renderer::new_scene_pass(cx, name, time), list: DrawList::new(cx) }
    }
    fn record(&mut self, cx: &mut Cx2d, size: DVec2, targets: &[&Texture], draw: &mut DrawQuad, reads: Option<DrawPassId>) {
        self.pass.set_size(cx, size);
        self.pass.clear_color_textures(cx.cx);
        for target in targets {
            self.pass.add_color_texture(cx.cx, target, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)));
        }
        self.pass.clear_depth_texture(cx.cx);
        cx.begin_pass(&self.pass, Some(1.0));
        self.pass.set_size(cx, size);
        self.list.begin_always(cx);
        if let Some(pass) = reads { cx.read_pass_id(pass); }
        cx.begin_root_turtle(cx.current_pass_size(), Layout::flow_overlay());
        draw.draw_abs(cx, Rect { pos: dvec2(0.0, 0.0), size });
        cx.end_pass_sized_turtle();
        self.list.end(cx);
        cx.end_pass(&self.pass);
    }
}

struct Resources {
    march: Stage, resolve: Stage, apply: Stage,
    raw: Texture, fog: [Texture; 2], depth: [Texture; 2], applied: Texture,
    draw_march: Box<DrawVolumeFogMarch>,
    draw_resolve: Box<DrawVolumeFogResolve>,
    draw_apply: Box<DrawVolumeFogApply>,
    draw_merged: Box<DrawSsrFogApply>,
}

/// The self-contained pass chain. `ensure` is called only for enabled HDR frames.
#[derive(Default)]
pub struct VolumeFogPass {
    scene_time: Option<f32>,
    resources: Option<Resources>,
    history: VolumeFogHistory,
    size: DVec2,
    march: DVec2,
    flip: usize,
    output_valid: bool,
    lights: [FogLight; 8],
    light_count: usize,
    overflow_logged: bool,
    /// The shadow atlas the march reads this frame.
    pub(crate) shadow_atlas: Option<DrawPassId>,
    /// How much of the history the lamps' shadows leave valid, and which
    /// lamps are shadowed (an assignment change drops the history).
    shadow_history: f32,
    shadow_set: u64,
    recorded_shadow_set: u64,
}

impl VolumeFogPass {
    pub(crate) fn set_scene_time(&mut self, cx: &mut Cx, time: Option<f32>) {
        self.scene_time = time;
        if let Some(r) = &self.resources {
            for stage in [&r.march, &r.resolve, &r.apply] { stage.pass.set_own_time(cx, time); }
        }
    }

    pub fn ensure(&mut self, cx: &mut Cx) -> bool {
        if self.resources.is_some() { return true; }
        let Some((march, resolve, apply, merged)) = cx.try_with_vm(|vm| (
            Box::new(DrawVolumeFogMarch::script_new_with_default(vm)),
            Box::new(DrawVolumeFogResolve::script_new_with_default(vm)),
            Box::new(DrawVolumeFogApply::script_new_with_default(vm)),
            Box::new(DrawSsrFogApply::script_new_with_default(vm)),
        )) else { return false; };
        let target = |cx: &mut Cx| Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true });
        self.resources = Some(Resources {
            march: Stage::new(cx, "volume fog march", self.scene_time), resolve: Stage::new(cx, "volume fog resolve", self.scene_time), apply: Stage::new(cx, "volume fog apply", self.scene_time),
            raw: target(cx), fog: [target(cx), target(cx)], depth: [target(cx), target(cx)], applied: target(cx),
            draw_march: march, draw_resolve: resolve, draw_apply: apply, draw_merged: merged,
        });
        true
    }

    pub fn reset_history(&mut self) { self.history = VolumeFogHistory::default(); self.output_valid = false; }

    /// Withdraw before releasing: disabled passes must never repaint retained targets.
    pub fn disable(&mut self, cx: &mut Cx) {
        if self.resources.is_none() { return; }
        if let Some(r) = &self.resources {
            for s in [&r.march, &r.resolve, &r.apply] {
                s.pass.clear_color_textures(cx);
                s.pass.withdraw(cx);
            }
        }
        *self = Self { scene_time: self.scene_time, ..Self::default() };
    }

    pub fn begin_frame(&mut self) { self.output_valid = false; }

    pub fn output(&self) -> Option<&Texture> {
        self.resources.as_ref().filter(|_| self.output_valid).map(|r| &r.fog[self.flip])
    }
    pub fn applied(&self) -> Option<&Texture> {
        self.resources.as_ref().filter(|_| self.output_valid).map(|r| &r.applied)
    }
    pub fn march_draw_vars(&mut self) -> Option<&mut DrawVars> {
        self.resources.as_mut().map(|r| &mut r.draw_march.draw_super.draw_vars)
    }

    /// Select the closest eight flagged lights without a per-frame allocation.
    /// `table`: `lights` is the clustered table's list (the clustered lamps
    /// then skip these). `shadow(i)` is None for a lamp without a shadow
    /// record, else the share of the history its shadow leaves valid.
    pub fn set_lights(&mut self, lights: &[crate::lightmap::LmLight], eye: Vec3f, table: bool, shadow: impl Fn(usize) -> Option<f32>) {
        self.light_count = 0;
        let mut weights = [None; 8];
        let mut distances = [f32::INFINITY; 8];
        let mut count = 0;
        // Enumerated before the filter: the index is the shadow record's.
        for (index, l) in lights.iter().enumerate().filter(|(_, l)| l.volumetric && l.radius > 0.0) {
            let distance = (l.pos - eye).length();
            if !distance.is_finite() || !l.radius.is_finite() || !l.dir.x.is_finite() || !l.dir.y.is_finite() || !l.dir.z.is_finite() { continue; }
            count += 1;
            let Some(slot) = distances.iter().position(|&d| distance < d) else { continue; };
            for i in (slot + 1..8).rev() { distances[i] = distances[i - 1]; self.lights[i] = self.lights[i - 1]; weights[i] = weights[i - 1]; }
            distances[slot] = distance;
            weights[slot] = shadow(index);
            let mut texels = crate::clustered::light_texels(l);
            for v in &mut texels[4..7] { *v = if v.is_finite() { v.clamp(0.0, 60000.0) } else { 0.0 }; }
            self.lights[slot] = FogLight {
                texels,
                shadow: weights[slot].map(|_| index as u32),
                table: table.then_some(index as u32),
            };
            self.light_count = (self.light_count + 1).min(8);
        }
        self.shadow_history = weights.iter().flatten().copied().fold(1.0, f32::min);
        // Order-independent: nearest-first reordering is not a new set.
        self.shadow_set = self.lights[..self.light_count].iter().filter_map(|l| l.shadow)
            .fold(0u64, |set, i| set.wrapping_add((i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)));
        if count > 8 && !self.overflow_logged {
            log!("volume fog: more than eight volumetric lights; nearest eight scatter, remaining lights still illuminate surfaces");
            self.overflow_logged = true;
        }
    }

    /// Record all three passes; caller parents its scene producer under the
    /// returned march pass. `frame` matrices and lighting describe that scene.
    pub fn run(&mut self, cx: &mut Cx2d, frame: VolumeFogFrame<'_>) -> Option<DrawPassId> {
        let scene = frame.scene;
        let apply = self.record(cx, frame)?;
        self.apply(cx, &apply, scene, None);
        Some(apply.first)
    }

    pub(crate) fn record(&mut self, cx: &mut Cx2d, frame: VolumeFogFrame<'_>) -> Option<FogApply> {
        if !frame.fog.active() { self.disable(cx.cx); return None; }
        if !self.ensure(cx.cx) { return None; }
        let (width, height) = Cx::pass_pixel_size(frame.size, cx.current_dpi_factor());
        let pixels = dvec2(width.max(1) as f64, height.max(1) as f64);
        let march = march_size(pixels, frame.march_pixels);
        if self.size != pixels || self.march != march { self.reset_history(); self.size = pixels; self.march = march; }
        if self.shadow_set != self.recorded_shadow_set { self.reset_history(); self.recorded_shadow_set = self.shadow_set; }
        let uniforms = self.history.uniforms(frame.fog, frame.camera);
        let previous = self.flip;
        self.flip ^= 1;
        let r = self.resources.as_mut().unwrap();
        r.march.pass.set_pass_parent(cx.cx, r.resolve.pass.draw_pass_id());
        r.resolve.pass.set_pass_parent(cx.cx, r.apply.pass.draw_pass_id());
        r.apply.pass.set_pass_parent(cx.cx, frame.parent);
        for dv in [&mut r.draw_march.draw_super.draw_vars, &mut r.draw_resolve.draw_super.draw_vars] {
            uniforms.bind(cx.cx, dv);
        }
        let dv = &mut r.draw_march.draw_super.draw_vars;
        dv.set_texture(0, frame.depth);
        let v3 = |v: Vec3f| [v.x, v.y, v.z];
        dv.set_uniform(cx.cx, live_id!(light_dir), &v3(frame.sun.dir));
        dv.set_uniform(cx.cx, live_id!(sun_color), &v3(frame.sun.color));
        dv.set_uniform(cx.cx, live_id!(sun_sky), &v3(frame.sun.sky));
        dv.set_uniform(cx.cx, live_id!(u_albedo), &uniforms.fog.color);
        // The cluster scan carries the flagged lamps when each is a table lamp
        // the table lists wherever it reaches; their slots then scatter none.
        let carried = frame.table_lamps && self.light_count > 0 && self.lights[..self.light_count].iter().all(|l| l.table.is_some());
        let slots = if carried { 0.0 } else { self.light_count as f32 };
        dv.set_uniform(cx.cx, live_id!(u_scatter), &[uniforms.fog.anisotropy, uniforms.fog.shafts, (uniforms.frame % 4096) as f32, slots]);
        let look = FOG_LOOK;
        dv.set_uniform(cx.cx, live_id!(u_phase), &[look.back_lobe, look.back_g, look.multiple_gain, look.multiple_length]);
        dv.set_uniform(cx.cx, live_id!(u_shape), &[look.march_curve, look.sky, if frame.wisps { look.wisps } else { 0.0 }, 0.0]);
        let (cells, drift) = wisp_lattice(frame.wind_scroll);
        dv.set_uniform(cx.cx, live_id!(u_wisp_cells), &cells);
        dv.set_uniform(cx.cx, live_id!(u_wisp_drift), &drift);
        let (scan, others) = (frame.clustered_lamps || carried, if frame.clustered_lamps { look.cluster_lights } else { 0.0 });
        dv.set_uniform(cx.cx, live_id!(u_cluster_fog), &[if scan { 1.0 } else { 0.0 }, others, look.cluster_min_strength, look.lamp_core]);
        dv.set_uniform(cx.cx, live_id!(u_cluster_slots), &[if carried { 1.0 } else { 0.0 }]);
        let steps = frame.steps.clamp(1.0, 24.0);
        dv.set_uniform(cx.cx, live_id!(march_steps), &[steps]);
        dv.set_uniform(cx.cx, live_id!(march_floor), &[look.march_floor(steps)]);
        for (i, (pos, color, dir)) in [
            (live_id!(u_local_pos0), live_id!(u_local_color0), live_id!(u_local_dir0)),
            (live_id!(u_local_pos1), live_id!(u_local_color1), live_id!(u_local_dir1)),
            (live_id!(u_local_pos2), live_id!(u_local_color2), live_id!(u_local_dir2)),
            (live_id!(u_local_pos3), live_id!(u_local_color3), live_id!(u_local_dir3)),
            (live_id!(u_local_pos4), live_id!(u_local_color4), live_id!(u_local_dir4)),
            (live_id!(u_local_pos5), live_id!(u_local_color5), live_id!(u_local_dir5)),
            (live_id!(u_local_pos6), live_id!(u_local_color6), live_id!(u_local_dir6)),
            (live_id!(u_local_pos7), live_id!(u_local_color7), live_id!(u_local_dir7)),
        ].into_iter().enumerate() {
            let texels = &self.lights[i].texels;
            dv.set_uniform(cx.cx, pos, &texels[..4]);
            dv.set_uniform(cx.cx, color, &texels[4..8]);
            dv.set_uniform(cx.cx, dir, &texels[8..]);
        }
        let (mut ids, mut entries) = ([-1.0f32; 8], [-1.0f32; 8]);
        for ((id, entry), light) in ids.iter_mut().zip(&mut entries).zip(&self.lights[..self.light_count]) {
            if let Some(record) = light.shadow { *id = record as f32; }
            if let Some(index) = light.table { *entry = index as f32; }
        }
        dv.set_uniform(cx.cx, live_id!(u_shadow_ids0), &ids[..4]);
        dv.set_uniform(cx.cx, live_id!(u_shadow_ids1), &ids[4..]);
        dv.set_uniform(cx.cx, live_id!(u_light_ids0), &entries[..4]);
        dv.set_uniform(cx.cx, live_id!(u_light_ids1), &entries[4..]);
        r.march.record(cx, march, &[&r.raw], &mut r.draw_march.draw_super, self.shadow_atlas);
        let dv = &mut r.draw_resolve.draw_super.draw_vars;
        dv.set_texture(0, &r.raw);
        dv.set_texture(1, &r.fog[previous]);
        dv.set_texture(2, &r.depth[previous]);
        dv.set_texture(3, frame.depth);
        dv.set_uniform(cx.cx, live_id!(u_previous_clip), &uniforms.previous.general.clip_from_world);
        dv.set_uniform(cx.cx, live_id!(u_previous_eye), &uniforms.previous.eye);
        dv.set_uniform(cx.cx, live_id!(u_previous_axis), &uniforms.previous.axis);
        dv.set_uniform(cx.cx, live_id!(u_previous_ref), &uniforms.previous.reference);
        dv.set_uniform(cx.cx, live_id!(u_history), &[if uniforms.history { self.shadow_history } else { 0.0 }]);
        dv.set_uniform(cx.cx, live_id!(u_resolve), &[look.history, look.history_disoccluded, look.history_sigma]);
        r.resolve.record(cx, march, &[&r.fog[self.flip], &r.depth[self.flip]], &mut r.draw_resolve.draw_super, None);
        Some(FogApply { first: r.march.pass.draw_pass_id(), pixels, depth: frame.depth.clone(), uniforms })
    }

    pub(crate) fn apply(&mut self, cx: &mut Cx2d, fog: &FogApply, scene: &Texture, ssr: Option<&SsrApply>) {
        let r = self.resources.as_mut().unwrap();
        if let Some(ssr) = ssr {
            let draw = &mut r.draw_merged.draw_super;
            fog.uniforms.bind(cx.cx, &mut draw.draw_vars);
            ssr.bind(cx.cx, &mut draw.draw_vars);
            draw.draw_vars.set_texture(SSR_APPLY_TEXTURES, &r.fog[self.flip]);
            draw.draw_vars.set_texture(SSR_APPLY_TEXTURES + 1, &r.depth[self.flip]);
            r.apply.record(cx, fog.pixels, &[&r.applied, &ssr.target], draw, None);
            // The draw list owns these bindings. Fog can outlive the SSR targets.
            draw.draw_vars.texture_slots[..SSR_APPLY_TEXTURES].fill(None);
        } else {
            let draw = &mut r.draw_apply.draw_super;
            fog.uniforms.bind(cx.cx, &mut draw.draw_vars);
            draw.draw_vars.set_texture(0, scene);
            draw.draw_vars.set_texture(1, &r.fog[self.flip]);
            draw.draw_vars.set_texture(2, &r.depth[self.flip]);
            draw.draw_vars.set_texture(3, &fog.depth);
            r.apply.record(cx, fog.pixels, &[&r.applied], draw, None);
        }
        self.history.commit(&fog.uniforms);
        self.output_valid = true;
    }

    pub fn parent_apply(&self, cx: &mut Cx, parent: DrawPassId) {
        if let Some(r) = &self.resources { r.apply.pass.set_pass_parent(cx, parent); }
    }
}

/// The march and resolve target for a view of `pixels`: scaled evenly down
/// to at most `budget` pixels, and never above half the view's side.
fn march_size(pixels: DVec2, budget: f32) -> DVec2 {
    let scale = if budget > 0.0 { (budget as f64 / (pixels.x * pixels.y)).sqrt().min(0.5) } else { 0.5 };
    dvec2((pixels.x * scale).floor().max(1.0), (pixels.y * scale).floor().max(1.0))
}

pub(crate) struct FogApply {
    pub first: DrawPassId, pub pixels: DVec2, pub depth: Texture, pub uniforms: VolumeFogUniforms,
}

pub struct VolumeFogFrame<'a> {
    pub fog: VolumeFog,
    /// the march's steps per pixel, 1 to 24
    pub steps: f32,
    /// The most pixels the march renders (`TierBudget::fog_march_pixels`).
    pub march_pixels: f32,
    /// The clustered table's lamps scatter too (the tier allows it and the
    /// march's cluster bindings hold a table), not only the flagged ones.
    pub clustered_lamps: bool,
    /// The bound table lists every lamp in each cluster it reaches, out to
    /// the fog's far end (`Clustered::lists_every_lamp_to`): the march finds
    /// flagged table lamps through it.
    pub table_lamps: bool,
    /// The density drifts in wisps (`TierBudget::volumetric_wisps`).
    pub wisps: bool,
    /// The world wind's scroll (`WindClock::scroll`) the wisps ride.
    pub wind_scroll: [f32; 4],
    pub camera: VolumeFogCamera,
    pub sun: crate::SunLight,
    pub depth: &'a Texture,
    pub scene: &'a Texture,
    pub size: DVec2,
    pub parent: DrawPassId,
}

impl FogLook {
    /// The fewest of `steps` a march takes, however short.
    fn march_floor(&self, steps: f32) -> f32 {
        (steps * self.short_march).ceil().clamp(1.0, steps)
    }
}

#[cfg(test)]
impl FogLook {
    /// The march's `march_depth` as a share of the march distance.
    fn march_depth(&self, u: f32) -> f32 {
        u * (1.0 - self.march_curve + self.march_curve * u)
    }
    /// The march's `march_count` for a march of `distance` through a fog
    /// `max_distance` deep.
    fn march_count(&self, steps: f32, distance: f32, max_distance: f32) -> f32 {
        let share = (distance / max_distance.max(0.001)).clamp(0.0, 1.0).sqrt();
        (steps * share).ceil().clamp(self.march_floor(steps), steps)
    }
    /// The march's `phase` for a medium of anisotropy `g`, per steradian.
    fn phase(&self, cosine: f32, g: f32) -> f32 {
        let hg = |g: f32| {
            let den = (1.0 + g * g - 2.0 * g * cosine.clamp(-1.0, 1.0)).max(0.01);
            (1.0 - g * g) / (4.0 * std::f32::consts::PI * den * den.sqrt())
        };
        (1.0 - self.back_lobe) * hg(g.clamp(0.0, 0.9)) + self.back_lobe * hg(self.back_g)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fog_lamps_keep_their_shadow_records_through_filtering_and_sorting() {
        let lamp = |x: f32, volumetric: bool| crate::lightmap::LmLight {
            volumetric,
            ..crate::lightmap::LmLight::omni(vec3f(x, 0.0, 0.0), vec3f(1.0, 1.0, 1.0), 4.0)
        };
        // A surface-only lamp first, then nine volumetric ones far to near.
        let mut lights = vec![lamp(0.0, false)];
        lights.extend((0..9).map(|i| lamp(9.0 - i as f32, true)));
        let mut pass = VolumeFogPass::default();
        pass.set_lights(&lights, Vec3f::default(), true, |i| (i != 9).then_some(if i == 8 { 0.65 } else { 1.0 }));
        assert_eq!(pass.light_count, 8);
        let records: Vec<_> = pass.lights.iter().map(|light| light.shadow).collect();
        assert_eq!(records, [None, Some(8), Some(7), Some(6), Some(5), Some(4), Some(3), Some(2)]);
        let entries: Vec<_> = pass.lights.iter().map(|light| light.table).collect();
        assert_eq!(entries, [9, 8, 7, 6, 5, 4, 3, 2].map(Some), "every slot names its table lamp, shadowed or not");
        assert_eq!(pass.lights[0].texels, crate::clustered::light_texels(&lights[9]), "a slot holds the lamp's table texels");
        assert_eq!(pass.shadow_history, 0.65);
        let set = pass.shadow_set;
        pass.set_lights(&lights, vec3f(10.0, 0.0, 0.0), true, |i| (i != 9).then_some(1.0));
        assert_ne!(pass.shadow_set, set, "the farthest lamp enters the set");
        pass.set_lights(&lights, Vec3f::default(), false, |_| None);
        assert_eq!((pass.shadow_set, pass.shadow_history), (0, 1.0));
        assert!(pass.lights.iter().all(|light| light.table.is_none()), "a list that is not the table names no table lamps");
    }

    #[test]
    fn the_march_fits_the_tier_budget_at_most_half_the_view() {
        use crate::quality_tier::GraphicsTier;
        let view = dvec2(1920.0, 1080.0);
        assert_eq!(march_size(view, GraphicsTier::High.budget().fog_march_pixels), dvec2(480.0, 270.0));
        assert_eq!(march_size(view, GraphicsTier::Ultra.budget().fog_march_pixels), dvec2(640.0, 360.0));
        // A dense laptop view scales evenly down to the budget.
        let dense = march_size(dvec2(2848.0, 1656.0), 300_000.0);
        assert!(dense.x * dense.y <= 300_000.0 && dense.x * dense.y > 290_000.0, "{dense:?}");
        assert!((dense.x / dense.y - 2848.0 / 1656.0).abs() < 0.01, "evenly scaled: {dense:?}");
        // A view whose half fits the budget keeps half its side, as does one without a budget.
        assert_eq!(march_size(dvec2(1280.0, 720.0), 300_000.0), dvec2(640.0, 360.0));
        assert_eq!(march_size(dvec2(800.0, 600.0), 0.0), dvec2(400.0, 300.0));
        assert_eq!(march_size(dvec2(1.0, 1.0), 300_000.0), dvec2(1.0, 1.0));
    }

    #[test]
    fn a_shorter_march_takes_fewer_steps_down_to_its_floor() {
        let look = FOG_LOOK;
        assert_eq!(look.march_count(24.0, 76.0, 76.0), 24.0, "across the whole fog distance");
        assert_eq!(look.march_count(24.0, 300.0, 76.0), 24.0, "a background march is clamped to it");
        assert_eq!(look.march_count(24.0, 19.0, 76.0), 12.0, "a quarter of the distance, half the steps");
        assert_eq!(look.march_count(24.0, 0.5, 76.0), look.march_floor(24.0), "a wall at arm's length");
        assert_eq!(look.march_floor(24.0), 9.0);
        assert_eq!(look.march_floor(1.0), 1.0);
        let mut last = 0.0;
        for d in 0..=80 {
            let n = look.march_count(16.0, d as f32, 76.0);
            assert!(n >= last && (look.march_floor(16.0)..=16.0).contains(&n), "{d} m: {n} steps");
            last = n;
        }
    }

    #[test]
    fn the_march_spends_more_steps_near_the_camera() {
        let look = FOG_LOOK;
        let samples = 1000;
        let mut last = 0.0;
        assert_eq!(look.march_depth(0.0), 0.0);
        for i in 1..=samples {
            let depth = look.march_depth(i as f32 / samples as f32);
            assert!(depth > last, "the curve rises at step {i}");
            last = depth;
        }
        assert!((last - 1.0).abs() < 1e-6, "the curve ends at the march distance: {last}");
        // Of 24 steps over an 80 m march, those starting inside 15 m.
        let near = |depth: &dyn Fn(f32) -> f32| (0..24).filter(|&i| depth(i as f32 / 24.0) * 80.0 < 15.0).count();
        let (curved, even) = (near(&|u| look.march_depth(u)), near(&|u| u));
        assert!(curved >= even + 3, "{curved} curved steps inside 15 m, {even} even ones");
    }

    #[test]
    fn the_two_lobe_phase_integrates_to_one_and_peaks_forward() {
        let look = FOG_LOOK;
        for g in [0.0, 0.3, 0.6, 0.9] {
            // Over the sphere: 2 pi times the integral over the cosine.
            let n = 20000;
            let integral: f32 = (0..n).map(|i| {
                let cosine = -1.0 + (i as f32 + 0.5) * 2.0 / n as f32;
                look.phase(cosine, g) * 2.0 / n as f32
            }).sum::<f32>() * 2.0 * std::f32::consts::PI;
            assert!((integral - 1.0).abs() < 0.01, "g {g}: integrates to {integral}");
            let (forward, side, back) = (look.phase(1.0, g), look.phase(0.0, g), look.phase(-1.0, g));
            if g >= 0.3 {
                assert!(forward > side && forward > back, "g {g}: forward {forward}, side {side}, back {back}");
            }
        }
        // The backward lobe lifts the view away from the light over one lobe alone.
        let single = FogLook { back_lobe: 0.0, ..FOG_LOOK };
        assert!(look.phase(-1.0, 0.6) > single.phase(-1.0, 0.6));
    }

    #[test]
    fn the_wisps_lattice_repeats_where_the_wind_scroll_wraps() {
        use makepad_scene::wind::WIND_CELLS;
        let scroll = [3.25, 101.5, 17.0, 250.75];
        let (cells, drift) = wisp_lattice(scroll);
        for octave in 0..2 {
            let (cell, period) = (cells[octave * 2], cells[octave * 2 + 1]);
            assert!(cell > 0.0 && period.fract() == 0.0, "octave {octave}: a whole-cell period ({cell} m, {period})");
            for axis in 0..2 {
                // The clock wraps its scroll by WIND_CELLS layer cells.
                let mut wrapped = scroll;
                wrapped[WISP_OCTAVES[octave].0 * 2 + axis] -= WIND_CELLS;
                let jump = (drift[octave * 2 + axis] - wisp_lattice(wrapped).1[octave * 2 + axis]) / cell;
                assert!((jump - period).abs() < 1e-2, "octave {octave}: the wrap moves {jump} cells, the period is {period}");
            }
        }
        assert!(cells[0] > cells[2], "the second octave is the finer one");
    }

    #[test]
    fn disabled_fog_and_previous_camera_uniforms() {
        let mut history = VolumeFogHistory::default();
        let first = VolumeFogCamera::from_clip(Mat4f::identity());
        let off = history.uniforms(VolumeFog::default(), first);
        assert!(!off.active(), "zero density must leave the chain off");
        history.commit(&off);
        let fog = VolumeFog { density: 0.03, ..Default::default() };
        let on = history.uniforms(fog, first);
        assert!(!on.history, "a disabled frame creates no history");
        history.commit(&on);
        let mut moved = Mat4f::identity();
        moved.v[12] = 2.0;
        let second = history.uniforms(fog, VolumeFogCamera::from_clip(moved));
        assert!(second.history);
        assert_eq!(second.previous.general.clip_from_world, first.general.clip_from_world, "reprojection uses the previous frame's view-projection");
        history.commit(&second);
        let third = history.uniforms(fog, first);
        assert_eq!(third.previous.general.clip_from_world, moved.v, "camera history advances after recording");
    }
}
