    use super::*;
    use crate::event::Event;
    use crate::script::vm::ScriptVmCx;
    use std::{cell::RefCell, rc::Rc};

    fn test_cx() -> Cx {
        Cx::new(Box::new(|_cx: &mut Cx, _event: &Event| {}))
    }

    fn web_geom(dpi_factor: f64, width: f64, height: f64) -> WindowGeom {
        WindowGeom {
            dpi_factor,
            inner_size: dvec2(width, height),
            outer_size: dvec2(width, height),
            ..Default::default()
        }
    }

    #[test]
    fn a_reused_window_slot_starts_clean() {
        let mut windows = CxWindowPool::default();
        let first = windows.alloc();
        let first_id = first.window_id();
        let window = &mut windows[first_id];
        window.is_fullscreen = true;
        window.create_maximized = true;
        window.windowed_frame = Some((dvec2(10.0, 20.0), dvec2(640.0, 480.0)));
        drop(first);

        let next = windows.alloc();
        let next_id = next.window_id();
        assert_eq!(next_id.id(), first_id.id(), "the slot index must be reused");
        let window = &windows[next_id];
        assert!(!window.is_fullscreen, "is_fullscreen must reset to false");
        assert!(!window.create_maximized, "create_maximized must reset to false");
        assert_eq!(window.windowed_frame, None, "windowed_frame must reset to None");
    }

    #[test]
    fn web_cached_native_geometry_is_applied_when_window_zero_is_created() {
        let mut windows = CxWindowPool::default();
        let mut native_cache = WindowGeom::default();
        let mut window_zero_cache = WindowGeom::default();
        let native_geom = web_geom(3.0, 400.0, 300.0);

        assert!(windows
            .web_resize_window_geom(
                &mut native_cache,
                &mut window_zero_cache,
                native_geom.clone(),
            )
            .is_none());
        let window_zero = windows.alloc();
        let window_zero_id = window_zero.window_id();
        windows[window_zero_id].dpi_override = Some(2.0);

        let event = windows.web_create_window_geom(
            window_zero_id,
            &native_cache,
            &mut window_zero_cache,
        );

        assert_eq!(native_cache, native_geom);
        assert_eq!(event.window_id, window_zero_id);
        assert_eq!(event.old_geom, event.new_geom);
        assert_eq!(event.new_geom.inner_size, dvec2(600.0, 450.0));
        assert_eq!(windows[window_zero_id].window_geom, event.new_geom);
        assert_eq!(window_zero_cache, event.new_geom);
    }

    #[test]
    fn web_resize_caches_before_creation_then_converts_and_emits_after() {
        let mut windows = CxWindowPool::default();
        let mut native_cache = WindowGeom::default();
        let mut window_zero_cache = WindowGeom::default();
        let first_native = web_geom(2.0, 100.0, 80.0);
        let replacement_native = web_geom(3.0, 120.0, 90.0);

        assert!(windows
            .web_resize_window_geom(
                &mut native_cache,
                &mut window_zero_cache,
                first_native,
            )
            .is_none());
        assert!(windows
            .web_resize_window_geom(
                &mut native_cache,
                &mut window_zero_cache,
                replacement_native.clone(),
            )
            .is_none());
        assert_eq!(native_cache, replacement_native);
        assert_eq!(window_zero_cache, replacement_native);

        let window_zero = windows.alloc();
        let window_zero_id = window_zero.window_id();
        windows[window_zero_id].dpi_override = Some(2.0);
        windows.web_create_window_geom(
            window_zero_id,
            &native_cache,
            &mut window_zero_cache,
        );
        let old_window_geom = windows[window_zero_id].window_geom.clone();
        window_zero_cache = web_geom(9.0, 1.0, 1.0);
        let resized_native = web_geom(4.0, 200.0, 150.0);

        let event = windows
            .web_resize_window_geom(
                &mut native_cache,
                &mut window_zero_cache,
                resized_native.clone(),
            )
            .unwrap();

        assert_eq!(event.window_id, window_zero_id);
        assert_eq!(event.old_geom, old_window_geom);
        assert_eq!(event.new_geom.inner_size, dvec2(400.0, 300.0));
        assert_eq!(native_cache, resized_native);
        assert_eq!(window_zero_cache, event.new_geom);
        assert_eq!(windows[window_zero_id].window_geom, event.new_geom);
    }

    #[test]
    fn web_focus_is_delivered_without_a_window_and_uses_current_generation() {
        let received = Rc::new(RefCell::new(Vec::new()));
        let received_by_handler = received.clone();
        let mut cx = Cx::new(Box::new(move |_cx, event| match event {
            Event::WindowGotFocus(window_id) => {
                received_by_handler.borrow_mut().push((true, *window_id));
            }
            Event::WindowLostFocus(window_id) => {
                received_by_handler
                    .borrow_mut()
                    .push((false, *window_id));
            }
            _ => {}
        }));

        assert!(cx.windows.current_id_zero().is_none());
        cx.call_window_zero_focus_event(true);
        cx.call_window_zero_focus_event(false);

        let first_window_zero = WindowHandle::new(&mut cx);
        drop(first_window_zero);
        let recycled_window_zero = WindowHandle::new(&mut cx);
        assert_eq!(recycled_window_zero.window_id(), WindowId(0, 1));
        cx.call_window_zero_focus_event(true);

        assert_eq!(
            *received.borrow(),
            vec![
                (true, WindowId(0, 0)),
                (false, WindowId(0, 0)),
                (true, recycled_window_zero.window_id()),
            ]
        );
    }

    #[test]
    fn web_nonzero_window_creation_preserves_window_zero_geometry() {
        let mut windows = CxWindowPool::default();
        let mut window_zero_cache = WindowGeom::default();
        let native_cache = web_geom(2.0, 100.0, 80.0);
        let window_zero = windows.alloc();
        let window_zero_id = window_zero.window_id();
        windows[window_zero_id].dpi_override = Some(2.0);
        windows.web_create_window_geom(
            window_zero_id,
            &native_cache,
            &mut window_zero_cache,
        );
        let cached_before = window_zero_cache.clone();
        let window_zero_before = windows[window_zero_id].window_geom.clone();

        let second_window = windows.alloc();
        let second_window_id = second_window.window_id();
        windows[second_window_id].dpi_override = Some(1.0);
        let event = windows.web_create_window_geom(
            second_window_id,
            &native_cache,
            &mut window_zero_cache,
        );

        assert_eq!(event.new_geom.inner_size, dvec2(200.0, 160.0));
        assert_eq!(window_zero_cache, cached_before);
        assert_eq!(windows[window_zero_id].window_geom, window_zero_before);
    }

    #[test]
    fn window_visuals_defaults() {
        let mut cx = test_cx();
        let window = WindowHandle::new(&mut cx);
        let cx_window = &cx.windows[window.window_id()];
        assert!(!cx_window.transparent);
        assert_eq!(cx_window.backdrop, WindowBackdrop::None);
        assert_eq!(cx_window.backdrop_intensity, 1.0);
        assert_eq!(
            cx_window.wayland_decorations,
            WaylandDecorationPreference::ServerSide
        );
    }

    #[test]
    fn reused_window_slot_resets_wayland_decoration_state() {
        let mut cx = test_cx();
        let first = WindowHandle::new(&mut cx);
        let first_id = first.window_id();
        cx.windows[first_id].wayland_decorations = WaylandDecorationPreference::ClientSide;
        cx.windows[first_id].uses_client_side_decorations = true;
        cx.windows[first_id].wayland_is_fullscreen = true;
        drop(first);

        let second = WindowHandle::new(&mut cx);
        let second_id = second.window_id();
        assert_eq!(second_id.0, first_id.0);
        assert_ne!(second_id.1, first_id.1);
        assert_eq!(
            cx.windows[second_id].wayland_decorations,
            WaylandDecorationPreference::ServerSide
        );
        assert!(!cx.windows[second_id].uses_client_side_decorations);
        assert!(!cx.windows[second_id].wayland_is_fullscreen);
    }

    #[test]
    fn set_window_visuals_updates_and_dedups_platform_ops() {
        let mut cx = test_cx();
        let mut window = WindowHandle::new(&mut cx);
        let window_id = window.window_id();

        cx.windows[window_id].is_created = true;
        cx.platform_ops.clear();

        window.set_backdrop(&mut cx, WindowBackdrop::Mica);
        assert_eq!(cx.platform_ops.len(), 1);
        assert!(matches!(
            cx.platform_ops[0],
            CxOsOp::SetWindowVisuals(
                _,
                WindowVisuals {
                    backdrop: WindowBackdrop::Mica,
                    ..
                }
            )
        ));

        cx.platform_ops.clear();
        window.set_backdrop(&mut cx, WindowBackdrop::Mica);
        assert!(cx.platform_ops.is_empty());

        window.set_backdrop_intensity(&mut cx, 0.25);
        assert_eq!(cx.platform_ops.len(), 1);
        assert!(matches!(
            cx.platform_ops[0],
            CxOsOp::SetWindowVisuals(
                _,
                WindowVisuals {
                    backdrop_intensity: 0.25,
                    ..
                }
            )
        ));
    }

    #[test]
    fn macos_window_config_default_preserves_standard_window_behavior() {
        assert_eq!(
            MacosWindowConfig::default(),
            MacosWindowConfig {
                kind: MacosWindowKind::Standard,
                chrome: MacosWindowChrome::Titled,
                level: MacosWindowLevel::Normal,
                non_activating: false,
                closable: true,
                miniaturizable: true,
                resizable: true,
                join_all_spaces: false,
                full_screen_auxiliary: false,
                becomes_key_only_if_needed: false,
            }
        );
    }

    #[test]
    fn macos_window_config_floating_panel_preset_matches_plan_defaults() {
        assert_eq!(
            MacosWindowConfig::floating_panel(),
            MacosWindowConfig {
                kind: MacosWindowKind::FloatingPanel,
                chrome: MacosWindowChrome::Titled,
                level: MacosWindowLevel::Floating,
                non_activating: true,
                closable: true,
                miniaturizable: false,
                resizable: false,
                join_all_spaces: true,
                full_screen_auxiliary: true,
                becomes_key_only_if_needed: false,
            }
        );
    }

    #[test]
    fn macos_window_config_script_hook_applies_floating_panel_defaults_only_when_missing() {
        let mut host = test_cx();
        let config = host.with_vm(|vm| {
            let obj = vm.heap_mut().new_object();
            vm.heap_mut().map_insert_own(obj, ScriptValue::from_id(id!(kind)), NIL);

            let mut config = MacosWindowConfig::default();
            config.kind = MacosWindowKind::FloatingPanel;
            config.on_after_apply(vm, &Apply::New, &mut Scope::empty(), obj.into());
            config
        });

        assert_eq!(config.level, MacosWindowLevel::Floating);
        assert!(config.non_activating);
        assert!(!config.miniaturizable);
        assert!(!config.resizable);
        assert!(config.join_all_spaces);
        assert!(config.full_screen_auxiliary);
    }

    #[test]
    fn configure_macos_window_preserves_explicit_floating_panel_overrides() {
        let mut cx = test_cx();
        let mut window = WindowHandle::new(&mut cx);
        let config = MacosWindowConfig {
            kind: MacosWindowKind::FloatingPanel,
            chrome: MacosWindowChrome::Borderless,
            level: MacosWindowLevel::Normal,
            non_activating: false,
            closable: false,
            miniaturizable: true,
            resizable: true,
            join_all_spaces: false,
            full_screen_auxiliary: false,
            becomes_key_only_if_needed: true,
        };

        window.configure_macos_window(&mut cx, config);

        assert_eq!(cx.windows[window.window_id()].macos, config);
    }

    #[test]
    fn script_window_handle_on_after_apply_writes_macos_config_into_cx_window() {
        let mut host = test_cx();
        host.with_vm(|vm| {
            let handle = WindowHandle::new(vm.cx_mut());
            let window_id = handle.window_id();
            let mut script_window = ScriptWindowHandle {
                handle,
                title: "Floating Panel".to_string(),
                app_id: "floating-panel".to_string(),
                inner_size: Some(dvec2(320.0, 80.0)),
                position: Some(dvec2(40.0, 50.0)),
                kind_id: 7,
                dpi_override: Some(2.0),
                topmost: false,
                transparent: true,
                backdrop: WindowBackdrop::Blur,
                backdrop_intensity: 0.5,
                macos: MacosWindowConfig::floating_panel(),
                wayland_decorations: WaylandDecorationPreference::ClientSide,
                caption_bar_height_override: None,
                dropdown: false,
                notice: false,
            };

            script_window.on_after_apply(vm, &Apply::New, &mut Scope::empty(), NIL);

            let cx = vm.cx_mut();
            let cx_window = &cx.windows[window_id];
            assert_eq!(cx_window.create_title, badge_window_title("Floating Panel".to_string()));
            assert_eq!(cx_window.create_app_id, "floating-panel");
            assert_eq!(cx_window.create_inner_size, Some(dvec2(320.0, 80.0)));
            assert_eq!(cx_window.create_position, Some(dvec2(40.0, 50.0)));
            assert_eq!(cx_window.kind_id, 7);
            assert_eq!(cx_window.dpi_override, Some(2.0));
            assert_eq!(
                cx_window.window_visuals(),
                WindowVisuals {
                    transparent: true,
                    backdrop: WindowBackdrop::Blur,
                    backdrop_intensity: 0.5,
                }
            );
            assert_eq!(cx_window.macos, MacosWindowConfig::floating_panel());
            assert_eq!(
                cx_window.wayland_decorations,
                WaylandDecorationPreference::ClientSide
            );
        });
    }

    #[test]
    fn dpi_conversion_helpers_keep_native_geometry_physically_fixed() {
        let window = CxWindow {
            dpi_override: Some(2.0),
            os_dpi_factor: Some(3.0),
            window_geom: WindowGeom {
                dpi_factor: 3.0,
                ..Default::default()
            },
            ..Default::default()
        };

        assert_eq!(window.native_points_to_layout(30.0), 45.0);
        assert_eq!(window.physical_pixels_to_layout(90.0), 45.0);
        assert_eq!(window.layout_points_to_native_points(45.0), 30.0);
        assert_eq!(window.layout_points_to_physical_pixels(45.0), 90.0);
        assert_eq!(
            window.native_safe_area_insets_to_layout(SafeAreaInsets {
                top: 30.0,
                right: 10.0,
                bottom: 12.0,
                left: 4.0,
            }),
            SafeAreaInsets {
                top: 45.0,
                right: 15.0,
                bottom: 18.0,
                left: 6.0,
            }
        );
    }

    #[test]
    fn native_window_geom_to_layout_converts_every_in_window_metric() {
        let window = CxWindow {
            dpi_override: Some(2.0),
            os_dpi_factor: Some(3.0),
            ..Default::default()
        };

        let geom = window.native_window_geom_to_layout(WindowGeom {
            dpi_factor: 3.0,
            inner_size: dvec2(400.0, 300.0),
            outer_size: dvec2(420.0, 330.0),
            safe_area_insets: SafeAreaInsets {
                top: 30.0,
                right: 10.0,
                bottom: 12.0,
                left: 4.0,
            },
            window_chrome_buttons: Rect {
                pos: dvec2(8.0, 6.0),
                size: dvec2(72.0, 24.0),
            },
            ..Default::default()
        });

        assert_eq!(geom.dpi_factor, 2.0);
        assert_eq!(geom.inner_size, dvec2(600.0, 450.0));
        assert_eq!(geom.outer_size, dvec2(630.0, 495.0));
        assert_eq!(
            geom.safe_area_insets,
            SafeAreaInsets {
                top: 45.0,
                right: 15.0,
                bottom: 18.0,
                left: 6.0,
            }
        );
        assert_eq!(geom.window_chrome_buttons.pos, dvec2(12.0, 9.0));
        assert_eq!(geom.window_chrome_buttons.size, dvec2(108.0, 36.0));
    }

    #[test]
    fn dpi_factor_helpers_fall_back_past_invalid_stored_values() {
        let window = CxWindow {
            os_dpi_factor: Some(f64::NAN),
            dpi_override: None,
            window_geom: WindowGeom {
                dpi_factor: 3.0,
                ..Default::default()
            },
            ..Default::default()
        };

        assert_eq!(window.native_dpi_factor(), 3.0);
        assert_eq!(window.effective_dpi_factor(), 3.0);

        let window = CxWindow {
            os_dpi_factor: Some(3.0),
            dpi_override: Some(f64::NAN),
            ..Default::default()
        };

        assert_eq!(window.native_dpi_factor(), 3.0);
        assert_eq!(window.effective_dpi_factor(), 3.0);
    }

    #[test]
    fn set_window_dpi_override_converts_every_in_window_metric() {
        let mut cx = test_cx();
        let window = WindowHandle::new(&mut cx);
        let window_id = window.window_id();
        cx.windows[window_id].os_dpi_factor = Some(3.0);
        cx.windows[window_id].window_geom = WindowGeom {
            dpi_factor: 3.0,
            inner_size: dvec2(400.0, 300.0),
            outer_size: dvec2(420.0, 330.0),
            safe_area_insets: SafeAreaInsets {
                top: 30.0,
                right: 10.0,
                bottom: 12.0,
                left: 4.0,
            },
            window_chrome_buttons: Rect {
                pos: dvec2(8.0, 6.0),
                size: dvec2(72.0, 24.0),
            },
            ..Default::default()
        };

        cx.set_window_dpi_override(window_id, Some(2.0));

        let geom = &cx.windows[window_id].window_geom;
        assert_eq!(geom.dpi_factor, 2.0);
        assert_eq!(geom.inner_size, dvec2(600.0, 450.0));
        assert_eq!(geom.outer_size, dvec2(630.0, 495.0));
        assert_eq!(
            geom.safe_area_insets,
            SafeAreaInsets {
                top: 45.0,
                right: 15.0,
                bottom: 18.0,
                left: 6.0,
            }
        );
        assert_eq!(geom.window_chrome_buttons.pos, dvec2(12.0, 9.0));
        assert_eq!(geom.window_chrome_buttons.size, dvec2(108.0, 36.0));
        assert_eq!(cx.pending_window_geom_changes.len(), 1);

        cx.set_window_dpi_override(window_id, None);

        let geom = &cx.windows[window_id].window_geom;
        assert_eq!(geom.dpi_factor, 3.0);
        assert_eq!(geom.inner_size, dvec2(400.0, 300.0));
        assert_eq!(geom.outer_size, dvec2(420.0, 330.0));
        assert_eq!(
            geom.safe_area_insets,
            SafeAreaInsets {
                top: 30.0,
                right: 10.0,
                bottom: 12.0,
                left: 4.0,
            }
        );
        assert_eq!(geom.window_chrome_buttons.pos, dvec2(8.0, 6.0));
        assert_eq!(geom.window_chrome_buttons.size, dvec2(72.0, 24.0));
        assert_eq!(cx.pending_window_geom_changes.len(), 2);
    }

    /// A scale dragged there and back between 1x and 3x changes how much fits the window, never its
    /// pixels: what covers it keeps its render target, and a pointer that rests stays where it is.
    #[test]
    fn a_dragged_scale_never_changes_the_windows_pixels() {
        let mut cx = test_cx();
        let window = WindowHandle::new(&mut cx);
        let id = window.window_id();
        for (px, native) in [((3840, 2160), 1.0), ((3840, 2400), 2.0), ((2560, 1600), 1.875)] {
            let size = dvec2(px.0 as f64 / native, px.1 as f64 / native);
            cx.windows[id].dpi_override = None;
            cx.windows[id].os_dpi_factor = Some(native);
            cx.windows[id].window_geom = WindowGeom { dpi_factor: native, inner_size: size, outer_size: size, ..Default::default() };
            let hand = dvec2(px.0 as f64 * 0.73, px.1 as f64 * 0.31);
            for step in 0..=1200i32 {
                let scale = f64::from(300 - (step % 400 - 200).abs()) / 100.0;
                cx.set_window_dpi_override(id, Some(scale));
                let geom = &cx.windows[id].window_geom;
                assert_eq!(geom.dpi_factor, scale);
                let covering = Rect { pos: Vec2d::default(), size: geom.inner_size };
                assert_eq!(Cx::pass_pixel_size(covering.size, scale), px, "at {scale}");
                assert_eq!(Cx::pass_pixel_size(Cx::pass_device_rect(covering, scale).size, scale), px, "at {scale}");
                assert_eq!(makepad_hal::window_pixels([geom.inner_size.x, geom.inner_size.y], scale), [px.0 as u32, px.1 as u32]);
                let at = cx.windows[id].remap_dpi_override(hand / native) * scale;
                assert!((at - hand).length() < 1e-6, "the pointer moved to {at:?} at {scale}");
            }
        }
    }

    #[test]
    fn show_notice_creates_then_places_fifo() {
        let mut cx = test_cx();
        let mut window = WindowHandle::new(&mut cx);
        let id = window.window_id();
        assert!(window.cancel_initial_create(&mut cx));
        window.configure_notice(&mut cx);
        let place = NoticePlace { corner: ScreenCorner::TopRight, size: dvec2(300.0, 80.0), margin: 12.0 };
        window.show_notice(&mut cx, place);
        assert!(cx.windows[id].notice, "configured before its first show");
        let supported = cfg!(target_os = "macos") && !crate::app_main::hosted_by_window_manager();
        assert_eq!(cx.desktop_has_notice_windows(), supported);
        if !supported {
            assert!(cx.platform_ops.is_empty(), "an unsupported desktop must not create a window");
            // Exercise the supported desktop's queue even when the test runner has no notice UI.
            window.queue_notice(&mut cx, place);
        }
        assert_eq!(cx.platform_ops.make_contiguous(), &[CxOsOp::CreateWindow(id), CxOsOp::ShowWindowNotice(id, place)]);
        let larger = NoticePlace { size: dvec2(360.0, 96.0), ..place };
        if supported {
            window.show_notice(&mut cx, larger);
        } else {
            window.queue_notice(&mut cx, larger);
        }
        assert_eq!(cx.platform_ops.make_contiguous(), &[CxOsOp::CreateWindow(id), CxOsOp::ShowWindowNotice(id, larger)]);
        cx.platform_ops.pop_front();
        cx.windows[id].is_created = true;
        window.set_visible(&mut cx, false);
        assert_eq!(cx.platform_ops.make_contiguous(), &[CxOsOp::HideWindow(id)]);
    }

    #[test]
    fn create_window_then_set_topmost_queues_fifo() {
        let mut cx = test_cx();
        let mut window = WindowHandle::new(&mut cx);
        window.set_topmost(&mut cx, true);

        let first = cx.platform_ops.pop_front().unwrap();
        let second = cx.platform_ops.pop_front().unwrap();
        assert!(matches!(first, CxOsOp::CreateWindow(_)));
        assert!(matches!(second, CxOsOp::SetTopmost(_, true)));
        assert!(cx.platform_ops.is_empty());
    }

    /// An unnamed dispatch inherits its command's sender. A named inner dispatch uses its
    /// own sender until it returns. Only injected input without a named scope is anonymous.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn injected_input_names_its_sender() {
        let cx = test_cx();
        assert_eq!(cx.injected_by(), None);
        {
            let _unnamed = crate::remote::remote_input_scope(&cx);
            assert_eq!(cx.injected_by().as_deref(), Some("a sender its connection does not name"));
        }
        assert_eq!(cx.injected_by(), None);
        {
            let _outer = crate::remote::remote_input_scope_by(&cx, "agent LANE7, pid 812 makepad");
            assert_eq!(cx.injected_by().as_deref(), Some("agent LANE7, pid 812 makepad"));
            {
                let _inner = crate::remote::remote_input_scope(&cx);
                assert_eq!(cx.injected_by().as_deref(), Some("agent LANE7, pid 812 makepad"));
            }
            {
                let _inner = crate::remote::remote_input_scope_by(&cx, "second");
                assert_eq!(cx.injected_by().as_deref(), Some("second"));
            }
            assert_eq!(cx.injected_by().as_deref(), Some("agent LANE7, pid 812 makepad"));
        }
        assert_eq!(cx.injected_by(), None);
    }
