//! DrawSceneFoliageLit: the lane swaying trees and bushes draw through.

use super::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    // The leaves' light, shared by the swaying lane and the far stand-ins
    // (shaders/impostor.rs), so a tree and its stand-in sit in exactly the
    // same light by construction: the wrapped sun and the light through the
    // leaves, a waxy cuticle's glint (a dielectric GGX lobe, f0 0.04 at
    // roughness 0.48), the sky the wet cuticle mirrors at a grazing look, the
    // fill with GI's bounce under multi-bounce occlusion (a shaded canopy
    // keeps its green), and the lamps.
    mod.draw.SceneFoliageShade = {
        // The cut-out's alpha cutoff for a pixel that steps dx, dy texels:
        // `near` while the texture is magnified, falling to `far` as it
        // shrinks. A filtered texel holds the mean coverage of the leaves and
        // gaps under it, and an airy crown's mean is below one half: a fixed
        // cutoff would strip a distant tree to its trunk.
        leaf_cutoff: fn(near: float, far: float, dx: vec2, dy: vec2) -> float {
            let texels = sqrt(max(max(dot(dx, dx), dot(dy, dy)), 1.0))
            return mix(far, near, 1.0 / texels)
        }

        foliage_lit: fn(albedo: vec3, n: vec3, broad: vec3, v: vec3, l: vec3, wp: vec3, ao: float, ao_pack: vec4, vis: float, through: vec3) -> vec3 {
            let ndl = dot(n, l)
            let wrap = clamp(ndl * 0.7 + 0.3, 0.0, 1.0)
            let hemi = mix(self.sun_ground, self.sun_sky, clamp(n.y * 0.5 + 0.5, 0.0, 1.0))
            let ambient = self.gi_ambient_at(wp, n, n, hemi) * self.screen_ao_diffuse(ao_pack, ao, albedo)
            var local = vec3(0.0, 0.0, 0.0)
            if self.cluster_on > 0.5 { local = self.cluster_sum(wp, n) }
            let h = normalize(l + v)
            let ndv = max(dot(n, v), 0.0001)
            let ndh = max(dot(n, h), 0.0)
            let a2 = 0.0530842
            let den = ndh * ndh * (a2 - 1.0) + 1.0
            let fresnel = 0.04 + 0.96 * self.pow5(1.0 - max(dot(v, h), 0.0))
            let glint = a2 / max(3.14159265 * den * den, 0.0001) * self.brdf_v_smith_ggx(ndv, max(ndl, 0.0001), 0.2304) * fresnel
                * max(ndl, 0.0) * 0.35 * mix(1.0, 3.14159265, self.lin_ctl.x)
            // The sky in the cuticle: the hemisphere along the reflection at
            // the lobe's rough Fresnel, closed by the crown's occlusion. The
            // grazing look ends at 75 degrees: past it a crown's normal
            // faces away from what is seen, and is no mirror's edge.
            // `broad` is the crown's normal without the leaves' relief, which
            // the bake does not carry: a mirror's Fresnel would show it.
            let facing = dot(broad, v)
            let ry = 2.0 * facing * broad.y - v.y
            let sky = mix(self.sun_ground, self.sun_sky, smoothstep(-0.2, 0.7, ry))
            let sheen = (0.04 + 0.48 * self.pow5(1.0 - max(facing, 0.25))) * 0.5 * ao
            let shade = vis * mix(1.0, ao, 0.6)
            return albedo * (ambient + local * mix(1.0, ao, 0.5) + self.sun_color * ((vec3(wrap, wrap, wrap) + through) * shade))
                + self.sun_color * (glint * shade) + sky * sheen
        }
    }

    // A model whose layers sway in the wind (makepadShading.wind) draws
    // here instead of the PBR lane: the same vertex stage (the wind bend
    // lives in DrawSceneSkinned), the same lane binding, and a pixel made
    // for leaves. A tree wall fills a large part of the screen, and leaf
    // cards overdraw several deep, so the per-pixel cost is what foliage
    // costs: no reflection lookup, one cascade tap (csm_vis_fast), and a
    // normal map only on leaves that carry one. What it keeps: albedo x tint, baked AO, a wrapped sun
    // term (a crown is a soft volume, not a hard surface), sunlight through
    // the leaves when the camera looks toward the sun, a cuticle glint, the
    // fill with GI's bounce, the lamps, SSAO and fog (SceneFoliageShade).
    // The cut-out test goes through `clip`, so the opaque layers (trunks,
    // crown cores) draw through this lane's no-discard variant (opaque.rs).
    mod.draw.DrawSceneFoliageLit = mod.std.set_type_default() do #(DrawSceneFoliageLit::script_shader(vm)){
        ..mod.draw.DrawScenePbr,
        ..mod.draw.SceneFoliageShade,

        // 1: the layer's normals are the crown's (kit trees: the direction
        // from the lobe centre blended with the card's) and its vertex
        // colour is crown occlusion (makepadShading.crown).
        crown: uniform(0.0)

        // The normal map over the uvs' screen-space frame (cards carry no
        // tangents); Z is rebuilt (BC5 normal maps store only XY).
        leaf_relief: fn(n: vec3, dp1: vec3, dp2: vec3, du1: vec2, du2: vec2) -> vec3 {
            let xy = (self.normal_map.sample_grad_repeat(self.v_uv, du1 * self.lod_ctl.y, du2 * self.lod_ctl.y).xy * 2.0 - vec2(1.0, 1.0)) * self.normal_scale
            let det = du1.x * du2.y - du1.y * du2.x
            if abs(det) < 0.00000001 { return n }
            let side = sign(det)
            let tangent = normalize(dp1 * du2.y - dp2 * du1.y) * side
            let bitangent = normalize(dp2 * du1.x - dp1 * du2.x) * side
            return normalize(tangent * xy.x + bitangent * xy.y + n * sqrt(max(1.0 - dot(xy, xy), 0.04)))
        }

        pixel: fn() {
            // Chain levels and the mesh <-> stand-in switch dissolve.
            self.door_window()
            let tex = self.base_texel()
            let texels = self.tex.size()
            let wp = self.v_csm.xyz
            let dp1 = dFdx(wp)
            let dp2 = dFdy(wp)
            let du1 = dFdx(self.v_uv)
            let du2 = dFdy(self.v_uv)
            let cut = self.cut_coverage(tex.w, self.leaf_cutoff(0.5, 0.36, du1 * texels, du2 * texels))
            // A gap between the leaves, most of a card, is not lit: every
            // screen derivative is taken above this return.
            if cut <= 0.0 {
                self.clip()
                return vec4(0.0, 0.0, 0.0, 0.0)
            }
            let v = normalize(self.eye.xyz - wp)
            var n = normalize(self.v_csm_n)
            // Cards are two-sided: light the side the camera sees. Crown
            // normals stay as authored: the far half of a crown faces away
            // from the camera and from the sun, and that is its volume.
            if self.crown < 0.5 && dot(n, v) < 0.0 { n = n * (0.0 - 1.0) }
            // The leaf's own relief (its cup, its midrib) on the crown's
            // broad normal: each leaf then catches the light by itself. Solid
            // parts (a trunk, a post) keep their smooth normal.
            let broad = n
            if self.alpha_mode > 0.5 && self.surface_on > 0.5 && self.normal_scale > 0.0001 { n = self.leaf_relief(n, dp1, dp2, du1, du2) }
            let l = normalize(self.light_dir)
            let ndl = dot(n, l)
            let sp = self.v_spos.xy / max(self.v_spos.w, 0.000001)
            let ao_pack = self.screen_ao_pack(vec2(sp.x * 0.5 + 0.5, 0.5 - sp.y * 0.5))
            let vis = self.csm_vis_fast(wp, n, max(ndl, 0.0)) * self.screen_ao_contact(ao_pack)
            // The copy's own tint and adjust (a scatter varies its crowns).
            // A crown's vertex colour is its occlusion (inner and underside
            // leaves darker), which shades the ambient and the light through
            // the leaves rather than the leaf's own colour.
            var vertex_color = self.to_lin(self.v_tint.xyz)
            var ao = clamp(mix(self.v_tint.w, 1.0, self.surface_on), 0.0, 1.0)
            if self.crown > 0.5 {
                ao = clamp(self.v_tint.y, 0.0, 1.0)
                vertex_color = vec3(1.0, 1.0, 1.0)
            }
            let albedo = self.color_adjust(self.to_scene(tex.xyz) * vertex_color, self.tint, self.color_adjust_ctl)
            let back = max(dot(v * (0.0 - 1.0), l), 0.0)
            var through = vec3(1.0, 1.0, 1.0) * (back * back * back * 0.5 * step(0.5, self.alpha_mode))
            if self.crown > 0.5 {
                // Sunlight through a leaf comes out yellow-green (the leaf
                // absorbs red and blue twice over), strongest through the
                // outer leaves and fading toward the crown's heart.
                through = vec3(1.1, 1.2, 0.45) * (back * back * back * 0.8 * ao)
            }
            // The authored thin-sheet response also belongs to swaying
            // meshes. Solid blades have no alpha cutout to identify them.
            let sheet = self.sheet_response()
            if sheet.w > 0.0 {
                let grazing = max(0.0 - ndl, 0.0)
                let forward = back * back * (0.26 + 0.74 * back)
                let backlight = (0.49 * grazing + 0.95 * forward) * ao
                through = mix(through, sheet.xyz * backlight, sheet.w)
            }
            var lit = self.foliage_lit(albedo, n, broad, v, l, wp, ao, ao_pack, vis, through)
            // Few leaves glow: the rest skip the read.
            if dot(self.emissive, self.emissive) > 0.0 {
                lit += self.to_scene(self.emissive_map.sample_grad_repeat(self.v_uv, du1 * self.lod_ctl.y, du2 * self.lod_ctl.y).xyz) * self.emissive
            }
            return self.csm_debug_view(vec4(self.scene_fogged(self.to_display(lit), self.v_fog, wp, self.fog_density), self.cut_alpha(cut)), wp, n)
        }

        fragment: fn() {
            self.fb0 = depth_clip(self.world, self.pixel(), self.depth_clip)
        }
    }
}
