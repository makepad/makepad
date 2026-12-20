//! SceneWeathering: the weather every lit lane wears, worked out per pixel in
//! world space (metres) from the scene's `WeatherState` (`weather`,
//! `weather_ctl`, bound with the cluster uniforms) and the material's
//! porosity and wear (`weather_mat`). It reads no texture: the hollows, the
//! streaks and the tide line are value noise of world position.
//!
//! - A film of water: a porous surface drinks it (darker, barely glossier),
//!   a sealed one keeps its colour under a glossy film whose smooth face
//!   fills the micro-relief (the mapped normal flattens toward the surface).
//! - Puddles in the hollows of level ground near `ground_y`, filled from the
//!   lowest up: mirror-smooth, level and not metallic.
//! - Runoff streaks down walls, broken along their length.
//! - Rising damp: a band up from the ground with a ragged tide line, and a
//!   little grime at the foot of walls.
//! - Edge wear: where the geometric normal turns fast per metre (a bevel,
//!   a corner) the surface lightens toward a worn substrate.
//!
//! Dry (all zero, the default) costs one uniform branch and shades exactly
//! as before. The Rust functions below are the CPU twins of the shader's
//! response curves, for the tests.

use super::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    mod.draw.SceneWeathering = {
        // wetness, rain, puddle level (0..1), rising damp height (m)
        weather: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // ground height (m), on, the scene's edge wear, 0
        weather_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // The material's porosity and wear (0..1); negative: worked out
        // from its roughness and metal / the scene's wear.
        weather_mat: uniform(vec4(-1.0, -1.0, 0.0, 0.0))

        weather_hash: fn(p: vec2) -> float {
            return fract(sin(dot(p, vec2(41.37, 289.13))) * 43758.5453)
        }
        weather_noise: fn(p: vec2) -> float {
            let i = floor(p)
            let f = fract(p)
            let u = f * f * (vec2(3.0, 3.0) - f * 2.0)
            let a = mix(self.weather_hash(i), self.weather_hash(i + vec2(1.0, 0.0)), u.x)
            let b = mix(self.weather_hash(i + vec2(0.0, 1.0)), self.weather_hash(i + vec2(1.0, 1.0)), u.x)
            return mix(a, b, u.y)
        }
        // A rough dielectric is porous (plaster, brick, wood); a smooth one
        // or any metal is sealed.
        weather_porosity: fn(rough: float, metal: float) -> float {
            if self.weather_mat.x >= 0.0 { return clamp(self.weather_mat.x, 0.0, 1.0) }
            return (1.0 - clamp(metal, 0.0, 1.0)) * smoothstep(0.25, 0.85, rough)
        }
        // (film, puddle, damp, edge wear) at world point `wp` of geometric
        // normal `gn`, each 0..1.
        weather_at: fn(wp: vec3, gn: vec3) -> vec4 {
            if self.weather_ctl.y < 0.5 { return vec4(0.0, 0.0, 0.0, 0.0) }
            let w = self.weather
            let up = gn.y
            let height = wp.y - self.weather_ctl.x
            // Rain reaches what faces the sky; an overhang's underside stays drier.
            var film = w.x * mix(0.3, 1.0, smoothstep(-0.35, 0.35, up))
            // Along a wall's face, horizontally: the streaks' and the tide line's axis.
            let side = vec2(0.0 - gn.z, gn.x)
            let along = dot(wp.xz, side / max(length(side), 0.0001))
            let wall = 1.0 - smoothstep(0.45, 0.8, abs(up))
            // Runoff: narrow columns stretched down the wall, broken along their length.
            let column = self.weather_noise(vec2(along * 2.3, wp.y * 0.12))
            let breaks = self.weather_noise(vec2(along * 2.3 + 17.0, wp.y * 0.9))
            film = max(film, smoothstep(0.58, 0.82, column) * mix(0.55, 1.0, breaks) * wall * max(w.y, w.x * 0.35))
            var wear = self.weather_ctl.z
            if self.weather_mat.y >= 0.0 { wear = self.weather_mat.y }
            // Rising damp up to a ragged tide line; grime at the foot of a wall.
            var damp = wear * 0.4 * (1.0 - smoothstep(0.0, 0.6, height)) * step(-0.25, height) * wall
            if w.w > 0.0 {
                let tide = w.w * (0.75 + 0.5 * self.weather_noise(vec2(along * 0.9, 3.7)))
                damp = max(damp, (1.0 - smoothstep(tide * 0.7, tide, height)) * step(-0.25, height) * mix(0.6, 1.0, wall))
            }
            // Puddles: the hollows of level ground near the ground height,
            // the deepest first.
            var puddle = 0.0
            if w.z > 0.0 {
                let level = smoothstep(0.9, 0.98, up) * (1.0 - smoothstep(0.1, 0.6, abs(height)))
                let hollow = self.weather_noise(wp.xz * 0.31) * 0.65 + self.weather_noise(wp.xz * 1.37 + vec2(5.2, 1.3)) * 0.35
                puddle = level * smoothstep(1.0 - w.z, 1.0 - w.z + 0.06, hollow)
            }
            // Edge wear: how fast the geometric normal turns per metre.
            let dn = abs(dFdx(gn)) + abs(dFdy(gn))
            let dp = abs(dFdx(wp)) + abs(dFdy(wp))
            let bend = (dn.x + dn.y + dn.z) / max(dp.x + dp.y + dp.z, 0.0001)
            let edge = smoothstep(0.6, 3.0, bend) * wear
            return clamp(vec4(film, puddle, damp, edge), vec4(0.0, 0.0, 0.0, 0.0), vec4(1.0, 1.0, 1.0, 1.0))
        }
        // The wet albedo: a porous surface drinks the water and darkens
        // more; worn edges lighten toward the substrate.
        weather_albedo: fn(albedo: vec3, wx: vec4, porosity: float) -> vec3 {
            let wet = max(wx.x, max(wx.y, wx.z))
            let dark = (1.0 - wet * mix(0.12, 0.55, porosity)) * (1.0 - 0.15 * wx.y)
            let worn = min(albedo * 1.3 + vec3(0.04, 0.04, 0.04), vec3(1.0, 1.0, 1.0))
            return mix(albedo, worn, wx.w * 0.6) * dark
        }
        // The film fills the micro-relief: a sealed surface glosses to the
        // water's own roughness, a porous one only part way; standing water
        // is a mirror; a dry worn edge roughens a little.
        weather_rough: fn(rough: float, wx: vec4, porosity: float) -> float {
            let wet = max(wx.x, wx.z * 0.6)
            let film = mix(0.08, 0.45, porosity)
            let r = mix(rough, min(rough, film), wet)
            return clamp(mix(r, 0.03, wx.y) + wx.w * 0.12 * (1.0 - wet), 0.0, 1.0)
        }
        // Water over a metal hides it.
        weather_metal: fn(metal: float, wx: vec4) -> float {
            return metal * (1.0 - wx.y)
        }
        // Standing water is level; a film half fills a sealed surface's relief.
        weather_normal: fn(n: vec3, gn: vec3, wx: vec4, porosity: float) -> vec3 {
            let settle = max(wx.y, wx.x * (1.0 - porosity) * 0.5)
            let toward = mix(gn, vec3(0.0, 1.0, 0.0), wx.y)
            return normalize(mix(n, toward, settle))
        }
        // A lane without a material model (cube, terrain, the skinned
        // atlas lane): the albedo's share only, at a rough dielectric.
        weather_albedo_at: fn(albedo: vec3, wp: vec3, gn: vec3) -> vec3 {
            let wx = self.weather_at(wp, gn)
            return self.weather_albedo(albedo, wx, self.weather_porosity(0.8, 0.0))
        }
        // The same, as a factor on an already lit colour whose every term
        // carries the albedo (the cube lane).
        weather_shade_factor: fn(wp: vec3, gn: vec3) -> vec3 {
            return self.weather_albedo_at(vec3(1.0, 1.0, 1.0), wp, gn)
        }
    }
}

/// The scene's `weather` and `weather_ctl` uniforms: zero (off) when dry.
pub(crate) fn weather_uniforms(state: &makepad_scene::WeatherState) -> [[f32; 4]; 2] {
    let s = state.sanitized();
    if !s.active() {
        return [[0.0; 4]; 2];
    }
    [[s.wetness, s.rain, s.puddle_level, s.damp_height], [s.ground_y, 1.0, s.wear, 0.0]]
}

/// A material's `weather_mat`: porosity and wear, negative where it sets none.
pub(crate) fn weather_material(porosity: Option<f32>, wear: Option<f32>) -> [f32; 4] {
    let unit = |v: Option<f32>| v.filter(|v| v.is_finite()).map_or(-1.0, |v| v.clamp(0.0, 1.0));
    [unit(porosity), unit(wear), 0.0, 0.0]
}

/// CPU twin of `weather_porosity` without a material override.
#[cfg(test)]
fn porosity(rough: f32, metal: f32) -> f32 {
    let t = ((rough - 0.25) / 0.6).clamp(0.0, 1.0);
    (1.0 - metal.clamp(0.0, 1.0)) * t * t * (3.0 - 2.0 * t)
}

/// CPU twin of `weather_albedo`'s darkening for (film, puddle, damp, wear).
#[cfg(test)]
fn albedo(albedo: f32, wx: [f32; 4], porosity: f32) -> f32 {
    let wet = wx[0].max(wx[1]).max(wx[2]);
    let dark = (1.0 - wet * (0.12 + (0.55 - 0.12) * porosity)) * (1.0 - 0.15 * wx[1]);
    let worn = (albedo * 1.3 + 0.04).min(1.0);
    (albedo + (worn - albedo) * wx[3] * 0.6) * dark
}

/// CPU twin of `weather_rough`.
#[cfg(test)]
fn rough(rough: f32, wx: [f32; 4], porosity: f32) -> f32 {
    let wet = wx[0].max(wx[2] * 0.6);
    let film = 0.08 + (0.45 - 0.08) * porosity;
    let r = rough + (rough.min(film) - rough) * wet;
    (r + (0.03 - r) * wx[1] + wx[3] * 0.12 * (1.0 - wet)).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wet_porous_surfaces_darken_more_and_sealed_ones_gloss_more() {
        let (plaster, tile) = (porosity(0.9, 0.0), porosity(0.2, 0.0));
        assert!(plaster > 0.95 && tile == 0.0, "rough dielectrics are porous, smooth ones sealed: {plaster} {tile}");
        assert_eq!(porosity(0.9, 1.0), 0.0, "a metal is sealed");
        let dry = [0.0; 4];
        let soaked = [1.0, 0.0, 0.0, 0.0];
        assert_eq!(albedo(0.5, dry, plaster), 0.5, "dry is the authored albedo");
        assert_eq!(rough(0.7, dry, plaster), 0.7, "dry is the authored roughness");
        let (wet_plaster, wet_tile) = (albedo(0.5, soaked, plaster), albedo(0.5, soaked, tile));
        assert!(wet_plaster < wet_tile && wet_tile < 0.5, "porous darkens more: {wet_plaster} < {wet_tile} < 0.5");
        assert!(wet_plaster < 0.25, "a soaked porous surface loses about half its albedo: {wet_plaster}");
        // Roughness tightens with the film; a sealed surface glosses further.
        let (rp, rt) = (rough(0.9, soaked, plaster), rough(0.9, soaked, tile));
        assert!(rt < rp && rp < 0.9, "wet roughness tightens, a sealed one most: {rt} < {rp} < 0.9");
        assert!((rt - 0.08).abs() < 1.0e-6, "a sealed film is the water's own gloss: {rt}");
        // The darkening grows monotonically with the wetness.
        let mut last = 1.0;
        for i in 0..=10 {
            let a = albedo(1.0, [i as f32 / 10.0, 0.0, 0.0, 0.0], plaster);
            assert!(a <= last, "monotone darkening at wetness {i}/10");
            last = a;
        }
    }

    #[test]
    fn puddles_are_mirrors_and_worn_edges_lighten() {
        let puddle = [0.0, 1.0, 0.0, 0.0];
        assert!((rough(0.8, puddle, 0.5) - 0.03).abs() < 1.0e-6, "standing water is a mirror");
        let worn = albedo(0.4, [0.0, 0.0, 0.0, 1.0], 0.5);
        assert!(worn > 0.4 && worn <= 1.0, "a worn edge lightens: {worn}");
        assert!(rough(0.5, [0.0, 0.0, 0.0, 1.0], 0.5) > 0.5, "a dry worn edge roughens");
    }

    #[test]
    fn dry_weather_binds_off_and_materials_default_to_derived() {
        assert_eq!(weather_uniforms(&makepad_scene::WeatherState::default()), [[0.0; 4]; 2]);
        let rain = makepad_scene::WeatherState { wetness: 0.8, rain: 1.0, puddle_level: 0.5, damp_height: 0.6, ground_y: 2.0, wear: 0.3 };
        assert_eq!(weather_uniforms(&rain), [[0.8, 1.0, 0.5, 0.6], [2.0, 1.0, 0.3, 0.0]]);
        assert_eq!(weather_material(None, None), [-1.0, -1.0, 0.0, 0.0]);
        assert_eq!(weather_material(Some(2.0), Some(f32::NAN)), [1.0, -1.0, 0.0, 0.0]);
    }
}
