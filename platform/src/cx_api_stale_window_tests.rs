    use super::*;
    use crate::window::WindowHandle;

    #[test]
    fn immutable_global_accessor_is_optional_and_preserves_the_value() {
        let mut cx = Cx::new(Box::new(|_cx: &mut Cx, _event: &Event| {}));
        assert_eq!(cx.get_global_ref::<u64>(), None);
        cx.set_global(41_u64);
        assert_eq!(cx.get_global_ref::<u64>(), Some(&41));
    }

    /// A window the HAL reports at 930×848 points and dpi 2 whose app
    /// shrank its own dpi to 1.6: it lays out 1.25× larger, and a host
    /// pointer at (100, 100) must land at (125, 125) in its points.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_hosted_window_with_a_dpi_override_lays_out_larger_and_remaps_the_host_pointer() {
        let mut cx = Cx::new(Box::new(|_cx: &mut Cx, _event: &Event| {}));
        let window = WindowHandle::new(&mut cx);
        let window_id = window.window_id();
        cx.windows[window_id].is_created = true;
        let restore = makepad_hal::window_state::RESTORE;
        cx.hal_window_geom(window_id, dvec2(0.0, 0.0), dvec2(930.0, 848.0), 2.0, restore);
        assert_eq!(cx.windows[window_id].window_geom.inner_size, dvec2(930.0, 848.0));
        cx.windows[window_id].dpi_override = Some(1.6);
        cx.hal_window_geom(window_id, dvec2(0.0, 0.0), dvec2(930.0, 848.0), 2.0, restore);
        let again = cx.windows[window_id].window_geom.clone();
        assert!(
            (again.inner_size.x - 1162.5).abs() < 1e-9,
            "{:?}",
            again.inner_size
        );
        assert!((again.inner_size.y - 1060.0).abs() < 1e-9);
        assert_eq!(again.dpi_factor, 1.6);
        let mut pos = dvec2(100.0, 100.0);
        cx.dpi_override_scale(&mut pos, window_id);
        assert!(
            (pos.x - 125.0).abs() < 1e-9 && (pos.y - 125.0).abs() < 1e-9,
            "{pos:?}"
        );
        // The host's point (900, 800) is still inside the window: containment is in host points.
        let (hit, origin) = cx.windows.window_id_contains(dvec2(900.0, 800.0));
        assert_eq!(hit, window_id);
        assert_eq!(origin, dvec2(0.0, 0.0));
    }

    #[test]
    fn dpi_override_ignores_closed_and_out_of_range_windows() {
        let mut cx = Cx::new(Box::new(|_cx: &mut Cx, _event: &Event| {}));
        let window = WindowHandle::new(&mut cx);
        let window_id = window.window_id();
        cx.windows[window_id].is_created = true;
        cx.windows[window_id].os_dpi_factor = Some(2.0);
        cx.windows[window_id].dpi_override = Some(1.0);

        let mut live_pos = dvec2(12.0, 8.0);
        cx.dpi_override_scale(&mut live_pos, window_id);
        assert_eq!(live_pos, dvec2(24.0, 16.0));

        cx.windows[window_id].is_created = false;
        let mut closed_pos = dvec2(12.0, 8.0);
        cx.dpi_override_scale(&mut closed_pos, window_id);
        assert_eq!(closed_pos, dvec2(12.0, 8.0));

        let mut stale_pos = dvec2(12.0, 8.0);
        cx.dpi_override_scale(&mut stale_pos, WindowId(usize::MAX, u64::MAX));
        assert_eq!(stale_pos, dvec2(12.0, 8.0));
    }
