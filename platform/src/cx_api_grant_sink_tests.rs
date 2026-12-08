    use super::*;
    use crate::{
        area::RectArea,
        draw_list::{CxRectArea, DrawList},
        event::{DragOut, Hit},
        native_layer::{NativeContent, NativeLayerMode, NativeLayerOperation},
        notification::Notification,
        permission::Permission,
        tray::TrayIcon,
        window::WindowHandle,
    };
    use makepad_script_std::ScriptStd;

    const DESKTOP_BITS: [HostGrants; 8] = [
        HostGrants::CLIPBOARD, HostGrants::OPEN_URL, HostGrants::BROWSER_NAV,
        HostGrants::DESKTOP_SHELL, HostGrants::DRAG, HostGrants::NATIVE_LAYERS,
        HostGrants::FILE_DIALOGS, HostGrants::DEVICE_IO,
    ];

    fn context(grants: HostGrants) -> Cx {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.script_data.std.set_grants(grants);
        cx.platform_ops.clear();
        cx
    }

    #[test]
    fn host_grants_blocks_desktop_capture_without_grant() {
        use crate::desktop_capture::{DesktopCaptureOptions, DesktopSource};
        let mut cx = context(HostGrants::ALL.without(HostGrants::SCREEN_CAPTURE));
        assert_eq!(cx.list_desktop_sources(true), 0);
        let opts = DesktopCaptureOptions { source: DesktopSource::Display(1), max_fps: 30,
            max_width: 1920, max_height: 1080, show_cursor: true, capture_audio: true, exclude_self: true };
        let result = cx.start_desktop_capture(opts, Box::new(|_| panic!("denied stream called sink")));
        assert_eq!(result.err().as_deref(), Some("SCREEN_CAPTURE host grant required"));

        // An impossible size exercises the granted native entry and its discard thunk
        // without enumerating a screen or asking the user for permission.
        cx.script_data.std.set_grants(HostGrants::SCREEN_CAPTURE);
        let owner = std::sync::Arc::new(());
        let held = owner.clone();
        let result = cx.start_desktop_capture(
            DesktopCaptureOptions { max_width: 1, ..opts },
            Box::new(move |_| { let _ = &held; panic!("invalid capture called sink"); }),
        );
        assert!(result.is_err());
        assert_ne!(result.err().as_deref(), Some("SCREEN_CAPTURE host grant required"));
        assert_eq!(std::sync::Arc::strong_count(&owner), 1, "failed start must release the app's sink");
    }

    #[test]
    fn host_grants_bit_layout_and_algebra() {
        let mut all = HostGrants::NONE;
        let mut desktop = HostGrants::NONE;
        for (index, bit) in [HostGrants::NETWORK, HostGrants::LOCAL_RESOURCES].into_iter()
            .chain(DESKTOP_BITS).enumerate()
        {
            assert_eq!(bit.bits(), 1 << index, "wrong grant at bit {index}");
            all = all.union(bit);
            if index >= 2 {
                desktop = desktop.union(bit);
            }
        }
        assert_eq!(desktop, HostGrants::DESKTOP_ALL, "desktop mask covers exactly the desktop bits");
        assert_eq!(HostGrants::SCREEN_CAPTURE.bits(), 1 << 10);
        assert!(!desktop.contains(HostGrants::SCREEN_CAPTURE));
        all = all.union(HostGrants::SCREEN_CAPTURE);
        assert_eq!(all, HostGrants::ALL, "host mask covers every bit");
        assert!(all.without(all).is_empty(), "removing all grants leaves the empty mask");
        assert_eq!(all.without(HostGrants::CLIPBOARD).bits(), 0b111_1111_1011, "only clipboard is removed");

        let cx = Cx::new(Box::new(|_, _| {}));
        let mut std = ScriptStd::with_network_runtime(cx.net.clone());
        assert_eq!(std.grants(), HostGrants::ALL, "the main host starts fully granted");
        std.restrict_grants(HostGrants::NETWORK);
        assert!(std.net.is_some(), "retaining NETWORK keeps its installed runtime");
        std.restrict_grants(HostGrants::ALL);
        assert_eq!(std.grants(), HostGrants::NETWORK, "restriction cannot add a bit");
        std.set_grants(HostGrants::NONE);
        assert!(std.net.is_none(), "revoking NETWORK drops its installed runtime");
    }

    fn check_clipboard_hits(cx: &mut Cx, allowed: bool) {
        let list = DrawList::new(cx);
        let draw_list = &mut cx.draw_lists[list.id()];
        draw_list.rect_areas.push(CxRectArea { rect: Rect::default(), draw_clip: Default::default() });
        let area = Area::Rect(RectArea { draw_list_id: list.id(), rect_id: 0, redraw_id: draw_list.redraw_id });
        cx.set_key_focus(area);
        cx.keyboard.cycle_key_focus_changed();
        assert!(area.is_valid(cx) && cx.keyboard.has_key_focus(area), "clipboard target must be live and focused");
        let copy = Event::TextCopy(Default::default()).hits(cx, area);
        let cut = Event::TextCut(Default::default()).hits(cx, area);
        if allowed {
            assert!(matches!(copy, Hit::TextCopy(_)), "a focused clipboard grantee receives copy");
            assert!(matches!(cut, Hit::TextCut(_)), "a focused clipboard grantee receives cut");
        } else {
            assert!(matches!(copy, Hit::Nothing), "copy reached a focused widget without CLIPBOARD");
            assert!(matches!(cut, Hit::Nothing), "cut reached a focused widget without CLIPBOARD");
        }
    }

    // Check each operation at its call site, including its payload and any unexpected queued op.
    fn expect_op(cx: &mut Cx, allowed: bool, op: CxOsOp) {
        let name = op.name();
        let grants = cx.script_data.std.grants();
        assert_eq!(cx.platform_ops.pop_front(), allowed.then_some(op), "{name} under {grants:?}");
    }

    #[test]
    fn notice_ops_need_the_desktop_shell_grant() {
        let mut cx = context(HostGrants::ALL.without(HostGrants::DESKTOP_SHELL));
        let mut window = WindowHandle::new(&mut cx);
        let id = window.window_id();
        window.configure_notice(&mut cx);
        assert!(!cx.windows[id].notice, "configuring requires the desktop shell grant");
        let place = NoticePlace { corner: crate::ScreenCorner::TopRight, size: dvec2(100.0, 50.0), margin: 4.0 };
        cx.script_data.std.set_grants(HostGrants::DESKTOP_SHELL);
        window.configure_notice(&mut cx);
        assert!(cx.windows[id].notice, "the desktop shell grant permits configuring");
        cx.script_data.std.set_grants(HostGrants::NONE);
        window.show_notice(&mut cx, place);
        assert!(cx.platform_ops.is_empty(), "showing a configured notice still requires the grant");
    }

    fn check_desktop_families(cx: &mut Cx, grants: HostGrants) {
        let clipboard = grants.contains(HostGrants::CLIPBOARD);
        check_clipboard_hits(cx, clipboard);
        cx.copy_to_clipboard("selection");
        expect_op(cx, clipboard, CxOsOp::CopyToClipboard(ClipboardWrite::text("selection")));
        let read = cx.read_clipboard();
        assert_eq!(read, if clipboard { 1 } else { 0 }, "clipboard read ID under {grants:?}");
        #[cfg(not(target_arch = "wasm32"))]
        expect_op(cx, clipboard, CxOsOp::ReadClipboard(read));

        let open = grants.contains(HostGrants::OPEN_URL);
        let url = "https://example.invalid/";
        cx.open_url(url, OpenUrlInPlace::Yes);
        expect_op(cx, open, CxOsOp::OpenUrl { url: url.into(), in_place: OpenUrlInPlace::Yes });
        <Cx as CxOsApi>::open_url(cx, url, OpenUrlInPlace::No);
        expect_op(cx, open, CxOsOp::OpenUrl { url: url.into(), in_place: OpenUrlInPlace::No });

        let nav = grants.contains(HostGrants::BROWSER_NAV);
        cx.browser_update_url("/one", false);
        expect_op(cx, nav, CxOsOp::BrowserUpdateUrl { url: "/one".into(), replace: false });
        <Cx as CxOsApi>::browser_update_url(cx, "/two", true);
        expect_op(cx, nav, CxOsOp::BrowserUpdateUrl { url: "/two".into(), replace: true });
        cx.browser_history_go(1);
        expect_op(cx, nav, CxOsOp::BrowserHistoryGo(1));
        <Cx as CxOsApi>::browser_history_go(cx, -1);
        expect_op(cx, nav, CxOsOp::BrowserHistoryGo(-1));
        cx.browser_history_go(0);
        assert!(cx.platform_ops.is_empty(), "zero history delta queued an op under {grants:?}");

        let shell = grants.contains(HostGrants::DESKTOP_SHELL);
        let id = LiveId(7);
        cx.update_macos_menu(MacosMenu::Line);
        expect_op(cx, shell, CxOsOp::UpdateMacosMenu(MacosMenu::Line));
        let tray = TrayIcon { id, image: Default::default(), tooltip: "tray".into(), menu: vec![], dropdown: false };
        cx.set_tray(tray.clone());
        expect_op(cx, shell, CxOsOp::SetTray(tray));
        cx.remove_tray(id);
        expect_op(cx, shell, CxOsOp::RemoveTray(id));
        let note = Notification { id, title: "title".into(), body: "body".into() };
        cx.post_notification(note.clone());
        expect_op(cx, shell, CxOsOp::PostNotification(note));
        cx.remove_notification(id);
        expect_op(cx, shell, CxOsOp::RemoveNotification(id));
        cx.show_in_dock(false);
        expect_op(cx, shell, CxOsOp::ShowInDock(false));
        cx.lock_mouse_pointer(true);
        expect_op(cx, shell, CxOsOp::LockMousePointer(true));
        cx.cancel_quit();
        expect_op(cx, shell, CxOsOp::CancelQuit);
        cx.os_type = OsType::Ios(Default::default());
        cx.defer_system_gestures(ScreenEdges::BOTTOM);
        expect_op(cx, shell, CxOsOp::DeferSystemGestures(ScreenEdges::BOTTOM));
        cx.set_screen_orientation(ScreenOrientation::Portrait);
        expect_op(cx, shell, CxOsOp::SetScreenOrientation(ScreenOrientation::Portrait));
        cx.set_keep_screen_on(true);
        expect_op(cx, shell, CxOsOp::SetKeepScreenOn(true));
        cx.os_type = OsType::Macos;
        let mut window = WindowHandle::new(cx);
        let wid = window.window_id();
        expect_op(cx, shell, CxOsOp::CreateWindow(wid));
        cx.windows[wid].is_created = true;
        window.set_title(cx, "New title".into());
        expect_op(cx, shell, CxOsOp::SetWindowTitle(wid, crate::window::badge_window_title("New title".into())));
        let visuals = WindowVisuals { transparent: true, ..WindowVisuals::default() };
        window.set_window_visuals(cx, visuals);
        expect_op(cx, shell, CxOsOp::SetWindowVisuals(wid, visuals));
        cx.set_window_dpi_override(wid, Some(2.0));
        expect_op(cx, shell, CxOsOp::SetWindowDpiOverride(wid, Some(2.0)));
        assert_eq!(cx.windows[wid].dpi_override, shell.then_some(2.0), "window DPI under {grants:?}");

        let drag = grants.contains(HostGrants::DRAG);
        cx.start_dragging(vec![DragItem::String { value: "item".into(), internal_id: None }]);
        assert_eq!(cx.drag_drop.has_internal_drag(), drag, "internal drag under {grants:?}");
        cx.start_external_dragging(wid, DragOut { items: vec![], image: None });
        expect_op(cx, drag, CxOsOp::StartExternalDragging { window_id: wid, items: vec![], image: None });

        let native = grants.contains(HostGrants::NATIVE_LAYERS);
        let content = NativeContent::Web { url: url.into() };
        let layer = cx.native_layer_new(content.clone());
        expect_op(cx, native, CxOsOp::NativeLayerCreate { id: layer.id(), content });
        let mode = if native { NativeLayerMode::Pending } else { NativeLayerMode::Unsupported };
        assert_eq!(layer.mode(cx), mode, "native-layer creation mode under {grants:?}");
        cx.native_layer(layer.id()).navigate(url, true);
        expect_op(cx, native, CxOsOp::NativeLayerOp { id: layer.id(), op: NativeLayerOperation::Navigate { url: url.into(), replace: true } });
        if native {
            cx.script_data.std.restrict_grants(grants.without(HostGrants::NATIVE_LAYERS));
            cx.native_layer(layer.id()).navigate(url, false);
            assert!(cx.platform_ops.is_empty(), "revoking NATIVE_LAYERS stops operations on a live layer");
            cx.native_layer(layer.id()).close();
            expect_op(cx, true, CxOsOp::NativeLayerDestroy { id: layer.id() });
            cx.script_data.std.set_grants(grants);
        }

        let dialogs = grants.contains(HostGrants::FILE_DIALOGS);
        cx.open_select_file_dialog(FileDialog::new());
        expect_op(cx, dialogs, CxOsOp::SelectFileDialog(FileDialog::new()));
        let device = grants.contains(HostGrants::DEVICE_IO);
        let req = cx.request_permission(Permission::Location);
        assert_eq!(req, if device { 1 } else { 0 }, "permission request ID under {grants:?}");
        expect_op(cx, device, CxOsOp::RequestPermission { request_id: req, permission: Permission::Location });
        cx.open_permission_settings(Permission::Camera);
        expect_op(cx, device, CxOsOp::OpenPermissionSettings(Permission::Camera));
        let capture = grants.contains(HostGrants::SCREEN_CAPTURE);
        let id = cx.request_permission(Permission::ScreenCapture);
        assert_eq!(id != 0, capture);
        expect_op(cx, capture, CxOsOp::RequestPermission { request_id: id, permission: Permission::ScreenCapture });
        let id = cx.check_permission(Permission::ScreenCapture);
        assert_eq!(id != 0, capture);
        expect_op(cx, capture, CxOsOp::CheckPermission { request_id: id, permission: Permission::ScreenCapture });
        cx.open_permission_settings(Permission::ScreenCapture);
        expect_op(cx, capture, CxOsOp::OpenPermissionSettings(Permission::ScreenCapture));
        cx.start_location_updates();
        expect_op(cx, device, CxOsOp::StartLocationUpdates);
        assert!(cx.platform_ops.is_empty(), "unexpected trailing ops under {grants:?}: {:?}", cx.platform_ops);
    }

    #[test]
    fn each_grant_bit_enables_only_its_own_sink_family() {
        for bit in DESKTOP_BITS.into_iter().chain([HostGrants::SCREEN_CAPTURE]) {
            for grants in [bit, HostGrants::ALL.without(bit)] {
                let mut cx = context(grants);
                check_desktop_families(&mut cx, grants);
            }
        }
    }

    fn prepare_media(cx: &mut Cx, source: &VideoSource) {
        cx.prepare_video_playback_with_permission(
            LiveId(1), source.clone(), CameraPreviewMode::Auto, 0, cx.null_texture().texture_id(),
            false, false, Permission::Camera,
        );
        cx.prepare_audio_playback(LiveId(2), source.clone(), false, false);
    }

    #[test]
    fn none_grants_refuse_every_desktop_sink() {
        let mut cx = context(HostGrants::NONE);
        check_desktop_families(&mut cx, HostGrants::NONE);
        cx.copy_to_clipboard_flavours(ClipboardWrite { html: Some("selection".into()), ..Default::default() });
        cx.set_primary_selection("selection");
        cx.share_text("share");
        cx.repin_mouse_pointer();
        cx.set_native_appearance(NativeAppearance::Dark);
        assert_ne!(cx.display_context.native_appearance, Some(NativeAppearance::Dark), "denied appearance changed host state");
        #[cfg(not(target_os = "linux"))]
        assert!(!cx.activate_process(1), "denied process activation reported success");
        cx.quit();
        assert!(!cx.request_quit(QuitReason::App), "denied quit request reported handled");

        let mut parent = WindowHandle::new(&mut cx);
        let id = parent.window_id();
        let pos = dvec2(1., 2.);
        let size = dvec2(3., 4.);
        let mut popup = WindowHandle::new_popup(&mut cx, id, pos, size);
        parent.show_at_tray(&mut cx, LiveId(1), size);
        parent.show(&mut cx);
        cx.windows[id].is_created = true;
        parent.minimize(&mut cx);
        parent.maximize(&mut cx);
        parent.fullscreen(&mut cx);
        parent.normal(&mut cx);
        parent.set_topmost(&mut cx, true);
        parent.set_chromeless_when_maximized(&mut cx, true);
        parent.resize(&mut cx, size);
        parent.reposition(&mut cx, pos);
        parent.restore(&mut cx);
        parent.request_close(&mut cx);
        parent.set_visible(&mut cx, false);
        popup.close(&mut cx);

        cx.open_system_savefile_dialog();
        cx.open_system_openfile_dialog();
        cx.open_save_file_dialog(FileDialog::new());
        cx.open_system_savefolder_dialog();
        cx.open_system_openfolder_dialog();
        cx.open_select_folder_dialog(FileDialog::new());
        let limits = cx.virtual_file_limits();
        cx.set_virtual_file_limits(1, 2);
        assert_eq!(cx.virtual_file_limits(), limits, "denied picker limits changed host state");
        let print = cx.print_pdf(PrintJob { pdf: Default::default(), title: "document".into() });
        assert_ne!(print.0, 0, "denied print still returns its request ID");

        for source in [VideoSource::InMemory(Rc::default()), VideoSource::Network("https://example.invalid/".into()),
            VideoSource::Filesystem("clip".into()), VideoSource::Camera(Default::default(), Default::default())]
        {
            prepare_media(&mut cx, &source);
        }
        assert!(cx.pending_camera_playbacks.is_empty(), "denied camera was scheduled");
        assert_eq!(cx.check_permission(Permission::Location), 0, "denied permission check consumed an ID");
        assert_eq!(cx.permissions_request_id, 0, "denied device requests advanced the counter");
        cx.stop_location_updates();
        assert!(cx.platform_ops.is_empty(), "denied sinks queued {:?}", cx.platform_ops);
        cx.script_data.std.set_grants(HostGrants::CLIPBOARD);
        assert_eq!(cx.read_clipboard(), 1, "denied clipboard reads consumed an ID");
    }

    #[test]
    fn media_playback_requires_both_device_io_and_source_grant() {
        use crate::{playback_session::MediaPlaybackSessionId, video_session::VideoFrameSessionId};
        let mut cx = context(HostGrants::NONE);
        let device = HostGrants::DEVICE_IO;
        let net = HostGrants::NETWORK;
        let local = HostGrants::LOCAL_RESOURCES;
        for grants in [device, device.union(net), device.union(local), net, local] {
            cx.script_data.std.set_grants(grants);
            for (source, needed) in [
                (VideoSource::InMemory(Rc::default()), device),
                (VideoSource::Network("https://example.invalid/clip".into()), device.union(net)),
                (VideoSource::Filesystem("clip".into()), device.union(local)),
                (VideoSource::PlaybackSession(MediaPlaybackSessionId(1)), device),
                (VideoSource::Session(VideoFrameSessionId(1)), device),
            ] {
                prepare_media(&mut cx, &source);
                if grants.contains(needed) {
                    let texture = cx.null_texture().texture_id();
                    assert_eq!(cx.platform_ops.pop_front(), Some(CxOsOp::PrepareVideoPlayback(
                        LiveId(1), source.clone(), CameraPreviewMode::Auto, 0, texture, false, false,
                    )), "video source {source:?} under {grants:?}");
                    assert_eq!(cx.platform_ops.pop_front(), Some(CxOsOp::PrepareAudioPlayback(
                        LiveId(2), source.clone(), false, false,
                    )), "audio source {source:?} under {grants:?}");
                }
                assert!(cx.platform_ops.is_empty(), "unexpected ops for {source:?} under {grants:?}: {:?}", cx.platform_ops);
            }
        }
    }
