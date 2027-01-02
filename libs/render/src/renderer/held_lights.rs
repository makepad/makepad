//! The local lights on the held models: the first-person list is drawn over
//! the finished world without its light clusters, so the few lamps and
//! flashes that matter at arm's length are picked here, once per view.

use super::*;
use crate::lightmap::LmLight;

/// Lamps the held-model shader evaluates.
pub(super) const HELD_LAMPS: usize = 3;

const LAMP_POS: [LiveId; HELD_LAMPS] = [id!(lamp_pos_a), id!(lamp_pos_b), id!(lamp_pos_c)];
const LAMP_COLOR: [LiveId; HELD_LAMPS] = [id!(lamp_color_a), id!(lamp_color_b), id!(lamp_color_c)];

/// What the holder's place and use of the held models do to their light.
pub(super) struct HeldLight {
    /// Eased sun visibility at the first-person camera.
    pub(super) sun: f32,
    /// Gain on the emissive parts.
    glow: f32,
}

impl Default for HeldLight {
    fn default() -> Self {
        Self { sun: 1.0, glow: 1.0 }
    }
}

/// Position with reach, and colour, as the shader reads one lamp.
type HeldLamp = ([f32; 4], [f32; 4]);

/// A lamp's cone toward `at`, folded into its colour: a held model is small
/// against any spot's footprint.
fn cone_toward(light: &LmLight, at: Vec3f) -> f32 {
    let away = at - light.pos;
    if away.length() < 1.0e-4 || light.dir.length() < 1.0e-4 {
        return 1.0;
    }
    let cosine = away.normalize().dot(light.dir.normalize());
    let part = match light.cone {
        Some((inner, outer)) => {
            let (inner, outer) = (inner.to_radians().cos(), outer.to_radians().cos());
            ((cosine - outer) / (inner - outer).max(1.0e-5)).clamp(0.0, 1.0).powi(2)
        }
        None => cosine.max(0.0).powi(2),
    };
    if light.cone.is_some() { part } else { 1.0 + (part - 1.0) * light.spot.clamp(0.0, 1.0) }
}

/// The strongest lamps at `at`. What the first lamp left out would add is
/// taken off every one kept, so a lamp enters and leaves the list at zero
/// while the player walks. A lamp with its own shadow map, an area emitter
/// and a candela-rated asset light stay out: nothing here can tell whether a
/// wall stands before the first, and the others have a different falloff.
fn pick(lights: &[LmLight], at: Vec3f) -> [HeldLamp; HELD_LAMPS] {
    let mut best: [(f32, Option<&LmLight>); HELD_LAMPS + 1] = [(0.0, None); HELD_LAMPS + 1];
    for light in lights {
        if light.shadows || light.area.is_some() || light.spot < 0.0 || light.radius <= 0.0 {
            continue;
        }
        let near = 1.0 - (light.pos - at).length() / light.radius;
        if near <= 0.0 {
            continue;
        }
        let peak = light.color.x.max(light.color.y).max(light.color.z);
        let weight = peak * near * near * cone_toward(light, at);
        let Some(slot) = best.iter().position(|(w, _)| weight > *w) else { continue };
        best[slot..].rotate_right(1);
        best[slot] = (weight, Some(light));
    }
    let floor = best[HELD_LAMPS].0;
    std::array::from_fn(|i| {
        let (weight, Some(light)) = best[i] else { return ([0.0, 0.0, 0.0, 1.0], [0.0; 4]) };
        let color = light.color * (cone_toward(light, at) * (weight - floor) / weight);
        ([light.pos.x, light.pos.y, light.pos.z, light.radius], [color.x, color.y, color.z, 1.0])
    })
}

impl Renderer {
    /// Light the emissive parts of the held models by `gain` (1 = as
    /// authored): a barrel or a charge cell that flares with each use.
    pub fn set_view_model_glow(&mut self, gain: f32) {
        self.held_light.glow = gain;
    }

    /// Bind the lamps and the glow for the held models drawn at `at` (world).
    pub(super) fn bind_held_lights(&self, cx: &Cx, draw: &mut DrawSceneViewModel, at: Vec3f) {
        for (i, (pos, color)) in pick(&self.frame_lights, at).iter().enumerate() {
            draw.draw_vars.set_uniform(cx, LAMP_POS[i], pos);
            draw.draw_vars.set_uniform(cx, LAMP_COLOR[i], color);
        }
        draw.draw_vars.set_uniform(cx, id!(glow), &[self.held_light.glow]);
        draw.draw_vars.set_uniform(cx, id!(lod_ctl), &self.clustered.lod_ctl);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lamp(x: f32, strength: f32) -> LmLight {
        LmLight::omni(vec3f(x, 0.0, 0.0), vec3f(strength, 0.5 * strength, 0.0), 8.0)
    }

    #[test]
    fn the_strongest_lamps_light_the_held_model_and_change_without_a_step() {
        let at = Vec3f::default();
        assert!(pick(&[], at).iter().all(|(_, color)| color[..3] == [0.0; 3]), "no lamp adds nothing");
        // A flash at the muzzle outranks every lamp of the room.
        let room = [lamp(6.0, 1.0), lamp(4.0, 1.0), lamp(7.0, 1.0), lamp(5.0, 1.0)];
        let flash = LmLight::omni(vec3f(0.5, 0.0, 0.0), vec3f(9.0, 6.0, 2.0), 5.0);
        let mut lights = room.to_vec();
        lights.push(flash);
        let picked = pick(&lights, at);
        assert_eq!(picked.map(|(pos, _)| pos[0]), [0.5, 4.0, 5.0]);
        // The third and fourth trade places at zero, on both sides of the swap.
        for x in [5.999, 6.001] {
            let picked = pick(&[lamp(2.0, 1.0), lamp(3.0, 1.0), lamp(x, 1.0), lamp(-6.0, 1.0)], at);
            assert!(picked[2].1[0] < 0.01, "the entering lamp starts dark: {picked:?}");
        }
    }

    #[test]
    fn a_shadowed_lamp_and_the_dark_side_of_a_spot_stay_off_the_held_model() {
        let at = Vec3f::default();
        let shadowed = LmLight { shadows: true, ..lamp(1.0, 1.0) };
        let spot = |dir| LmLight { dir, cone: Some((20.0, 40.0)), ..lamp(2.0, 1.0) };
        let lit = |light| pick(&[light], at)[0].1[0];
        assert_eq!(lit(shadowed), 0.0);
        assert_eq!(lit(spot(vec3f(1.0, 0.0, 0.0))), 0.0);
        assert!((lit(spot(vec3f(-1.0, 0.0, 0.0))) - 1.0).abs() < 1.0e-5);
    }
}
