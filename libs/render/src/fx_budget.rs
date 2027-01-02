//! What a tier spends at an effects quality below full.
//!
//! [`FxBudget::at`] takes a tier's budget ([`TierBudget`]) and a quality in 0..=1 (the governor's,
//! [`crate::thermometer::Thermometer`]) and gives everything the renderer spends on effects. At 1
//! it is the tier exactly as authored. Below it effects thin in the order that saves the most GPU
//! time for the least visible loss:
//!
//! * to 0.8: the planar mirror, light bounced and reflected over the radiance pyramid, clustered
//!   fog light, the relief march's finer steps;
//! * to 0.55: contact-hardening, sun cascades of every caster per frame (then the settled static
//!   ones with movers' silhouettes), screen-space reflections, the soft particle pass, occlusion;
//! * to 0.25: probe light, grass, far meshes, terrain paint, lamps per cluster, volumetric fog
//!   (into the plain haze), bloom, particles;
//! * to 0: silhouettes become blobs, the cascades draw in, temporal anti-aliasing becomes FXAA.
//!
//! The render resolution is not in it, and neither is anything a game reads. Continuous knobs are
//! uniforms and draw parameters: they move every frame at no cost. Knobs whose change draws
//! something again (the cascades' casters, the fog's own small target) move in coarse steps, and a
//! pass turns on again only [`HYSTERESIS`] above where it turned off.

use crate::quality_tier::{TierBudget, PLAIN_REFLECTION_GLOSS_FLOOR};

/// A pass comes back this far above the quality it was dropped at.
const HYSTERESIS: f32 = 0.04;

/// What is on or off, by the quality it is dropped below.
const MIRROR_AT: f32 = 0.94;
const CONE_AT: f32 = 0.86;
const PCSS_AT: f32 = 0.78;
const SOFT_VFX_AT: f32 = 0.74;
const REALTIME_SUN_AT: f32 = 0.70;
const REFLECTIONS_AT: f32 = 0.60;
const OCCLUSION_AT: f32 = 0.52;
const TRAMPLE_AT: f32 = 0.50;
const GI_AT: f32 = 0.45;
const FOG_AT: f32 = 0.30;
const SILHOUETTES_AT: f32 = 0.18;
const TEMPORAL_AT: f32 = 0.12;

/// The narrowest grass blade, screen pixels, at quality 0.
const FLOOR_GRASS_PIXELS: f32 = 12.0;
/// How far terrain blends its paint at quality 0, and just below full, metres.
const FLOOR_BLEND_REACH: f32 = 25.0;
const TOP_BLEND_REACH: f32 = 1000.0;
const FLOOR_CLUSTER_LIGHTS: f32 = 4.0;
/// The share of the distances whole meshes and their detail keep at quality 0: nearer cards show
/// their flatness and save little.
const FLOOR_DETAIL: f32 = 0.8;
const FLOOR_BLOOM_LEVELS: f32 = 2.0;
const FLOOR_GI_MS: f32 = 0.4;
/// Fewer contact steps than this find no contact worth their cost.
const MIN_CONTACT_TAPS: u32 = 3;

/// The passes that turn on and off, kept between qualities so that one holds its state inside the
/// hysteresis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Switches {
    mirror: bool,
    cone: bool,
    pcss: bool,
    soft_vfx: bool,
    realtime_sun: bool,
    reflections: bool,
    occlusion: bool,
    trample: bool,
    gi: bool,
    fog: bool,
    silhouettes: bool,
    temporal: bool,
}

impl Switches {
    const ON: Self = Self {
        mirror: true, cone: true, pcss: true, soft_vfx: true, realtime_sun: true, reflections: true,
        occlusion: true, trample: true, gi: true, fog: true, silhouettes: true, temporal: true,
    };

    fn at(self, q: f32) -> Self {
        let on = |was: bool, at: f32| q >= if was { at } else { at + HYSTERESIS };
        Self {
            mirror: on(self.mirror, MIRROR_AT),
            cone: on(self.cone, CONE_AT),
            pcss: on(self.pcss, PCSS_AT),
            soft_vfx: on(self.soft_vfx, SOFT_VFX_AT),
            realtime_sun: on(self.realtime_sun, REALTIME_SUN_AT),
            reflections: on(self.reflections, REFLECTIONS_AT),
            occlusion: on(self.occlusion, OCCLUSION_AT),
            trample: on(self.trample, TRAMPLE_AT),
            gi: on(self.gi, GI_AT),
            fog: on(self.fog, FOG_AT),
            silhouettes: on(self.silhouettes, SILHOUETTES_AT),
            temporal: on(self.temporal, TEMPORAL_AT),
        }
    }
}

/// Everything the renderer spends on effects at one quality ([`FxBudget::at`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FxBudget {
    /// The quality this is the budget of, 0..=1.
    pub quality: f32,
    /// The tier's budget with this quality's cuts in it. Its render scale is the tier's own.
    pub tier: TierBudget,
    /// Shares of the authored strengths. 0: the pass does not run.
    pub reflection_strength: f32,
    pub fog_strength: f32,
    pub ao_strength: f32,
    pub gi_strength: f32,
    /// Bloom's share; its chain still meters exposure at 0.
    pub bloom_strength: f32,
    /// The sun's cascades may draw every caster each frame (`GpuLightmapMode::Realtime`); without
    /// it a host's Realtime renders as OnChange.
    pub realtime_sun: bool,
    /// Particles may take their own soft pass.
    pub soft_vfx: bool,
    /// The share of each particle burst drawn.
    pub particle_scale: f32,
    /// Multiplier on the distances models keep their detail to.
    pub detail_distance_scale: f32,
    /// Multiplier on how many casters get a projected silhouette shadow.
    pub shadow_caster_scale: f32,
    /// Off: silhouettes degrade to blobs, which still ground what casts them.
    pub projected_shadows: bool,
    switches: Switches,
}

/// 0 at or below `from`, 1 at or above `to`.
fn ramp(q: f32, from: f32, to: f32) -> f32 {
    ((q - from) / (to - from)).clamp(0.0, 1.0)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// `value` in 0..=1 in `steps` equal steps, for knobs whose change draws something again.
fn stepped(value: f32, steps: f32) -> f32 {
    (value * steps).round() / steps
}

/// From `low` at 0 to `high` at 1 by equal ratios.
fn geometric(low: f32, high: f32, t: f32) -> f32 {
    low * (high / low).powf(t)
}

impl FxBudget {
    /// The tier as authored.
    pub fn full(tier: TierBudget) -> Self {
        Self {
            quality: 1.0,
            tier,
            reflection_strength: 1.0,
            fog_strength: 1.0,
            ao_strength: 1.0,
            gi_strength: 1.0,
            bloom_strength: 1.0,
            realtime_sun: true,
            soft_vfx: true,
            particle_scale: 1.0,
            detail_distance_scale: 1.0,
            shadow_caster_scale: 1.0,
            projected_shadows: true,
            switches: Switches::ON,
        }
    }

    /// `tier` at quality `q`, after a frame at this budget: a pass between its two thresholds
    /// stays as it is here.
    pub fn at(&self, tier: TierBudget, q: f32) -> Self {
        let q = if q.is_finite() { q.clamp(0.0, 1.0) } else { 1.0 };
        if q == 1.0 {
            return Self::full(tier);
        }
        let on = self.switches.at(q);
        let share = |on: bool, from: f32, to: f32| if on { ramp(q, from, to) } else { 0.0 };
        let mut b = tier;

        b.planar_mirror &= on.mirror;
        if !b.planar_mirror { b.planar_mirror_scale = 0.0; }
        // Rough receivers leave the reflections before the cone that widens them does.
        b.reflection_gloss_floor = b.reflection_gloss_floor.max(lerp(PLAIN_REFLECTION_GLOSS_FLOOR, 0.0, ramp(q, CONE_AT + HYSTERESIS, 1.0)));
        b.ssr_rough_cone &= on.cone;
        b.ssgi &= on.cone;
        b.volumetric_clustered &= on.cone;
        b.volumetric_wisps &= on.cone;
        b.relief_steps *= if q > 0.8 { lerp(0.5, 1.0, ramp(q, 0.8, 1.0)) } else { lerp(0.0, 0.5, ramp(q, 0.4, 0.8)) };
        if b.relief_steps < 1.0 { b.relief_steps = 0.0; }
        b.contact_taps = (b.contact_taps as f32 * ramp(q, 0.4, 0.95)).round() as u32;
        b.contact_shadows &= on.occlusion && b.contact_taps >= MIN_CONTACT_TAPS;
        if !b.contact_shadows { b.contact_taps = 0; }
        if !on.occlusion { b.ao = None; }

        b.pcss_shadows &= on.pcss;
        b.gi_budget_ms = b.gi_budget_ms.min(lerp(FLOOR_GI_MS, b.gi_budget_ms, ramp(q, GI_AT, 0.9)));
        b.bloom_levels = b.bloom_levels.min(lerp(FLOOR_BLOOM_LEVELS, b.bloom_levels as f32, ramp(q, 0.35, 0.75)).round() as usize);
        b.fog_steps = b.fog_steps.min((b.fog_steps * lerp(0.5, 1.0, ramp(q, FOG_AT, 0.95))).max(6.0));
        b.fog_march_pixels *= stepped(lerp(0.5, 1.0, ramp(q, 0.5, 0.95)), 4.0);

        b.grass_pixels = b.grass_pixels.max(lerp(FLOOR_GRASS_PIXELS, b.grass_pixels, ramp(q, 0.1, 0.75)));
        if !on.trample { b.trample = None; }
        b.impostor_scale *= stepped(lerp(FLOOR_DETAIL, 1.0, ramp(q, 0.1, 0.6)), 20.0);
        if q < 0.92 { b.terrain_blend_reach = b.terrain_blend_reach.min(geometric(FLOOR_BLEND_REACH, TOP_BLEND_REACH, ramp(q, 0.1, 0.92))); }
        b.lights_per_cluster = b.lights_per_cluster.min(geometric(FLOOR_CLUSTER_LIGHTS, (b.lights_per_cluster as f32).max(FLOOR_CLUSTER_LIGHTS), ramp(q, 0.15, 0.7)).round() as usize);
        b.csm_range *= stepped(lerp(0.6, 1.0, ramp(q, 0.05, 0.25)), 5.0);
        b.temporal_aa &= on.temporal;

        Self {
            quality: q,
            tier: b,
            reflection_strength: share(on.reflections, REFLECTIONS_AT, 0.82),
            fog_strength: share(on.fog, FOG_AT, 0.55),
            ao_strength: share(on.occlusion, OCCLUSION_AT, 0.72),
            gi_strength: share(on.gi, GI_AT, 0.62),
            bloom_strength: ramp(q, 0.2, 0.5),
            realtime_sun: on.realtime_sun,
            soft_vfx: on.soft_vfx,
            particle_scale: lerp(0.25, 1.0, ramp(q, 0.1, 0.55)),
            detail_distance_scale: stepped(lerp(FLOOR_DETAIL, 1.0, ramp(q, 0.1, 0.5)), 10.0),
            shadow_caster_scale: lerp(0.3, 1.0, ramp(q, 0.05, 0.4)),
            projected_shadows: on.silhouettes,
            switches: on,
        }
    }

    /// What this quality has thinned so far, in a few words: a governor that degrades silently
    /// reads as a bug.
    pub fn note(&self) -> &'static str {
        match self.quality {
            q if q >= 1.0 => "all effects",
            q if q >= 0.8 => "thinner mirrors and relief",
            q if q >= 0.55 => "+ simpler shadows, reflections and occlusion",
            q if q >= 0.25 => "+ thinner grass, haze, glow and far detail",
            _ => "+ blob shadows and plain light",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quality_tier::GraphicsTier;
    use makepad_draw::GpuBackend;

    /// Qualities from full to none in steps finer than any band.
    fn descent(tier: TierBudget) -> Vec<FxBudget> {
        let mut at = FxBudget::full(tier);
        (0..=1000).map(|i| { at = at.at(tier, 1.0 - i as f32 / 1000.0); at }).collect()
    }

    fn budgets() -> impl Iterator<Item = TierBudget> {
        GraphicsTier::ALL.into_iter().flat_map(|t| [GpuBackend::Metal, GpuBackend::WebGl].map(|b| t.budget_for_backend(b)))
    }

    #[test]
    fn full_quality_is_the_tier_as_authored() {
        for tier in budgets() {
            let low = FxBudget::full(tier).at(tier, 0.0);
            assert_eq!(low.at(tier, 1.0), FxBudget::full(tier));
            assert_eq!(FxBudget::full(tier).tier, tier);
            assert_eq!(low.at(tier, f32::NAN), FxBudget::full(tier));
        }
    }

    #[test]
    fn less_quality_never_costs_more_in_any_dimension_and_keeps_the_resolution() {
        for tier in budgets() {
            for w in descent(tier).windows(2) {
                let (a, b) = (&w[0], &w[1]);
                let q = b.quality;
                let (x, y) = (&a.tier, &b.tier);
                assert_eq!((y.render_scale, y.csm_resolution, y.max_anisotropy), (tier.render_scale, tier.csm_resolution, tier.max_anisotropy), "{q}: no target or sampler changes size");
                assert!(y.impostor_scale <= x.impostor_scale && y.grass_pixels >= x.grass_pixels && y.terrain_blend_reach <= x.terrain_blend_reach, "{q}");
                assert!(y.csm_range <= x.csm_range && y.relief_steps <= x.relief_steps && y.lights_per_cluster <= x.lights_per_cluster, "{q}");
                assert!(y.fog_steps <= x.fog_steps && y.fog_march_pixels <= x.fog_march_pixels && y.gi_budget_ms <= x.gi_budget_ms, "{q}");
                assert!(y.bloom_levels <= x.bloom_levels && y.contact_taps <= x.contact_taps && y.reflection_gloss_floor >= x.reflection_gloss_floor, "{q}");
                assert!(y.planar_mirror_scale <= x.planar_mirror_scale && y.ao.is_some() <= x.ao.is_some() && y.trample.is_some() <= x.trample.is_some(), "{q}");
                for (x, y) in [
                    (x.contact_shadows, y.contact_shadows), (x.ssgi, y.ssgi), (x.ssr_rough_cone, y.ssr_rough_cone),
                    (x.volumetric_clustered, y.volumetric_clustered), (x.volumetric_wisps, y.volumetric_wisps),
                    (x.pcss_shadows, y.pcss_shadows), (x.temporal_aa, y.temporal_aa), (x.planar_mirror, y.planar_mirror),
                    (a.realtime_sun, b.realtime_sun), (a.soft_vfx, b.soft_vfx), (a.projected_shadows, b.projected_shadows),
                ] {
                    assert!(x || !y, "{q}: a pass came back on the way down");
                }
                for (x, y) in [
                    (a.reflection_strength, b.reflection_strength), (a.fog_strength, b.fog_strength), (a.ao_strength, b.ao_strength),
                    (a.gi_strength, b.gi_strength), (a.bloom_strength, b.bloom_strength), (a.particle_scale, b.particle_scale),
                    (a.detail_distance_scale, b.detail_distance_scale), (a.shadow_caster_scale, b.shadow_caster_scale),
                ] {
                    assert!(y <= x && y >= 0.0, "{q}: {x} -> {y}");
                }
                assert!(y.ssr_rough_cone || y.reflection_gloss_floor >= PLAIN_REFLECTION_GLOSS_FLOOR, "{q}: rough receivers reflect without the cone");
            }
        }
    }

    #[test]
    fn strengths_fade_out_before_their_passes_stop_and_the_floor_still_draws_a_world() {
        for tier in budgets() {
            let down = descent(tier);
            for w in down.windows(2) {
                let (a, b) = (&w[0], &w[1]);
                for (name, x, y) in [("reflections", a.reflection_strength, b.reflection_strength), ("fog", a.fog_strength, b.fog_strength),
                    ("occlusion", a.ao_strength, b.ao_strength), ("probe light", a.gi_strength, b.gi_strength), ("bloom", a.bloom_strength, b.bloom_strength)] {
                    assert!(x - y < 0.02, "{name} drops {x} -> {y} at {}", b.quality);
                }
                assert!(a.tier.ao.is_none() || b.tier.ao.is_some() || a.ao_strength < 0.02);
            }
            let floor = down.last().unwrap();
            assert!(floor.particle_scale > 0.0 && floor.shadow_caster_scale > 0.0 && floor.tier.csm_range > 0.0);
            assert!(floor.tier.impostor_scale >= 0.8 * tier.impostor_scale && floor.tier.lights_per_cluster >= 1);
            assert!(!floor.realtime_sun && !floor.projected_shadows && !floor.tier.temporal_aa);
            assert_eq!((floor.reflection_strength, floor.fog_strength, floor.ao_strength, floor.gi_strength, floor.bloom_strength), (0.0, 0.0, 0.0, 0.0, 0.0));
        }
    }

    /// The knobs whose change draws the cascades again or reallocates the fog's target move a few
    /// times over the whole range, and no pass flaps on a quality that wavers.
    #[test]
    fn costly_knobs_move_in_few_steps_and_passes_do_not_flap() {
        let tier = GraphicsTier::Ultra.budget_for_backend(GpuBackend::Metal);
        let down = descent(tier);
        let moves = |of: &dyn Fn(&FxBudget) -> f32| down.windows(2).filter(|w| of(&w[0]) != of(&w[1])).count();
        assert!(moves(&|b| b.tier.fog_march_pixels) <= 2);
        assert!(moves(&|b| b.tier.csm_range) <= 2);
        assert!(moves(&|b| b.tier.impostor_scale) <= 9);
        assert!(moves(&|b| b.detail_distance_scale) <= 4);
        for i in 0..=100 {
            let centre = i as f32 / 100.0;
            let mut at = FxBudget::full(tier).at(tier, centre);
            let mut turns = 0;
            for k in 0..40 {
                let next = at.at(tier, centre + if k % 2 == 0 { 0.015 } else { -0.015 });
                turns += (next.switches != at.switches) as usize;
                at = next;
            }
            assert!(turns <= 2, "passes flap at {centre}");
        }
    }

    #[test]
    fn every_band_says_what_it_thinned() {
        let tier = GraphicsTier::High.budget_for_backend(GpuBackend::Metal);
        let mut notes: Vec<_> = descent(tier).iter().map(|b| b.note()).collect();
        notes.dedup();
        assert_eq!(notes.len(), 5, "{notes:?}");
    }
}
