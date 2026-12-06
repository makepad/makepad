    use super::*;

    fn screen(x: f64, y: f64, w: f64, h: f64, is_primary: bool) -> ScreenGeom {
        let bounds = rect(x, y, w, h);
        ScreenGeom {
            bounds,
            work_area: bounds,
            is_primary,
        }
    }

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect {
            pos: dvec2(x, y),
            size: dvec2(w, h),
        }
    }

    #[test]
    fn a_window_already_inside_a_display_is_left_alone() {
        let screens = [screen(0.0, 0.0, 1920.0, 1080.0, true)];
        let want = rect(100.0, 100.0, 800.0, 600.0);
        assert_eq!(fit_window_rect_to_screens(&screens, want), want);
    }

    #[test]
    fn no_screens_leaves_the_request_untouched() {
        let want = rect(-32000.0, -32000.0, 0.0, 0.0);
        assert_eq!(fit_window_rect_to_screens(&[], want), want);
    }

    #[test]
    fn the_win32_minimized_sentinel_comes_back_onto_the_primary_display() {
        let screens = [screen(0.0, 0.0, 1920.0, 1080.0, true)];
        let fitted = fit_window_rect_to_screens(&screens, rect(-32000.0, -32000.0, 0.0, 0.0));
        assert_eq!(fitted.pos, dvec2(0.0, 0.0));
        assert_eq!(fitted.size, MIN_WINDOW_SIZE);
    }

    #[test]
    fn a_window_past_the_right_edge_is_pulled_back_in() {
        let screens = [screen(0.0, 0.0, 1920.0, 1080.0, true)];
        let fitted = fit_window_rect_to_screens(&screens, rect(1900.0, 50.0, 800.0, 600.0));
        assert_eq!(fitted, rect(1120.0, 50.0, 800.0, 600.0));
    }

    #[test]
    fn a_window_larger_than_the_work_area_is_capped_to_it() {
        let screens = [ScreenGeom {
            bounds: rect(0.0, 0.0, 1920.0, 1080.0),
            work_area: rect(0.0, 0.0, 1920.0, 1040.0),
            is_primary: true,
        }];
        let fitted = fit_window_rect_to_screens(&screens, rect(-500.0, -500.0, 4000.0, 4000.0));
        assert_eq!(fitted, rect(0.0, 0.0, 1920.0, 1040.0));
    }

    #[test]
    fn a_window_keeps_the_secondary_display_it_sits_on() {
        let screens = [
            screen(0.0, 0.0, 1920.0, 1080.0, true),
            screen(1920.0, 0.0, 2560.0, 1440.0, false),
        ];
        let want = rect(2000.0, 200.0, 800.0, 600.0);
        assert_eq!(fit_window_rect_to_screens(&screens, want), want);
    }

    #[test]
    fn a_window_on_a_display_that_is_gone_moves_to_the_nearest_one() {
        // The secondary display it was saved on is no longer attached.
        let screens = [screen(0.0, 0.0, 1920.0, 1080.0, true)];
        let fitted = fit_window_rect_to_screens(&screens, rect(3000.0, 200.0, 800.0, 600.0));
        assert_eq!(fitted, rect(1120.0, 200.0, 800.0, 600.0));
    }

    #[test]
    fn a_window_spanning_two_adjacent_displays_is_left_alone() {
        let screens = [
            screen(0.0, 0.0, 1920.0, 1080.0, true),
            screen(1920.0, 0.0, 1920.0, 1080.0, false),
        ];
        // The window straddles the seam but every pixel of it is on a display.
        let want = rect(1720.0, 100.0, 800.0, 600.0);
        assert_eq!(fit_window_rect_to_screens(&screens, want), want);
    }

    #[test]
    fn a_window_over_a_gap_between_displays_moves_to_the_one_holding_most_of_it() {
        // Displays side by side with a gap between them, as a mismatched pair produces.
        let screens = [
            screen(0.0, 0.0, 1920.0, 1080.0, true),
            screen(2400.0, 0.0, 1920.0, 1080.0, false),
        ];
        let fitted = fit_window_rect_to_screens(&screens, rect(1800.0, 100.0, 800.0, 600.0));
        assert_eq!(fitted, rect(2400.0, 100.0, 800.0, 600.0));
    }

    #[test]
    fn a_window_hanging_off_the_end_of_the_arrangement_is_pulled_in() {
        let screens = [
            screen(0.0, 0.0, 1920.0, 1080.0, true),
            screen(1920.0, 0.0, 1920.0, 1080.0, false),
        ];
        let fitted = fit_window_rect_to_screens(&screens, rect(3600.0, 100.0, 800.0, 600.0));
        assert_eq!(fitted, rect(3040.0, 100.0, 800.0, 600.0));
    }

    #[test]
    fn a_window_spanning_displays_of_different_heights_is_not_left_hanging() {
        // The taller display sits lower, so the strip below the shorter one is off-desktop.
        let screens = [
            screen(0.0, 0.0, 1920.0, 1080.0, true),
            screen(1920.0, 0.0, 1920.0, 1440.0, false),
        ];
        let fitted = fit_window_rect_to_screens(&screens, rect(1600.0, 900.0, 800.0, 400.0));
        assert!(fitted != rect(1600.0, 900.0, 800.0, 400.0));
        assert!(screens.iter().any(|s| fitted.is_inside_of(s.work_area)));
    }

    #[test]
    fn non_finite_geometry_falls_back_to_the_primary_display() {
        let screens = [
            screen(-1920.0, 0.0, 1920.0, 1080.0, false),
            screen(0.0, 0.0, 1920.0, 1080.0, true),
        ];
        let fitted =
            fit_window_rect_to_screens(&screens, rect(f64::NAN, f64::INFINITY, f64::NAN, 600.0));
        assert_eq!(fitted, rect(0.0, 0.0, 960.0, 540.0));
    }

    #[test]
    fn cocoa_bottom_left_coordinates_fit_the_same_way() {
        // macOS reports the primary display at the origin with y growing upwards; a window
        // saved below the display comes back inside it.
        let screens = [ScreenGeom {
            bounds: rect(0.0, 0.0, 1728.0, 1117.0),
            work_area: rect(0.0, 76.0, 1728.0, 1004.0),
            is_primary: true,
        }];
        let fitted = fit_window_rect_to_screens(&screens, rect(20.0, -400.0, 900.0, 700.0));
        assert_eq!(fitted, rect(20.0, 76.0, 900.0, 700.0));
    }

    #[test]
    fn a_display_smaller_than_the_minimum_size_still_fits_a_window() {
        let screens = [screen(0.0, 0.0, 100.0, 60.0, true)];
        let fitted = fit_window_rect_to_screens(&screens, rect(500.0, 500.0, 800.0, 600.0));
        assert_eq!(fitted, rect(0.0, 0.0, 100.0, 60.0));
    }

    #[test]
    fn a_negative_size_is_raised_to_the_minimum() {
        let screens = [screen(0.0, 0.0, 1920.0, 1080.0, true)];
        let fitted = fit_window_rect_to_screens(&screens, rect(10.0, 10.0, -800.0, -600.0));
        assert_eq!(fitted, rect(10.0, 10.0, MIN_WINDOW_SIZE.x, MIN_WINDOW_SIZE.y));
    }

    #[test]
    fn coordinates_far_outside_the_integer_range_land_on_a_display() {
        let screens = [screen(0.0, 0.0, 1920.0, 1080.0, true)];
        for want in [
            rect(1e300, 1e300, 800.0, 600.0),
            rect(-1e300, -1e300, 800.0, 600.0),
            rect(f64::MAX, f64::MIN, f64::MAX, f64::MAX),
        ] {
            let fitted = fit_window_rect_to_screens(&screens, want);
            assert!(fitted.is_inside_of(screens[0].work_area), "{fitted:?}");
        }
    }

    #[test]
    fn every_fitted_rectangle_lies_within_some_work_area() {
        let screens = [
            screen(0.0, 0.0, 1920.0, 1080.0, true),
            screen(1920.0, -200.0, 2560.0, 1440.0, false),
        ];
        for want in [
            rect(-32000.0, -32000.0, 0.0, 0.0),
            rect(f64::NAN, f64::NAN, f64::NAN, f64::NAN),
            rect(f64::INFINITY, f64::NEG_INFINITY, 1e12, -1e12),
            rect(1e9, 1e9, 1e9, 1e9),
            rect(4400.0, 1100.0, 300.0, 200.0),
            rect(0.0, 0.0, 0.0, 0.0),
        ] {
            let fitted = fit_window_rect_to_screens(&screens, want);
            let areas: Vec<Rect> = screens.iter().map(|s| s.work_area).collect();
            assert!(is_covered_by(&areas, fitted), "{want:?} fitted to {fitted:?}");
            assert!(fitted.pos.x.is_finite() && fitted.pos.y.is_finite());
            assert!(fitted.size.x > 0.0 && fitted.size.y > 0.0);
        }
    }

    #[test]
    fn sanitizing_rejects_every_size_a_windowing_system_cannot_use() {
        for bad in [
            dvec2(0.0, 0.0),
            dvec2(-800.0, -600.0),
            dvec2(f64::NAN, f64::NAN),
            dvec2(f64::INFINITY, 600.0),
            dvec2(1.0, 1.0),
        ] {
            let (_, size) = sanitize_window_geom(None, bad);
            assert!(size.x >= MIN_WINDOW_SIZE.x && size.y >= MIN_WINDOW_SIZE.y, "{bad:?}");
            assert!(size.x.is_finite() && size.y.is_finite(), "{bad:?}");
        }
    }

    #[test]
    fn a_size_carrying_no_information_becomes_the_default_not_the_floor() {
        // Restoring a 200x120 sliver from a zeroed state file is visible but useless.
        for empty in [
            dvec2(0.0, 0.0),
            dvec2(-800.0, -600.0),
            dvec2(0.0, 800.0),
            dvec2(f64::NAN, f64::NAN),
        ] {
            assert_eq!(sanitize_window_geom(None, empty).1, DEFAULT_WINDOW_SIZE, "{empty:?}");
        }
        // A small but real request is only raised to something grabbable.
        assert_eq!(
            sanitize_window_geom(None, dvec2(50.0, 40.0)).1,
            MIN_WINDOW_SIZE
        );
    }

    #[test]
    fn a_size_no_renderer_can_back_is_capped_rather_than_passed_on() {
        // Wayland enumerates no displays, so this cap is the only thing between a state file
        // holding 1e9 and `eglCreateWindowSurface`.
        let (_, size) = sanitize_window_geom(None, dvec2(1e9, 1e9));
        assert_eq!(size, MAX_WINDOW_SIZE);
        let (_, size) = sanitize_window_geom(None, dvec2(1e9, 800.0));
        assert_eq!(size, dvec2(MAX_WINDOW_SIZE.x, 800.0));
    }

    #[test]
    fn a_resize_that_carries_no_usable_size_is_refused_not_substituted() {
        // Unlike a create, a resize has a working window to leave alone.
        for bad in [
            dvec2(0.0, 0.0),
            dvec2(-800.0, -600.0),
            dvec2(f64::NAN, f64::NAN),
            dvec2(f64::INFINITY, 600.0),
            dvec2(0.5, 600.0),
        ] {
            assert_eq!(sanitize_resize(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_resize_is_held_between_the_minimum_and_the_maximum() {
        assert_eq!(sanitize_resize(dvec2(900.0, 600.0)), Some(dvec2(900.0, 600.0)));
        assert_eq!(sanitize_resize(dvec2(1.0, 1.0)), Some(MIN_WINDOW_SIZE));
        assert_eq!(sanitize_resize(dvec2(1e9, 1e9)), Some(MAX_WINDOW_SIZE));
        assert_eq!(
            sanitize_resize(dvec2(100000.0, 100000.0)),
            Some(MAX_WINDOW_SIZE)
        );
    }

    #[test]
    fn sanitizing_keeps_a_usable_request_intact() {
        let (pos, size) = sanitize_window_geom(Some(dvec2(-1200.0, 40.0)), dvec2(1280.0, 800.0));
        // A position on a left-hand secondary display is legitimate and is not a size problem,
        // so it survives untouched; fitting to the displays is a separate, later step.
        assert_eq!(pos, Some(dvec2(-1200.0, 40.0)));
        assert_eq!(size, dvec2(1280.0, 800.0));
    }

    #[test]
    fn sanitizing_drops_a_position_that_is_not_a_real_number() {
        assert_eq!(
            sanitize_window_geom(Some(dvec2(f64::NAN, 0.0)), dvec2(800.0, 600.0)).0,
            None
        );
        assert_eq!(
            sanitize_window_geom(Some(dvec2(0.0, f64::INFINITY)), dvec2(800.0, 600.0)).0,
            None
        );
    }

    #[test]
    fn a_clamped_point_leaves_a_minimum_window_visible() {
        let screens = [ScreenGeom {
            bounds: rect(0.0, 0.0, 1920.0, 1080.0),
            work_area: rect(0.0, 0.0, 1920.0, 1040.0),
            is_primary: true,
        }];
        assert_eq!(
            clamp_point_to_screens(&screens, dvec2(-32000.0, -32000.0)),
            dvec2(0.0, 0.0)
        );
        assert_eq!(
            clamp_point_to_screens(&screens, dvec2(1e9, 1e9)),
            dvec2(1920.0 - MIN_WINDOW_SIZE.x, 1040.0 - MIN_WINDOW_SIZE.y)
        );
        assert_eq!(
            clamp_point_to_screens(&screens, dvec2(f64::NAN, 5.0)),
            dvec2(0.0, 0.0)
        );
        assert_eq!(clamp_point_to_screens(&screens, dvec2(40.0, 50.0)), dvec2(40.0, 50.0));
    }
