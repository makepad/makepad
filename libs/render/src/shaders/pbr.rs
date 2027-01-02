//! DrawScenePbr (Cook-Torrance props) and the view-model shader.

use super::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    // Installed by the reflection variants in renderer/variants.rs.
    // Stock and blended shaders never declare these outputs. BGRA8 storage
    // exposes logical RGBA channels, as every other eight-bit scene target does.
    mod.draw.pbr_reflections = {
        fb1: fragment_output(1, vec4f)
        fb2: fragment_output(2, vec4f)
        // A held model (the view model): no receiver, and its surface alpha
        // marks it so the trace never takes it as a reflection source.
        ssr_held: fn() {
            self.no_receiver_color()
            self.fb1 = vec4(0.0, 0.0, 0.0, #(crate::ssr::SSR_HELD_SURFACE))
            self.fb2 = vec4(0.0, 0.0, 0.0, 0.0)
        }
        ssr_surface: fn(n: vec3, rough: float, env: vec3, reflectance: vec3, to_eye: vec3) {
            var oct = n / max(abs(n.x) + abs(n.y) + abs(n.z), 0.000001)
            if oct.z < 0.0 {
                let signs = vec2(mix(-1.0, 1.0, step(0.0, oct.x)), mix(-1.0, 1.0, step(0.0, oct.y)))
                oct = vec3((vec2(1.0, 1.0) - abs(oct.yx)) * signs, oct.z)
            }
            self.fb1 = vec4(oct.xy * 0.5 + vec2(0.5, 0.5), 1.0 - rough, 1.0)
            // The SSR reflectance is the largest component of the surface's own
            // environment Fresnel, not a guessed F0; negative when the
            // components differ (a coloured metal), so the reflection pass
            // takes the replaced term's hue (ssr.rs `ssr_replace`).
            let peak = clamp(max(reflectance.x, max(reflectance.y, reflectance.z)), 0.0, 1.0)
            var weight = peak
            if min(reflectance.x, min(reflectance.y, reflectance.z)) < peak * 0.9 { weight = 0.0 - peak }
            self.fb2 = vec4(self.fur_shade(env, n, to_eye), weight)
        }
        // A coat over the surface keeps the base's tint flag.
        ssr_coat: fn(env: vec3, reflectance: vec3, base_share: float) {
            var weight = clamp(abs(self.fb2.w) * base_share + max(reflectance.x, max(reflectance.y, reflectance.z)), 0.0, 1.0)
            if self.fb2.w < 0.0 { weight = 0.0 - weight }
            self.fb2 = vec4(self.fb2.xyz * base_share + env, weight)
        }
        // A receiver that must not take part in screen-space reflections:
        // gloss 0 in the surface target, so the passes skip it and its
        // analytic environment term stays as shaded.
        ssr_gloss_none: fn() {
            self.fb1 = vec4(self.fb1.xy, 0.0, self.fb1.w)
        }
        ssr_finish: fn(lit: vec3, least: vec3, fin: vec4, fog: float, wp: vec3) {
            // The reflection passes skip a pixel whose surface gloss is at or
            // under their floor (ssr.rs `ssr_skip`) and never read its term:
            // finish only the others. One 8-bit step of margin keeps the test
            // on the safe side of the surface target's rounding.
            if self.fb1.z > self.ssr_pass_floor - 1.0 / 255.0 {
                // Carry the captured term through the same floor, finish and
                // analytic fog as scene colour. No second environment lookup.
                let without = self.mat_finish(vec4(self.to_display(max(lit - self.fb2.xyz, least)), 1.0))
                let with_fog = self.scene_fogged(fin.xyz, fog, wp, self.fog_density)
                let without_fog = self.scene_fogged(without.xyz, fog, wp, self.fog_density)
                self.fb2 = vec4(max(with_fog * fin.w - without_fog * without.w, vec3(0.0, 0.0, 0.0)), self.fb2.w)
            }
        }
    }

    // Static props whose glTF material actually carries SHININESS: a
    // metallic-roughness texture, or a roughness the author narrowed below 1
    // (model.rs PbrMaterial::is_shiny). Everything else keeps DrawSceneSkinned.
    //
    // A SIBLING, for the reason written above DrawSceneSkyAnalytic and
    // DrawSceneSkyMap: DrawSceneSkinned's pixel fn already sits at the
    // script-shader's capacity, and a specular branch inside it would make
    // every Kenney wall in the world execute a GGX lobe it can never show.
    // Which shader a model draws with is decided ONCE, at load, from its
    // material (renderer.rs LoadedModel::pbr).
    //
    // It INHERITS the whole of DrawSceneSkinned — vertex stage, cascades,
    // dynamic lights, octahedral decode — and replaces only `pixel`. That is
    // what keeps the two lanes from drifting: a fix to the CSM receive path
    // or the dl slot gate lands in both by construction. The replaced pixel
    // fn drops what a generated PBR mesh provably never has, and those drops
    // are what pays for the lobe:
    //   * the Q3/Unreal detail overlay (detail maps come with prelit worlds,
    //     which are excluded from this lane by definition),
    //   * the prelit COLOR_0-is-a-lightmap mix (same reason: prelit maps are
    //     the retro look and get no specular),
    //   * the BUILD magenta punch-through key (a Duke overlay convention),
    //   * the AO and lightmap DEBUG views (host settings)
    //     still work on every OTHER prop in the scene; a shiny generated mesh
    //     simply keeps its lit look while they are on).
    mod.draw.ScenePbrSurface = #(DrawScenePbr::script_shader(vm)){
        ..mod.draw.DrawSceneSkinned,
        // Swaying leaf cards overdraw several deep and use the fast sample.
        model_cascade_at: fn(light_p_ndl: vec4, geo_n: vec3) -> float {
            if self.morph_ctl.w < -0.5 {
                return self.csm_vis_fast(light_p_ndl.xyz, geo_n, light_p_ndl.w)
            }
            return self.csm_vis(light_p_ndl.xyz, geo_n, light_p_ndl.w)
        }
        // TRUE world camera position (w unused). A specular lobe is the one
        // term in this file that needs the eye: everything else here is
        // view-independent. TRUE world, not stage world, so it matches
        // v_csm.xyz and v_csm_n — the same convention the cascades and the
        // dynamic lights already use. Read it through `toward_eye`, which
        // also holds for an orthographic view.
        eye: uniform(vec4(0.0, 0.0, 0.0, 0.0))

        // ---- this layer's material, off the vertex stream ----
        // Set once per layer by `ModelDraw::set_material`, in the same breath
        // that binds that layer's geometry, ORM/normal/occlusion/emissive maps
        // and blend options, so one draw item never holds two materials and a
        // uniform is what they always were. They rode the instance stream
        // until the base and material payload passed the 32-input `vs_5_0`
        // limit and the lane stopped compiling on D3D11.
        // glTF `metallicFactor`, multiplied by the ORM map's B channel.
        metallic: uniform(0.0)
        // glTF `roughnessFactor`, multiplied by the ORM map's G channel.
        roughness: uniform(1.0)
        // 1.0 when a metallicRoughness texture is bound on slot 6. Zero folds
        // the sample out of both products, so a factors-only material costs
        // one 1x1 fetch and nothing else.
        orm_on: uniform(0.0)
        surface_on: uniform(0.0)
        material_alpha: uniform(1.0)
        alpha_mode: uniform(0.0)
        alpha_cutoff: uniform(0.5)
        // 1 when the texture's alpha is coverage; 0 for an opaque layer, whose
        // texture alpha holds other data (a height), so its pixels start at alpha 1.
        tex_alpha: uniform(1.0)
        normal_scale: uniform(0.0)
        occlusion_strength: uniform(0.0)
        double_sided: uniform(0.0)
        // Triplanar UV scale (1/metres), 0 = mesh UVs (MaterialSurface).
        triplanar: uniform(0.0)
        // The reflection passes' gloss floor (ssr.rs `u_ssr_gloss`), set per
        // draw (renderer/draw_models.rs): the capture skips finishing the
        // pixels those passes skip. 0, unset: every pixel is finished.
        ssr_pass_floor: uniform(0.0)
        // After the scalars and before the vec4 `optics`: a scalar straight
        // after a vec3 takes its fourth lane in std140, a layout Metal has no
        // form for (DrawSceneSkinned's `fog_density` says what that costs).
        emissive: uniform(vec3(0.0, 0.0, 0.0))

        // The material hooks (makepad-render-material). Each stock body
        // returns its input, so the stock lane draws exactly as before and a
        // custom material (custom_material.rs) replaces only what it hooks.
        // `surface` is also game.material's albedo hook.
        surface: fn(base: vec4) -> vec4 { return base }
        mat_normal: fn(n: vec3) -> vec3 { return n }
        mat_metal_rough: fn(mr: vec2) -> vec2 { return mr }
        mat_emission: fn(e: vec3) -> vec3 { return e }
        mat_ambient: fn(n: vec3, a: vec3) -> vec3 { return a }
        mat_lighting: fn(direct: vec3, ambient: vec3) -> vec3 { return direct + ambient }
        mat_finish: fn(c: vec4) -> vec4 { return c }
        finish_lit: fn(lit: vec3, spec: vec3, surf_w: float, f_env: vec3) -> vec4 {
            // A transmissive layer drawn here has no snapshot behind it
            // (the glass phase never calls this): it blends.
            if self.alpha_mode > 1.5 || (self.optics.x > 0.0 && self.ssao_ctl.x >= 0.0) {
                // Coverage attenuates diffuse/emission, not reflection; Fresnel
                // also attenuates the background transmitted through the surface.
                let alpha_out = surf_w + (1.0 - surf_w) * max(f_env.x, max(f_env.y, f_env.z))
                let rgb = (max(lit - spec, vec3(0.0, 0.0, 0.0)) * surf_w + spec) / max(alpha_out, 0.0001)
                return self.mat_finish(vec4(self.to_display(rgb), alpha_out))
            }
            return self.mat_finish(vec4(self.to_display(lit), 1.0))
        }
        // The lit colour from its parts (see mat_compose_hooked in
        // render-material for what a light or lighting hook swaps in): the
        // ambient, sun and lamp diffuse (a, s, l) under the diffuse albedo,
        // plus the sun, ambient and clustered specular (ss, sa, sl). The
        // trailing arguments describe the sun for the hooks and fold away here.
        mat_compose: fn(albedo: vec3, metal: float, a: vec3, s: vec3, l: vec3, ss: vec3, sa: vec3, sl: vec3, n: vec3, ldir: vec3, v: vec3, sun_rad: vec3, f: vec3, lobe: float) -> vec3 {
            return albedo * ((1.0 - metal) * (a + s + l)) + ss + sa + sl
        }
        tn_hash: fn(p: vec2) -> float {
            return fract(sin(dot(p, vec2(127.1, 311.7))) * 43758.5453)
        }
        // Smooth value noise in 0..1 (terrain splat edges).
        tn_noise: fn(p: vec2) -> float {
            let i = floor(p)
            let f = fract(p)
            let u = f * f * (vec2(3.0, 3.0) - f * 2.0)
            let a = self.tn_hash(i)
            let b = self.tn_hash(i + vec2(1.0, 0.0))
            let c = self.tn_hash(i + vec2(0.0, 1.0))
            let d = self.tn_hash(i + vec2(1.0, 1.0))
            return mix(mix(a, b, u.x), mix(c, d, u.x), u.y)
        }

        // x^5, the Schlick exponent. Written out rather than pow(x, 5.0):
        // two multiplies and a square beat a transcendental on every tiler.
        pow5: fn(x: float) -> float {
            let x2 = x * x
            return x2 * x2 * x
        }

        // Specular environment without a probe: the sky this frame already
        // resolved. The horizon is the fog colour (in the HDR lane that IS
        // the horizon radiance the dome shows), the zenith the sky fill, a
        // soft aureole sits around the sun (the GGX lobe draws the disc
        // itself), and below the horizon the ground. Roughness widens the
        // horizon band and pulls the whole map toward the hemisphere
        // average, as a prefiltered mip chain would.
        sky_env: fn(r: vec3, rough: float) -> vec3 {
            let band = 0.06 + rough * 0.5
            let up = smoothstep(0.0 - band * 0.25, band + 0.3, r.y)
            var sky = mix(self.fog_color, self.sun_sky, up)
            let sd = max(dot(r, normalize(self.light_dir)), 0.0)
            let sd4 = sd * sd * sd * sd
            sky = sky + self.sun_color * (sd4 * sd4 * (0.12 - 0.08 * rough))
            let below = 1.0 - smoothstep(0.0 - band - 0.04, 0.0, r.y)
            let env = mix(sky, self.sun_ground * 0.7, below)
            let avg = mix(self.sun_ground, self.sun_sky, clamp(r.y * 0.5 + 0.5, 0.0, 1.0))
            return mix(env, avg, rough)
        }
        // The reflection beside the key's lobe, with the visibility that lobe
        // uses: the analytic sky holds no key, so it is the plain lookup. The
        // IBL lane's override (render-material's mat_ibl_lane_sky_env_lit)
        // takes the key's share out in its cast shadow.
        sky_env_lit: fn(r: vec3, rough: float, vis: float) -> vec3 {
            return self.sky_env(r, rough)
        }
        // The same at a surface point `wp`: the IBL lane's override adds the
        // local reflection probes holding it (render-material's
        // mat_ibl_lane_sky_env_local); everywhere else it is sky_env_lit.
        sky_env_lit_at: fn(wp: vec3, r: vec3, rough: float, vis: float) -> vec3 {
            return self.sky_env_lit(r, rough, vis)
        }

        // The treeline car paint's lacquer reflects: `env`, the coat's
        // reflection along `r`, with a silhouette painted along the horizon
        // (dark, broken by azimuth), which the analytic sky does not have.
        // A function of its own so that a program lit from an environment
        // map drops it: render-material's Builtin::Ibl installs the
        // identity, the map supplies its own horizon.
        coat_treeline: fn(env: vec3, r: vec3) -> vec3 {
            let az = atan2(r.z, r.x)
            let ridge = 0.035 + 0.05 * self.tn_noise(vec2(az * 9.0, 0.5)) + 0.03 * self.tn_noise(vec2(az * 37.0, 1.5))
            let tree = (1.0 - smoothstep(ridge - 0.01, ridge + 0.01, r.y)) * smoothstep(-0.02, 0.0, r.y)
            return mix(env, self.sun_ground * 0.28 + self.fog_color * 0.12, tree * 0.85)
        }

        // Traced surfaces have no interpolated mesh position. They take
        // the integrated lobe even on pixels that hit a single facet.
        flake_cell: fn(wp: vec3) -> vec4 { return vec4(wp, 0.0) }

        // Race paint and toy gloss (tex_mag.y packs rim * 255 * 65536 +
        // clearcoat * 255 * 256 + flake * 255): a mirror-smooth lacquer over
        // the base lobe. Its own Fresnel takes
        // light from the base, and it reflects the sky environment sharply
        // with a treeline silhouette along the horizon (coat_treeline), so
        // the reflection reads as a place and slides over the
        // body as the object turns. Flakes beneath the coat have their
        // own broad lobe and locally tilted normals.
        clear_coat: fn(wp: vec3, base: vec3, n: vec3, v: vec3, l: vec3, albedo: vec3, sun: vec3, amb_occ: float, spec_occ: float, sun_vis: float) -> vec3 {
            let packed_all = floor(self.tex_mag.y + 0.5)
            let rim = floor(packed_all / 65536.0)
            let packed = packed_all - rim * 65536.0
            let coat = floor(packed / 256.0) / 255.0
            let flake = (packed - floor(packed / 256.0) * 256.0) / 255.0
            return self.clear_coat_layer(wp, base, n, v, l, albedo, sun, amb_occ, spec_occ, sun_vis, coat, clamp(self.optics.w, 0.03, 1.0), flake, rim)
        }
        surface_clear_coat: fn(coat_uv: vec2) -> vec2 { return vec2(0.0, 0.03) }
        clear_coat_layer: fn(wp: vec3, base: vec3, n: vec3, v: vec3, l: vec3, albedo: vec3,
            sun: vec3, amb_occ: float, spec_occ: float, sun_vis: float,
            coat: float, coat_rough: float, flake: float, rim: float) -> vec3 {
            let ndv = max(dot(n, v), 0.0001)
            let r = n * (2.0 * ndv) - v
            let r_c = self.brdf_aa_roughness(n, coat_rough)
            let fc = (0.04 + 0.96 * self.pow5(1.0 - ndv)) * coat
            var env = self.sky_env_lit(normalize(r), r_c, sun_vis)
            // The treeline is car paint's; a toy (rim set) reflects a plain
            // studio sky, and skips the two noise taps.
            if rim < 0.5 { env = self.coat_treeline(env, r) }
            env = env * spec_occ
            let h = normalize(l + v)
            let ndh = max(dot(n, h), 0.0)
            let ndl = max(dot(n, l), 0.0001)
            let vdh = clamp(dot(v, h), 0.0, 1.0)
            let fresnel = coat * (0.04 + 0.96 * self.pow5(1.0 - vdh))
            let glint = self.brdf_sun_ndf(ndh, r_c) * self.brdf_v_smith_ggx(ndv, ndl, r_c * r_c)
                * fresnel * mix(1.0, 3.14159265, self.lin_ctl.x)
            let coat_env = env * (fc * amb_occ)
            self.ssr_coat(coat_env, vec3(fc, fc, fc), 1.0 - fc)
            var out = base * (1.0 - fc) + coat_env + sun * glint * self.key_lobe_gain(r_c)
            if flake > 0.0 {
                let cell = self.flake_cell(wp)
                var p = fract(floor(cell.xyz) * vec3(0.1031, 0.11369, 0.13787))
                p = p + dot(p, p.yzx + vec3(19.19))
                let hash = fract((p.xxy + p.yxx) * p.zyx)
                let offset = (hash - vec3(0.5)) * 0.68
                let tilt = normalize(n + offset - n * dot(offset, n))
                let facet = pow(max(dot(tilt, h), 0.0), 256.0) * step(0.38, hash.z)
                // As a flake falls below a pixel, integrate its light into
                // the base lobe. The mean is independent of camera motion.
                let envelope = pow(clamp(ndh, 0.0, 1.0), 27.0)
                let sparkle = mix(envelope * 0.082, facet, cell.w)
                let share = flake * (1.0 - fc)
                let flake_env = env * albedo * (share * 0.10 * amb_occ)
                self.ssr_coat(flake_env, albedo * (share * 0.10), 1.0)
                out = out + sun * albedo * (sparkle * share * 5.0) * self.key_lobe_gain(0.31) + flake_env
            }
            if rim > 0.0 { out = out + self.toy_rim(n, v, l, amb_occ) * (rim / 255.0) }
            return out
        }

        // The studio rim a toy diorama is lit with: a soft Fresnel edge of
        // sky, brightened by the sun when it is behind the object, so a
        // silhouette separates from the set around it.
        toy_rim: fn(n: vec3, v: vec3, l: vec3, amb_occ: float) -> vec3 {
            let e = 1.0 - max(dot(n, v), 0.0)
            let back = 0.35 + 0.65 * max(0.0 - dot(l, v), 0.0)
            return (self.sun_color * (back * mix(1.0, 3.14159265, self.lin_ctl.x) * 0.45) + self.sun_sky * 0.8) * (e * e * e * amb_occ)
        }

        // From the surface point `p` (true world) toward the eye: to the
        // eye itself in perspective; in an orthographic view, along the
        // view's back axis (its rays all run parallel to it, wherever on it
        // the eye stands), as far as `p` lies below the eye. The pass view
        // differs from true world only by a translation, so its axis is the
        // same in both.
        toward_eye: fn(p: vec3) -> vec3 {
            let d = self.eye.xyz - p
            if (self.draw_pass.camera_projection * vec4(0.0, 0.0, -1.0, 0.0)).w > 0.5 { return d }
            let back = normalize((self.draw_pass.camera_inv * vec4(0.0, 0.0, 1.0, 0.0)).xyz)
            return back * dot(d, back)
        }

        surface_depth_clip_at: fn(stage_p: vec4, color: vec4) -> vec4 {
            return depth_clip(stage_p, color, self.depth_clip)
        }

        // The layer's glass, sheet and coat terms (renderer/draw_items.rs
        // `MaterialOptics`): transmission, ior, thickness, coat roughness;
        optics: uniform(vec4(0.0, 1.5, 0.0, 0.03))
        // attenuation colour and 1 / attenuation distance;
        retention: uniform(vec4(1.0, 1.0, 1.0, 0.0))
        // sheet transmission colour and share.
        sheet: uniform(vec4(1.0, 1.0, 1.0, 0.0))
        // Only the reflection attachment variant supplies capture operations.
        ssr_surface: fn(n: vec3, rough: float, env: vec3, reflectance: vec3, to_eye: vec3) {}
        ssr_coat: fn(env: vec3, reflectance: vec3, base_share: float) {}
        ssr_gloss_none: fn() {}
        ssr_finish: fn(lit: vec3, least: vec3, fin: vec4, fog: float, wp: vec3) {}

        material_occlusion_at: fn(uv: vec2) -> float { return 1.0 }

        sheet_response: fn() -> vec4 { return self.sheet }
        // Only the glass phase (ssao_ctl.x negative: the opaque colour is
        // bound) takes a transmissive layer's diffuse.
        glass_share: fn() -> float {
            if self.ssao_ctl.x < 0.0 { return self.optics.x }
            return 0.0
        }

        // The dielectric F0 of the layer's index of refraction.
        dielectric_f0: fn() -> float {
            if abs(self.optics.y - 1.5) < 0.0001 { return 0.04 }
            let k = (self.optics.y - 1.0) / (self.optics.y + 1.0)
            return k * k
        }

        // What shows through a glass pixel, before the transmission share:
        // the opaque colour (ssao_map sharp, ao_map half size and blurred)
        // along the ray refracted at this interface, absorbed over the path
        // inside (thickness in mesh units times the copy's scale along the
        // normal, ao_uv.x). One snapshot: it cannot show another pane.
        glass_behind: fn(stage_p: vec4, geo_n: vec3, to_eye: vec3, n: vec3, screen_uv: vec2, ao_uv: vec2, albedo: vec3, rough: float, metal: float) -> vec3 {
            let v = normalize(to_eye)
            var face = n
            if dot(face, v) < 0.0 { face = vec3(0.0, 0.0, 0.0) - n }
            let ior = max(self.optics.y, 1.0)
            var eta = 1.0 / ior
            if dot(geo_n, to_eye) < 0.0 { eta = ior }
            let c = clamp(dot(face, v), 0.0, 1.0)
            let k = 1.0 - eta * eta * (1.0 - c * c)
            // Total internal reflection: nothing comes through.
            if k <= 0.0 { return vec3(0.0, 0.0, 0.0) }
            let ray = v * (0.0 - eta) + face * (eta * c - sqrt(k))
            var path = 0.0
            var uv = screen_uv
            let size = self.ssao_map.size()
            // A thin sheet neither shifts nor absorbs.
            if self.optics.z > 0.0 {
                path = self.optics.z * ao_uv.x / max(abs(dot(ray, face)), 0.05)
                let shift = ray * path
                let exit = stage_p + self.draw_list.view_transform * vec4(shift.x, shift.y, shift.z, 0.0)
                let clip = self.draw_pass.camera_projection * (self.draw_pass.camera_view * exit)
                if clip.w > 0.0 {
                    let to = self.model_screen_uv(clip)
                    let edge = min(min(to.x, 1.0 - to.x) * size.x, min(to.y, 1.0 - to.y) * size.y)
                    uv = mix(screen_uv, to, clamp(edge * 0.5, 0.0, 1.0))
                }
            }
            let half_texel = vec2(0.5, 0.5) / size
            let at = clamp(uv, half_texel, vec2(1.0, 1.0) - half_texel)
            // Bilinear from the four nearest texels: the screen AO reads this
            // map nearest (screen_ao_pack), and a filtering sampler beside it
            // would take a texture unit of its own (WebGL2 has sixteen).
            let p = at * size - vec2(0.5, 0.5)
            let f = fract(p)
            let t = (floor(p) + vec2(0.5, 0.5)) / size
            let d = vec2(1.0, 1.0) / size
            var behind = mix(
                mix(self.ssao_map.sample_nearest(t, 0.0).xyz, self.ssao_map.sample_nearest(t + vec2(d.x, 0.0), 0.0).xyz, f.x),
                mix(self.ssao_map.sample_nearest(t + vec2(0.0, d.y), 0.0).xyz, self.ssao_map.sample_nearest(t + d, 0.0).xyz, f.x),
                f.y
            )
            if rough > 0.0 {
                let blur_size = self.ao_map.size()
                let lo = vec2(0.5, 0.5) / blur_size
                let hi = vec2(1.0, 1.0) - lo
                let spread = vec2(rough * rough * 4.0, rough * rough * 4.0) / blur_size
                let blur = self.ao_map.sample(clamp(at, lo, hi)).xyz * 0.5
                    + (self.ao_map.sample(clamp(at + vec2(spread.x, 0.0), lo, hi)).xyz
                        + self.ao_map.sample(clamp(at - vec2(spread.x, 0.0), lo, hi)).xyz
                        + self.ao_map.sample(clamp(at + vec2(0.0, spread.y), lo, hi)).xyz
                        + self.ao_map.sample(clamp(at - vec2(0.0, spread.y), lo, hi)).xyz) * 0.125
                behind = mix(behind, blur, rough * rough)
            }
            var beer = vec3(1.0, 1.0, 1.0)
            let exponent = path * self.retention.w
            if exponent > 0.0 {
                beer = pow(max(self.retention.xyz, vec3(0.000001, 0.000001, 0.000001)), vec3(exponent, exponent, exponent))
            }
            let d0 = self.dielectric_f0()
            let fresnel = d0 + (1.0 - d0) * self.pow5(1.0 - c)
            return albedo * beer * behind * ((1.0 - metal) * (1.0 - fresnel))
        }

        // Stock shading receives GI with the surface's shading normal available.
        gi_surface_ambient: fn(gi_pre: vec4, wp: vec3, n_geo: vec3, n: vec3, fallback: vec3) -> vec3 {
            return self.gi_ambient_at(wp, n_geo, n, fallback)
        }
        // Combine the early receive with the surface's own fill.
        gi_surface_ambient_pre: fn(gi_pre: vec4, wp: vec3, n_geo: vec3, n: vec3, fallback: vec3) -> vec3 {
            return gi_pre.xyz + fallback * gi_pre.w
        }

        // stage_p includes the stage transform. Lighting, GI and fog use light_p_ndl.xyz.
        // Mesh adapters supply their interpolated vertex light and chart values unchanged.
        // gi_pre is an early GI receive (rgb + fallback weight) for the hoisted terrain variant.
        shade_mr_surface_at: fn(
            stage_p: vec4, light_p_ndl: vec4, geo_n: vec3, to_eye: vec3,
            screen_uv: vec2, fog: float, tint: vec4, uv: vec2,
            ao_uv: vec2, lm_uv: vec2, ground: vec4,
            legacy_dl: vec3, legacy_direct: vec3, legacy_ambient: vec3,
            albedo: vec3, surf_w: float, mr: vec2, n: vec3, least: vec3,
            f0: vec3, sun_visibility: float, emission_rgb: vec3, gi_pre: vec4
        ) -> vec4 {
            let glass = self.glass_share()
            // The unfloored roughness blurs what shows through; the
            // specular lobes keep the GGX floor.
            var rough = mr.y
            if glass > 0.0 { rough = max(mr.y, 0.045) }
            let metal = mr.x
            let l = normalize(self.light_dir)
            // A sheet lets part of its diffuse light out of the far side.
            let sheet = self.sheet_response()
            let front = (1.0 - glass) * (1.0 - sheet.w)
            let back = sheet.xyz * ((1.0 - metal) * (1.0 - glass) * sheet.w)
            let sun_behind = sheet.w > 0.0 && dot(n, l) <= 0.0
            // A sun behind the leaf is received by the face toward it.
            var receive_n = geo_n
            var receive_p = light_p_ndl
            if sun_behind {
                let toward = dot(normalize(geo_n), l)
                if toward < 0.0 { receive_n = vec3(0.0, 0.0, 0.0) - geo_n }
                receive_p = vec4(light_p_ndl.xyz, abs(toward))
            }
            // Occlusion, sun visibility and lamps: verbatim from
            // DrawSceneSkinned, so a PBR prop sits in the same light as the
            // wall behind it.
            var baked = 0.0
            if self.ao_enabled > 0.5 { baked = self.ao_map.sample(ao_uv).x }
            let hash = fract(
                sin(dot(stage_p.xy + stage_p.zz, vec2(12.9898, 78.233))) * 43758.5453
            )
            let ao = clamp(
                mix(mix(tint.w,1.0,self.surface_on), baked, self.ao_enabled) + (hash - 0.5) * 0.03,
                0.0, 1.0
            )
            // AO takes some of the DIRECT term too (a crease reads in sunlight);
            // the HDR lane keeps less of that stylisation — its real shadows
            // and fill already carry the contrast.
            let ao_direct = mix(1.0, ao, mix(0.75, 0.35, self.lin_ctl.x))
            // Screen-space AO on the ambient terms only, exactly as
            // DrawSceneSkinned: the diffuse fill below and the ambient
            // specular — never the sun's diffuse or its lobe, which lose only
            // the contact march's share (the pack's alpha).
            let ao_pack = self.screen_ao_pack(screen_uv)
            let sao = self.screen_ao_ambient(ao_pack)
            let lm = self.model_lightmap_at(receive_p, receive_n, lm_uv, ground)
            let lm_ind = self.model_lightmap_settled(light_p_ndl.xyz, geo_n, n, lm_uv)
            let sun_all = lm.w * sun_visibility * self.screen_ao_contact(ao_pack)
            // Legacy local diffuse; clustered PBR evaluates the same light
            // list once below, including each lamp's GGX specular response.
            var local = lm.xyz + legacy_dl
            if self.cluster_on > 0.5 { local = vec3(0.0,0.0,0.0) }
            let sun_lit = self.sun_filled(sun_all, local)

            let v = normalize(to_eye)
            let h = normalize(l + v)
            let ndv = max(dot(n, v), 0.0001)
            let ndl = max(dot(n, l), 0.0001)
            let ndh = max(dot(n, h), 0.0001)
            let vdh = max(dot(v, h), 0.0)
            // The lobes' roughness, widened where the normal turns faster
            // than a pixel (a bevel's highlight cannot sparkle).
            let r_spec = self.brdf_aa_roughness(n, rough)

            // Cook-Torrance: GGX distribution, height-correlated Smith
            // visibility, Schlick Fresnel off an F0 that a metal takes from
            // its own albedo (that colour shift IS what reads as metal), and
            // the energy a single scattering loses on rough surfaces restored.
            let f = f0 + (vec3(1.0, 1.0, 1.0) - f0) * self.pow5(1.0 - vdh)
            let dist = self.brdf_sun_ndf(ndh, r_spec)
            let vis = self.brdf_v_smith_ggx(ndv, ndl, r_spec * r_spec)
            let dfg = self.brdf_env_dfg(r_spec, ndv)
            let ms = self.brdf_multiscatter(f0, dfg)
            // v_direct is already sun_color * N.L, so the BRDF here carries
            // no cosine of its own — the two compose to the standard
            // radiance * BRDF * N.L. Shadowed exactly like the diffuse sun:
            // a highlight surviving inside a shadow is the classic tell.
            var sun_ndl = ndl
            var sun_face = 1.0
            if sheet.w > 0.0 { sun_ndl = max(dot(n, l), 0.0) }
            if sun_behind { sun_face = 0.0 }
            // The sun through its cookie (a window's glass, a canopy) and,
            // under water, the caustics' focus (cookies.rs; white without).
            let sun_tint = self.sun_cookie(light_p_ndl.xyz, n)
            let surface_direct=mix(legacy_direct,self.sun_color*sun_ndl,self.surface_on)*sun_tint
            // The fill along the bent normal (toward the open sky where the
            // screen pass measured one; the normal otherwise).
            let n_amb = self.screen_ao_bent(ao_pack, n)
            // GI occludes the material's fill (an environment map's) and adds its bounce.
            let hemisphere_ambient=self.mat_ambient(n_amb,mix(legacy_ambient,mix(self.sun_ground,self.sun_sky,clamp(n_amb.y*0.5+0.5,0.0,1.0)),self.surface_on))
            var surface_ambient=self.gi_surface_ambient(gi_pre,light_p_ndl.xyz,normalize(geo_n),n,hemisphere_ambient)
            if lm_ind.w > 0.5 { surface_ambient = lm_ind.xyz }
            let spec_occ=self.gi_specular_occlusion(surface_ambient,hemisphere_ambient)
            // Light arrives as irradiance/pi units (the diffuse lobe carries
            // no 1/pi), so the HDR lane lifts the lobe by pi to match.
            let lobe = dist * vis * mix(1.0, 3.14159265, self.lin_ctl.x) * self.key_lobe_gain(clamp(r_spec, 0.0, 1.0)) * sun_face
            let sun_spec = surface_direct * lobe * (sun_lit * ao_direct)

            // Ambient specular from the analytic sky environment (sky_env)
            // along the reflected view ray, weighted by the split-sum
            // environment BRDF and its multi-scattering share. A polished
            // surface picks up the bright horizon, the sky above and the
            // ground below; a rough one collapses back to the flat ambient.
            // Specular occlusion (Lagarde, and the reflection's horizon
            // against the bent normal) keeps a crease from mirroring the sky.
            let refl = normalize(n * (2.0 * ndv) - v)
            let env = self.sky_env_lit_at(light_p_ndl.xyz, refl, r_spec, sun_lit)
            let f_env = f0 * dfg.x + vec3(dfg.y, dfg.y, dfg.y)
            let spec_vis = self.brdf_spec_occlusion(ndv, ao * sao, r_spec, refl, n_amb, 1.0)
            let amb_spec = env * (f_env * ms) * (spec_vis * spec_occ)
            // What the two specular lobes reflect never enters the surface:
            // the diffuse keeps the rest (1 - F), and the ambient's
            // occlusion keeps its bounce colour.
            let kd_env = vec3(1.0, 1.0, 1.0) - clamp(f_env * ms, vec3(0.0, 0.0, 0.0), vec3(1.0, 1.0, 1.0))
            let kd_sun = vec3(1.0, 1.0, 1.0) - f

            let local_pbr = self.cluster_lights_f0(light_p_ndl.xyz, n, light_p_ndl.xyz + to_eye, albedo, rough, metal, 1.0, f0)
            let occlusion = self.material_occlusion_at(uv)
            let emission = self.mat_emission(emission_rgb)
            // The sun as the light hook sees it: its radiance (colour and
            // shadow, before N.L) and its specular lobe per unit N.L.
            let sun_rad = self.sun_color * sun_tint * (ao_direct * sun_lit)
            let spec_sun = sun_spec * f * ms
            let added_env = amb_spec * occlusion
            let spec_local = local_pbr * ao_direct
            let ambient_vis = self.screen_ao_diffuse(ao_pack, ao * occlusion, albedo)
            self.ssr_surface(n, rough, added_env, f_env, to_eye)
            var lit = self.fur_shade(self.mat_compose(albedo, metal, surface_ambient*ambient_vis*kd_env*front, surface_direct*kd_sun*(ao_direct*sun_lit*front), local*(ao_direct*front), spec_sun, added_env, spec_local, n, l, v, sun_rad, f, lobe), n, to_eye) + emission
            // The sun the water's surface throws up onto what faces it
            // (walls, ceilings, hulls above it): diffuse only.
            lit = lit + albedo * self.sun_color * self.caustic_lift(light_p_ndl.xyz, n) * (ao_direct * front * (1.0 - metal))
            if sheet.w > 0.0 {
                // The far side: the sun folded across the sheet, and the
                // opposite half of the sky and ground. Never tinted again by
                // the reflected colour.
                let behind_nl = max(0.0 - dot(n, l), 0.0)
                if behind_nl > 0.0 {
                    let half_sum = l + n * (2.0 * behind_nl) + v
                    let fold_h = half_sum / max(length(half_sum), 0.0001)
                    let fold_f = f0 + (vec3(1.0, 1.0, 1.0) - f0) * self.pow5(1.0 - max(dot(v, fold_h), 0.0))
                    lit = lit + self.sun_color * (ao_direct * sun_lit * behind_nl) * (vec3(1.0, 1.0, 1.0) - fold_f) * back
                }
                lit = lit + mix(self.sun_ground, self.sun_sky, clamp(0.5 - n.y * 0.5, 0.0, 1.0)) * back * (ao * sao * occlusion)
            }
            let extra_coat = self.surface_clear_coat(ao_uv)
            var seen = vec3(0.0, 0.0, 0.0)
            if glass > 0.0 {
                seen = self.glass_behind(stage_p, geo_n, to_eye, n, screen_uv, ao_uv, albedo, mr.y, metal) * glass
                // The coat takes its share of what shows through as of
                // everything under it.
                var coat = extra_coat.x
                if self.tex_mag.y > 0.5 {
                    let packed = floor(self.tex_mag.y + 0.5)
                    let low = packed - floor(packed / 65536.0) * 65536.0
                    coat = floor(low / 256.0) / 255.0
                }
                if coat > 0.01 { seen = seen * (1.0 - (0.04 + 0.96 * self.pow5(1.0 - ndv)) * coat) }
            }
            if self.tex_mag.y > 0.5 {
                lit = self.clear_coat(light_p_ndl.xyz, lit, n, v, l, albedo, surface_direct * (sun_lit * ao_direct), ao * sao, spec_occ, sun_lit)
            } else if extra_coat.x > 0.01 {
                lit = self.clear_coat_layer(light_p_ndl.xyz, lit, n, v, l, albedo, surface_direct * (sun_lit * ao_direct),
                    ao * sao * occlusion, spec_occ, sun_lit, extra_coat.x, extra_coat.y, 0.0, 0.0)
            }
            lit = max(lit, least)
            var fin = vec4(0.0, 0.0, 0.0, 1.0)
            if glass > 0.0 {
                // Over the refracted result a blended layer keeps its own
                // coverage; an opaque or masked one replaces the pixel.
                fin = self.mat_finish(vec4(self.to_display(lit), mix(1.0, surf_w, step(1.5, self.alpha_mode))))
            } else {
                var cover = surf_w
                if self.optics.x > 0.0 { cover = surf_w * (1.0 - (1.0 - metal) * self.optics.x) }
                fin = self.finish_lit(lit, spec_sun + added_env + spec_local, cover, f_env)
            }
            self.ssr_finish(lit, least, fin, fog, light_p_ndl.xyz)
            let coverage=fin.w
            // What shows through is already fogged: fog only the local light.
            let shaded = self.scene_fogged(fin.xyz, fog, light_p_ndl.xyz, self.fog_density) + self.to_display(seen)
            return self.csm_debug_view(self.gi_display_at(vec4(shaded*coverage,coverage),light_p_ndl.xyz,normalize(geo_n),n),light_p_ndl.xyz,n)
        }
    }

    mod.draw.DrawScenePbr = mod.std.set_type_default() do #(DrawScenePbr::script_shader(vm)){
        ..mod.draw.ScenePbrSurface
        // Grain stays on the moving, rotating surface. Use the same
        // undeformed coordinates already carried by the paint chart.
        flake_cell: fn(wp: vec3) -> vec4 {
            let p = self.v_paint.xyz * 316.0
            let dx = dFdx(p)
            let dy = dFdy(p)
            let size2 = max(dot(dx, dx), dot(dy, dy))
            return vec4(p, 1.0 - smoothstep(0.38, 6.25, size2))
        }
        // Keep the stock maps in their existing slots after the common lighting textures.
        orm_map: texture_2d(float)
        normal_map: texture_2d(float)
        // The occlusion rides the ORM's red (texture_pack.rs repacks it), so
        // this slot holds the light cookie atlas (cookies.rs): the sun's and
        // the lamps' patterns and the water's caustics.
        cookie_atlas: texture_2d(float)
        emissive_map: texture_2d(float),
        ..mod.draw.SceneCookies,
        sun_cookie: mod.draw.SceneCookies.cookie_sun
        cluster_cookie: mod.draw.SceneCookies.cookie_lamp
        caustic_lift: mod.draw.SceneCookies.cookie_lift

        // glTF occlusion: the ORM's red, by occlusion_strength (0 without
        // an occlusion map, whose red then holds nothing).
        material_occlusion_at: fn(uv: vec2) -> float {
            if self.occlusion_strength * self.surface_on > 0.0 {
                return mix(1.0, self.orm_map.sample_bias_repeat(uv, self.lod_ctl.x).x, self.occlusion_strength * self.surface_on)
            }
            return 1.0
        }

        mesh_emission_at: fn(uv: vec2) -> vec3 {
            if max(self.emissive.x, max(self.emissive.y, self.emissive.z)) > 0.0 {
                return self.to_scene(self.emissive_map.sample_bias_repeat(uv, self.lod_ctl.x).xyz) * self.emissive
            }
            return vec3(0.0, 0.0, 0.0)
        }

        // The layer's normal and ORM texels, and what its paint adds to the
        // map's (metal, roughness) before the material's hook sees them. A
        // program that composes a layered surface replaces these.
        normal_texel: fn() -> vec4 { return self.normal_map.sample_bias_repeat(self.v_uv, self.lod_ctl.x) }
        orm_texel: fn() -> vec4 { return self.orm_map.sample_bias_repeat(self.v_uv, self.lod_ctl.x) }
        surface_mr: fn(mr: vec2) -> vec2 { return mr }
        // ... and on the albedo, a linear gain over a texel of this height.
        surface_gain: fn(height: float) -> vec3 { return vec3(1.0, 1.0, 1.0) }

        pixel: fn() {
            self.host_cut()
            self.door_window()
            self.occluder_fade_at(self.v_csm.xyz, self.v_spos)
            if self.fur_mask() < 0.5 { self.clip() }
            var tex = vec4(0.0, 0.0, 0.0, 0.0)
            if self.triplanar != 0.0 {
                // World-position triplanar (generated terrain): three planar
                // samples blended by the geometric normal, so a cliff keeps
                // an unstretched texture with no per-triangle projection
                // seams. Height (alpha) blends the same way for the masks.
                let wp = self.v_csm.xyz * abs(self.triplanar)
                let gn = abs(normalize(self.v_csm_n))
                var bw = gn * gn
                bw = bw * bw
                bw = bw / max(bw.x + bw.y + bw.z, 0.0001)
                let ty = self.tex.sample_bias_repeat(vec2(wp.x, wp.z), self.lod_ctl.x)
                if self.triplanar < 0.0 {
                    // An up-facing part (negative scale, terrain_mesh
                    // FLAT_Y): the side projections weigh ~1% at most.
                    // A per-draw branch, so implicit mip selection holds.
                    tex = ty
                } else {
                    let tx = self.tex.sample_bias_repeat(vec2(wp.z, 0.0 - wp.y), self.lod_ctl.x)
                    let tz = self.tex.sample_bias_repeat(vec2(wp.x, 0.0 - wp.y), self.lod_ctl.x)
                    tex = tx * bw.x + ty * bw.y + tz * bw.z
                }
                // Anti-tiling: a texture that repeats every few metres reads
                // as a checker grid from the air. With distance, blend in a
                // second top-down read at an unrelated scale and offset, and
                // drift the brightness over ~60 m, so no period survives.
                let dist = length(self.toward_eye(self.v_csm.xyz))
                let far = smoothstep(25.0, 140.0, dist)
                if far > 0.001 {
                    let t2 = self.tex.sample_bias_repeat(vec2(wp.x * 0.173 + 0.31, wp.z * 0.173 - 0.47), self.lod_ctl.x)
                    tex = vec4(mix(tex.xyz, t2.xyz, 0.5 * far * bw.y), tex.w)
                }
            } else {
                tex = self.base_texel()
            }
            var alpha=mix(1.0,tex.w,self.tex_alpha)*self.material_alpha*mix(1.0,self.v_tint.w,self.surface_on)
            if self.triplanar != 0.0 && self.alpha_mode>0.5 && self.alpha_mode<1.5 {
                // A terrain splat overlay (gen terrain_mesh: vertex alpha is
                // 0.45 + 0.55 * weight, texture alpha is a height). Where two
                // layers share a cell at weight ~0.5 the product height *
                // alpha stays under the cutoff for BOTH overlays, so the
                // per-triangle dominant base shows raw: a sawtooth of
                // triangles. Cover instead by weight around 0.5, shifted by
                // the texture's height and by world noise (~2 m and ~0.5 m),
                // so the boundary follows the weight contour and frays into
                // an organic edge. Weight 1 always covers, weight 0 never.
                let w = clamp((self.v_tint.w - 0.45) / 0.55, 0.0, 1.0)
                let np = self.v_csm.xz
                let n = self.tn_noise(np * 0.45) * 0.6 + self.tn_noise(np * 1.9) * 0.4
                // 0.36, not 0.5: three or four layers often share a vertex,
                // so the base under an overlay may itself hold under half.
                let cover = w + (tex.w - 0.5) * 0.45 + (n - 0.5) * 0.5
                alpha = mix(0.0, 1.0, step(0.36, cover) * step(0.02, w)) * self.material_alpha
            }
            if self.surface_on<0.5 && tex.w<0.5 {self.clip()}
            if self.alpha_mode>0.5 && self.alpha_mode<1.5 && self.cut_coverage(alpha, self.alpha_cutoff)<=0.0 {self.clip()}
            if self.triplanar != 0.0 {
                // The brightness drift over ~60 m (tex.w, which the cuts
                // above read, is untouched): after the cuts, so a splat
                // overlay's discarded pixels skip its two noise reads.
                let drift = self.tn_noise(self.v_csm.xz * 0.017) * 0.65 + self.tn_noise(self.v_csm.xz * 0.061) * 0.35
                tex = vec4(tex.xyz * (0.86 + 0.28 * drift), tex.w)
            }
            let base = self.to_scene(vec3(tex.x, tex.y, tex.z)) * self.surface_gain(tex.w)
            var material_tint = self.to_scene(self.v_tint.xyz)
            // The text decoder already used the material factor as ink;
            // multiplying it again would tint the badge fill and border.
            if self.tex_mag.x > 2.5 { material_tint = vec3(1.0, 1.0, 1.0) }
            // Only the mask test below cuts on hook alpha. On an opaque layer,
            // set_material keeps the program's declared mask and cutoff.
            // In opaque mode the hook's alpha never cuts a pixel.
            let surf = self.surface(vec4(self.color_adjust(
                // the vertex tint is encoded like a texel: both scene-referred lanes decode it
                base * material_tint,
                self.tint,
                self.color_adjust_ctl
            ), alpha))
            // A Mask material cuts on the alpha its surface hook gives (the
            // stock hook returns the alpha tested above).
            var cut = 1.0
            if self.alpha_mode>0.5 && self.alpha_mode<1.5 {
                cut = self.cut_coverage(surf.w, self.alpha_cutoff)
                if cut<=0.0 {self.clip()}
            }
            let painted = self.paint_mix(surf.xyz)
            let out = self.shade(painted.xyz, surf.w, self.paint_floor(painted.xyz, painted.w))
            return vec4(out.xyz, out.w * self.cut_alpha(cut))
        }

        // The lit surface: the layer's metal/roughness and mapped normal,
        // then shade_mr. Its own function so an unlit program's variant can
        // replace it with shade_unlit (renderer/variants.rs).
        // An alpha-tested cut-out's coverage of the pixel: 0 (cut: `clip`) or 1 at `cutoff`. In an
        // MSAA pass (`draw_pass.msaa_samples`: its pipelines turn alpha into coverage) a ramp a pixel
        // wide across the cut instead: the share of the pixel's samples the surface covers, so cut
        // edges (leaves, fences, decals) are anti-aliased like geometry.
        cut_coverage: fn(a: float, cutoff: float) -> float {
            if self.draw_pass.msaa_samples > 1.5 {
                return clamp((a - cutoff) / max(abs(dFdx(a)) + abs(dFdy(a)), 0.0001) + 0.5, 0.0, 1.0)
            }
            return step(cutoff, a)
        }
        // The output alpha of a cut-out of coverage `cut`: in an MSAA pass the coverage (colour
        // not premultiplied: the samples it covers take the colour as it is), else 1 as always.
        cut_alpha: fn(cut: float) -> float {
            return mix(1.0, cut, step(1.5, self.draw_pass.msaa_samples))
        }
        // `least`: see shade_mr.
        shade: fn(albedo: vec3, surf_w: float, least: vec3) -> vec4 {
            // The material. Factor x map, per the glTF spec; orm_on is 0 for
            // a factors-only material so the sample folds out to 1.
            // Factors only (orm_on 0): the map would fold out, so it is not read.
            var orm = vec4(1.0, 1.0, 1.0, 1.0)
            if self.orm_on > 0.0 { orm = self.orm_texel() }
            // Roughness floored at 0.045: a2 goes to zero below that and the
            // GGX denominator collapses to a single blown-out pixel that
            // aliases into a crawling white dot as the camera moves.
            // Glass keeps its authored roughness for what shows through.
            var rough_floor = 0.045
            if self.glass_share() > 0.0 { rough_floor = 0.0 }
            let mr = self.mat_metal_rough(self.surface_mr(vec2(
                clamp(self.paint_metal(self.paint_header(), self.metallic * mix(1.0, orm.z, self.orm_on)), 0.0, 1.0),
                clamp(self.roughness * mix(1.0, orm.y, self.orm_on), rough_floor, 1.0)
            )))
            var n=normalize(self.v_csm_n)
            if self.double_sided>0.5 && dot(n,self.toward_eye(self.v_csm.xyz))<0.0 {n=n*(-1.0)}
            let geo_n=n
            if self.surface_on>0.5 && abs(self.normal_scale)>0.00001 {
                let dp1=dFdx(self.v_csm.xyz)
                let dp2=dFdy(self.v_csm.xyz)
                let du1=dFdx(self.v_uv)
                let du2=dFdy(self.v_uv)
                let determinant=du1.x*du2.y-du1.y*du2.x
                if abs(determinant)>0.00000001 {
                    let orientation=sign(determinant)
                    let tangent=normalize(dp1*du2.y-dp2*du1.y)*orientation
                    let bitangent=normalize(dp2*du1.x-dp1*du2.x)*orientation
                    // Tangent-space X and Y; Z is rebuilt (BC5 normal maps store only XY).
                    let xy=self.normal_texel().xy*2.0-vec2(1.0,1.0)
                    let mapped=vec3(xy.x,xy.y,sqrt(max(1.0-dot(xy,xy),0.0)))
                    n=normalize(tangent*(mapped.x*self.normal_scale)+bitangent*(mapped.y*self.normal_scale)+n*mapped.z)
                }
            }
            n = self.mat_normal(n)
            // The weather it wears (shaders/weathering.rs): film, puddles,
            // streaks, damp and worn edges; dry is the identity.
            let wx = self.weather_at(self.v_csm.xyz, geo_n)
            let porosity = self.weather_porosity(mr.y, mr.x)
            var paint = albedo
            var rough = mr.y
            if self.is_aged() {
                let age = self.aged_at(self.v_csm.xyz, geo_n)
                paint = self.aged_albedo(albedo, age, porosity)
                rough = self.aged_rough(mr.y, age)
            }
            let worn = vec2(self.weather_metal(mr.x, wx), max(self.weather_rough(rough, wx, porosity), rough_floor))
            return self.shade_mr(self.weather_albedo(paint, wx, porosity), surf_w, worn, self.weather_normal(n, geo_n, wx, porosity), least)
        }

        // Both mesh and splat keep their vertex-interpolated lighting inputs.
        shade_mr_surface: fn(albedo: vec3, surf_w: float, mr: vec2, n: vec3, least: vec3, f0: vec3, sun_visibility: float, gi_pre: vec4) -> vec4 {
            return self.shade_mr_surface_at(
                self.world, self.v_csm, self.v_csm_n, self.toward_eye(self.v_csm.xyz),
                self.model_screen_uv(self.v_spos), self.v_fog, self.v_tint, self.v_uv,
                self.v_ao_uv, self.v_lm_uv, self.v_lmg, self.v_dl, self.v_direct, self.v_ambient,
                albedo, surf_w, mr, n, least, f0, sun_visibility, self.mesh_emission_at(self.v_uv), gi_pre
            )
        }

        shade_mr: fn(albedo: vec3, surf_w: float, mr: vec2, n: vec3, least: vec3) -> vec4 {
            let d0 = self.dielectric_f0()
            return self.shade_mr_surface(albedo, surf_w, mr, n, least, mix(vec3(d0, d0, d0), albedo, mr.x), 1.0, vec4(0.0, 0.0, 0.0, 1.0))
        }

        // shade for a program whose composition reads no light (Unlit,
        // Flat, the error material): the same normal, emission, finish, fog
        // and debug views, without computing the light it would ignore (nor
        // a clear coat: an unlit surface reflects nothing).
        shade_unlit: fn(albedo: vec3, surf_w: float, least: vec3) -> vec4 {
            var n=normalize(self.v_csm_n)
            if self.double_sided>0.5 && dot(n,self.toward_eye(self.v_csm.xyz))<0.0 {n=n*(-1.0)}
            if self.surface_on>0.5 && abs(self.normal_scale)>0.00001 {
                let dp1=dFdx(self.v_csm.xyz)
                let dp2=dFdy(self.v_csm.xyz)
                let du1=dFdx(self.v_uv)
                let du2=dFdy(self.v_uv)
                let determinant=du1.x*du2.y-du1.y*du2.x
                if abs(determinant)>0.00000001 {
                    let orientation=sign(determinant)
                    let tangent=normalize(dp1*du2.y-dp2*du1.y)*orientation
                    let bitangent=normalize(dp2*du1.x-dp1*du2.x)*orientation
                    let xy=self.normal_texel().xy*2.0-vec2(1.0,1.0)
                    let mapped=vec3(xy.x,xy.y,sqrt(max(1.0-dot(xy,xy),0.0)))
                    n=normalize(tangent*(mapped.x*self.normal_scale)+bitangent*(mapped.y*self.normal_scale)+n*mapped.z)
                }
            }
            n = self.mat_normal(n)
            let l = normalize(self.light_dir)
            let te = self.toward_eye(self.v_csm.xyz)
            let v = normalize(te)
            let emission = self.mat_emission(self.mesh_emission_at(self.v_uv))
            let none = vec3(0.0,0.0,0.0)
            let lit = max(self.fur_shade(self.mat_compose(albedo, 0.0, none, none, none, none, none, none, n, l, v, none, none, 0.0), n, te) + emission, least)
            let fin=self.mat_finish(vec4(self.to_display(lit),mix(1.0,surf_w,step(1.5,self.alpha_mode))))
            let coverage=fin.w
            return self.csm_debug_view(self.gi_display(vec4(self.scene_fogged(fin.xyz, self.v_fog, self.v_csm.xyz, self.fog_density)*coverage,coverage),self.v_csm.xyz,n),self.v_csm.xyz,n)
        }

        // Re-declared rather than inherited so the depth-clip wrapper is
        // provably calling THIS pixel fn.
        fragment: fn() {
            self.fb0 = self.surface_depth_clip_at(self.world, self.pixel())
        }
    }

    // Camera-space FPS held mesh. A small sibling of DrawScenePbr, not a
    // mode inside the world shader: no lightmap, top-map, CSM, fog or
    // dynamic-light instructions. It is still a real PBR surface, because a
    // held weapon fills a third of the screen at arm's length: the layer's
    // normal map, its metallic-roughness (factor x map), a GGX sun lobe and
    // the same analytic sky reflection the world props get (sky_env), so
    // blued steel, polymer, wood and fabric read by their material rather
    // than as flat paint.
    mod.draw.DrawSceneViewModel = mod.std.set_type_default() do #(DrawSceneViewModel::script_shader(vm)){
        alpha_blend: false
        cull_mode: @Back
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.GameMeshVertexAo, geom.GameMeshAoGeom)
        tex: texture_2d(float)
        orm_map: texture_2d(float)
        normal_map: texture_2d(float)
        emissive_map: texture_2d(float)
        // The strongest local lamps and flashes (renderer/held_lights.rs):
        // position and reach, then colour.
        lamp_pos_a: uniform(vec4(0.0, 0.0, 0.0, 1.0))
        lamp_pos_b: uniform(vec4(0.0, 0.0, 0.0, 1.0))
        lamp_pos_c: uniform(vec4(0.0, 0.0, 0.0, 1.0))
        lamp_color_a: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        lamp_color_b: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        lamp_color_c: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // Texture detail (clustered.rs).
        lod_ctl: uniform(vec2(0.0, 1.0))
        // The emissive parts' gain this frame.
        glow: uniform(1.0)
        // Where the bright side of the sunlit surroundings sits for the
        // viewer, and the weaker one across from it (world).
        v_key: varying(vec3f)
        v_rim: varying(vec3f)
        v_uv: varying(vec2f)
        v_world: varying(vec3f)
        v_n: varying(vec3f)
        v_eye: varying(vec3f)
        v_vc: varying(vec4f)

        oct_decode: fn(e: vec2f) -> vec3f {
            let nz = 1.0 - abs(e.x) - abs(e.y)
            let t = max(0.0 - nz, 0.0)
            let sx = step(0.0, e.x) * 2.0 - 1.0
            let sy = step(0.0, e.y) * 2.0 - 1.0
            return normalize(vec3(e.x - t * sx, e.y - t * sy, nz))
        }

        vertex: fn() {
            let pos = vec3(self.geom.px, self.geom.py, self.geom.pz)
            let normal_in = self.oct_decode(unpack2f16(self.geom.nrm))
            let model_view = self.draw_list.view_transform * self.transform
            let world = model_view * vec4(pos.x, pos.y, pos.z, 1.0)
            let view_pos = self.draw_pass.camera_view * world
            let clip = self.draw_pass.camera_projection * view_pos
            self.v_n = normalize((model_view * vec4(normal_in.x, normal_in.y, normal_in.z, 0.0)).xyz)
            self.v_world = world.xyz
            self.v_eye = (self.draw_pass.camera_inv * vec4(0.0, 0.0, 0.0, 1.0)).xyz
            self.v_key = (self.draw_pass.camera_inv * vec4(-0.50, 0.81, 0.30, 0.0)).xyz
            self.v_rim = (self.draw_pass.camera_inv * vec4(0.80, 0.42, -0.43, 0.0)).xyz
            self.v_vc = unpack4u8(self.geom.color)
            self.v_uv = unpack2f16(self.geom.uv)
            // Portable late overlay: 0..w clip depth is valid on Metal/D3D/
            // Vulkan and also inside GL's -w..w range. Retaining a tiny slice
            // of original depth preserves the held model's triangle order.
            let original_01 = clamp(clip.z / clip.w * 0.5 + 0.5, 0.0, 1.0)
            self.vertex_pos = vec4(
                clip.x,
                clip.y,
                clip.w * (0.0001 + original_01 * 0.0008),
                clip.w
            )
        }

        // sRGB to linear (the same curve as `to_lin`) in the HDR lane.
        lin3: fn(c: vec3) -> vec3 {
            if self.lin < 0.5 { return c }
            return c * (c * (c * 0.305306011 + vec3(0.682171111, 0.682171111, 0.682171111)) + vec3(0.012522878, 0.012522878, 0.012522878))
        }

        pow5: fn(x: float) -> float {
            let x2 = x * x
            return x2 * x2 * x
        }

        // DrawScenePbr's analytic sky environment, verbatim (fog colour as
        // the horizon, sky fill overhead, a sun aureole, the ground below).
        sky_env: fn(r: vec3, rough: float) -> vec3 {
            let band = 0.06 + rough * 0.5
            let up = smoothstep(0.0 - band * 0.25, band + 0.3, r.y)
            var sky = mix(self.fog_color, self.sun_sky, up)
            let sd = max(dot(r, normalize(self.light_dir)), 0.0)
            let sd4 = sd * sd * sd * sd
            sky = sky + self.sun_color * (sd4 * sd4 * (0.12 - 0.08 * rough))
            let below = 1.0 - smoothstep(0.0 - band - 0.04, 0.0, r.y)
            let env = mix(sky, self.sun_ground * 0.7, below)
            let avg = mix(self.sun_ground, self.sun_sky, clamp(r.y * 0.5 + 0.5, 0.0, 1.0))
            return mix(env, avg, rough)
        }

        // One lamp by the clustered lights' response (clustered.rs), so a
        // held model and the wall beside it answer a flash alike. `pa` is
        // (ndv, the geometry term's k, its view half, a^2).
        lamp: fn(pos: vec4, color: vec3, n: vec3, v: vec3, f0: vec3, dalb: vec3, pa: vec4) -> vec3 {
            let delta = pos.xyz - self.v_world
            let distance = length(delta)
            let l = delta / max(distance, 0.0001)
            let ndl = dot(n, l)
            if ndl <= 0.0 || distance >= pos.w { return vec3(0.0, 0.0, 0.0) }
            let near = 1.0 - distance / pos.w
            let h = normalize(l + v)
            let ndh = max(dot(n, h), 0.0)
            let f = f0 + (vec3(1.0, 1.0, 1.0) - f0) * self.pow5(1.0 - max(dot(v, h), 0.0))
            let den = ndh * ndh * (pa.w - 1.0) + 1.0
            let dist = pa.w / max(3.14159265 * den * den, 0.000001)
            let geo = pa.z * (ndl / max(ndl * (1.0 - pa.y) + pa.y, 0.0001))
            let spec = f * (dist * geo / max(4.0 * pa.x * ndl, 0.0001))
            return color * (near * near * ndl) * ((vec3(1.0, 1.0, 1.0) - f) * dalb + spec) * mix(1.0, 3.14159265, step(0.5, self.lin))
        }

        pixel: fn() {
            // Repeat, like the world shaders: a material `tile` pattern
            // (wood grain, knurling, camo) runs its UVs past 1.
            let tex = self.tex.sample_bias_repeat(self.v_uv, self.lod_ctl.x)
            // Masked decals (stencilled markings, vents, serrations) cut out.
            if self.alpha_mode > 0.5 && tex.w < self.alpha_cutoff { discard() }
            let albedo = self.lin3(tex.xyz) * self.lin3(self.v_vc.xyz)
            let ao = self.v_vc.w
            var n = normalize(self.v_n)
            if self.normal_scale > 0.0 {
                let dp1 = dFdx(self.v_world)
                let dp2 = dFdy(self.v_world)
                let du1 = dFdx(self.v_uv)
                let du2 = dFdy(self.v_uv)
                let det = du1.x * du2.y - du1.y * du2.x
                if abs(det) > 0.00000001 {
                    let o = sign(det)
                    let t = normalize(dp1 * du2.y - dp2 * du1.y) * o
                    let b = normalize(dp2 * du1.x - dp1 * du2.x) * o
                    let xy = self.normal_map.sample_bias_repeat(self.v_uv, self.lod_ctl.x).xy * 2.0 - vec2(1.0, 1.0)
                    let m = vec3(xy.x, xy.y, sqrt(max(1.0 - dot(xy, xy), 0.0)))
                    n = normalize(t * (m.x * self.normal_scale) + b * (m.y * self.normal_scale) + n * m.z)
                }
            }
            let orm = self.orm_map.sample_bias_repeat(self.v_uv, self.lod_ctl.x)
            let rough = clamp(self.roughness * mix(1.0, orm.y, self.orm_on), 0.04, 1.0)
            let metal = clamp(self.metallic * mix(1.0, orm.z, self.orm_on), 0.0, 1.0)
            let l = normalize(self.light_dir)
            let v = normalize(self.v_eye - self.v_world)
            let h = normalize(l + v)
            let ndv = max(dot(n, v), 0.0001)
            let ndl = max(dot(n, l), 0.0)
            let ndh = max(dot(n, h), 0.0001)
            let vdh = max(dot(v, h), 0.0)
            let f0 = mix(vec3(0.04, 0.04, 0.04), albedo, metal)
            let f = f0 + (vec3(1.0, 1.0, 1.0) - f0) * self.pow5(1.0 - vdh)
            let a2 = rough * rough * rough * rough
            let den = ndh * ndh * (a2 - 1.0) + 1.0
            let dist = a2 / max(3.14159265 * den * den, 0.0001)
            let k = (rough + 1.0) * (rough + 1.0) * 0.125
            let geo_v = ndv / max(ndv * (1.0 - k) + k, 0.0001)
            let geo = geo_v * (max(ndl, 0.0001) / max(ndl * (1.0 - k) + k, 0.0001))
            let direct = self.sun_color * (ndl * self.sun_vis)
            let sun_spec = direct * (dist * geo / max(4.0 * ndv * max(ndl, 0.0001), 0.0001)) * mix(1.0, 3.14159265, step(0.5, self.lin))
            let ambient = mix(self.sun_ground, self.sun_sky, clamp(n.y * 0.5 + 0.5, 0.0, 1.0))
            let refl = normalize(n * (2.0 * ndv) - v)
            // Light the sunlit surroundings throw back: most of what a held
            // model gets once its holder steps into shade. Metal shows it as
            // two broad soft windows, matt parts as a wash from above.
            let bounce = self.sun_color * (0.16 - 0.10 * self.sun_vis)
            let edge = 0.74 - 0.5 * rough
            let windows = 5.2 * smoothstep(edge, 1.0, dot(refl, self.v_key)) + 3.6 * smoothstep(edge, 1.0, dot(refl, self.v_rim))
            let env = self.sky_env(refl, rough) + bounce * (0.2 + windows)
            let wash = bounce * (0.55 + 0.45 * dot(n, self.v_key))
            let smooth3 = 1.0 - rough
            let fr = max(vec3(smooth3, smooth3, smooth3), f0)
            let f_env = f0 + (fr - f0) * self.pow5(1.0 - ndv)
            let emission = self.lin3(self.emissive_map.sample_bias_repeat(self.v_uv, self.lod_ctl.x).xyz) * self.emissive * self.glow
            let pa = vec4(ndv, k, geo_v, a2)
            let dalb = albedo * ((1.0 - metal) * mix(1.0, ao, 0.35) * 0.318309886)
            let lamps = self.lamp(self.lamp_pos_a, self.lamp_color_a.xyz, n, v, f0, dalb, pa)
                + self.lamp(self.lamp_pos_b, self.lamp_color_b.xyz, n, v, f0, dalb, pa)
                + self.lamp(self.lamp_pos_c, self.lamp_color_c.xyz, n, v, f0, dalb, pa)
            let lit = albedo * ((1.0 - metal) * ((ambient + wash) * ao + direct * mix(1.0, ao, 0.35)))
                + sun_spec * f + env * f_env * ao + lamps + emission
            return vec4(lit, 1.0)
        }

        fragment: fn() {
            self.fb0 = self.pixel()
        }
    }
}
