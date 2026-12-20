//! Sky domes: authored gradient, analytic (Preetham) and map sky surfaces.

use super::*;

impl DrawSceneSky {
    /// Register the stock domes when a host builds a sky on its own VM.
    pub(crate) fn register_domes(vm: &mut ScriptVm) {
        if vm.heap().type_default_for_id(Self::script_type_id_static()).is_none() {
            script_mod(vm);
        }
    }
}

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    // Sky dome: a big cube around the camera, gradient by view direction
    // (the Godot ProceduralSkyMaterial look).
    mod.draw.DrawSceneSky = mod.std.set_type_default() do #(DrawSceneSky::script_shader(vm)){
        ..mod.draw.DrawCube,
        // DELIBERATE: the sky is a cube the camera sits INSIDE, so every
        // visible face is a back face. Culling erases the sky completely.
        cull_mode: @None
        // Drawn after the opaque world, on the far plane: nothing to occlude.
        depth_write: false
        v_dir: varying(vec3f)

        vertex: fn() {
            let pos = self.get_size() * self.geom.geom_pos + self.get_pos()
            let model_view = self.draw_list.view_transform * self.transform
            self.world = model_view * vec4(pos.x, pos.y, pos.z, 1.0)
            self.v_dir = self.geom.geom_pos
            let view_pos = self.draw_pass.camera_view * self.world
            let clip = self.draw_pass.camera_projection * view_pos
            // Pin the sky ON the far plane (z = w, depth exactly 1.0, the
            // cleared value): the dome never clips against the far plane no
            // matter its world size, and every depth test is LessEqual, so
            // anything inside the frustum wins. Not z = 0.99995 w: with the
            // perspective depth curve that depth is reached long before the
            // far plane (2 near (1/d - 1/far) = 5e-5: ~11 km of a 24 km far
            // at near 0.48), and the dome painted over all terrain past it.
            self.vertex_pos = vec4(clip.x, clip.y, clip.w, clip.w)
        }

        pixel: fn() {
            let v = normalize(self.v_dir)
            let y = v.y
            let up = clamp(y * 2.2, 0.0, 1.0)
            let down = clamp((0.0 - y) * 2.2, 0.0, 1.0)
            let sky = mix(self.sky_horizon, self.sky_top, up)
            let ground = mix(self.sky_ground, self.sky_bottom, down)
            // A short blend across the horizon instead of a hard step: where
            // the terrain ends short of the horizon the dome's ground band
            // no longer meets the sky on a knife edge.
            let color = mix(ground, sky, smoothstep(-0.03, 0.03, y))
            // Dome-anchored hash dither (same idiom as the world shaders'
            // AO dither): a shallow gradient over 800 world units lands as
            // visible 8-bit bands otherwise. ±0.4% ~= ±1 LSB.
            let hash = fract(
                sin(dot(v.xy + v.zz, vec2(12.9898, 78.233))) * 43758.5453
            )
            return vec4(color + vec3(1.0, 1.0, 1.0) * ((hash - 0.5) * 0.008), 1.0)
        }
    }

    // The analytic (Preetham) daylight sky — a SIBLING of DrawSceneSky
    // rather than a branch inside it: the combined pixel fn sat exactly at
    // a script-shader capacity limit where one more statement silently
    // broke the whole shader, and the two skies never draw together
    // anyway. DrawSceneSky keeps the authored-gradient path; this one
    // carries Preetham + the setting sun disc + the night star dome.
    mod.draw.DrawSceneSkyAnalytic = mod.std.set_type_default() do #(DrawSceneSkyAnalytic::script_shader(vm)){
        ..mod.draw.DrawCube,
        // Same deliberate choice as DrawSceneSky: the camera sits INSIDE
        // the dome, every visible face is a back face.
        cull_mode: @None
        // Drawn after the opaque world, on the far plane: nothing to occlude.
        depth_write: false
        // Night-sky panorama (equirectangular; NASA SVS Deep Star Map —
        // see the sandbox's resources/sky/ATTRIBUTION.txt). A 1x1 black
        // stand-in binds when no map is loaded; star_r0.w gates it.
        star_tex: texture_2d(float)
        v_dir: varying(vec3f)
        // HDR lane: the sky takes the same height fog as the world, so the
        // horizon has no seam. sky_fog = (density at base height x scale
        // height x layer above the eye, 0, 0, on); fog colour in rgb.
        sky_fog: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        sky_fog_color: uniform(vec3(0.0, 0.0, 0.0))
        // The sun-dependent half of the sky (crate::sky::SkyFrame), one per
        // view. Perez A,B,C,D per channel (E rides in `pz_e`).
        pz_y: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        pz_x: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        pz_yc: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        pz_e: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // 1 / F(0, theta_s) per channel.
        pz_f0: uniform(vec4(1.0, 1.0, 1.0, 0.0))
        // Zenith Yxy + night blend in w.
        zenith: uniform(vec4(1.0, 0.31, 0.32, 0.0))
        // MODEL sun direction (clamped ~2 deg for Perez) + exposure in w.
        sun_e: uniform(vec4(0.0, 1.0, 0.0, 0.12))
        // TRUE sun direction, unclamped: the disc, Mie and afterglow ride it
        // below the horizon. w is the HDR lane's sky gain.
        sun_true: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        // Celestial rotation rows (world dir -> star map dir); row 0's w is
        // the star gain (0 = no map bound).
        star_r0: uniform(vec4(1.0, 0.0, 0.0, 0.0))
        star_r1: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        star_r2: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        // The shared sky model's lanes (crate::sky::SkyFrame), for sky hooks.
        sun_model: uniform(vec4(0.0, 1.0, 0.0, 0.025))
        sun_dir: uniform(vec4(0.0, 1.0, 0.0, 0.999989))
        sun_radiance: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        world_up: uniform(vec4(0.0, 1.0, 0.0, 1.0))
        star_east: uniform(vec4(1.0, 0.0, 0.0, 0.0))
        blend: uniform(vec4(1.0, 0.0, 0.0, 0.0))
        exposure: uniform(1.0)

        vertex: fn() {
            let pos = self.get_size() * self.geom.geom_pos + self.get_pos()
            let model_view = self.draw_list.view_transform * self.transform
            self.world = model_view * vec4(pos.x, pos.y, pos.z, 1.0)
            self.v_dir = self.geom.geom_pos
            let view_pos = self.draw_pass.camera_view * self.world
            let clip = self.draw_pass.camera_projection * view_pos
            // On the far plane (z = w), as DrawSceneSky: never clips
            // against it, and everything inside the frustum wins depth.
            self.vertex_pos = vec4(clip.x, clip.y, clip.w, clip.w)
        }

        pixel: fn() {
            let v = normalize(self.v_dir)
            // The established engine sky. The sun-dependent half is prepared
            // once in sky.rs; this evaluates the per-pixel Perez product.
            let ct = max(v.y, 0.01)
            let cg = clamp(dot(v, self.sun_e.xyz), 0.0 - 1.0, 1.0)
            let g = acos(cg)
            let cg2 = cg * cg
            let fy = (1.0 + self.pz_y.x * exp(self.pz_y.y / ct))
                * (1.0 + self.pz_y.z * exp(self.pz_y.w * g) + self.pz_e.x * cg2)
            let fx = (1.0 + self.pz_x.x * exp(self.pz_x.y / ct))
                * (1.0 + self.pz_x.z * exp(self.pz_x.w * g) + self.pz_e.y * cg2)
            let fc = (1.0 + self.pz_yc.x * exp(self.pz_yc.y / ct))
                * (1.0 + self.pz_yc.z * exp(self.pz_yc.w * g) + self.pz_e.z * cg2)
            let yl = self.zenith.x * fy * self.pz_f0.x
            let xc = self.zenith.y * fx * self.pz_f0.y
            let yc = max(self.zenith.z * fc * self.pz_f0.z, 0.0001)
            // sun_true.w = 1: the HDR lane wants linear radiance (the
            // composite tone maps), so no Reinhard, normalise or gamma.
            // (w is the HDR sky gain, 0 in the legacy lane.)
            let hdr = step(0.000001, self.sun_true.w)
            var yt = max(yl * self.sun_e.w, 0.0)
            yt = mix(yt / (1.0 + yt), yt * self.sun_true.w, hdr)
            let bx = xc * (yt / yc)
            let bz = (1.0 - xc - yc) * (yt / yc)
            let r = max(3.2406 * bx - 1.5372 * yt - 0.4986 * bz, 0.0)
            let gr = max((0.0 - 0.9689) * bx + 1.8758 * yt + 0.0415 * bz, 0.0)
            let b = max(0.0557 * bx - 0.204 * yt + 1.057 * bz, 0.0)
            let m = max(max(r, gr), max(b, 1.0))
            var day = pow(
                vec3(r / m, gr / m, b / m),
                vec3(0.4545454, 0.4545454, 0.4545454)
            )
            day = mix(day, vec3(r, gr, b), hdr) * mix(1.0, 0.35, clamp((0.0 - v.y) * 3.0, 0.0, 1.0))
                * self.color.xyz

            // The visible disc, Mie glow and afterglow follow the true sun;
            // sun_e is clamped above the horizon only for Perez stability.
            let nb = self.zenith.w
            let sun_t = self.sun_true.xyz
            let gt = acos(clamp(dot(v, sun_t), 0.0 - 1.0, 1.0))
            let absf = exp(vec3(0.39, 0.57, 1.0)
                * (0.0 - 0.485 / pow(max(v.y + 0.033, 0.02), 0.75))) * 2.0
            let abss = exp(vec3(0.39, 0.57, 1.0)
                * (0.0 - 0.485 / pow(max(sun_t.y + 0.033, 0.012), 0.75))) * 2.0
            let limb = 1.0 - smoothstep(0.048, 0.055, gt)
            let mie_d = clamp(1.0 - pow(gt * 0.55, 0.1), 0.0, 1.0)
            let mie = mie_d * mie_d * (3.0 - 2.0 * mie_d) * 1.4
            day = day + (absf * (limb * 20.0) + abss * mie)
                * clamp((v.y + 0.033) * 90.0 + 0.5, 0.0, 1.0)

            // The game's moonless night dome. The bright day/afterglow term
            // is completely absent once nb reaches one at civil twilight.
            // The HDR lane takes it at a fifth: night exposure runs two stops
            // over noon, and at full value the dome metered as a grey-blue
            // haze (sRGB ~60-80) instead of a night. It then meets the HDR
            // night fog (sky.rs) at the horizon.
            let nsky = mix(
                vec3(0.010, 0.012, 0.020),
                vec3(0.002, 0.003, 0.006),
                clamp(v.y * 1.4, 0.0, 1.0)
            ) * mix(1.0, 0.2, hdr)

            // Rotate into the panorama's (galactic) frame, turning with the
            // clock (sun.rs star_rows).
            let sd = vec3(
                dot(self.star_r0.xyz, v),
                dot(self.star_r1.xyz, v),
                dot(self.star_r2.xyz, v)
            )
            let star_fade = nb * clamp(v.y * 6.0 + 0.1, 0.0, 1.0)
            // By day (nb 0) the stars weigh nothing: skip the Milky Way read
            // and both hashed point layers.
            var stars = vec3(0.0, 0.0, 0.0)
            if star_fade > 0.0 {
                // The Milky Way: only the panorama's broad light, from a blurred
                // mip. At full resolution a texel is 5' of arc, several screen
                // pixels, and its stars drew as a magnified grey mottle; the
                // stars come from the point layers below instead.
                let su = atan2(sd.z, sd.x) * 0.15915494 + 0.5
                let sv = 0.5 - asin(clamp(sd.y, 0.0 - 1.0, 1.0)) * 0.31830989
                // (The panorama is stored sRGB-encoded: decode to linear light.)
                let bc = self.star_tex.sample_lod(vec2(su, sv), 4.0).xyz
                let band = bc * (bc * (bc * 0.305306011 + vec3(0.682171111, 0.682171111, 0.682171111))
                    + vec3(0.012522878, 0.012522878, 0.012522878)) * self.star_r0.w
                let mw = max(dot(band, vec3(0.3, 0.5, 0.2)) - 0.004, 0.0)
                // Point stars: hashed cells of a 3D grid over the sphere (no
                // pinch at the poles), each star a Gaussian of a fixed PIXEL
                // size (sky_fog.y = a pixel's angle): a 1-2 px point at any
                // resolution and field of view, never a magnified blob. More
                // stars along the Milky Way.
                let psz = clamp(self.sky_fog.y * 1.0, 0.00002, 0.0012)
                let c1 = floor(sd * 110.0)
                var k1 = fract(c1 * vec3(0.1031, 0.103, 0.0973))
                k1 = k1 + vec3(1.0, 1.0, 1.0) * dot(k1, k1.yzx + vec3(33.33, 33.33, 33.33))
                k1 = fract((k1.xxy + k1.yzz) * k1.zyx)
                let d1 = length(cross(sd, normalize(c1 + k1 * 0.5 + vec3(0.25, 0.25, 0.25)))) / psz
                let b1 = fract(k1.x * 7.13 + k1.y * 3.71)
                let s1 = step(0.72 - min(mw * 6.0, 0.3), fract(k1.z * 11.9 + k1.x * 5.3))
                    * (0.04 + 0.5 * b1 * b1 * b1) * exp(0.0 - d1 * d1)
                let c2 = floor(sd * 36.0)
                var k2 = fract(c2 * vec3(0.1031, 0.103, 0.0973))
                k2 = k2 + vec3(1.0, 1.0, 1.0) * dot(k2, k2.yzx + vec3(33.33, 33.33, 33.33))
                k2 = fract((k2.xxy + k2.yzz) * k2.zyx)
                let d2 = length(cross(sd, normalize(c2 + k2 * 0.5 + vec3(0.25, 0.25, 0.25)))) / psz
                let s2 = step(0.8, fract(k2.z * 11.9 + k2.x * 5.3))
                    * (0.4 + 2.0 * pow(fract(k2.x * 7.13 + k2.y * 3.71), 4.0)) * exp(0.0 - d2 * d2)
                stars = (vec3(0.62, 0.68, 0.95) * mw * 0.35
                    + mix(vec3(1.0, 0.86, 0.7), vec3(0.8, 0.88, 1.0), k1.y) * s1
                    + mix(vec3(1.0, 0.9, 0.78), vec3(0.85, 0.92, 1.0), k2.y) * s2) * star_fade
            }
            let hash = fract(
                sin(dot(v.xy + v.zz, vec2(12.9898, 78.233))) * 43758.5453
            )
            var sky_rgb = mix(day, nsky, nb) + stars
            if self.sky_fog.w > 0.5 {
                // Optical depth of the height fog along a ray to infinity:
                // density * H * layer / sin(elevation); below the horizon
                // the ray meets the fogged ground plane.
                let fog = 1.0 - exp(0.0 - self.sky_fog.x / max(v.y, 0.02))
                sky_rgb = mix(sky_rgb, self.sky_fog_color, fog)
            }
            return vec4(sky_rgb + vec3(1.0, 1.0, 1.0) * ((hash - 0.5) * 0.008), 1.0)
        }
    }

    // A MAP's own sky surfaces (model.rs SkyPart): the faces Doom, Quake and
    // Q3 drew as "look through here", shaded by the view ray instead of by
    // the world's light.
    //
    // A sibling of DrawSceneSkinned rather than a mode inside it, for the
    // reason written above DrawSceneSkyAnalytic: that shader's pixel fn is
    // already at the script-shader's capacity, and a sky branch there would
    // also make every prop in the world pay for it. This one has no
    // lighting, no AO, no lightmap, no CSM and no fog to execute — the sky
    // is not lit, it IS the light — and it is drawn once per map.
    //
    // Depth is written normally: the faces sit where the level put them, so
    // walls in front occlude them for free and the sky never covers the
    // world.
    mod.draw.DrawSceneSkyMap = mod.std.set_type_default() do #(DrawSceneSkyMap::script_shader(vm)){
        alpha_blend: false
        // Classic sky portals are ceiling/floor sheets seen from their
        // underside as often as their front. Culling those faces exposes the
        // pass clear colour (black) even though SKY1 is correctly bound.
        cull_mode: @None
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        // The same packed stream the static models use, so a map's sky faces
        // upload through exactly the same path as the rest of the map.
        geom: vertex_buffer(geom.GameMeshVertexAo, geom.GameMeshAoGeom)
        sky0: texture_2d(float)
        sky1: texture_2d(float)
        // The lighting convention (see ClusteredLighting.lin_ctl): the HDR
        // lane decodes the painted sky and pre-divides it by exposure so it
        // reaches the screen at its authored brightness.
        lin_ctl: uniform(vec4(0.0, 1.0, 1.0, 1.0))
        sky_out: fn(c: vec3) -> vec4 {
            if self.lin_ctl.x < 0.5 { return vec4(c * self.brightness, 1.0) }
            let l = c * (c * (c * 0.305306011 + vec3(0.682171111, 0.682171111, 0.682171111)) + vec3(0.012522878, 0.012522878, 0.012522878))
            return vec4(l * (self.brightness * self.lin_ctl.z), 1.0)
        }
        world: varying(vec4f)
        // The TRUE world ray, camera to fragment. Interpolating the ray and
        // normalizing per fragment is what makes the sky follow the camera's
        // rotation exactly while staying pinned to real geometry.
        v_ray: varying(vec3f)

        vertex: fn() {
            let pos = vec3(self.geom.px, self.geom.py, self.geom.pz)
            let model_view = self.draw_list.view_transform * self.transform
            self.world = model_view * vec4(pos.x, pos.y, pos.z, 1.0)
            // Pre-stage world position: the ray is measured where the camera
            // physically is, never in an MR diorama's shrunken space.
            let wp = (self.transform * vec4(pos.x, pos.y, pos.z, 1.0)).xyz
            self.v_ray = wp - self.eye.xyz
            self.vertex_pos = self.draw_pass.camera_projection
                * (self.draw_pass.camera_view * self.world)
        }

        // Every branch returns rather than assigning a shared colour: the
        // three projections share no work, and one `if` per fragment with an
        // early out is both the cheapest and the shape the other shaders in
        // this file already use.
        //
        // Every result is unlit, unfogged and at full brightness — the
        // prelit contract. A sky that takes fog goes grey at the horizon
        // while the painted horizon in the image says otherwise, and a sky
        // that takes sun goes black when you look away from it.
        pixel: fn() {
            let dir = normalize(self.v_ray)
            if self.sky_p.x < 1.5 {
                // CYLINDER (Doom/Duke). Yaw wraps `repeat` times round the
                // compass — Doom's 256-wide strip goes round four times —
                // and pitch covers a BAND, not the hemisphere: sky_q.x is
                // how much of a half turn the image's height spans, and both
                // ends clamp, which is what keeps the horizon row stretched
                // under the player exactly as Doom drew it.
                let u = atan2(dir.x, dir.z) * 0.15915494 * self.sky_p.y + self.sky_p.z
                let pitch = asin(clamp(dir.y, 0.0 - 1.0, 1.0))
                let v = clamp(0.5 - pitch * 0.31830989 / max(self.sky_q.x, 0.001), 0.0, 1.0)
                let c = self.sky0.sample_repeat(vec2(u, v))
                return self.sky_out(c.xyz)
            }
            if self.sky_p.x < 2.5 {
                // QUAKE_SCROLL. Quake flattens the sphere by stretching the
                // up axis 3x and rescaling the direction to a fixed radius
                // (6*63 units), which is what gives the classic swirl toward
                // the zenith; the two layers then slide across it at their
                // own speeds and the front one keys the back one through.
                let d = vec3(dir.x, dir.y * 3.0, dir.z)
                let l = 378.0 / max(length(d), 0.0001)
                let back = vec2(self.sky_p.z + d.x * l, self.sky_p.z + d.z * l) * 0.0078125
                let front = vec2(self.sky_p.w + d.x * l, self.sky_p.w + d.z * l) * 0.0078125
                let b = self.sky0.sample_repeat(back)
                let f = self.sky1.sample_repeat(front)
                let c = mix(b.xyz, f.xyz, f.w * self.sky_q.y)
                return self.sky_out(c)
            }
            // CUBE, sampled as its equirect twin: longitude round, latitude
            // down. v is held a hair off the poles because the wrap sampler
            // would otherwise fetch the opposite pole's row in the last texel.
            let u = atan2(dir.x, dir.z) * 0.15915494 + 0.5 + self.sky_p.z
            let v = clamp(acos(clamp(dir.y, 0.0 - 1.0, 1.0)) * 0.31830989, 0.001, 0.999)
            let c = self.sky0.sample_repeat(vec2(u, v))
            return self.sky_out(c.xyz)
        }

        fragment: fn() {
            self.fb0 = depth_clip(self.world, self.pixel(), self.depth_clip)
        }
    }
}
