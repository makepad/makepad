    use super::{smooth_scroll_step, SMOOTH_SCROLL_TOLERANCE};

    /// Returns the target's top at the start and after each frame of a smooth scroll from `top` to `goal`.
    fn tops(mut top: f64, goal: f64, speed: f64) -> Vec<f64> {
        let mut tops = vec![top];
        while let Some(step) = smooth_scroll_step(top, goal, speed, false, false) {
            assert!(step.abs() <= speed);
            top += step;
            tops.push(top);
            assert!(tops.len() < 1000, "never got from {} to {goal}", tops[0]);
        }
        tops
    }

    #[test]
    fn a_smooth_scroll_lands_right_on_its_goal() {
        // Targets start below their goal (scrolling down the list) or above it (scrolling up).
        for (start, goal, speed) in [
            (1234.5, 10.0, 50.0),
            (60.25, 10.0, 50.0),
            (-987.3, 10.0, 50.0),
            (-3.0, 0.0, 90.0),
            (77.7, 33.3, 13.0),
        ] {
            let tops = tops(start, goal, speed);
            let last = *tops.last().unwrap();
            assert!((last - goal).abs() < 1e-9, "{start} -> {goal} stopped at {last}");
            // It never goes past the goal, so it never has to come back.
            assert!(
                tops.iter().all(|&top| (top - goal) * (start - goal) >= -1e-9),
                "{start} -> {goal} went past it: {tops:?}"
            );
            assert_eq!(tops.len() - 1, ((start - goal).abs() / speed).ceil() as usize);
        }
    }

    #[test]
    fn a_target_already_there_needs_no_scrolling() {
        assert_eq!(smooth_scroll_step(10.0, 10.0, 50.0, false, false), None);
        let close = 10.0 - SMOOTH_SCROLL_TOLERANCE / 2.0;
        assert_eq!(smooth_scroll_step(close, 10.0, 50.0, false, false), None);
        // A top that's only off by float drift (from adding up heights) counts as there too.
        assert_eq!(smooth_scroll_step(9.999999999999986, 10.0, 50.0, false, false), None);
    }

    #[test]
    fn a_target_past_its_goal_comes_back() {
        // E.g., the items scrolled over turned out shorter or taller than estimated.
        assert_eq!(smooth_scroll_step(-20.0, 10.0, 50.0, false, false), Some(30.0));
        assert_eq!(smooth_scroll_step(45.5, 10.0, 50.0, false, false), Some(-35.5));
    }

    #[test]
    fn the_ends_of_the_list_stop_it_short() {
        // At the end, a target near the bottom of the list can't come up any further...
        assert_eq!(smooth_scroll_step(300.0, 10.0, 50.0, false, true), None);
        // ...but the list can still move away from the end.
        assert_eq!(smooth_scroll_step(-300.0, 10.0, 50.0, false, true), Some(50.0));
        // Same at the start, for a target near the top of the list.
        assert_eq!(smooth_scroll_step(4.0, 10.0, 50.0, true, false), None);
        assert_eq!(smooth_scroll_step(300.0, 10.0, 50.0, true, false), Some(-50.0));
    }
