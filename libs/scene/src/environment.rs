use makepad_math::*;

/// Sky + atmosphere, set from script with game.sky({...}). Off by default so
/// existing indoor/abstract games keep their dark backdrop.
#[derive(Clone, Copy, PartialEq)]
pub struct SkyConfig {
    pub top: Vec4f,
    pub horizon: Vec4f,
    pub ground: Vec4f,
    pub ground_bottom: Vec4f,
    /// Exponential distance-fog density toward the horizon color.
    pub fog: f32,
    /// Inputs for the shared analytic daylight/twilight model.
    pub turbidity: f32,
    pub sky_strength: f32,
    pub sun_strength: f32,
    /// User compensation on top of mean-luminance auto exposure.
    pub exposure_ev: f32,
    /// A drifting cloud layer over whichever sky is drawn; `None` draws none.
    pub clouds: Option<CloudLayer>,
}

/// One layer of clouds, in world metres and linear light.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CloudLayer {
    /// Share of the sky covered (0..1).
    pub coverage: f32,
    /// Extinction per metre inside a cloud.
    pub density: f32,
    /// The layer's base above the world's origin, and its depth.
    pub altitude: f32,
    pub thickness: f32,
    /// Metres across the largest billows.
    pub scale: f32,
    /// Drift in metres a second along x and z.
    pub wind: [f32; 2],
    /// Tint of the light the clouds scatter.
    pub color: [f32; 3],
    /// How much of the sun a cloud takes from the ground under it (0..1).
    pub shadow: f32,
}

impl Default for CloudLayer {
    fn default() -> Self {
        Self { coverage: 0.45, density: 0.012, altitude: 900.0, thickness: 320.0, scale: 1400.0, wind: [6.0, 2.0], color: [1.0; 3], shadow: 0.5 }
    }
}

impl CloudLayer {
    /// Sanitize host input as well as script input before writing uniforms.
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        let finite = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
        Self {
            coverage: finite(self.coverage, d.coverage).clamp(0.0, 1.0),
            density: finite(self.density, d.density).clamp(0.0, 1.0),
            altitude: finite(self.altitude, d.altitude).clamp(50.0, 20_000.0),
            thickness: finite(self.thickness, d.thickness).clamp(10.0, 5_000.0),
            scale: finite(self.scale, d.scale).clamp(20.0, 50_000.0),
            wind: self.wind.map(|v| finite(v, 0.0).clamp(-200.0, 200.0)),
            color: self.color.map(|v| finite(v, 1.0).clamp(0.0, 4.0)),
            shadow: finite(self.shadow, d.shadow).clamp(0.0, 1.0),
        }
    }

    /// Whether the layer draws anything.
    pub fn visible(&self) -> bool { self.coverage > 0.0 && self.density > 0.0 }
}

impl Default for SkyConfig {
    fn default() -> Self {
        // The sky every app gets. The warm, slightly deeper horizon and the
        // thin haze were tuned on the sandbox's village demo and looked
        // right there — a sunset that reads as air rather than a grey veil —
        // so they belong to the engine, not to one scene: the viewer and
        // every game now open on the same sky.
        Self {
            top: vec4(0.32, 0.58, 0.9, 1.0),
            horizon: vec4(0.66, 0.76, 0.80, 1.0),
            ground: vec4(0.68, 0.75, 0.66, 1.0),
            ground_bottom: vec4(0.3, 0.4, 0.3, 1.0),
            fog: 0.0015,
            turbidity: 2.5,
            sky_strength: 1.0,
            sun_strength: 4.0,
            exposure_ev: 0.0,
            clouds: None,
        }
    }
}

/// A height-varying participating medium, in linear light and world metres.
/// Extinction is `density * exp(-max(y - height, 0) * falloff)`.
/// Local lights explicitly marked volumetric scatter; a shadowed spot casts a shaft.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VolumeFog {
    pub density: f32,
    pub height: f32,
    pub falloff: f32,
    /// Linear albedo tint (0..1).
    pub color: [f32; 3],
    /// Henyey-Greenstein g toward the sun (0..0.9).
    pub anisotropy: f32,
    /// Sun in-scattering gain; zero leaves ambient and local lights.
    pub shafts: f32,
    pub max_distance: f32,
}

impl Default for VolumeFog {
    fn default() -> Self {
        Self { density: 0.0, height: 0.0, falloff: 0.0, color: [1.0; 3], anisotropy: 0.6, shafts: 1.0, max_distance: 80.0 }
    }
}

impl VolumeFog {
    /// Sanitize host input as well as script input before writing uniforms.
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        let finite = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
        Self {
            density: finite(self.density, d.density).clamp(0.0, 1.0),
            height: finite(self.height, d.height),
            falloff: finite(self.falloff, d.falloff).clamp(0.0, 5.0),
            color: self.color.map(|v| finite(v, 1.0).clamp(0.0, 1.0)),
            anisotropy: finite(self.anisotropy, d.anisotropy).clamp(0.0, 0.9),
            shafts: finite(self.shafts, d.shafts).clamp(0.0, 8.0),
            max_distance: finite(self.max_distance, d.max_distance).clamp(5.0, 500.0),
        }
    }

    pub fn active(self) -> bool { self.density.is_finite() && self.density > 0.0 }
}

/// Screen-space reflections on glossy surfaces, disabled by default.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SsrSettings {
    pub strength: f32,
    /// Maximum reflection ray distance in world metres.
    pub max_distance: f32,
}

impl Default for SsrSettings {
    fn default() -> Self {
        Self { strength: 0.0, max_distance: 30.0 }
    }
}

impl SsrSettings {
    /// Sanitize host input as well as script input before writing uniforms.
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        let finite = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
        Self {
            strength: finite(self.strength, d.strength).clamp(0.0, 2.0),
            max_distance: finite(self.max_distance, d.max_distance).clamp(2.0, 200.0),
        }
    }

    pub fn active(self) -> bool { self.strength.is_finite() && self.strength > 0.0 }
}

/// A place the static scene is captured from, for glass and polished walls
/// around it to reflect, and the box its walls stand on (a street between its
/// facades): a reflection is read where its ray leaves the box.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CapturePoint {
    pub pos: Vec3f,
    pub min: Vec3f,
    pub max: Vec3f,
}

/// The places one world may capture.
pub const MAX_CAPTURES: usize = 6;

/// Temporal anti-aliasing of a live HDR view (`Renderer::set_taa`): every
/// frame is drawn a sub-pixel apart and averaged with the previous ones,
/// reprojected from depth, so a still view converges to `samples` times
/// supersampling and thin edges stop crawling. Locked stills keep their own
/// supersampling (`StillAa`); XR keeps MSAA.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TaaSettings {
    pub mode: TaaMode,
    /// Frames a still pixel averages, and the jitter's cycle (2..=32).
    pub samples: u32,
    /// Frames a moving pixel keeps (1..=`samples`): fewer follow motion
    /// sooner, more stay smoother.
    pub motion_samples: u32,
}

/// Whether a view resolves temporally.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaaMode {
    /// Where the view asks for anti-aliasing (FXAA on, the default), its
    /// graphics tier resolves temporally (above Low) and the device renders
    /// float targets; FXAA otherwise.
    #[default]
    Auto,
    /// Wherever the device renders float targets, FXAA or not.
    On,
    /// FXAA alone.
    Off,
}

impl Default for TaaSettings {
    fn default() -> Self {
        Self { mode: TaaMode::Auto, samples: 32, motion_samples: 10 }
    }
}

impl TaaSettings {
    /// Sanitize host input as well as script input before it drives a frame.
    pub fn sanitized(self) -> Self {
        let samples = self.samples.clamp(2, 32);
        Self { mode: self.mode, samples, motion_samples: self.motion_samples.clamp(1, samples) }
    }
}

/// How a world is lit. `Dynamic` (the default) lights every frame as it
/// stands. `OnChange` bakes the static direct light (the lamps' lightmap)
/// and bakes it again when the world changes. `Settled` holds what does not
/// move: the sun's cascades keep the static play area in one tile drawn
/// once and the movers in a tile of their own drawn each frame, and the
/// indirect light is baked once and frozen (the lightmap's sky and bounce,
/// the settled ambient-cube field, the rooms' reflection probes). The
/// renderer applies `World::lighting` each frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LightingMode {
    #[default]
    Dynamic,
    Settled,
    OnChange,
}

/// The settled ambient-cube spacing range, in metres.
pub const LIGHTING_PROBE_SPACING_RANGE: (f32, f32) = (0.25, 1.0);
/// The settled bake's bounce passes range.
pub const LIGHTING_BOUNCE_PASSES_RANGE: (u8, u8) = (1, 4);

/// A world's lighting policy (`World::lighting`; the renderer applies it each frame).
/// The contact-hardening sun is the one [`PcssConfig`] here: nothing else
/// carries its sun size or penumbrae.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LightingConfig {
    pub mode: LightingMode,
    /// The settled play area (static sun tile and the ambient-cube grid);
    /// `None` fits the static geometry.
    pub bounds: Option<(Vec3f, Vec3f)>,
    /// Settled ambient-cube spacing in metres
    /// ([`LIGHTING_PROBE_SPACING_RANGE`], default 0.35). A grid too dense
    /// for the device's tier is coarsened, never refused.
    pub probe_spacing: f32,
    /// Bounce passes of the settled bake ([`LIGHTING_BOUNCE_PASSES_RANGE`],
    /// default 2): the first gathers sun, sky and lamps, each next one the
    /// light the last one bounced.
    pub bounce_passes: u8,
    /// Contact-hardening sun shadows; `None` keeps the fixed filter.
    pub pcss: Option<PcssConfig>,
    /// Bake again when the bake's signature no longer matches the world. A
    /// guest that streams a host's verified bake sets it false and never
    /// bakes.
    pub auto_bake: bool,
}

impl Default for LightingConfig {
    fn default() -> Self {
        Self { mode: LightingMode::Dynamic, bounds: None, probe_spacing: 0.35, bounce_passes: 2, pcss: None, auto_bake: true }
    }
}

impl LightingConfig {
    pub fn validate(&self) -> Result<(), String> {
        if let Some((min, max)) = self.bounds {
            if !(min.is_finite() && max.is_finite()) {
                return Err("bounds must be finite".into());
            }
            if !(min.x < max.x && min.y < max.y && min.z < max.z) {
                return Err("bounds: min must be below max on every axis".into());
            }
        }
        let (lo, hi) = LIGHTING_PROBE_SPACING_RANGE;
        if !(self.probe_spacing.is_finite() && (lo..=hi).contains(&self.probe_spacing)) {
            return Err(format!("probe_spacing must be in {lo}..={hi} m"));
        }
        let (lo, hi) = LIGHTING_BOUNCE_PASSES_RANGE;
        if !(lo..=hi).contains(&self.bounce_passes) {
            return Err(format!("bounce_passes must be in {lo}..={hi}"));
        }
        if let Some(p) = self.pcss {
            if !(p.sun_angular_tan.is_finite() && p.min_penumbra.is_finite() && p.max_penumbra.is_finite()) {
                return Err("pcss must be finite".into());
            }
        }
        Ok(())
    }

    /// Sanitize host and script input into the ranges [`Self::validate`]
    /// accepts; the PCSS part through [`PcssConfig::sanitized`].
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        let bounds = self.bounds.filter(|(a, b)| a.is_finite() && b.is_finite() && a.x < b.x && a.y < b.y && a.z < b.z);
        let (lo, hi) = LIGHTING_PROBE_SPACING_RANGE;
        let probe_spacing = if self.probe_spacing.is_finite() { self.probe_spacing.clamp(lo, hi) } else { d.probe_spacing };
        let (blo, bhi) = LIGHTING_BOUNCE_PASSES_RANGE;
        Self {
            mode: self.mode,
            bounds,
            probe_spacing,
            bounce_passes: self.bounce_passes.clamp(blo, bhi),
            pcss: self.pcss.map(PcssConfig::sanitized),
            auto_bake: self.auto_bake,
        }
    }

    /// The indirect light is baked and frozen (`LightingMode::Settled`).
    pub fn settled(&self) -> bool {
        self.mode == LightingMode::Settled
    }
}

/// Contact-hardening sun shadows (`Renderer::set_pcss`): the soft edge of a
/// shadow widens with its distance from the caster, as under a sun disc
/// whose angular radius has the tangent `sun_angular_tan`, from
/// `min_penumbra` where the caster touches the receiver to `max_penumbra`.
/// Penumbrae are radii in metres (half the soft edge's width).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PcssConfig {
    pub sun_angular_tan: f32,
    pub min_penumbra: f32,
    pub max_penumbra: f32,
}

impl Default for PcssConfig {
    /// A 0.8 degree sun, softer than the real one (0.27 degrees, a tangent
    /// of 0.00465): a 10 m caster's edge is about 14 cm soft.
    fn default() -> Self {
        Self { sun_angular_tan: 0.014, min_penumbra: 0.008, max_penumbra: 0.22 }
    }
}

impl PcssConfig {
    /// Sanitize host and script input: finite values, a sun between about
    /// 0.03 and 26 degrees, penumbrae non-negative and ordered.
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        let or = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
        let min_penumbra = or(self.min_penumbra, d.min_penumbra).max(0.0);
        Self {
            sun_angular_tan: or(self.sun_angular_tan, d.sun_angular_tan).clamp(0.0005, 0.5),
            min_penumbra,
            max_penumbra: or(self.max_penumbra, d.max_penumbra).max(min_penumbra),
        }
    }
}

/// How auto-exposure meters and adapts (`ColorGrade::meter`). The default
/// keeps a dim room dim: it opens up for only part of a dark scene's
/// shortfall, closes down faster than it opens (the eye adapts to light in
/// seconds and to the dark slowly), and lets the frame's highlights pull the
/// meter so a window or a lamp holds detail instead of the room around it
/// setting the exposure. All of it stays inside the grade's auto band.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExposureSettings {
    /// Share of a dark scene's shortfall, in EV against the metered
    /// exposure, that auto-exposure makes up (0..1; 1 opens fully).
    pub dark_compensation: f32,
    /// Share of a bright scene's excess it takes away (0..1).
    pub bright_compensation: f32,
    /// How fast the picture darkens toward a brighter scene and brightens
    /// toward a darker one, in e-folds per second.
    pub darken_rate: f32,
    pub brighten_rate: f32,
    /// How far the frame's brightest parts pull the meter (0..1; 0 meters
    /// the geometric mean alone).
    pub highlight_protection: f32,
}

impl Default for ExposureSettings {
    fn default() -> Self {
        Self { dark_compensation: 0.6, bright_compensation: 0.9, darken_rate: 2.0, brighten_rate: 0.8, highlight_protection: 0.2 }
    }
}

impl ExposureSettings {
    /// The meter that adapts fully and symmetrically to the geometric mean:
    /// auto-exposure as it was before the dark-preserving meter.
    pub const FULL: Self = Self { dark_compensation: 1.0, bright_compensation: 1.0, darken_rate: 0.8, brighten_rate: 0.8, highlight_protection: 0.0 };

    /// Sanitize host input as well as script input before writing uniforms.
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        let finite = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
        Self {
            dark_compensation: finite(self.dark_compensation, d.dark_compensation).clamp(0.0, 1.0),
            bright_compensation: finite(self.bright_compensation, d.bright_compensation).clamp(0.0, 1.0),
            darken_rate: finite(self.darken_rate, d.darken_rate).clamp(0.01, 50.0),
            brighten_rate: finite(self.brighten_rate, d.brighten_rate).clamp(0.01, 50.0),
            highlight_protection: finite(self.highlight_protection, d.highlight_protection).clamp(0.0, 1.0),
        }
    }
}

/// What the camera's lens and sensor add (`ColorGrade::lens`). Both follow
/// the exposure gain: a daylight frame shows neither, and they rise as a
/// dark scene's metering and auto-exposure open the picture up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LensSettings {
    /// Film grain at full gain (0..1; 0 leaves the plain display dither).
    /// Strongest in the mid-tones and none in black, so it never lifts the
    /// blacks. Off with the display dither (exact comparisons).
    pub grain: f32,
    /// How much longer the motion-blur shutter stays open at full gain
    /// (0..1; 0 keeps the grade's fixed shutter). Needs `motion_blur`.
    pub shutter_gain: f32,
}

impl Default for LensSettings {
    fn default() -> Self {
        Self { grain: 0.35, shutter_gain: 0.5 }
    }
}

impl LensSettings {
    /// Sanitize host input as well as script input before writing uniforms.
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        let finite = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
        Self {
            grain: finite(self.grain, d.grain).clamp(0.0, 1.0),
            shutter_gain: finite(self.shutter_gain, d.shutter_gain).clamp(0.0, 1.0),
        }
    }
}

/// Camera-following probe lighting. None on a world leaves GI off.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GiSettings {
    /// Finest cascade's probe spacing, in metres.
    pub spacing: f32,
    /// Blend from ordinary ambient to probe lighting (0..1).
    pub strength: f32,
    /// Previous-field feedback for further bounces (0..0.95).
    pub bounce: f32,
}

impl Default for GiSettings {
    fn default() -> Self {
        Self { spacing: 1.0, strength: 1.0, bounce: 0.85 }
    }
}

/// A game's colour grade (`game.grade({...})`), applied where the HDR
/// composite tone maps. Every default reproduces the stock look.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorGrade {
    /// Exposure bias in EV on top of the metered (and adapted) exposure.
    pub exposure_ev: f32,
    /// Contrast about mid-grey, in the tone map's log domain (1 = stock).
    pub contrast: f32,
    /// Saturation multiplier (1 = stock).
    pub saturation: f32,
    /// Auto-exposure on; off holds the metered exposure (plus the bias).
    pub auto: bool,
    /// How far auto-exposure may move from the metered exposure, in EV.
    pub auto_min_ev: f32,
    pub auto_max_ev: f32,
    /// Local tone mapping, 0 (off, stock) to 1: places darker than the scene's
    /// mean open up and brighter ones hold back, by up to a stop at 1.
    pub local_tone: f32,
    /// Screen-space ambient occlusion strength multiplier (1 = stock): how
    /// dark corners, wall feet and the undersides of things read.
    pub ao: f32,
    /// Tilt-shift (the diorama look): how far the frame above and below a
    /// sharp horizontal band softens into the blurred image, 0 = off.
    pub tilt: f32,
    /// The sharp band's centre (0 = top of the frame, 1 = bottom) and its
    /// half-height, in frame heights.
    pub tilt_center: f32,
    pub tilt_width: f32,
    /// Cool (-1) to warm (+1) shifts for dark and bright tones. Zero is neutral.
    pub shadow_warmth: f32,
    pub highlight_warmth: f32,
    /// Display-space corner attenuation (0..1).
    pub vignette: f32,
    /// Multiplier on the renderer's bloom mix. Does not scale tilt blur.
    pub bloom: f32,
    /// Only the excess over this peak linear RGB value spills. Zero selects all light;
    /// the stock 0.9 keeps the blurred frame out of the shadows (no milky lift of the blacks).
    pub bloom_threshold: f32,
    /// Soft transition half-width as a fraction of the threshold (0..1).
    pub bloom_knee: f32,
    /// Warm light returned along the dark side of bright edges (0..1).
    pub halation: f32,
    /// Camera motion blur in a live HDR view. Zero closes the shutter.
    pub motion_blur: f32,
    /// Depth of field in a live HDR view: strength (dimensionless), focus
    /// distance in metres along the optical axis, and the entrance pupil
    /// DIAMETER in metres. All three must be positive for a lens; a path
    /// tracer taking a lens radius uses half the diameter at strength 1.
    pub dof_strength: f32,
    pub dof_focus_dist: f32,
    pub dof_aperture: f32,
    /// How auto-exposure meters and adapts inside its band.
    pub meter: ExposureSettings,
    /// Grain and shutter that follow the exposure gain.
    pub lens: LensSettings,
}

impl Default for ColorGrade {
    fn default() -> Self {
        Self {
            exposure_ev: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            auto: true,
            // x0.75 .. x1.6 of the metered exposure.
            auto_min_ev: -0.415,
            auto_max_ev: 0.678,
            local_tone: 0.0,
            ao: 1.0,
            tilt: 0.0,
            tilt_center: 0.6,
            tilt_width: 0.2,
            shadow_warmth: 0.0,
            highlight_warmth: 0.0,
            vignette: 0.0,
            bloom: 1.0,
            bloom_threshold: 0.9,
            bloom_knee: 0.55,
            halation: 0.0,
            motion_blur: 0.0,
            dof_strength: 0.0,
            dof_focus_dist: 0.0,
            dof_aperture: 0.0,
            meter: ExposureSettings::default(),
            lens: LensSettings::default(),
        }
    }
}

/// What `game.sun({...})` asked for. The sim stores only the request — it
/// cannot depend on `makepad_draw`, so the renderer resolves this against
/// the shared `SceneSun` model (see game_render's `resolve_sun`). Lighting
/// is presentation: nothing here is ever read by the step.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct SunConfig {
    /// Local solar hour 0..24. `None` keeps the default rig.
    pub time_of_day: Option<f32>,
    /// Latitude for the solar model, degrees.
    pub latitude: f32,
    /// Explicit direction toward the sun (y-up), overriding `time_of_day`.
    pub dir: Option<Vec3f>,
    /// Direct-term multiplier.
    pub color: Option<Vec3f>,
    /// Flat ambient, applied to both hemisphere terms.
    pub ambient: Option<Vec3f>,
    /// How much brighter the DISC is than the DOME at full daylight, as a
    /// ratio of luminances. `None` keeps the stock split (roughly 2.6:1),
    /// which is a soft, forgiving key for a stylised world. A viewer that
    /// wants a CLEAR sky asks for around 9: measured clear daylight puts
    /// only about a tenth of the light in the dome, and that is the
    /// difference between shadows that read and shadows that fill in.
    ///
    /// Applied to the DAYLIGHT rig only — the twilight and night ramps run
    /// on top of it untouched, so an evening keeps its own floor.
    pub daylight_balance: Option<f32>,
    /// How dark cast shadows draw, 0..1.
    pub shadow_alpha: Option<f32>,
}


/// The key light an environment carries (the HDRI generator's phase 2):
/// the sun of a sky, the moon, or a studio's key light, as a renderer's one
/// directional light should see it. `dir` points TOWARD the light (unit,
/// y-up) in the environment map's own frame: a generator's own
/// `rotation_deg` is baked in, `Ibl.rotation_deg` is NOT; the renderer
/// turns the sun together with the map.
/// - `cos_radius` is the cosine of the angular radius of the key's cone, the
///   cone `radiance` is averaged over.
/// - `radiance` is the AVERAGE radiance over that cone (linear Rec.709, the
///   environment's own units), with one meaning for every key: the light's
///   whole emission (∫ L dΩ as the map draws it) divided by the cone's solid
///   angle 2π(1 − cos_radius). So `radiance × 2π(1 − cos_radius)`
///   ([`EnvSun::irradiance`]) is the key's whole emission, which a surface
///   facing a small light receives in full and a wide one in part (`facing`).
/// - `facing` is the share of that emission a surface facing the key's centre
///   receives, ∫ L cosθ dΩ / ∫ L dΩ over the key's reach (θ measured from
///   `dir`), in 0..=1. The sun and the moon, discs under a degree wide, have
///   1.0. A studio key's comes from the same integral as its `radiance`, a
///   detected sun's from the texels it gathered; of the built-in studio
///   presets the Overcast dome (a 110 degree disc) has about 0.78, the Top
///   softbox 0.93, the Rim pair 0.95, the Three-point and Ring lights 0.98.
///   The renderer multiplies its directional light's colour by it, so the
///   one light delivers what a surface facing the key receives from the map.
/// - `cos_cover` is the cosine of the half-angle of the smallest cone around
///   `dir` that holds the key's whole reach: a sun's or moon's outer limb
///   (soft edge included), a studio key's reach box with its corners and soft
///   edge (a stroke's: the cone round its centre line that holds its band),
///   a detected sun's grown cone. It is at most `cos_radius` (the cone
///   `radiance` is averaged over lies inside it). Nothing of the key lies
///   outside it, so it bounds what the renderer takes out of the map's own
///   lighting (SH9, specular), where the directional light carries the
///   key's energy instead: no part of the key is lit twice.
///
/// What each producer puts in `radiance`. A generated map's key carries
/// exactly the light the map draws of it (the generator's ruling D1), never
/// light the map does not show:
/// - a generated sun: its irradiance at the ground spread over the nominal
///   disc's cone, the soft limb past it included, times the part of its disc
///   above the horizon and the cover along it (the clouds, a cloud volume,
///   the weather's rain, rain shafts and fog), times what stands in front of
///   the disc in the map (the lights drawn over the sky: flags, gels, a
///   scrim's cloth, a window filled with sky, its glass at its own exposure
///   and its frame and bars dark against the sky; a base image below its
///   horizon line), per channel, weighed by the disc as it draws itself;
/// - the moon: the mean over its disc, times the share of it the key carries
///   as it arrives after dusk, the cover along it and what stands in front of
///   it, as for the sun;
/// - the sun of a base image that is the whole base: the sun found in the
///   photograph (`env_map::detect_sun`) at the image's exposure, times what the
///   lights in front of it leave of it, weighed by the photograph;
/// - a studio key: its whole emission as the map draws it, integrated once
///   per map, when the engine first asks for it: its shape, corner, ring,
///   soft edge, hotspot, roll, picture and colour ramp, what hangs in front
///   of it (a gobo, barn doors and a grid, the wear of its face), and the
///   lights listed after it that dim it (flags and gels, a scrim's cloth, a
///   window filled with sky, whose glass shows the sky in its place and
///   whose frame and bars, against the sky, hide it too). A light in its
///   own box (a rect, disc, ring, polygon or scrim) is integrated over its
///   own tangent plane, a picture light weighed by its picture, and a
///   stroke, which its points place, over the cones round its centre line.
///   So a thin strip or a ring carries only what it draws, and part of a
///   wide rect's or a soft light's emission lies outside the cone (up to
///   about 8 % for the built-in studio presets) and is counted in it, and
///   `cos_cover` is what holds it. A window filled with sky as the key
///   carries the sky it lets in, measured against that sky, not its own
///   colour. A stroke that spreads wider round its middle than an 85 degree
///   key is never the key (the generator's D2);
/// - a detected sun (`env_map::detect_sun`): the energy it gathered over the
///   cone's solid angle.
///
/// `cos_radius` is an f32: for the 0.53 degree sun `1 − cos_radius` keeps
/// about three significant digits, and for a 0.1 degree sun about one. So
/// every producer divides the emission by the cone as an f32 `cos_radius`
/// gives it, the cone every consumer computes ([`EnvSun::cone_radiance`]):
/// `irradiance()`, the directional light's colour and the meter then give
/// back the emission the producer had, at any size.
///
/// The renderer takes the key out of the lighting it derives from the map,
/// because the directional light carries the energy: a generated map's
/// exactly, through the same map baked with the key's own light left out
/// (which the renderer bakes for a procedural preset and a host registers
/// beside its own bake; what the key hides stays hidden in it, so a scrim
/// key keeps its cloth and a window key its glass, letting no sky in), and a
/// file's detected sun, or a whole-base image's sun, whose photograph has
/// nothing known behind it, by filling its covering cone with the sky around
/// it. The drawn dome keeps the key.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EnvSun {
    pub dir: Vec3f,
    pub radiance: Vec3f,
    pub cos_radius: f32,
    pub facing: f32,
    pub cos_cover: f32,
}

impl EnvSun {
    /// Every field finite, a direction with length, light that is not
    /// negative, a cosine that names a cone, a share in 0..=1 and a covering
    /// cone at least as wide as the key's own.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.dir.is_finite() || self.dir.length() < 1.0e-3 {
            return Err("sun direction must be finite and non-zero");
        }
        if !self.radiance.is_finite() || self.radiance.x < 0.0 || self.radiance.y < 0.0 || self.radiance.z < 0.0 {
            return Err("sun radiance must be finite and non-negative");
        }
        if !self.cos_radius.is_finite() || !(-1.0..=1.0).contains(&self.cos_radius) {
            return Err("sun cos_radius must lie in -1..=1");
        }
        if !self.facing.is_finite() || !(0.0..=1.0).contains(&self.facing) {
            return Err("sun facing must lie in 0..=1");
        }
        if !self.cos_cover.is_finite() || !(-1.0..=self.cos_radius).contains(&self.cos_cover) {
            return Err("sun cos_cover must lie in -1..=cos_radius");
        }
        Ok(())
    }

    /// The key's whole emission: radiance x the cone's solid angle
    /// 2π(1 - cos r) (the irradiance on a surface facing a small light;
    /// a wide one delivers `facing` of it, which is not in this).
    pub fn irradiance(&self) -> Vec3f {
        self.radiance * cone_solid_angle(self.cos_radius)
    }

    /// The radiance a producer stores for a key whose whole emission is
    /// `emission` over the cone of `cos_radius`: the emission over the cone's
    /// solid angle 2π(1 − cos_radius), computed from the f32 cosine exactly as
    /// [`Self::irradiance`] and the renderer compute it, so the round trip
    /// gives the emission back to the float's rounding however small the
    /// cone (a cancellation-free cone would differ from theirs by up to 6 %
    /// for a 0.1 degree sun). A cone with no solid angle (a cosine of 1 or
    /// more, or not finite) has no average: zero.
    pub fn cone_radiance(emission: Vec3f, cos_radius: f32) -> Vec3f {
        let cone = cone_solid_angle(cos_radius);
        if !(cone > 0.0) {
            return Vec3f::default();
        }
        vec3f(emission.x / cone, emission.y / cone, emission.z / cone)
    }
}

/// 2π(1 − cos r) from the f32 cosine: the one cone `EnvSun`'s producers and
/// consumers share.
fn cone_solid_angle(cos_radius: f32) -> f32 {
    std::f32::consts::TAU * (1.0 - cos_radius.clamp(-1.0, 1.0))
}

/// What surrounds a world: its background, image-based lighting and fog.
/// `Environment::default()` asks for nothing, and a host that leaves it so
/// keeps its own sky (`World::sky`) and analytic reflections.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Environment {
    pub background: Background,
    /// `Some` switches on image-based lighting (prefiltered specular and
    /// SH9 diffuse). `None` keeps the analytic sky reflection.
    pub ibl: Option<Ibl>,
    pub fog: Fog,
    /// The environment's key light, when its producer knows one (a baked
    /// sky's sun, a studio's key, a detected sun in a loaded HDRI). Once the
    /// environment's IBL is prepared, the renderer's sun rig takes its
    /// direction, colour and fill from the map (`facing` and the key's
    /// radiance give the one directional light's colour), unless the host's
    /// sun config (`SunConfig.dir`, `color`, `ambient`) or a `Light::Sun` /
    /// `Light::Sky` say otherwise. `None`, or a key with no radiance, under a
    /// prepared environment means NO directional light from the environment
    /// (an overcast map, a studio without a key, a sun that has set): the map
    /// lights with its fill alone, never with the analytic rig's sun colour,
    /// and draws no drop shadows unless `SunConfig.shadow_alpha` is authored
    /// (with a key, their strength is the key's share of the light); the
    /// shadows' direction then stays the rig's own (`resolve_sun`), so
    /// the cascades and the baked lightmaps do not move. A world with no
    /// environment IBL, or one the renderer has not prepared yet, keeps the
    /// analytic rig bit for bit. `dir` is in the map's own frame: a
    /// generator's own `rotation_deg` is baked in, `Ibl.rotation_deg` is NOT;
    /// the renderer turns the sun together with the map.
    pub sun: Option<EnvSun>,
    /// The environment's own sun, when its producer has one: the direction
    /// TOWARD it (y-up, in the map's own frame like `sun.dir`, turned with
    /// the map by `Ibl.rotation_deg`), also when it is below the horizon. A
    /// generated sky reports it whatever its key is: the sun itself, the
    /// moon, or no key at all at twilight. Its
    /// elevation is what the renderer's "is it day?" switches read (the
    /// street lamps' photocell, a streamed city's night factor and its lit
    /// windows and headlights, the analytic sky), while `sun` lights the
    /// scene and casts its shadows: under a moonlit sky the moon is the key
    /// and the lamps are on. While the key IS this sun (within a degree), the
    /// light is the sun, and the analytic sky draws it where the light is
    /// aimed (`SunConfig.dir` included), so the disc sits where the shadows
    /// come from. `None` (a studio, a loaded file, an environment
    /// that knows no sun): those switches follow the world's own sun
    /// (`World::sun`), as they do without an environment. The renderer
    /// reads it, like `sun`, from the preparation that is bound, once the
    /// environment's IBL is prepared.
    pub daylight_sun: Option<Vec3f>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Background {
    /// The host's sky (`World::sky`, or none).
    #[default]
    Host,
    Color(Vec4f),
    /// Vertical gradient, zenith to nadir.
    Gradient { top: Vec4f, bottom: Vec4f },
    /// The IBL source image itself, blurred by `blur` (0..1, the
    /// prefilter's roughness) and scaled by `intensity`.
    Environment { blur: f32, intensity: f32 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ibl {
    pub source: IblSource,
    pub intensity: f32,
    /// Rotation about +Y, degrees.
    pub rotation_deg: f32,
    /// Who draws the declared key's highlight: [`KeyReflection::Light`] (the
    /// default) keeps the directional lobe; [`KeyReflection::Map`] keeps
    /// `Environment::sun` in the sharp specular atlas levels and fades each
    /// directional lobe in as its lookup crosses the cut, while this
    /// preparation is bound and the light aims at the key. Diffuse and
    /// shadows are unchanged. Map suits keys wider than about two atlas
    /// texels (3 degrees at width 256), such as a studio softbox. A sun disc
    /// should stay Light: at 256 it aliases and loses energy. No size limit
    /// is enforced.
    pub key_reflection: KeyReflection,
}

/// Where the declared key (`Environment::sun`) draws its highlight.
/// Map suits a key wider than about two atlas texels (3 degrees at width
/// 256), such as a studio softbox. A sun disc should stay Light: prefiltered
/// at 256 it aliases and loses energy. No size limit is enforced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum KeyReflection {
    /// The directional light draws the key's highlight, as before.
    #[default]
    Light,
    /// The key stays in atlas levels below a cut derived from its angular
    /// radius. Lobes wider than the key keep the directional light; each
    /// lobe fades in across the atlas lookup's transition at the cut while
    /// this preparation is bound and the light aims at the key.
    /// Diffuse and shadows are unchanged. `Background::Environment { blur }`
    /// reads this atlas too: a backdrop blurred past the cut has no key
    /// (as under Light), while one below it shows the key.
    Map,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum IblSource {
    /// An equirectangular HDR image (a resident texture handle).
    Hdri(crate::item::TextureRef),
    /// One of the built-in procedural environments, by index.
    Procedural(u32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Fog {
    /// The host's fog (`SkyConfig::fog`), or none.
    #[default]
    Host,
    None,
    Linear { color: Vec3f, start: f32, end: f32 },
    Exp2 { color: Vec3f, density: f32 },
    /// Exponential in distance, falling off with height above `base`.
    Height { color: Vec3f, density: f32, base: f32, falloff: f32 },
}

impl Environment {
    pub fn validate(&self) -> Result<(), &'static str> {
        let f = |v: f32| v.is_finite();
        if let Some(ibl) = &self.ibl {
            if !f(ibl.intensity) || ibl.intensity < 0.0 || !f(ibl.rotation_deg) {
                return Err("ibl intensity must be non-negative and its rotation finite");
            }
        }
        if let Some(sun) = &self.sun {
            sun.validate()?;
        }
        if let Some(dir) = self.daylight_sun {
            if !dir.is_finite() || dir.length() < 1.0e-3 {
                return Err("daylight sun direction must be finite and non-zero");
            }
        }
        match self.fog {
            Fog::Linear { start, end, .. } if !(f(start) && f(end) && start < end) => Err("linear fog needs start < end"),
            Fog::Exp2 { density, .. } if !(f(density) && density >= 0.0) => Err("fog density must be non-negative"),
            Fog::Height { density, falloff, base, .. } if !(f(density) && density >= 0.0 && f(falloff) && falloff >= 0.0 && f(base)) => {
                Err("height fog needs a non-negative density and falloff")
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reflections_default_off_and_sanitize_host_settings() {
        let defaults = SsrSettings::default();
        assert_eq!(defaults, SsrSettings { strength: 0.0, max_distance: 30.0 });
        assert!(!defaults.active(), "existing worlds keep reflections off");
        for (value, expected) in [
            (-1000.0, SsrSettings { strength: 0.0, max_distance: 2.0 }),
            (1000.0, SsrSettings { strength: 2.0, max_distance: 200.0 }),
            (f32::NAN, defaults),
            (f32::INFINITY, defaults),
            (f32::NEG_INFINITY, defaults),
        ] {
            let raw = SsrSettings { strength: value, max_distance: value };
            assert_eq!(raw.sanitized(), expected, "host range/finite checks for {value}");
            assert_eq!(raw.active(), value.is_finite() && value > 0.0, "only finite positive strength is active");
        }
        assert!(SsrSettings { strength: 1.0, ..defaults }.active());
    }

    fn sun() -> EnvSun {
        EnvSun { dir: vec3f(0.0, 0.8, -0.6), radiance: vec3f(5.0e4, 4.8e4, 4.5e4), cos_radius: 0.99996, facing: 1.0, cos_cover: 0.99995 }
    }

    /// The field is additive: an environment that asks for nothing still
    /// has no sun, validates, and stays a plain `Copy` value (hosts pass
    /// it by value every frame).
    #[test]
    fn an_environment_asks_for_no_sun_by_default_and_stays_copy() {
        let e = Environment::default();
        assert_eq!(e.sun, None);
        assert!(e.validate().is_ok());
        let copy: Environment = e;
        assert_eq!(copy, e);
        let lit = Environment { sun: Some(sun()), ..Environment::default() };
        assert!(lit.validate().is_ok());
        assert_ne!(lit, e);
    }

    /// A sun that cannot light anything is refused at the frame check, the
    /// way a negative IBL intensity is: NaN, a zero direction, negative
    /// light, a cosine outside [-1, 1], a share outside 0..=1, or a covering
    /// cone narrower than the cone the light is averaged over.
    #[test]
    fn a_sun_must_be_finite_with_a_cone_and_non_negative_light() {
        assert!(sun().validate().is_ok());
        let bad = [
            EnvSun { dir: vec3f(f32::NAN, 1.0, 0.0), ..sun() },
            EnvSun { dir: vec3f(0.0, 0.0, 0.0), ..sun() },
            EnvSun { radiance: vec3f(-1.0, 1.0, 1.0), ..sun() },
            EnvSun { radiance: vec3f(1.0, f32::INFINITY, 1.0), ..sun() },
            EnvSun { cos_radius: 1.5, cos_cover: -1.0, ..sun() },
            EnvSun { cos_radius: f32::NAN, ..sun() },
            EnvSun { facing: -0.1, ..sun() },
            EnvSun { facing: 1.5, ..sun() },
            EnvSun { facing: f32::NAN, ..sun() },
            EnvSun { facing: f32::INFINITY, ..sun() },
            // The covering cone holds the cone `radiance` is averaged over,
            // so its cosine is the smaller one, and a cosine names a cone.
            EnvSun { cos_cover: 0.99997, ..sun() },
            EnvSun { cos_cover: -1.5, ..sun() },
            EnvSun { cos_cover: f32::NAN, ..sun() },
            EnvSun { cos_cover: f32::NEG_INFINITY, ..sun() },
        ];
        for s in bad {
            assert!(s.validate().is_err(), "{s:?}");
            let e = Environment { sun: Some(s), ..Environment::default() };
            assert!(e.validate().is_err(), "the environment check sees the sun: {s:?}");
        }
    }

    /// The ends of every range are valid: a key that is a point, one that
    /// lights a surface edge-on, a cone that covers the whole sphere.
    #[test]
    fn the_ends_of_a_suns_ranges_are_valid() {
        let ok = [
            EnvSun { facing: 0.0, ..sun() },
            EnvSun { facing: 1.0, ..sun() },
            EnvSun { cos_cover: 0.99996, ..sun() },
            EnvSun { cos_cover: -1.0, ..sun() },
            EnvSun { cos_radius: 1.0, cos_cover: 1.0, ..sun() },
            EnvSun { cos_radius: -1.0, cos_cover: -1.0, ..sun() },
            EnvSun { radiance: vec3f(0.0, 0.0, 0.0), ..sun() },
        ];
        for s in ok {
            assert!(s.validate().is_ok(), "{s:?}");
        }
    }

    /// radiance x the cone's solid angle: a hemisphere-wide "sun" of
    /// radiance 1 delivers 2π, a zero-width one nothing. The cosine across
    /// a wide light is `facing`'s, not the irradiance's.
    #[test]
    fn a_sun_irradiance_is_its_radiance_over_its_cone() {
        let wide = EnvSun { dir: vec3f(0.0, 1.0, 0.0), radiance: vec3f(1.0, 2.0, 3.0), cos_radius: 0.0, facing: 1.0, cos_cover: 0.0 };
        let e = wide.irradiance();
        let tau = std::f32::consts::TAU;
        assert!((e.x - tau).abs() < 1.0e-4 && (e.y - 2.0 * tau).abs() < 1.0e-4 && (e.z - 3.0 * tau).abs() < 1.0e-4, "{e:?}");
        let point = EnvSun { cos_radius: 1.0, cos_cover: 1.0, ..wide };
        assert_eq!(point.irradiance(), vec3f(0.0, 0.0, 0.0));
        let tilted = EnvSun { facing: 0.78, cos_cover: -0.5, ..wide };
        assert_eq!(tilted.irradiance(), wide.irradiance(), "facing and the covering cone are not in it");
    }

    /// M6: a producer stores the emission over the cone as the f32 cosine
    /// gives it, so `irradiance()` hands the emission back to the float's
    /// rounding, for the 0.1 degree sun (where 1 − cos keeps one digit) as
    /// for the 0.53 degree one and a wide studio key.
    #[test]
    fn a_cone_radiance_gives_its_emission_back() {
        let emission = vec3f(120.0, 95.0, 70.0);
        for size_deg in [0.1f32, 0.53, 30.0, 110.0] {
            let cos_radius = (0.5 * size_deg).to_radians().cos();
            let sun = EnvSun { dir: vec3f(0.0, 1.0, 0.0), radiance: EnvSun::cone_radiance(emission, cos_radius), cos_radius, facing: 1.0, cos_cover: cos_radius };
            let back = sun.irradiance();
            for (got, want) in [(back.x, emission.x), (back.y, emission.y), (back.z, emission.z)] {
                assert!((got / want - 1.0).abs() < 1.0e-6, "{size_deg} deg: {got} for {want}");
            }
        }
        // A cone with no solid angle has no average.
        assert_eq!(EnvSun::cone_radiance(emission, 1.0), Vec3f::default());
        assert_eq!(EnvSun::cone_radiance(emission, f32::NAN), Vec3f::default());
    }

    #[test]
    fn camera_settings_sanitize_into_their_ranges_and_default_dark_preserving() {
        let taa = TaaSettings { mode: TaaMode::On, samples: 99, motion_samples: 0 }.sanitized();
        assert_eq!((taa.samples, taa.motion_samples), (32, 1));
        assert_eq!(TaaSettings { samples: 4, motion_samples: 10, ..Default::default() }.sanitized().motion_samples, 4);
        let meter = ExposureSettings { dark_compensation: f32::NAN, bright_compensation: 3.0, darken_rate: f32::INFINITY, brighten_rate: -1.0, highlight_protection: -2.0 }.sanitized();
        assert_eq!(meter.dark_compensation, ExposureSettings::default().dark_compensation);
        assert_eq!((meter.bright_compensation, meter.brighten_rate, meter.highlight_protection), (1.0, 0.01, 0.0));
        assert_eq!(meter.darken_rate, ExposureSettings::default().darken_rate);
        let lens = LensSettings { grain: f32::NAN, shutter_gain: 7.0 }.sanitized();
        assert_eq!((lens.grain, lens.shutter_gain), (LensSettings::default().grain, 1.0));
        let d = ExposureSettings::default();
        assert!(d.dark_compensation < d.bright_compensation && d.bright_compensation <= 1.0, "a dark room stays darker than a bright one is closed down");
        assert!(d.darken_rate > d.brighten_rate, "the picture darkens faster than it opens up");
        assert_eq!(ColorGrade::default().meter, d);
        let pcss = PcssConfig { sun_angular_tan: f32::NAN, min_penumbra: 0.3, max_penumbra: 0.1 }.sanitized();
        assert_eq!(pcss.sun_angular_tan, PcssConfig::default().sun_angular_tan);
        assert_eq!((pcss.min_penumbra, pcss.max_penumbra), (0.3, 0.3), "the widest penumbra is never narrower than contact");
        assert_eq!(PcssConfig { sun_angular_tan: 0.0, ..Default::default() }.sanitized().sun_angular_tan, 0.0005);
        assert_eq!(LightingMode::default(), LightingMode::Dynamic);
    }

    /// The lighting policy holds THE one PCSS config (no copy of its sun
    /// size or penumbrae beside it), sanitizes through it, and validates its
    /// ranges.
    #[test]
    fn lighting_config_validates_and_carries_the_one_pcss_config() {
        let d = LightingConfig::default();
        assert!(d.validate().is_ok());
        assert_eq!((d.mode, d.pcss, d.probe_spacing, d.bounce_passes, d.auto_bake), (LightingMode::Dynamic, None, 0.35, 2, true));
        let pcss = PcssConfig { sun_angular_tan: f32::NAN, min_penumbra: 0.3, max_penumbra: 0.1 };
        let c = LightingConfig { mode: LightingMode::Settled, pcss: Some(pcss), probe_spacing: 9.0, bounce_passes: 0, ..d }.sanitized();
        assert_eq!(c.pcss, Some(pcss.sanitized()), "the PCSS part sanitizes through PcssConfig itself");
        assert_eq!((c.probe_spacing, c.bounce_passes), (1.0, 1));
        assert!(c.settled() && c.validate().is_ok());
        let bad_bounds = LightingConfig { bounds: Some((vec3f(0.0, 0.0, 0.0), vec3f(1.0, -1.0, 1.0))), ..d };
        assert!(bad_bounds.validate().unwrap_err().contains("bounds"));
        assert_eq!(bad_bounds.sanitized().bounds, None, "an inverted play area falls back to the fitted one");
        assert!(LightingConfig { probe_spacing: 0.1, ..d }.validate().is_err());
        assert!(LightingConfig { bounce_passes: 5, ..d }.validate().is_err());
        assert!(LightingConfig { pcss: Some(pcss), ..d }.validate().unwrap_err().contains("pcss"));
        assert!(!LightingConfig { mode: LightingMode::OnChange, ..d }.settled());
    }

    /// N1: the environment's own sun is an additive field like `sun`: none
    /// by default, `Copy` kept, refused at the frame check when it names no
    /// direction; any direction below the horizon is one.
    #[test]
    fn an_environment_reports_no_daylight_sun_by_default() {
        let e = Environment::default();
        assert_eq!(e.daylight_sun, None);
        let night = Environment { daylight_sun: Some(vec3f(0.3, -0.5, -0.8)), ..Environment::default() };
        assert!(night.validate().is_ok());
        let copy: Environment = night;
        assert_eq!(copy, night);
        for bad in [vec3f(f32::NAN, -1.0, 0.0), vec3f(0.0, 0.0, 0.0), vec3f(0.0, f32::INFINITY, 0.0)] {
            assert!(Environment { daylight_sun: Some(bad), ..Environment::default() }.validate().is_err(), "{bad:?}");
        }
    }
}
