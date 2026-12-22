//! Shared scene BRDF terms (`mod.draw.SceneBrdf`) and the screen-space
//! occlusion pack reader (`mod.draw.SceneScreenAo`): one definition each, so
//! every lit lane shades the same way.

use super::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    mod.draw.SceneBrdf = {
        // Geometric specular anti-aliasing (Kaplanyan / Tokuyoshi): the
        // roughness widens by the normal's screen-space variance, so a bevel
        // or a grazing curve narrower than a pixel cannot sparkle.
        brdf_aa_roughness: fn(n: vec3, rough: float) -> float {
            let dndx = dFdx(n)
            let dndy = dFdy(n)
            let variance = max(dot(dndx, dndx), dot(dndy, dndy))
            let kernel = min(variance * 0.5, 0.18)
            return sqrt(clamp(rough * rough + kernel, 0.002, 1.0))
        }

        // GGX under a finite sun. The disc broadens the half-vector by
        // half its angular radius. Work with ratios to keep the smooth
        // limit representable, including at the peak of a polished lobe.
        brdf_sun_ndf: fn(ndh: float, rough: float) -> float {
            let a = rough * rough
            let a2 = a * a + 0.00000541
            let h2 = min(1.0, ndh * ndh)
            let den = (1.0 - h2) + h2 * a2
            return (a2 / den) / (3.14159265 * den)
        }

        // Karis' analytic split-sum environment BRDF (scale, bias): the
        // reflectance of an environment is f0 * x + y, with no lookup texture.
        // The fit's bias dips under zero near roughness one; no surface
        // reflects negative light.
        brdf_env_dfg: fn(rough: float, ndv: float) -> vec2 {
            let r = vec4(-1.0, -0.0275, -0.572, 0.022) * rough + vec4(1.0, 0.0425, 1.04, -0.04)
            let a004 = min(r.x * r.x, exp2(-9.28 * ndv)) * r.x + r.y
            return max(vec2(-1.04, 1.04) * a004 + r.zw, vec2(0.0, 0.0))
        }

        // Height-correlated Smith GGX visibility, G / (4 N.L N.V), for the
        // GGX alpha `a` (roughness squared).
        brdf_v_smith_ggx: fn(ndv: float, ndl: float, a: float) -> float {
            let a2 = a * a
            let ggxv = ndl * sqrt(ndv * ndv * (1.0 - a2) + a2)
            let ggxl = ndv * sqrt(ndl * ndl * (1.0 - a2) + a2)
            return 0.5 / max(ggxv + ggxl, 0.0001)
        }

        // Multi-scattering energy compensation (Fdez-Aguera): the energy a
        // single-scattering lobe loses on rough surfaces, returned as a
        // factor >= 1 on the specular.
        brdf_multiscatter: fn(f0: vec3, dfg: vec2) -> vec3 {
            let ess = max(dfg.x + dfg.y, 0.001)
            let favg = f0 + (vec3(1.0, 1.0, 1.0) - f0) * (1.0 / 21.0)
            return vec3(1.0, 1.0, 1.0) + favg * ((1.0 - ess) / ess)
        }

        // Multi-bounce coloured occlusion (Jimenez et al., GTAO): light that
        // bounces inside a crease keeps the surface's colour, so a bright
        // albedo's crevice stays rich instead of turning grey. 1 stays 1.
        brdf_multi_bounce_ao: fn(ao: float, albedo: vec3) -> vec3 {
            let x = clamp(ao, 0.0, 1.0)
            let a = albedo * 2.0404 - vec3(0.3324, 0.3324, 0.3324)
            let b = vec3(0.6417, 0.6417, 0.6417) - albedo * 4.7951
            let c = albedo * 2.7552 + vec3(0.6903, 0.6903, 0.6903)
            return clamp(((a * x + b) * x + c) * x, vec3(x, x, x), vec3(1.0, 1.0, 1.0))
        }

        // Specular occlusion: Lagarde's from the ambient visibility, then the
        // reflection's own horizon against the bent normal (bent_weight 0:
        // no bent normal), so a glossy crease never reflects the open sky.
        brdf_spec_occlusion: fn(ndv: float, ao: float, rough: float, r_dir: vec3, n_bent: vec3, bent_weight: float) -> float {
            let lagarde = clamp(pow(ndv + ao, exp2(-16.0 * rough - 1.0)) - 1.0 + ao, 0.0, 1.0)
            let horizon = clamp(1.0 + 1.3 * dot(r_dir, n_bent), 0.0, 1.0)
            return lagarde * mix(1.0, horizon * horizon, bent_weight)
        }
    }

    // The screen-space occlusion pack (cortao `CortaoOutput`, bound by
    // `Renderer::set_ssao`): r the ambient visibility, gb the world bent normal
    // (octahedral fields folded at -y), a the sun's contact visibility. The
    // colour pack (`ssao_ctl.w` 1, a near light: cortao `CortaoNearLight`)
    // holds in rgb what the hemisphere ambient is scaled by (times cortao
    // `COLOR_PACK_SCALE`, so decoded by `COLOR_PACK_RANGE`): the
    // sky through the bent normal plus the near bounce.
    // `ssao_ctl` = (ambient strength, contact strength, bent-normal weight,
    // colour pack). A negative x is the glass phase, whose map holds the scene
    // behind: no term here reads it then.
    mod.draw.SceneScreenAo = {
        screen_ao_pack: fn(uv: vec2) -> vec4 {
            if self.ssao_ctl.x > 0.001 { return self.ssao_map.sample_nearest(uv) }
            return vec4(1.0, 0.5, 0.5, 1.0)
        }
        // The ambient visibility at the pack's strength (the colour pack's
        // brightness, at most one, for the specular occlusion).
        screen_ao_ambient: fn(pack: vec4) -> float {
            if self.ssao_ctl.x <= 0.001 { return 1.0 }
            var v = pack.x
            if self.ssao_ctl.w > 0.5 { v = min(dot(pack.xyz, vec3(0.2126, 0.7152, 0.0722)) * #(crate::cortao::COLOR_PACK_RANGE), 1.0) }
            return 1.0 - (1.0 - v) * min(self.ssao_ctl.x, 1.0)
        }
        // What reaches the diffuse ambient: the surface's own occlusion `ao`
        // times the pack's, with the colour a crease bounces (multi-bounce), or
        // the colour pack's measured bounce.
        screen_ao_diffuse: fn(pack: vec4, ao: float, albedo: vec3) -> vec3 {
            if self.ssao_ctl.x > 0.001 && self.ssao_ctl.w > 0.5 {
                return self.brdf_multi_bounce_ao(ao, albedo) * mix(vec3(1.0, 1.0, 1.0), pack.xyz * #(crate::cortao::COLOR_PACK_RANGE), min(self.ssao_ctl.x, 1.0))
            }
            return self.brdf_multi_bounce_ao(ao * self.screen_ao_ambient(pack), albedo)
        }
        // The sun's contact visibility at the pack's strength.
        screen_ao_contact: fn(pack: vec4) -> float {
            if self.ssao_ctl.x > 0.001 && self.ssao_ctl.y > 0.001 { return mix(1.0, pack.w, min(self.ssao_ctl.y, 1.0)) }
            return 1.0
        }
        // The surface normal turned toward the open sky by the pack's bent
        // normal (weight ssao_ctl.z), never past the surface's own horizon.
        screen_ao_bent: fn(pack: vec4, n: vec3) -> vec3 {
            if self.ssao_ctl.x <= 0.001 || self.ssao_ctl.z <= 0.001 { return n }
            let e = pack.yz * 2.0 - vec2(1.0, 1.0)
            var o = vec3(e.x, e.y, 1.0 - abs(e.x) - abs(e.y))
            if o.z < 0.0 {
                let s = vec2(mix(-1.0, 1.0, step(0.0, e.x)), mix(-1.0, 1.0, step(0.0, e.y)))
                o = vec3((vec2(1.0, 1.0) - abs(e.yx)) * s, o.z)
            }
            let t = normalize(mix(n, normalize(vec3(o.x, o.z, o.y)), min(self.ssao_ctl.z, 1.0)))
            return normalize(t + n * max(0.05 - dot(t, n), 0.0))
        }
    }
}

