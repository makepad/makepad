    use super::*;

    #[test]
    fn app_badge_coalesces_to_last_label() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.take_platform_ops();
        cx.set_app_badge(Some("1".into()));
        cx.set_app_badge(Some("2".into()));
        assert_eq!(cx.take_platform_ops(), vec![CxOsOp::SetAppBadge(Some("2".into()))]);
    }

    #[test]
    fn attention_requests_coalesce_to_one() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.take_platform_ops();
        cx.request_attention();
        cx.request_attention();
        assert_eq!(cx.take_platform_ops(), vec![CxOsOp::RequestAttention]);

        cx.script_data.std.set_grants(HostGrants::ALL.without(HostGrants::DESKTOP_SHELL));
        cx.request_attention();
        assert!(cx.take_platform_ops().is_empty(), "attention requires the desktop shell grant");
    }

    /// A cached view (the WM's whole desk, `WmScene`) is drawn back at the rect its pass renders:
    /// whole device pixels at every scale, and a draw-back at that rect snaps to itself. At 1.75 the
    /// desk sits 26 pt (45.5 px) below the top; drawn there its texture was resampled half a pixel
    /// off and squeezed a pixel, and every window and glyph of the WM blurred (WMSYNC).
    #[test]
    fn a_cached_pass_is_drawn_back_on_whole_pixels_at_its_own_rect() {
        for step in 100..=300 {
            let dpi = step as f64 / 100.0;
            for (x, y, w, h) in [(0.0, 26.0, 2194.2857142857, 1208.2857142857), (976.15, 458.46, 1000.77, 699.23), (0.3, 0.7, 333.3, 77.7)] {
                let rect = Rect { pos: dvec2(x, y), size: dvec2(w, h) };
                let snapped = Cx::pass_device_rect(rect, dpi);
                for v in [snapped.pos.x, snapped.pos.y, snapped.size.x, snapped.size.y] {
                    let px = v * dpi;
                    assert!((px - px.round()).abs() < 1e-6, "{rect:?} at {dpi}: {snapped:?} is not on whole pixels");
                }
                assert_eq!(Cx::pass_device_rect(snapped, dpi), snapped, "{rect:?} at {dpi}: snapping is not idempotent");
                let (tw, th) = Cx::pass_pixel_size(rect.size, dpi);
                assert_eq!(((snapped.size.x * dpi).round() as usize, (snapped.size.y * dpi).round() as usize), (tw, th));
            }
        }
    }

    /// A texture pass and its render target come out the same pixel size for every scale and
    /// window size: the target sized with `pass_pixel_size` of the logical size the pass is set
    /// to, the pass by `get_pass_rect` (snapped to `pass_logical_size`) and then the frame's
    /// pass size (`pass_pixel_size` again). A target floored where the pass was ceiled was a
    /// pixel short at 1.25 / 1.41 / 1.75 and the GPU refused the pass (a node, an app's Glass).
    #[test]
    fn a_pass_is_exactly_its_target_at_every_scale_and_size() {
        let sizes = [1.0, 7.0, 99.5, 333.0, 640.0, 875.25, 876.0, 1179.0, 1180.0, 1235.7, 1920.0, 2559.0, 4097.3];
        let mut checked = 0;
        for step in 100..=250 {
            let dpi = step as f64 / 100.0;
            for &w in &sizes {
                for &h in &sizes {
                    for logical in [dvec2(w, h), dvec2(w, h) * (1.0 - 1e-12)] {
                        let target = Cx::pass_pixel_size(logical, dpi);
                        // the pass: snapped in points, then the frame's pass size from that
                        let pass = Cx::pass_pixel_size(Cx::pass_logical_size(logical, dpi), dpi);
                        assert_eq!(pass, target, "logical {logical:?} at dpi {dpi}");
                        checked += 1;
                    }
                }
            }
        }
        assert_eq!(checked, 151 * 13 * 13 * 2);
    }

    #[test]
    fn nested_overlay_locks_unwind_one_level_at_a_time() {
        let mut cx = Cx::new(Box::new(|_cx: &mut Cx, _event: &Event| {}));
        let list = cx.draw_lists.alloc();
        let area = |rect_id| {
            Area::Rect(crate::area::RectArea {
                draw_list_id: list.id(),
                rect_id,
                redraw_id: 0,
            })
        };
        let (dialog, popover) = (area(0), area(1));

        cx.sweep_lock(dialog);
        cx.block_scrolling_except_within(dialog);
        cx.sweep_lock(popover);
        cx.block_scrolling_except_within(popover);
        assert_eq!(cx.sweep_lock_area(), Some(popover));
        assert_eq!(cx.fingers.blocked_scrolling_exception_area(), Some(popover));

        cx.sweep_unlock(popover);
        cx.unblock_scrolling_within_area(popover);
        assert_eq!(cx.sweep_lock_area(), Some(dialog));
        assert_eq!(cx.fingers.blocked_scrolling_exception_area(), Some(dialog));

        cx.sweep_unlock(dialog);
        cx.unblock_scrolling();
        assert_eq!(cx.sweep_lock_area(), None);
        assert_eq!(cx.fingers.blocked_scrolling_exception_area(), None);
    }

