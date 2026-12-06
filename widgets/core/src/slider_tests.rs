    use super::*;

    #[test]
    fn reset_goes_to_the_reset_value() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut slider = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let value = crate::script_eval!(vm, {use mod.widgets.* Slider{
                min: 40 max: 240 default: 112 taper: Audio
            }});
            Slider::script_from_value(vm, value)
        });

        slider.set_value(&mut cx, 150.0);
        let travel = slider.relative_value;
        slider.set_reset_value(Some(96.0));
        slider.reset_to_default(&mut cx);
        assert!((slider.value() - 96.0).abs() < 1e-9, "reset must return the owner's value");
        slider.set_value(&mut cx, 150.0);
        assert_eq!(slider.relative_value, travel, "the reset value must preserve the audio taper's travel");
        slider.set_reset_value(None);
        slider.reset_to_default(&mut cx);
        assert_eq!(slider.value(), 112.0, "clearing the reset value must restore the DSL default");
    }

    #[test]
    fn a_stepped_value_on_its_grid_maps_to_itself() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(crate::script_mod);
        let make_slider = |cx: &mut Cx, min: f64, max: f64, step: f64| {
            cx.with_vm(|vm| {
                let value = crate::script_eval!(vm, {use mod.widgets.* Slider{
                    min: #(min) max: #(max) step: #(step)
                }});
                Slider::script_from_value(vm, value)
            })
        };

        let mut outside = make_slider(&mut cx, 0.0, 1.0, 0.1);
        outside.set_value(&mut cx, 2.0);
        assert_eq!(outside.value(), 2.0, "a push well beyond the last step must keep its out-of-range value");

        for (min, max, step, steps) in [
            (40.0, 240.0, 0.1, 2000),
            (0.0, 1.0, 0.01, 100),
            (-12.0, 12.0, 0.5, 48),
        ] {
            let mut slider = make_slider(&mut cx, min, max, step);
            for i in 0..=steps {
                let value = min + i as f64 * step;
                slider.set_value(&mut cx, value);
                let shown = slider.value();
                assert!((shown - value).abs() < 1e-9, "on-grid value {value} came back as {shown}");
                slider.set_value(&mut cx, shown);
                assert_eq!(slider.value(), shown, "on-grid value {value} moved on its second round trip");
            }

            let travel = (2.0 - 0.01) * step / (max - min);
            assert_eq!(
                taper_to_value(SliderTaper::Linear, travel, min, max, min, step),
                min + step,
                "a drag 0.01 of a step below the second boundary must floor to the first"
            );
            if min == 40.0 {
                for i in 0..=steps {
                    let value = min + i as f64 * step;
                    slider.set_value(&mut cx, (value as f32) as f64);
                    let shown = slider.value();
                    assert!((shown - value).abs() < 1e-9, "f32 grid value {value} came back as {shown}");
                }
                slider.set_value(&mut cx, 112.08);
                let shown = slider.value();
                assert!((shown - 112.1).abs() < 1e-9, "pushed 112.08 must snap to 112.1, got {shown}");
            }
        }

        for (min, max, step, cases) in [
            (0.0, 1.0, 0.4, &[(1.0, 0.8), (0.9, 0.8), (0.1, 0.0)][..]),
            (0.7, 1.7, 0.1, &[(0.7_f32 as f64, 0.7), (1.7_f32 as f64, 1.7)][..]),
        ] {
            let mut slider = make_slider(&mut cx, min, max, step);
            for &(value, expected) in cases {
                slider.set_value(&mut cx, value);
                let shown = slider.value();
                assert!((shown - expected).abs() < 1e-9,
                    "pushed {value} must take the nearest step {expected} inside {min}..={max}, got {shown}");
            }
        }
    }

    #[test]
    fn a_push_never_panics_on_an_odd_range() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut slider = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let value = crate::script_eval!(vm, {use mod.widgets.* Slider{
                min: 0 max: 1 taper: Linear
            }});
            Slider::script_from_value(vm, value)
        });

        slider.step = -0.1;
        slider.set_value(&mut cx, 0.35);
        assert_eq!(slider.relative_value, 0.35, "a negative step must keep the plain travel");

        slider.min = 1.0;
        slider.max = 0.0;
        slider.step = 0.1;
        slider.set_value(&mut cx, 0.5);
        assert_eq!(slider.relative_value, 0.5, "a descending range must keep the plain travel");

        slider.min = 0.0;
        slider.max = 1.0;
        slider.set_value(&mut cx, f64::NAN);
    }

    #[test]
    fn a_stepped_slider_still_reaches_its_max() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut slider = cx.with_vm(|vm| {
            crate::script_mod(vm);
            let value = crate::script_eval!(vm, {use mod.widgets.* Slider{
                min: 0 max: 1 step: 0.4 taper: Stepped
            }});
            Slider::script_from_value(vm, value)
        });

        let end = taper_to_value(SliderTaper::Stepped, 1.0, 0.0, 1.0, 0.0, 0.4);
        assert_eq!(end, 1.0, "full travel must reach max on a partial last step");
        slider.set_value(&mut cx, end);
        assert_eq!(slider.relative_value, 1.0, "pushing max back must preserve full travel");
        slider.set_value(&mut cx, 0.9);
        assert_eq!(slider.value(), 0.8, "a push of 0.9 must read as the 0.8 detent");
        slider.set_value(&mut cx, 0.95);
        assert_eq!(slider.value(), 0.8, "a push of 0.95 must read 0.8, as a drag to that travel does");
    }

    /// Linear keeps the original floor between steps. The slack at a step
    /// boundary covers rounding from the trip through travel.
    #[test]
    fn linear_taper_is_the_old_map() {
        let v = taper_to_value(SliderTaper::Linear, 0.35, 0.0, 2.0, 1.0, 0.0);
        assert_eq!(v, 0.35 * 2.0);
        let stepped = taper_to_value(SliderTaper::Linear, 0.35, 0.0, 2.0, 1.0, 0.25);
        assert_eq!(stepped, 0.5, "floors, as it always did");
        assert_eq!(taper_to_travel(SliderTaper::Linear, 0.7, 0.0, 2.0, 1.0, 0.0), 0.35);
        // Out of range stays out of range: nothing clamps what a caller
        // pushed past the stops, exactly as before.
        assert_eq!(taper_to_value(SliderTaper::Linear, 1.5, 0.0, 2.0, 1.0, 0.0), 3.0);
    }

    #[test]
    fn audio_taper_rests_at_default_mid_travel_and_squares_the_cut() {
        let at = |t| taper_to_value(SliderTaper::Audio, t, 0.0, 2.0, 1.0, 0.0);
        assert_eq!(at(0.5), 1.0);
        assert_eq!(at(1.0), 2.0);
        assert_eq!(at(0.0), 0.0);
        assert_eq!(at(0.75), 1.5);
        assert_eq!(at(0.25), 0.25, "a square law on the cut side");
        for i in 0..=100 {
            let t = i as f64 / 100.0;
            let back = taper_to_travel(SliderTaper::Audio, at(t), 0.0, 2.0, 1.0, 0.0);
            assert!((back - t).abs() < 1e-12, "{t} came back as {back}");
        }
        // The default lands at half travel wherever it sits in the range.
        assert_eq!(taper_to_value(SliderTaper::Audio, 0.5, 0.0, 1.5, 1.0, 0.0), 1.0);
        assert_eq!(taper_to_travel(SliderTaper::Audio, 1.0, 0.0, 1.5, 1.0, 0.0), 0.5);
        // A default on a stop has no two halves: Linear, and no NaN from
        // the widget's own zeroed defaults on construction.
        assert_eq!(taper_to_value(SliderTaper::Audio, 0.25, 0.0, 2.0, 0.0, 0.0), 0.5);
        assert_eq!(taper_to_travel(SliderTaper::Audio, 0.5, 0.0, 2.0, 2.0, 0.0), 0.25);
        assert_eq!(taper_to_travel(SliderTaper::Audio, 1.0, 0.0, 2.0, 0.0, 0.0), 0.5);
    }

    #[test]
    fn log_taper_is_straight_in_octaves_and_refuses_a_zero_floor() {
        let at = |t| taper_to_value(SliderTaper::Log, t, 20.0, 20_000.0, 1_000.0, 0.0);
        assert!((at(0.5) - (20.0f64 * 20_000.0).sqrt()).abs() < 1e-6);
        let ratio = at(0.4) / at(0.3);
        assert!((at(0.8) / at(0.7) - ratio).abs() < 1e-9, "equal travel, equal ratio");
        let back = taper_to_travel(SliderTaper::Log, at(0.3), 20.0, 20_000.0, 1_000.0, 0.0);
        assert!((back - 0.3).abs() < 1e-12);
        assert_eq!(
            taper_to_value(SliderTaper::Log, 0.5, 0.0, 100.0, 50.0, 0.0),
            taper_to_value(SliderTaper::Linear, 0.5, 0.0, 100.0, 50.0, 0.0),
            "a floor of zero has no ratio to anything"
        );
    }

    #[test]
    fn stepped_rounds_to_the_nearest_detent_and_toggle_snaps() {
        let at = |t| taper_to_value(SliderTaper::Stepped, t, 0.0, 3.0, 0.0, 1.0);
        assert_eq!(at(0.6), 2.0);
        assert_eq!(at(0.49), 1.0);
        assert_eq!(at(1.0), 3.0, "the top detent is reachable");
        assert_eq!(taper_to_travel(SliderTaper::Stepped, 2.0, 0.0, 3.0, 0.0, 1.0), 2.0 / 3.0);
        let toggle = |t| taper_to_value(SliderTaper::Binary, t, 0.0, 1.0, 0.0, 0.0);
        assert_eq!(toggle(0.49), 0.0);
        assert_eq!(toggle(0.5), 1.0);
        assert_eq!(taper_to_travel(SliderTaper::Binary, 1.0, 0.0, 1.0, 0.0, 0.0), 1.0);
        assert_eq!(taper_to_travel(SliderTaper::Binary, 0.0, 0.0, 1.0, 0.0, 0.0), 0.0);
    }

    #[test]
    fn the_readout_carries_its_unit() {
        assert_eq!(format_readout(1.5, 2, "dB"), "1.50 dB");
        assert_eq!(format_readout(1.5, 2, ""), "1.50");
        assert_eq!(format_readout(1.5, 0, "%"), "2 %");
    }
