    use super::*;

    fn mods(control: bool, shift: bool) -> KeyModifiers {
        KeyModifiers { control, shift, alt: false, logo: false }
    }

    #[test]
    fn wheel_ladder() {
        // One Windows notch is scroll.y = -120 (wheel up) -> value moves UP.
        let up = Vec2d { x: 0.0, y: -120.0 };
        assert!((wheel_value_delta(up, &mods(false, false), 0.025) - 0.025).abs() < 1e-12);
        assert!((wheel_value_delta(up, &mods(false, true), 0.025) - 0.005).abs() < 1e-12);
        assert!((wheel_value_delta(up, &mods(true, false), 0.025) - 0.10).abs() < 1e-12);
        assert!((wheel_value_delta(up, &mods(true, true), 0.025) - 0.25).abs() < 1e-12);
    }

    #[test]
    fn wheel_down_decreases() {
        let down = Vec2d { x: 0.0, y: 120.0 };
        assert!((wheel_value_delta(down, &mods(false, false), 0.025) + 0.025).abs() < 1e-12);
    }

    #[test]
    fn horizontal_axis_fallback() {
        // Tilt wheels / horizontal trackpad gestures land on x when y is 0.
        let tilt = Vec2d { x: -120.0, y: 0.0 };
        assert!((wheel_value_delta(tilt, &mods(false, false), 0.025) - 0.025).abs() < 1e-12);
    }

    #[test]
    fn zero_step_disables() {
        let up = Vec2d { x: 0.0, y: -120.0 };
        assert_eq!(wheel_value_delta(up, &mods(true, true), 0.0), 0.0);
    }
