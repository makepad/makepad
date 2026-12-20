//! Built-in looks: five named moods, each a complete set of the world's
//! presentation values (sun, sky, lighting policy, weather, volume fog,
//! reflections, probe GI and colour grade) written in the scene's own types.
//! A look holds no state of its own: applying one writes those values, and
//! anything authored after it overrides them key by key. Pure data,
//! application-neutral.
#![forbid(unsafe_code)]
use crate::*;
use makepad_math::*;

/// Every built-in look, by name.
pub const LOOK_PRESETS: [&str; 5] = ["golden_hour_interior", "overcast_wet", "moonlit_cathedral", "clean_daylight", "neon_noir"];

/// One look: the values it writes, each in the type its consumer reads.
#[derive(Clone, Copy)]
pub struct LookPreset {
    pub name: &'static str,
    pub sun: SunConfig,
    pub sky: SkyConfig,
    pub lighting: LightingConfig,
    pub weather: WeatherState,
    pub fog: VolumeFog,
    pub reflections: SsrSettings,
    /// Probe GI; a settled look needs it on, since the settled field bakes
    /// through the probe tracer.
    pub gi: Option<GiSettings>,
    pub grade: ColorGrade,
}

/// A built-in look by name; case, spaces, `-` and `_` do not matter
/// ("Golden hour interior" is `golden_hour_interior`). None for a name that
/// is not one of [`LOOK_PRESETS`].
pub fn look_preset(name: &str) -> Option<LookPreset> {
    let key: String = name.trim().chars().map(|c| if c == ' ' || c == '-' { '_' } else { c.to_ascii_lowercase() }).collect();
    let name = *LOOK_PRESETS.iter().find(|n| **n == key)?;
    let sky = |top: [f32; 3], horizon: [f32; 3], ground: [f32; 3], bottom: [f32; 3], fog: f32| SkyConfig {
        top: vec4(top[0], top[1], top[2], 1.0),
        horizon: vec4(horizon[0], horizon[1], horizon[2], 1.0),
        ground: vec4(ground[0], ground[1], ground[2], 1.0),
        ground_bottom: vec4(bottom[0], bottom[1], bottom[2], 1.0),
        fog,
        ..SkyConfig::default()
    };
    let fog = |density: f32, shafts: f32, color: [f32; 3], anisotropy: f32| VolumeFog { density, shafts, color, anisotropy, ..VolumeFog::default() };
    let reflections = |strength: f32| SsrSettings { strength, ..SsrSettings::default() };
    // `dark_preserve` is the share of a dark scene's shortfall the meter
    // leaves dark (1 - `dark_compensation`); `grain` is the lens grain at
    // full exposure gain; `bloom` multiplies the renderer's stock share.
    let grade = |bloom: f32, dark_preserve: f32, grain: f32, saturation: f32, shadow_warmth: f32| ColorGrade {
        bloom,
        saturation,
        shadow_warmth,
        meter: ExposureSettings { dark_compensation: 1.0 - dark_preserve, ..ExposureSettings::default() },
        lens: LensSettings { grain, ..LensSettings::default() },
        ..ColorGrade::default()
    };
    let lighting = |mode: LightingMode, pcss: PcssConfig| LightingConfig { mode, pcss: Some(pcss), ..LightingConfig::default() };
    let sun = |dir: Vec3f, color: Vec3f, ambient: Vec3f, shadow_alpha: f32| SunConfig {
        latitude: 52.0,
        dir: Some(dir.normalize()),
        color: Some(color),
        ambient: Some(ambient),
        shadow_alpha: Some(shadow_alpha),
        ..SunConfig::default()
    };
    let preset = match name {
        // A low amber sun (16 degrees up) raking through the openings,
        // against a cool sky fill; the indirect light baked and settled.
        "golden_hour_interior" => LookPreset {
            name,
            sun: sun(vec3f(0.596, 0.276, -0.755), vec3f(1.74, 1.16, 0.62), vec3f(0.34, 0.40, 0.50), 0.92),
            sky: sky([0.36, 0.50, 0.66], [0.94, 0.74, 0.52], [0.40, 0.33, 0.27], [0.17, 0.15, 0.13], 0.0018),
            lighting: lighting(LightingMode::Settled, PcssConfig::default()),
            weather: WeatherState { wetness: 0.2, damp_height: 0.4, ..WeatherState::default() },
            fog: fog(0.012, 1.4, [1.0, 0.92, 0.82], 0.6),
            reflections: reflections(0.9),
            gi: Some(GiSettings::default()),
            grade: ColorGrade { highlight_warmth: 0.1, ..grade(1.0, 0.65, 0.3, 0.98, -0.15) },
        },
        // A soft cool key under cloud, most of the light from the sky; a
        // wide sun disc softens the shadows; rain on the ground.
        "overcast_wet" => LookPreset {
            name,
            sun: sun(vec3f(0.42, 0.74, -0.52), vec3f(0.86, 0.92, 1.0), vec3f(0.60, 0.64, 0.70), 0.45),
            sky: sky([0.55, 0.59, 0.63], [0.70, 0.72, 0.72], [0.36, 0.38, 0.36], [0.17, 0.19, 0.18], 0.0035),
            lighting: lighting(LightingMode::Dynamic, PcssConfig { sun_angular_tan: 0.04, max_penumbra: 0.45, ..PcssConfig::default() }),
            weather: WeatherState { wetness: 0.78, rain: 0.35, puddle_level: 0.55, ..WeatherState::default() },
            fog: fog(0.018, 0.4, [0.78, 0.82, 0.86], 0.3),
            reflections: reflections(1.0),
            gi: None,
            grade: ColorGrade { contrast: 0.96, ..grade(0.75, 0.45, 0.25, 0.92, -0.2) },
        },
        // High silver-blue moonlight through tall openings, deep shadow,
        // shafts in the haze; the indirect light settled.
        "moonlit_cathedral" => LookPreset {
            name,
            sun: sun(vec3f(-0.30, 0.85, -0.43), vec3f(0.55, 0.65, 0.92), vec3f(0.06, 0.075, 0.12), 0.95),
            sky: sky([0.02, 0.035, 0.08], [0.09, 0.13, 0.22], [0.05, 0.06, 0.08], [0.02, 0.025, 0.03], 0.001),
            lighting: lighting(LightingMode::Settled, PcssConfig::default()),
            weather: WeatherState { wetness: 0.15, damp_height: 0.5, ..WeatherState::default() },
            fog: fog(0.024, 2.2, [0.70, 0.78, 0.95], 0.7),
            reflections: reflections(0.85),
            gi: Some(GiSettings::default()),
            grade: ColorGrade { exposure_ev: -0.3, ..grade(1.25, 0.8, 0.45, 0.9, -0.25) },
        },
        // Crisp mid-morning sun from the engine's solar model, a clear
        // sky's disc-to-dome balance, dry air.
        "clean_daylight" => LookPreset {
            name,
            sun: SunConfig { time_of_day: Some(10.5), latitude: 52.0, daylight_balance: Some(8.5), ..SunConfig::default() },
            sky: SkyConfig { fog: 0.0012, ..SkyConfig::default() },
            lighting: lighting(LightingMode::Dynamic, PcssConfig::default()),
            weather: WeatherState::default(),
            fog: fog(0.002, 0.6, [0.85, 0.9, 1.0], 0.6),
            reflections: reflections(0.75),
            gi: None,
            grade: grade(0.75, 0.25, 0.15, 1.0, 0.0),
        },
        // Deep night carried by the lamps and signs: wet streets that
        // mirror them, a violet haze, a strong selective bloom.
        "neon_noir" => LookPreset {
            name,
            sun: SunConfig { time_of_day: Some(23.0), latitude: 52.0, ambient: Some(vec3f(0.06, 0.05, 0.10)), ..SunConfig::default() },
            sky: sky([0.015, 0.012, 0.035], [0.12, 0.05, 0.16], [0.03, 0.025, 0.04], [0.01, 0.01, 0.015], 0.002),
            lighting: lighting(LightingMode::Dynamic, PcssConfig::default()),
            weather: WeatherState { wetness: 0.85, puddle_level: 0.7, ..WeatherState::default() },
            fog: fog(0.02, 1.2, [0.55, 0.5, 0.75], 0.5),
            reflections: reflections(1.0),
            gi: None,
            grade: ColorGrade {
                exposure_ev: -0.3, bloom_threshold: 1.2, bloom_knee: 0.35, halation: 0.25, vignette: 0.18,
                ..grade(3.0, 0.7, 0.4, 1.08, 0.0)
            },
        },
        _ => return None,
    };
    Some(preset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_name_resolves_whatever_its_spelling_and_others_do_not() {
        for name in LOOK_PRESETS {
            assert_eq!(look_preset(name).map(|p| p.name), Some(name));
        }
        assert_eq!(look_preset("Golden hour-Interior").map(|p| p.name), Some("golden_hour_interior"));
        assert_eq!(look_preset("  NEON NOIR ").map(|p| p.name), Some("neon_noir"));
        for unknown in ["", "golden", "noir", "golden_hour_interior2", "clean daylight!"] {
            assert!(look_preset(unknown).is_none(), "{unknown}");
        }
    }

    #[test]
    fn every_look_is_finite_in_range_and_its_own() {
        let all: Vec<LookPreset> = LOOK_PRESETS.iter().map(|n| look_preset(n).unwrap()).collect();
        for p in &all {
            let n = p.name;
            assert!(p.lighting.validate().is_ok(), "{n}: {:?}", p.lighting.validate());
            assert_eq!(p.lighting.sanitized(), p.lighting, "{n}: lighting is already in range");
            assert!(p.lighting.pcss.is_some(), "{n}: every look keeps contact-hardening shadows");
            assert_eq!(p.lighting.settled(), p.gi.is_some(), "{n}: a settled look bakes through probe GI");
            assert_eq!(p.weather.sanitized(), p.weather, "{n}: weather");
            assert_eq!(p.fog.sanitized(), p.fog, "{n}: fog");
            assert!(p.fog.active(), "{n}: every look has air");
            assert_eq!(p.reflections.sanitized(), p.reflections, "{n}: reflections");
            assert_eq!(p.grade.meter.sanitized(), p.grade.meter, "{n}: meter");
            assert_eq!(p.grade.lens.sanitized(), p.grade.lens, "{n}: lens");
            let g = p.grade;
            for v in [g.exposure_ev, g.contrast, g.saturation, g.bloom, g.bloom_threshold, g.bloom_knee, g.halation, g.vignette, g.shadow_warmth, g.highlight_warmth] {
                assert!(v.is_finite(), "{n}: grade");
            }
            assert!((-1.0..=1.0).contains(&g.shadow_warmth) && (0.0..=1.0).contains(&g.vignette) && g.bloom >= 0.0, "{n}: grade range");
            let s = p.sky;
            for c in [s.top, s.horizon, s.ground, s.ground_bottom] {
                assert!([c.x, c.y, c.z, c.w].iter().all(|v| (0.0..=1.0).contains(v)), "{n}: sky colour");
            }
            assert!(s.fog.is_finite() && s.fog >= 0.0, "{n}: sky fog");
            let sun = p.sun;
            assert!(sun.dir.is_some() || sun.time_of_day.is_some(), "{n}: the sun has a place");
            if let Some(d) = sun.dir {
                assert!((d.length() - 1.0).abs() < 1.0e-4 && d.y > 0.0, "{n}: the key is above the horizon");
            }
            for v in [sun.color, sun.ambient].into_iter().flatten() {
                assert!(v.is_finite() && v.x >= 0.0 && v.y >= 0.0 && v.z >= 0.0, "{n}: sun colours");
            }
            assert!(sun.shadow_alpha.is_none_or(|a| (0.0..=1.0).contains(&a)), "{n}: shadow");
            assert!(p.gi.is_none_or(|gi| gi.spacing > 0.0 && (0.0..=1.0).contains(&gi.strength)), "{n}: gi");
        }
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                let same = a.lighting == b.lighting && a.weather == b.weather && a.fog == b.fog && a.grade == b.grade;
                assert!(!same, "{} and {} are one look", a.name, b.name);
            }
        }
    }

    #[test]
    fn the_wet_looks_are_wet_and_the_dry_one_dry() {
        let get = |n: &str| look_preset(n).unwrap();
        assert!(!get("clean_daylight").weather.active());
        assert!(get("overcast_wet").weather.rain > 0.0 && get("overcast_wet").weather.puddle_level > 0.0);
        assert!(get("neon_noir").weather.wetness > get("golden_hour_interior").weather.wetness);
        assert!(get("moonlit_cathedral").grade.meter.dark_compensation < get("clean_daylight").grade.meter.dark_compensation,
            "a night interior keeps its dark");
    }
}
