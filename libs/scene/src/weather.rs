//! The weather the lit surfaces wear (the renderer's SceneWeathering):
//! rain films, puddles, runoff streaks, rising damp and edge wear, worked
//! out per pixel from world position (metres) and the surface's normal.
//! Pure data, like the rest of the scene: `Renderer::set_weather` binds it.

/// The scene's weather. All zero (the default) is dry: the surfaces shade
/// exactly as authored.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WeatherState {
    /// 0 dry .. 1 soaked: the film of water on every surface open to the
    /// sky (an overhang's underside keeps less of it).
    pub wetness: f32,
    /// 0..1 rain falling or just fallen: runoff streaks down the walls.
    pub rain: f32,
    /// 0..1 how full the puddles stand in the hollows of level ground near
    /// `ground_y` (0 none, 1 a flooded floor).
    pub puddle_level: f32,
    /// Metres the damp rises up walls from `ground_y` (0 none).
    pub damp_height: f32,
    /// World height (m) of the ground the puddles and the damp sit on.
    pub ground_y: f32,
    /// 0..1 the scene's edge wear and grime, for a material that sets none
    /// of its own (`PbrParams::wear`).
    pub wear: f32,
}

impl WeatherState {
    /// Whether any of it shows (otherwise the lanes skip the work).
    pub fn active(&self) -> bool {
        [self.wetness, self.rain, self.puddle_level, self.damp_height, self.wear].iter().any(|v| v.is_finite() && *v > 0.0)
    }

    /// The same weather with every term finite and in range: a value that is
    /// not finite counts as none.
    pub fn sanitized(&self) -> Self {
        let unit = |v: f32| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        Self {
            wetness: unit(self.wetness),
            rain: unit(self.rain),
            puddle_level: unit(self.puddle_level),
            damp_height: if self.damp_height.is_finite() { self.damp_height.max(0.0) } else { 0.0 },
            ground_y: if self.ground_y.is_finite() { self.ground_y } else { 0.0 },
            wear: unit(self.wear),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dry_is_inactive_and_bad_values_count_as_none() {
        assert!(!WeatherState::default().active());
        let w = WeatherState { wetness: f32::NAN, rain: 2.0, damp_height: -1.0, ground_y: f32::INFINITY, ..Default::default() };
        let s = w.sanitized();
        assert_eq!((s.wetness, s.rain, s.damp_height, s.ground_y), (0.0, 1.0, 0.0, 0.0));
        assert!(s.active());
    }
}
