    use super::*;

    #[test]
    fn a_named_travel_replaces_the_control_size() {
        // No number -- the family default -- is the control's own extent,
        // which is what the drag divided by before this existed. Every
        // slider in the tree is on this line.
        assert_eq!(drag_span(0.0, 95.0), 95.0);
        assert_eq!(drag_span(0.0, 24.0), 24.0);
        assert_eq!(drag_span(0.0, 0.0), 0.0);
        // A number: that distance, whatever the control is drawn at.
        assert_eq!(drag_span(160.0, 24.0), 160.0);
        assert_eq!(drag_span(160.0, 300.0), 160.0);
        // Neither zero nor a negative is a travel.
        assert_eq!(drag_span(-10.0, 24.0), 24.0);
    }

    fn mods(control: bool, shift: bool, alt: bool) -> KeyModifiers {
        KeyModifiers { control, shift, alt, logo: false }
    }

    #[test]
    fn a_drag_moves_as_far_as_before_with_no_modifier_held() {
        // The drag used to be one sum, (pointer - press) over the span. It is
        // a running total of moves now, and over the same pointer path with
        // no key held the total is the same number: every slider in the
        // library that nobody holds a key on drags exactly as it did.
        let span = 160.0;
        let path = [
            Vec2d { x: 0.0, y: 0.0 },
            Vec2d { x: 7.0, y: -13.0 },
            Vec2d { x: 3.0, y: -40.0 },
            Vec2d { x: -11.0, y: -12.5 },
        ];
        let whole = path[path.len() - 1] - path[0];
        let plain = mods(false, false, false);

        let mut summed = 0.0;
        for step in path.windows(2) {
            summed += drag_value_delta(step[1] - step[0], DragAxis::Vertical, false, &plain, span);
        }
        assert!((summed - (-whole.y / span)).abs() < 1e-12, "{}", summed);

        let mut summed = 0.0;
        for step in path.windows(2) {
            summed += drag_value_delta(step[1] - step[0], DragAxis::Horizontal, false, &plain, span);
        }
        assert!((summed - (whole.x / span)).abs() < 1e-12, "{}", summed);
    }

    #[test]
    fn shift_makes_a_drag_five_times_finer_and_ctrl_four_times_faster() {
        let span = 160.0;
        let up = Vec2d { x: 0.0, y: -16.0 };
        let plain = drag_value_delta(up, DragAxis::Vertical, false, &mods(false, false, false), span);
        assert!((plain - 0.1).abs() < 1e-12, "{}", plain);

        let shift = drag_value_delta(up, DragAxis::Vertical, false, &mods(false, true, false), span);
        assert!((shift - plain * 0.2).abs() < 1e-12, "{}", shift);
        let ctrl = drag_value_delta(up, DragAxis::Vertical, false, &mods(true, false, false), span);
        assert!((ctrl - plain * 4.0).abs() < 1e-12, "{}", ctrl);
        let both = drag_value_delta(up, DragAxis::Vertical, false, &mods(true, true, false), span);
        assert!((both - plain * 10.0).abs() < 1e-12, "{}", both);

        // The wheel's ladder and the drag's are one ladder.
        let notch = Vec2d { x: 0.0, y: -120.0 };
        let wheel_plain = wheel_value_delta(notch, &mods(false, false, false), 0.025);
        for held in [mods(false, true, false), mods(true, false, false), mods(true, true, false)] {
            let by_wheel = wheel_value_delta(notch, &held, 0.025) / wheel_plain;
            let by_drag = drag_value_delta(up, DragAxis::Vertical, false, &held, span) / plain;
            assert!((by_wheel - by_drag).abs() < 1e-12, "{} vs {}", by_wheel, by_drag);
        }
    }

    #[test]
    fn alt_reads_a_vertical_sliders_drag_from_the_horizontal() {
        let span = 100.0;
        let right = Vec2d { x: 25.0, y: 0.0 };
        let up = Vec2d { x: 0.0, y: -25.0 };
        let plain = mods(false, false, false);

        // Held on a knob or a fader: the pointer's across movement moves the
        // value, right raising it as up does, and up does nothing.
        assert!((drag_value_delta(right, DragAxis::Vertical, true, &plain, span) - 0.25).abs() < 1e-12);
        assert_eq!(drag_value_delta(up, DragAxis::Vertical, true, &plain, span), 0.0);
        // and on a horizontal slider the other way about.
        assert!((drag_value_delta(up, DragAxis::Horizontal, true, &plain, span) - 0.25).abs() < 1e-12);
        assert_eq!(drag_value_delta(right, DragAxis::Horizontal, true, &plain, span), 0.0);
        // Not held, each reads its own way, up and right raising the value.
        assert!((drag_value_delta(up, DragAxis::Vertical, false, &plain, span) - 0.25).abs() < 1e-12);
        assert!((drag_value_delta(right, DragAxis::Horizontal, false, &plain, span) - 0.25).abs() < 1e-12);
        // The rates go with it: Alt says which way, the ladder says how fast.
        let fine = drag_value_delta(right, DragAxis::Vertical, true, &mods(false, true, false), span);
        assert!((fine - 0.05).abs() < 1e-12, "{}", fine);
    }

    #[test]
    fn changing_a_modifier_mid_drag_changes_the_rate_without_a_jump() {
        let span = 100.0;
        let step = Vec2d { x: 0.0, y: -10.0 };
        let mut value = 0.0;
        for _ in 0..3 {
            value += drag_value_delta(step, DragAxis::Vertical, false, &mods(false, false, false), span);
        }
        assert!((value - 0.3).abs() < 1e-12, "{}", value);

        // Shift goes down with the drag still in hand: the value stays where
        // it stands and only the rate from here on is finer. It does not
        // jump to the 0.06 a whole drag at the fine rate would have reached.
        for _ in 0..3 {
            value += drag_value_delta(step, DragAxis::Vertical, false, &mods(false, true, false), span);
        }
        assert!((value - 0.36).abs() < 1e-12, "{}", value);

        // And let go again: the plain rate from that point, no jump back.
        value += drag_value_delta(step, DragAxis::Vertical, false, &mods(false, false, false), span);
        assert!((value - 0.46).abs() < 1e-12, "{}", value);
    }
