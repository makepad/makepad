//! `CxOsOp` -> HAL commands. The ops the HAL's command set holds (HAL.md section 3) become
//! `Cmd`s in the frame builder's writer; the program-side ones (HTTP) run as before; the rest are
//! logged and dropped with the phase they arrive in. Nothing is faked.

use crate::{
    cx::Cx,
    cx_api::CxOsOp,
    makepad_live_id::*,
    event::hal_intake::hal_window_id,
    event::DragOutFile,
    MouseCursor,
    macos_menu::MacosMenu,
    window::WindowId,
};
use super::{DialogKind, PendingDialog};
use makepad_hal::{buffers::Wire, cursor, menu_kind as menu, mobile_ui, pointer_lock as pointer, selection_handles, window_kind, window_state, Id, MenuItem};

/// `ImeShow::config`: the field's flags and its soft keyboard (each enum as its variant's index).
fn ime_config(c: &crate::ime::TextInputConfig) -> u32 {
    use makepad_hal::input::ime_config as k;
    let kb = &c.soft_keyboard;
    let mut bits = 0;
    if c.is_multiline {
        bits |= k::MULTILINE;
    }
    if c.is_secure {
        bits |= k::SECURE;
    }
    if c.submit_on_enter {
        bits |= k::SUBMIT_ON_ENTER;
    }
    if c.is_read_only {
        bits |= k::READ_ONLY;
    }
    bits | (kb.input_mode as u32) << k::INPUT_MODE_SHIFT
        | (kb.autocapitalize as u32) << k::AUTOCAPITALIZE_SHIFT
        | (kb.autocorrect as u32) << k::AUTOCORRECT_SHIFT
        | (kb.return_key_type as u32) << k::RETURN_KEY_SHIFT
        | (c.content_type as u32) << k::CONTENT_TYPE_SHIFT
}

fn flatten_menu(menu: &MacosMenu, parent: u32, out: &mut Vec<(MenuItem, String)>) {
    let push = |item: MenuItem, name: String, out: &mut Vec<(MenuItem, String)>| -> u32 {
        out.push((item, name));
        out.len() as u32
    };
    match menu {
        MacosMenu::Main { items } => {
            for i in items {
                flatten_menu(i, parent, out);
            }
        }
        MacosMenu::Sub { name, items } => {
            let me = push(MenuItem { parent, kind: self::menu::SUB, ..Default::default() }, name.clone(), out);
            for i in items {
                flatten_menu(i, me, out);
            }
        }
        MacosMenu::Item { name, command, shift, key, enabled, dock } => {
            let mut kind = self::menu::ITEM;
            if *command == live_id!(quit) {
                kind |= self::menu::QUIT;
            }
            if *shift {
                kind |= self::menu::SHIFT;
            }
            if !*enabled {
                kind |= self::menu::DISABLED;
            }
            if *dock {
                kind |= self::menu::DOCK;
            }
            push(MenuItem { parent, kind, cmd: command.0, key: key.to_index(), str: 0 }, name.clone(), out);
        }
        MacosMenu::Line => {
            push(MenuItem { parent, kind: self::menu::LINE, ..Default::default() }, String::new(), out);
        }
    }
}

impl Cx {
    /// The window an op without one acts in: the focused one, else the first the HAL confirmed.
    fn hal_target_window(&self) -> Id {
        self.hal_target().map_or(Id::NONE, hal_window_id)
    }

    /// The window keyboard-ish requests act in: the focused one, else the first ready one.
    fn hal_target(&self) -> Option<WindowId> {
        self.hal.focused.filter(|w| self.windows.is_valid(*w)).or_else(|| self.windows.id_iter().find(|w| self.hal.window_ready(*w)))
    }

    #[cfg(target_os = "android")]
    pub(super) fn hal_send_pending_ime_hide(&mut self) {
        self.hal.pending_ime_hide = false;
        let w = self.hal_target_window();
        self.hal.frames.w.ime_hide(w);
    }

    /// Layout points of `window_id` (when it exists) in native window points.
    fn hal_native_points(&self, window_id: Option<WindowId>, p: crate::makepad_math::Vec2d) -> crate::makepad_math::Vec2d {
        match window_id {
            Some(w) => self.windows[w].layout_vec2d_to_native_points(p),
            None => p,
        }
    }

    fn hal_native_appearance(&mut self, appearance: crate::display_context::NativeAppearance) {
        use crate::display_context::NativeAppearance as A;
        use makepad_hal::native_appearance as hal;
        self.hal.frames.w.native_appearance(match appearance {
            A::System => hal::SYSTEM,
            A::Light => hal::LIGHT,
            A::Dark => hal::DARK,
        });
    }

    fn hal_create_window(&mut self, window_id: WindowId, popup: Option<(WindowId, crate::makepad_math::Vec2d, crate::makepad_math::Vec2d)>) {
        // A window made after the start (a tray dropdown, a second window, `create_on_start:
        // false`): its widget drew nothing while it was not created yet (Window::draw_walk), and
        // nothing else asks for a frame of it, so its pass would be presented without a draw list
        // (solid black). One full redraw after the create draws it.
        self.redraw_all();
        // the XR window was made by `hal_xr_start` (the headset's view): no window of the window
        // system or the host stands for it
        if self.hal.xr.as_ref().is_some_and(|xr| xr.window == window_id) { return; }
        if self.hal.hosted.is_some() {
            if !self.windows[window_id].notice {
                self.hal_hosted_create_window(window_id);
            }
            return;
        }
        let dpi = self.hal.info.map_or(1.0, |i| i.dpi as f64);
        let id = hal_window_id(window_id);
        let window = &mut self.windows[window_id];
        let mut exact = 0;
        let (kind, parent, position, size) = match popup {
            Some((parent, position, size)) => (window_kind::POPUP, hal_window_id(parent), position, size),
            None => {
                let (position, mut size) = window.create_geom();
                // `--window WxH@scale`: the layout size at that scale whatever the display runs at,
                // an exact size that is not fitted to the displays
                if let Some(launch) = crate::remote::app_clock::launch_window_for(window_id.id()) {
                    let (w, h) = launch.native_size(dpi);
                    size = crate::makepad_math::dvec2(w, h);
                    exact = makepad_hal::window_style::EXACT_SIZE;
                }
                // no position: the window system places it (a NaN position says so)
                let nan = crate::makepad_math::dvec2(f64::NAN, f64::NAN);
                if window.notice {
                    (window_kind::NOTICE, Id::NONE, nan, size)
                } else if window.dropdown {
                    // placed at its tray by `WindowAtTray`
                    (window_kind::DROPDOWN, Id::NONE, nan, size)
                } else {
                    (window_kind::NORMAL, Id::NONE, position.unwrap_or(nan), size)
                }
            }
        };
        // the geometry the app lays out against until the HAL confirms the window
        window.os_dpi_factor = Some(dpi);
        window.draws_chrome_buttons = !window.is_popup && self.hal.info.is_some_and(|info| info.flags & makepad_hal::info_flags::CLIENT_CHROME != 0);
        if cfg!(target_os = "linux") {
            window.uses_client_side_decorations = window.draws_chrome_buttons;
        }
        let placed = if position.x.is_nan() || position.y.is_nan() { crate::makepad_math::dvec2(0.0, 0.0) } else { position };
        window.window_geom = crate::event::WindowGeom { dpi_factor: dpi, position: placed, inner_size: size, outer_size: size, ..Default::default() };
        window.window_geom = window.native_window_geom_to_layout(window.window_geom.clone());
        window.is_created = true;
        let title = window.create_title.clone();
        let visuals = window.window_visuals();
        let kind = kind | exact | macos_window_style(&window.macos);
        let state = if window.is_fullscreen {
            Some(window_state::FULLSCREEN)
        } else if window.create_maximized {
            Some(window_state::MAXIMIZE)
        } else {
            None
        };
        // Keep the host's window (the load screen) for the app's first regular window.
        let adopt = !matches!(kind & 0xff, window_kind::DROPDOWN | window_kind::NOTICE)
            && !std::mem::replace(&mut self.hal.window_created, true);
        let fb = &mut self.hal.frames;
        fb.w.window_create(id, kind, parent, [position.x as f32, position.y as f32, size.x as f32, size.y as f32], adopt);
        if !title.is_empty() {
            let sid = fb.intern(&title);
            fb.w.window_title(id, sid);
        }
        // A window can be zoomed before it is created (or adopted from the host).
        if cfg!(target_os = "macos") {
            fb.w.window_dpi_override(id, window.dpi_override.and_then(crate::window::CxWindow::valid_dpi_factor).unwrap_or(0.0));
        }
        if let Some(state) = state {
            fb.w.window_state(id, state);
        }
        fb.w.window_visuals(id, visuals.transparent as u32 | (visuals.backdrop as u32) << 8, [visuals.backdrop_intensity, 0.0, 0.0, 0.0]);
        self.hal.windows.insert(window_id.0, super::HalWindow::default());
        // the OS-drawn parts of a new window look like the others'
        if let Some(appearance) = self.display_context.native_appearance {
            self.hal_native_appearance(appearance);
        }
        // the application icon, once (the Dock's; none in a bundled app, which has its own)
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        if !self.hal.icon_sent {
            self.hal.icon_sent = true;
            if let Some(buf) = crate::app_icon::window_icon().buffers.first() {
                self.hal.frames.w.app_icon(buf.width as u32, buf.height as u32, &buf.data);
            }
        }
    }

    /// A file dialog: the settings go to the HAL, the answer comes back as `DialogResult`.
    /// The text selection's drag handles (layout points of the target window -> native).
    fn hal_selection_handles(&mut self, op: u32, start: crate::makepad_math::Vec2d, end: crate::makepad_math::Vec2d) {
        let window_id = self.hal_target();
        let w = window_id.map_or(Id::NONE, hal_window_id);
        let (start, end) = (self.hal_native_points(window_id, start), self.hal_native_points(window_id, end));
        self.hal.frames.w.selection_handles(w, op, [start.x as f32, start.y as f32], [end.x as f32, end.y as f32])
    }

    fn hal_file_dialog(&mut self, kind: DialogKind, settings: crate::file_dialogs::FileDialog) {
        #[cfg(unix)]
        if crate::confine::delivery::route_dialog(self, crate::confine::state(), kind, &settings) {
            return;
        }
        self.hal.next_dialog += 1;
        let req = self.hal.next_dialog;
        self.hal.dialogs.insert(req, PendingDialog { kind, id: settings.id });
        let fb = &mut self.hal.frames;
        let title = fb.intern(settings.title.as_deref().unwrap_or_default());
        let location = fb.intern(&settings.location.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default());
        let filename = fb.intern(settings.filename.as_deref().unwrap_or_default());
        // each filter is two strings: its description and its extensions joined by commas
        let mut strs = Vec::new();
        for f in &settings.filters {
            strs.push(f.description.clone());
            strs.push(f.extensions.join(","));
        }
        // the strings as the arena holds them: u32 length, then the bytes
        let mut bytes = Vec::new();
        for s in &strs {
            bytes.extend_from_slice(&(s.len() as u32).to_le_bytes());
            bytes.extend_from_slice(s.as_bytes());
        }
        fb.w.file_dialog(req, kind as u32 | (settings.multiple as u32) << 8, title, location, filename, strs.len() as u32, &bytes);
    }

    fn hal_print_pdf(&mut self, id: crate::print::PrintId, job: crate::print::PrintJob) {
        // Reuse wire ids only after the preceding request has completed.
        loop {
            self.hal.next_print = self.hal.next_print.wrapping_add(1);
            if !self.hal.prints.contains_key(&self.hal.next_print) {
                break;
            }
        }
        let req = self.hal.next_print;
        self.hal.prints.insert(req, id);
        let fb = &mut self.hal.frames;
        let title = fb.intern(&job.title);
        fb.w.print_pdf(req, title, &job.pdf);
    }

    /// A hosted app's window `w` shows no window buttons of its own (`show`) or does: its host
    /// gives it its own where it does not (`hosted_window_op::HOST_BUTTONS`).
    fn hal_hosted_buttons(&mut self, w: WindowId, show: bool) {
        if self.windows[w].is_created {
            Self::send_hosted_window(makepad_hal::window_controls::HostedWindow { x: show as u8 as f64, ..makepad_hal::window_controls::HostedWindow::new(w.id(), makepad_hal::window_controls::hosted_window_op::HOST_BUTTONS) });
        }
    }

    /// Drains the platform ops into HAL commands. False when the app asked to quit.
    pub(crate) fn hal_handle_platform_ops(&mut self) -> bool {
        let _phase = crate::thread::ui_phase(crate::thread::UiPhase::PlatformOps);
        self.native_layer_retire();
        let mut tray_shown = false;
        while let Some(op) = self.platform_ops.pop_front() {
            match op {
                CxOsOp::OpenUrl { url, .. } => self.hal_open_url(&url),
                CxOsOp::BrowserUpdateUrl { .. } | CxOsOp::BrowserHistoryGo(_) => {}
                CxOsOp::SetOwnChrome(own) => {
                    if let Some(window) = self.windows.id_iter().find(|w| self.windows[*w].is_created) {
                        self.hal.frames.w.window_chrome(hal_window_id(window), own);
                    }
                }
                // ---- child windows and domains
                CxOsOp::ChildGeom { child, window, size, dpi } => {
                    self.hal.frames.w.child_geom(super::domain::hal_id(window), child, [size.x as f32, size.y as f32], dpi as f32)
                }
                CxOsOp::ForwardEvent { child, window, packed } => self.hal.frames.w.forward(super::domain::hal_id(window), child, &packed),
                CxOsOp::FocusChild(child) => self.hal.frames.w.child_focus(child),
                CxOsOp::CloseChildWindow { child, window } => self.hal.frames.w.child_close(super::domain::hal_id(window), child),
                CxOsOp::StartDomain { request, app, args } => {
                    let fb = &mut self.hal.frames;
                    let (app, args) = (fb.intern(&app), fb.intern(&args));
                    fb.w.domain_start(request, app, args)
                }
                CxOsOp::StopDomain { domain, kill } => {
                    self.hal.frames.w.domain_stop(domain, if kill { makepad_hal::domain_stop::KILL } else { makepad_hal::domain_stop::QUIT })
                }
                CxOsOp::RelaunchDomain(domain) => self.hal.frames.w.domain_relaunch(domain),
                CxOsOp::ListDomains(request) => self.hal.frames.w.domain_list(request),

                CxOsOp::CreateWindow(window_id) => {
                    self.windows[window_id].shown = !self.windows[window_id].notice;
                    self.hal_create_window(window_id, None)
                }
                CxOsOp::CreatePopupWindow { window_id, parent_window_id, position, size, grab_keyboard } => {
                    let window = &mut self.windows[window_id];
                    window.is_popup = true;
                    window.popup_parent = Some(parent_window_id);
                    window.popup_position = Some(position);
                    window.popup_size = Some(size);
                    window.popup_grab_keyboard = grab_keyboard;
                    self.hal_create_window(window_id, Some((parent_window_id, position, size)));
                }
                CxOsOp::ResizeWindow(window_id, size) => {
                    // the size is the app's, in layout points; the window system's are native
                    // (they differ by a window's `dpi_override`); a position is never scaled
                    let p = self.windows[window_id].window_geom.position;
                    let size = self.windows[window_id].layout_vec2d_to_native_points(size);
                    // a hosted app's windows are the host's tiles, whose sizes the host owns: they
                    // are asked over the hosted wire, the main window's as `HostedResize`, a later
                    // one's with its id (Linux's hosted transport asks from the WM's shell,
                    // linux/wm.rs; here the HAL is in-process and keeps hosted geometry)
                    let asks_host = cfg!(not(target_os = "linux")) && self.hal.hosted.is_some();
                    if asks_host && self.hal_hosted_extra_window(window_id) {
                        Self::send_hosted_window(makepad_hal::window_controls::HostedWindow { x: size.x, y: size.y, ..makepad_hal::window_controls::HostedWindow::new(window_id.id(), makepad_hal::window_controls::hosted_window_op::RESIZE) });
                    } else if asks_host {
                        Self::send_studio_message(crate::studio::AppToStudio::Custom(makepad_hal::window_controls::HostedResize { w: size.x, h: size.y }.to_json()));
                    } else {
                        self.hal.frames.w.window_geom(hal_window_id(window_id), [p.x as f32, p.y as f32, size.x as f32, size.y as f32]);
                    }
                }
                // A hosted app's later windows are windows of their own on the host: what the
                // app asks of them goes to the host with the window's id; its close is local
                // (the HAL answers it with `Closed`, which tells the host).
                CxOsOp::CloseWindow(w) if self.hal_hosted_extra_window(w) => {
                    if self.windows[w].is_created {
                        self.windows[w].is_created = false;
                        self.hal.frames.w.window_close(hal_window_id(w));
                        self.hal.close_pending = Some(std::time::Instant::now());
                    }
                }
                CxOsOp::MinimizeWindow(w) if self.hal_hosted_extra_window(w) => Self::send_hosted_window(makepad_hal::window_controls::HostedWindow::new(w.id(), makepad_hal::window_controls::hosted_window_op::MINIMIZE)),
                CxOsOp::MaximizeWindow(w) if self.hal_hosted_extra_window(w) => Self::send_hosted_window(makepad_hal::window_controls::HostedWindow::new(w.id(), makepad_hal::window_controls::hosted_window_op::MAXIMIZE)),
                CxOsOp::FullscreenWindow(w) if self.hal_hosted_extra_window(w) => Self::send_hosted_window(makepad_hal::window_controls::HostedWindow::new(w.id(), makepad_hal::window_controls::hosted_window_op::FULLSCREEN)),
                CxOsOp::Deminiaturize(w) | CxOsOp::RestoreWindow(w) | CxOsOp::NormalizeWindow(w) if self.hal_hosted_extra_window(w) => {
                    Self::send_hosted_window(makepad_hal::window_controls::HostedWindow::new(w.id(), makepad_hal::window_controls::hosted_window_op::RESTORE))
                }
                CxOsOp::SetWindowTitle(w, title) if self.hal_hosted_extra_window(w) => {
                    Self::send_hosted_window(makepad_hal::window_controls::HostedWindow::title(w.id(), &title))
                }
                CxOsOp::RepositionWindow(w, pos) if self.hal_hosted_extra_window(w) => {
                    Self::send_hosted_window(makepad_hal::window_controls::HostedWindow { x: pos.x, y: pos.y, ..makepad_hal::window_controls::HostedWindow::new(w.id(), makepad_hal::window_controls::hosted_window_op::MOVE) })
                }
                CxOsOp::RepositionWindow(window_id, pos) => {
                    let s = self.windows[window_id].window_geom.inner_size;
                    self.hal.frames.w.window_geom(hal_window_id(window_id), [pos.x as f32, pos.y as f32, s.x as f32, s.y as f32]);
                }
                // The host owns these operations, including close. Keep the child's
                // HAL window alive until the host ends the session, as in the stdin backends.
                CxOsOp::CloseWindow(_) if self.hal.hosted.is_some() => Self::send_host_window_op(makepad_studio_protocol::window_op::CLOSE),
                // a hosted (--stdin-loop) app's close button closes as its `close` does
                CxOsOp::RequestCloseWindow(w) if self.hal_hosted_extra_window(w) => {
                    if self.windows[w].is_created {
                        self.windows[w].is_created = false;
                        self.hal.frames.w.window_close(hal_window_id(w));
                        self.hal.close_pending = Some(std::time::Instant::now());
                    }
                }
                CxOsOp::RequestCloseWindow(_) if self.hal.hosted.is_some() => Self::send_host_window_op(makepad_studio_protocol::window_op::CLOSE),
                // the window system (or the parent of an embedded window) answers `CloseRequested`
                CxOsOp::RequestCloseWindow(w) => {
                    if self.windows[w].is_created {
                        self.hal.frames.w.window_state(hal_window_id(w), window_state::CLOSE);
                        self.hal.close_pending = Some(std::time::Instant::now());
                    }
                }
                CxOsOp::MinimizeWindow(_) if self.hal.hosted.is_some() => Self::send_host_window_op(makepad_studio_protocol::window_op::MINIMIZE),
                CxOsOp::MaximizeWindow(_) if self.hal.hosted.is_some() => Self::send_host_window_op(makepad_studio_protocol::window_op::MAXIMIZE),
                CxOsOp::RestoreWindow(_) if self.hal.hosted.is_some() => Self::send_host_window_op(makepad_studio_protocol::window_op::RESTORE),
                // A hosted app's tray dropdown is shown by its own op (`ShowWindowAtTray`) and says when it
                // is hidden; it is never the host's tile to minimise or show.
                CxOsOp::HideWindow(w) if self.hal.hosted.is_some() && self.windows[w].dropdown => {
                    Self::send_studio_message(crate::studio::AppToStudio::Custom(
                        crate::studio::HostedDropdown::new(w.id(), crate::studio::dropdown_op::HIDE).to_json(),
                    ));
                }
                CxOsOp::ShowWindow(w) if self.hal.hosted.is_some() && self.windows[w].dropdown => {}
                // A hosted app's hidden window is a minimised one on its host; shown, it comes back.
                CxOsOp::HideWindow(_) if self.hal.hosted.is_some() => Self::send_host_window_op(makepad_studio_protocol::window_op::MINIMIZE),
                CxOsOp::ShowWindow(_) if self.hal.hosted.is_some() => Self::send_host_window_op(makepad_studio_protocol::window_op::SHOW),
                CxOsOp::CloseWindow(window_id) if self.hal_is_embedded() => {
                    self.hal.frames.w.window_state(hal_window_id(window_id), window_state::CLOSE);
                }
                CxOsOp::CloseWindow(window_id) => {
                    if self.hal.window_ready(window_id) {
                        self.windows[window_id].is_created = false;
                        self.hal.frames.w.window_close(hal_window_id(window_id));
                        self.hal.close_pending = Some(std::time::Instant::now());
                        break;
                    }
                }
                CxOsOp::MinimizeWindow(w) => self.hal.frames.w.window_state(hal_window_id(w), window_state::MINIMIZE),
                CxOsOp::Deminiaturize(w) | CxOsOp::RestoreWindow(w) | CxOsOp::NormalizeWindow(w) => {
                    self.hal.frames.w.window_state(hal_window_id(w), window_state::RESTORE)
                }
                CxOsOp::MaximizeWindow(w) => self.hal.frames.w.window_state(hal_window_id(w), window_state::MAXIMIZE),
                CxOsOp::FullscreenWindow(w) => self.hal.frames.w.window_state(hal_window_id(w), window_state::FULLSCREEN),
                CxOsOp::HideWindow(w) => {
                    self.windows[w].shown = false;
                    self.hal.frames.w.window_state(hal_window_id(w), window_state::HIDE)
                }
                CxOsOp::ShowWindowNotice(w, place) => {
                    if self.hal.hosted.is_some() {
                        static SAID: std::sync::Once = std::sync::Once::new();
                        SAID.call_once(|| crate::log!("hosted apps do not support notice windows yet"));
                        continue;
                    }
                    use crate::ScreenCorner;
                    use makepad_hal::screen_corner;
                    let corner = match place.corner {
                        ScreenCorner::TopLeft => screen_corner::TOP_LEFT,
                        ScreenCorner::TopRight => screen_corner::TOP_RIGHT,
                        ScreenCorner::BottomLeft => screen_corner::BOTTOM_LEFT,
                        ScreenCorner::BottomRight => screen_corner::BOTTOM_RIGHT,
                    };
                    self.windows[w].shown = true;
                    let size = self.windows[w].layout_vec2d_to_native_points(place.size);
                    self.hal.frames.w.window_at_corner(hal_window_id(w), corner, size.x as f32, size.y as f32, place.margin as f32);
                }
                CxOsOp::ShowWindowAtTray(w, tray, size) => {
                    self.windows[w].shown = true;
                    // A hosted app (the makepad WM adopted it): the WM places the window under its
                    // tray item (`dropdown.rs`), the size is the app's own layout points.
                    if self.hal.hosted.is_some() {
                        Self::send_studio_message(crate::studio::AppToStudio::Custom(
                            crate::studio::HostedDropdown { window_id: w.id(), op: crate::studio::dropdown_op::SHOW, tray: tray.0, w: size.x, h: size.y }.to_json(),
                        ));
                        continue;
                    }
                    let size = self.windows[w].layout_vec2d_to_native_points(size);
                    self.hal.frames.w.window_at_tray(hal_window_id(w), tray.0, size.x as f32, size.y as f32);
                }
                CxOsOp::ShowWindow(w) => {
                    self.windows[w].shown = true;
                    self.hal.frames.w.window_state(hal_window_id(w), window_state::SHOW);
                    if self.hal.hosted.is_none() && !self.windows[w].notice { self.hal.frames.w.activate_app(); }
                }
                // A hosted app's host gives a window its buttons where the app shows none: it is told
                // by window id once the window exists there.
                CxOsOp::HideWindowButtons(w) if self.hal.hosted.is_some() => self.hal_hosted_buttons(w, false),
                CxOsOp::ShowWindowButtons(w) if self.hal.hosted.is_some() => self.hal_hosted_buttons(w, true),
                CxOsOp::HideWindowButtons(w) => self.hal.frames.w.window_buttons(hal_window_id(w), false),
                CxOsOp::ShowWindowButtons(w) => self.hal.frames.w.window_buttons(hal_window_id(w), true),
                CxOsOp::CenterWindowButtons(w, y_center) => {
                    let native = self.windows[w].layout_vec2d_to_native_points(crate::makepad_math::dvec2(0.0, y_center));
                    self.hal.frames.w.window_buttons_center(hal_window_id(w), native.y as f32);
                }
                CxOsOp::SetWindowCaption(w, caption, buttons, dark) => {
                    let native = |r: crate::makepad_math::Rect| {
                        let r = self.windows[w].layout_rect_to_native_points(r);
                        [r.pos.x as f32, r.pos.y as f32, r.size.x as f32, r.size.y as f32]
                    };
                    let [_, top, _, height] = native(caption);
                    self.hal.frames.w.window_caption(hal_window_id(w), top, height, native(buttons), dark);
                }
                // A hosted app's windows are stacked by its host: it is told by window id once
                // the window exists there (`hal_hosted_create_window` repeats a request made before).
                CxOsOp::SetTopmost(w, on) if self.hal.hosted.is_some() => {
                    self.windows[w].window_geom.is_topmost = on;
                    if self.windows[w].is_created {
                        Self::send_hosted_window(makepad_hal::window_controls::HostedWindow::topmost(w.id(), on));
                    }
                }
                CxOsOp::SetTopmost(w, on) => self.hal.frames.w.window_topmost(hal_window_id(w), on),
                CxOsOp::SetChromelessWhenMaximized(w, on) => self.hal.frames.w.chromeless_when_max(hal_window_id(w), on),
                CxOsOp::SetWindowTitle(w, title) => {
                    let sid = self.hal.frames.intern(&title);
                    self.hal.frames.w.window_title(hal_window_id(w), sid);
                }
                CxOsOp::SetWindowVisuals(w, v) => {
                    self.hal.frames.w.window_visuals(hal_window_id(w), v.transparent as u32 | (v.backdrop as u32) << 8, [v.backdrop_intensity, 0.0, 0.0, 0.0])
                }
                CxOsOp::SetWindowDpiOverride(w, dpi_override) => {
                    self.hal.frames.w.window_dpi_override(hal_window_id(w), dpi_override.and_then(crate::window::CxWindow::valid_dpi_factor).unwrap_or(0.0));
                }
                CxOsOp::ShowInDock(show) => {
                    if self.hal.hosted.is_none() { self.hal.frames.w.show_in_dock(show); }
                }
                CxOsOp::ActivateApp => {
                    if self.hal.hosted.is_none() { self.hal.frames.w.activate_app(); }
                }
                CxOsOp::LockMousePointer(lock) => {
                    let w = self.hal_target_window();
                    self.hal.frames.w.pointer_lock(w, if lock { pointer::LOCK } else { pointer::UNLOCK })
                }
                CxOsOp::PinMousePointer(on) => {
                    let w = self.hal_target_window();
                    self.hal.frames.w.pointer_lock(w, if on { pointer::PIN } else { pointer::UNPIN })
                }
                CxOsOp::RepinMousePointer => {
                    let w = self.hal_target_window();
                    self.hal.frames.w.pointer_lock(w, pointer::REPIN)
                }
                CxOsOp::ShowTextIME(area, cursor_rect, config) => {
                    // An input asking for the keyboard right after a hide (e.g., it just took
                    // focus from another input) keeps the keyboard up.
                    #[cfg(target_os = "android")]
                    { self.hal.pending_ime_hide = false; }
                    let config = ime_config(&config);
                    // The backend forgets its last show the moment the keyboard closes, so a repeat
                    // drawn before we've heard about that close would bring the keyboard back.
                    #[cfg(target_os = "android")]
                    if !self.hal_is_embedded() && self.hal.ime_shown.replace(config) == Some(config) {
                        continue;
                    }
                    // both corners of the caret line (area-relative layout points) in native points
                    let window_id = self.get_window_id_of(&area).unwrap_or(crate::window::CxWindowPool::id_zero());
                    let area_pos = area.clipped_rect(self).pos;
                    let tl = self.windows[window_id].layout_vec2d_to_native_points(area_pos + cursor_rect.pos);
                    let br = self.windows[window_id].layout_vec2d_to_native_points(area_pos + cursor_rect.pos + cursor_rect.size);
                    self.hal.frames.w.ime_show(hal_window_id(window_id), [tl.x as f32, tl.y as f32, (br.x - tl.x) as f32, (br.y - tl.y) as f32], config);
                }
                CxOsOp::HideTextIME => {
                    #[cfg(target_os = "android")]
                    { self.hal.ime_shown = None; }
                    // On Android a hide waits until after the next draw, but only the non-hosted
                    // beat in `hal_run` sends it, so a hosted or embedded session hides right away.
                    #[cfg(target_os = "android")]
                    if self.hal.hosted.is_none() && !self.hal.externally_driven {
                        self.hal.pending_ime_hide = true;
                        continue;
                    }
                    let w = self.hal_target_window();
                    self.hal.frames.w.ime_hide(w)
                }
                CxOsOp::SyncImeState { text, selection, composition } => {
                    let w = self.hal_target_window();
                    let (cs, ce) = composition.map_or((0, 0), |c| (c.start.0 as u32, c.end.0 as u32));
                    self.hal.frames.w.ime_sync(w, selection.start.0 as u32, selection.end.0 as u32, cs, ce, text.as_bytes());
                }
                CxOsOp::SetCursor(cursor) => {
                    #[cfg(target_os = "linux")]
                    if matches!(self.os_type, crate::cx::OsType::LinuxDirect) && self.hal.direct_cursor != cursor {
                        self.hal.direct_cursor = cursor;
                        self.redraw_all();
                    }
                    if self.hal.hosted.is_some() {
                        Self::send_studio_message(crate::studio::AppToStudio::SetCursor(cursor.into()));
                    } else {
                        let w = self.hal_target_window();
                        self.hal.frames.w.cursor(w, cursor_index(cursor));
                    }
                }
                CxOsOp::StartTimer { timer_id, interval, repeats } => {
                    if let Some(hosted) = self.hal.hosted.as_mut() {
                        hosted.timers.timers.insert(timer_id, crate::os::shared_framebuf::PollTimer::new(interval, repeats));
                        hosted.demand_changed = true;
                    } else {
                        self.hal.frames.w.timer_start(timer_id as u32, (interval * 1e9) as u64, repeats);
                    }
                }
                CxOsOp::StopTimer(timer_id) => {
                    if let Some(hosted) = self.hal.hosted.as_mut() {
                        hosted.demand_changed |= hosted.timers.timers.remove(&timer_id).is_some();
                    } else {
                        self.hal.frames.w.timer_stop(timer_id as u32);
                    }
                }
                CxOsOp::Quit => {
                    #[cfg(target_os = "linux")]
                    if std::env::var_os("MAKEPAD_HAL_LOG").is_some() {
                        eprintln!("[hal-linux] CxOsOp::Quit consumed: session={} windows={} confirmed={} completed_frames={}",
                            self.hal.info.map_or(0, |i| i.session), self.hal.windows.len(),
                            self.hal.windows.values().filter(|w| w.confirmed).count(), self.hal.frames_done);
                    }
                    self.hal.frames.w.quit();
                    return false;
                }
                CxOsOp::CancelQuit => self.hal.frames.w.quit_cancel(),
                CxOsOp::StartDragging(items) => {
                    // the in-window drag protocol: Drag / Drop are made from the pointer events
                    self.hal.internal_drag_items = Some(std::sync::Arc::new(items));
                }
                CxOsOp::StartExternalDragging { window_id, items, image } => {
                    if self.hal.hosted.is_some() {
                        crate::error!("external file dragging is not available in the hosted runtime");
                        self.call_event_handler(&crate::event::Event::DragEnd);
                        continue;
                    }
                    let fb = &mut self.hal.frames;
                    let flat: Vec<makepad_hal::DragItem> = items
                        .iter()
                        .map(|i| match i {
                            DragOutFile::File(path) => makepad_hal::DragItem { kind: makepad_hal::input::drag_item::FILE, str: fb.intern(path) },
                            DragOutFile::Promise { path, mime } => makepad_hal::DragItem {
                                kind: makepad_hal::input::drag_item::PROMISE,
                                str: fb.intern(&makepad_hal::drag_promise::encode(path, mime)),
                            },
                        })
                        .collect();
                    let mut bytes = Vec::new();
                    flat.iter().for_each(|i| i.write(&mut bytes));
                    let (w, h) = match &image {
                        Some(i) if i.width > 0 && i.height > 0 && i.rgba.len() == i.width as usize * i.height as usize * 4 => {
                            bytes.extend_from_slice(&i.rgba);
                            (i.width, i.height)
                        }
                        _ => (0, 0),
                    };
                    fb.w.drag_start(hal_window_id(window_id), flat.len() as u32, w, h, &bytes);
                }
                CxOsOp::UpdateMacosMenu(menu) => {
                    if self.hal.hosted.is_some() { continue; }
                    let mut flat = Vec::new();
                    flatten_menu(&menu, 0, &mut flat);
                    let fb = &mut self.hal.frames;
                    let items: Vec<MenuItem> = flat.into_iter().map(|(mut i, name)| {
                        i.str = fb.intern(&name);
                        i
                    }).collect();
                    let mut bytes = Vec::new();
                    items.iter().for_each(|i| i.write(&mut bytes));
                    fb.w.menu_set(items.len() as u32, &bytes);
                }
                CxOsOp::SetTray(tray) => {
                    // (a tray the desktop shows: below)
                    tray_shown |= self.trays.contains(&tray.id);
                    // A hosted app's tray is its host's to show (the makepad WM's tray area).
                    if self.hal.hosted.is_some() {
                        Self::send_studio_message(crate::studio::AppToStudio::Relay(crate::studio::ChildRelay::SetTray(crate::tray::relay_tray(&tray))));
                        continue;
                    }
                    let fb = &mut self.hal.frames;
                    let mut data = Vec::new();
                    let mut count = 0;
                    for item in &tray.menu {
                        let (kind, cmd, label) = match item {
                            crate::tray::TrayMenuItem::Item { id, label, enabled, checked } => {
                                let mut kind = self::menu::ITEM;
                                if !*enabled {
                                    kind |= self::menu::DISABLED;
                                }
                                if let Some(on) = checked {
                                    kind |= self::menu::CHECKABLE | if *on { self::menu::CHECKED } else { 0 };
                                }
                                (kind, id.0, fb.intern(label))
                            }
                            crate::tray::TrayMenuItem::Line => (self::menu::LINE, 0, 0),
                        };
                        MenuItem { parent: 0, kind, cmd, key: 0, str: label }.write(&mut data);
                        count += 1;
                    }
                    let image = &tray.image;
                    let pixels = image.width as usize * image.height as usize;
                    let (w, h) = if image.alpha.len() >= pixels { (image.width, image.height) } else { (0, 0) };
                    data.extend_from_slice(&image.alpha[..w as usize * h as usize]);
                    let tooltip = fb.intern(&tray.tooltip);
                    let flags = if tray.dropdown { makepad_hal::tray_flags::DROPDOWN } else { 0 };
                    fb.w.tray_set(tray.id.0, w, h, tooltip, count, flags, &data);
                }
                CxOsOp::SetAppBadge(_) if self.hal.hosted.is_some() => {
                    static SAID: std::sync::Once = std::sync::Once::new();
                    SAID.call_once(|| crate::log!("hosted apps do not support app icon badges"));
                }
                CxOsOp::SetAppBadge(label) => {
                    self.hal.frames.w.app_badge(label.is_some(), label.as_deref().unwrap_or_default().as_bytes());
                }
                CxOsOp::RequestAttention if self.hal.hosted.is_some() => {
                    static SAID: std::sync::Once = std::sync::Once::new();
                    SAID.call_once(|| crate::log!("hosted apps do not support attention requests"));
                }
                CxOsOp::RequestAttention => {
                    self.hal.frames.w.request_attention();
                }
                CxOsOp::RemoveTray(id) => {
                    if self.hal.hosted.is_some() {
                        Self::send_studio_message(crate::studio::AppToStudio::Relay(crate::studio::ChildRelay::RemoveTray { tray: id.0 }));
                    } else {
                        self.hal.frames.w.tray_remove(id.0);
                    }
                }
                CxOsOp::PostNotification(_) | CxOsOp::RemoveNotification(_) if self.hal.hosted.is_some() => {
                    static SAID: std::sync::Once = std::sync::Once::new();
                    SAID.call_once(|| crate::log!("notify: hosted apps do not support notifications yet"));
                }
                CxOsOp::PostNotification(n) => {
                    let fb = &mut self.hal.frames;
                    let title = fb.intern(&n.title);
                    let body = fb.intern(&n.body);
                    fb.w.notify_post(n.id.0, title, body);
                }
                CxOsOp::RemoveNotification(id) => self.hal.frames.w.notify_remove(id.0),
                // program-side networking, as every backend does it
                CxOsOp::HttpRequest { request_id, request } => {
                    let _ = self.net.http_start(request_id, request);
                }
                CxOsOp::CancelHttpRequest { request_id } => {
                    let _ = self.net.http_cancel(request_id);
                }
                CxOsOp::ShowClipboardActions { has_selection, rect, .. } => {
                    let window_id = self.hal_target();
                    let w = window_id.map_or(Id::NONE, hal_window_id);
                    let (tl, br) = (self.hal_native_points(window_id, rect.pos), self.hal_native_points(window_id, rect.pos + rect.size));
                    self.hal.frames.w.clipboard_actions(w, true, [tl.x as f32, tl.y as f32, (br.x - tl.x) as f32, (br.y - tl.y) as f32], has_selection)
                }
                CxOsOp::HideClipboardActions => {
                    let w = self.hal_target_window();
                    self.hal.frames.w.clipboard_actions(w, false, [0.0; 4], false)
                }
                CxOsOp::CopyToClipboard(write) => self.hal_clipboard_write(write),
                CxOsOp::ReadClipboard(request) => self.hal_clipboard_read(request, false),
                CxOsOp::ReadPrimarySelection(request) => self.hal_clipboard_read(request, true),
                CxOsOp::ShareText(text) => self.hal.frames.w.share_text(text.as_bytes()),
                // a hosted child's selection is its host's primary selection
                CxOsOp::SetPrimarySelection(text) => {
                    if self.hal.hosted.is_some() {
                        Self::send_studio_message(crate::studio::AppToStudio::Relay(crate::studio::ChildRelay::SetPrimarySelection { text }));
                    } else {
                        self.hal.frames.w.selection_set(text.as_bytes());
                    }
                }

                CxOsOp::SetNativeAppearance(appearance) => self.hal_native_appearance(appearance),
                CxOsOp::BoostFrameRate => self.hal.frames.w.frame_rate_boost(),

                // the mobile system UI (a desktop backend ignores it)
                CxOsOp::SetSystemBarDarkIcons(dark) => self.hal.frames.w.mobile_ui(mobile_ui::STATUS_BAR_DARK_ICONS, dark as u32),
                CxOsOp::SetScreenOrientation(orientation) => {
                    let value = match orientation {
                        crate::display_context::ScreenOrientation::Auto => mobile_ui::orientation::AUTO,
                        crate::display_context::ScreenOrientation::Portrait => mobile_ui::orientation::PORTRAIT,
                        crate::display_context::ScreenOrientation::Landscape => mobile_ui::orientation::LANDSCAPE,
                    };
                    self.hal.frames.w.mobile_ui(mobile_ui::ORIENTATION, value)
                }
                CxOsOp::SetKeepScreenOn(on) => self.hal.frames.w.mobile_ui(mobile_ui::KEEP_SCREEN_ON, on as u32),
                CxOsOp::DeferSystemGestures(edges) => {
                    use crate::cx_api::ScreenEdges;
                    let mut bits = 0;
                    for (edge, bit) in [(ScreenEdges::TOP, mobile_ui::edge::TOP), (ScreenEdges::LEFT, mobile_ui::edge::LEFT), (ScreenEdges::BOTTOM, mobile_ui::edge::BOTTOM), (ScreenEdges::RIGHT, mobile_ui::edge::RIGHT)] {
                        if edges.contains(edge) {
                            bits |= bit;
                        }
                    }
                    self.hal.frames.w.mobile_ui(mobile_ui::DEFER_SYSTEM_GESTURES, bits)
                }
                CxOsOp::ShowSelectionHandles { start, end } => self.hal_selection_handles(selection_handles::SHOW, start, end),
                CxOsOp::UpdateSelectionHandles { start, end } => self.hal_selection_handles(selection_handles::MOVE, start, end),
                CxOsOp::HideSelectionHandles => self.hal_selection_handles(selection_handles::HIDE, Default::default(), Default::default()),

                // the rest arrive as their own HAL modules (HAL.md phases 1b / 4 / 5)
                CxOsOp::SelectFileDialog(settings) => self.hal_file_dialog(DialogKind::SelectFile, settings),
                CxOsOp::PrintPdf(id, job) => self.hal_print_pdf(id, job),
                CxOsOp::SaveFileDialog(settings) => self.hal_file_dialog(DialogKind::SaveFile, settings),
                CxOsOp::SelectFolderDialog(settings) => self.hal_file_dialog(DialogKind::SelectFolder, settings),
                CxOsOp::SaveFolderDialog(settings) => self.hal_file_dialog(DialogKind::SaveFolder, settings),
                CxOsOp::A11yUpdate { window, bytes } => {
                    if self.a11y_host_consumers != 0 {
                        Self::send_studio_message(crate::studio::AppToStudio::A11yUpdate { window: window.id(), bytes: bytes.clone() });
                    }
                    self.hal.frames.w.a11y_update(hal_window_id(window), &bytes);
                    self.a11y.recycle_bytes(window, bytes);
                }
                CxOsOp::A11yActionDone { req, result, refused } => {
                    if self.a11y_host_consumers != 0 {
                        if let Some(reason) = refused {
                            Self::send_studio_message(crate::studio::AppToStudio::InputRefused { req, reason });
                        }
                        Self::send_studio_message(crate::studio::AppToStudio::A11yActionDone { req, result });
                    }
                    self.hal.frames.w.a11y_action_done(req, result as u32);
                }
                CxOsOp::A11yTypeDone { req, refused } => {
                    if self.a11y_host_consumers != 0 {
                        if let Some(reason) = refused {
                            Self::send_studio_message(crate::studio::AppToStudio::InputRefused { req, reason });
                        }
                        Self::send_studio_message(crate::studio::AppToStudio::A11yTypeDone { req });
                    }
                }
                CxOsOp::A11yLookupDone { seq } => self.hal.frames.w.a11y_lookup_done(seq),
                CxOsOp::A11yHostLookupDone { req } => Self::send_studio_message(crate::studio::AppToStudio::A11yLookupDone { req }),
                CxOsOp::OpenPermissionSettings(permission) => {
                    #[cfg(any(target_os = "macos", windows))]
                    if let Some(url) = makepad_hal::confine::permission_settings_url(permission.hal_code()) {
                        if crate::confine::state().is_locked() {
                            self.confine_request(crate::confine::BrokerRequest::OpenPermissionSettings { id: LiveId(0), permission });
                        } else {
                            self.hal_open_url(url.to_str().expect("static settings URL is ASCII"));
                        }
                    }
                    #[cfg(not(any(target_os = "macos", windows)))]
                    let _ = permission;
                }
                CxOsOp::CheckPermission { permission, request_id } => self.hal_permission(makepad_hal::media::permission_op::CHECK, permission, request_id),
                CxOsOp::RequestPermission { permission, request_id } => self.hal_permission(makepad_hal::media::permission_op::REQUEST, permission, request_id),
                CxOsOp::StartLocationUpdates => self.hal_location(makepad_hal::media::location_op::START),
                #[cfg(target_os = "android")]
                CxOsOp::HapticFeedback(kind) => self.hal_haptic(kind),
                CxOsOp::StopLocationUpdates => self.hal_location(makepad_hal::media::location_op::STOP),
                // AVPlayer and other native players send sound directly to the OS, outside the output seam.
                CxOsOp::PrepareVideoPlayback(video_id, source, camera_preview, _gl_handle, texture_id, autoplay, looping) => {
                    self.hal_prepare_video(video_id, source, Some(texture_id), autoplay, looping, camera_preview);
                    if crate::audio_mute::process_muted() {
                        self.hal_video_control(video_id, makepad_hal::media::video_op::MUTE, 0);
                    }
                }
                CxOsOp::PrepareAudioPlayback(video_id, source, autoplay, looping) => {
                    self.hal_prepare_video(video_id, source, None, autoplay, looping, crate::event::video_playback::CameraPreviewMode::Texture);
                    if crate::audio_mute::process_muted() {
                        self.hal_video_control(video_id, makepad_hal::media::video_op::MUTE, 0);
                    }
                }
                CxOsOp::BeginVideoPlayback(v) => self.hal_video_control(v, makepad_hal::media::video_op::PLAY, 0),
                CxOsOp::PauseVideoPlayback(v) => self.hal_video_control(v, makepad_hal::media::video_op::PAUSE, 0),
                CxOsOp::ResumeVideoPlayback(v) => self.hal_video_control(v, makepad_hal::media::video_op::RESUME, 0),
                CxOsOp::MuteVideoPlayback(v) => self.hal_video_control(v, makepad_hal::media::video_op::MUTE, 0),
                CxOsOp::UnmuteVideoPlayback(v) => {
                    if !crate::audio_mute::process_muted() {
                        self.hal_video_control(v, makepad_hal::media::video_op::UNMUTE, 0);
                    }
                }
                CxOsOp::CleanupVideoPlaybackResources(v) => self.hal_video_control(v, makepad_hal::media::video_op::CLEANUP, 0),
                CxOsOp::SeekVideoPlayback(v, position_ms) => self.hal_video_control(v, makepad_hal::media::video_op::SEEK, position_ms),
                // Some players (Android's) mute by volume, so a volume change could unmute them.
                CxOsOp::SetVideoVolume(v, volume) => {
                    if !crate::audio_mute::process_muted() {
                        self.hal_video_control(v, makepad_hal::media::video_op::VOLUME, (volume as f32).to_bits() as u64);
                    }
                }
                CxOsOp::SetVideoPlaybackRate(v, rate) => self.hal_video_control(v, makepad_hal::media::video_op::RATE, (rate as f32).to_bits() as u64),
                CxOsOp::SelectVideoTrack(v, track) => self.hal_video_control(v, makepad_hal::media::video_op::SELECT_VIDEO_TRACK, track as u64),
                CxOsOp::SelectAudioTrack(v, track) => self.hal_video_control(v, makepad_hal::media::video_op::SELECT_AUDIO_TRACK, track as u64),
                CxOsOp::NativeLayerCreate { id, content } => self.hal_native_layer_create(id, content),
                CxOsOp::NativeLayerOp { id, op } => self.hal_native_layer_op(id, op),
                CxOsOp::NativeLayerDestroy { id } => self.hal.frames.w.native_layer_destroy(id.hal()),
                CxOsOp::XrStartPresenting => self.hal_xr_start(),
                CxOsOp::XrStopPresenting => self.hal_xr_stop(),
                CxOsOp::XrSetRenderScale(_)
                | CxOsOp::XrSetLocalAnchor(_)
                | CxOsOp::XrSetLocalFloor(_)
                | CxOsOp::XrAdvertiseAnchor(_)
                | CxOsOp::XrDiscoverAnchor(_) => self.hal.frames.gap("XR render scale and anchors are not on the HAL yet"),
            }
        }
        // A tray app shows itself with its tray: when these ops made no window, the first tray the
        // desktop shows is its first present (the launcher, the JIT's startup and its first-frame
        // deadline wait for one; `makepad run`'s load screen closes with it). A window app's stays
        // its first frame, also when its window comes in the same ops as its tray, after it.
        if tray_shown && !self.windows.id_iter().any(|w| self.windows[w].is_created) {
            crate::startup_trace_first_present();
        }
        // A zoom queued layout geometry while handling these ops. Deliver it before the
        // next event; AppKit's moved buttons follow through the ordered Chrome/Geom pipe.
        self.handle_pending_window_geom_changes();
        true
    }
}

/// How the app wants its macOS window made, as the bits above the window kind.
fn macos_window_style(c: &crate::window::MacosWindowConfig) -> u32 {
    use crate::window::{MacosWindowChrome, MacosWindowKind, MacosWindowLevel};
    use makepad_hal::window_style as style;
    let c = c.normalized();
    let mut bits = 0;
    let mut set = |on: bool, bit: u32| {
        if on {
            bits |= bit;
        }
    };
    set(c.kind == MacosWindowKind::FloatingPanel, style::PANEL);
    set(c.chrome == MacosWindowChrome::Borderless, style::BORDERLESS);
    set(!c.closable, style::NOT_CLOSABLE);
    set(!c.miniaturizable, style::NOT_MINIATURIZABLE);
    set(!c.resizable, style::NOT_RESIZABLE);
    set(c.level == MacosWindowLevel::Floating, style::LEVEL_FLOATING);
    set(c.level == MacosWindowLevel::StatusBar, style::LEVEL_STATUS);
    set(c.non_activating, style::NON_ACTIVATING);
    set(c.becomes_key_only_if_needed, style::KEY_ONLY_IF_NEEDED);
    set(c.join_all_spaces, style::JOIN_ALL_SPACES);
    set(c.full_screen_auxiliary, style::FULLSCREEN_AUXILIARY);
    bits
}

fn cursor_index(c: MouseCursor) -> u32 {
    match c {
        MouseCursor::Hidden => cursor::HIDDEN,
        MouseCursor::Default => cursor::DEFAULT,
        MouseCursor::Crosshair => cursor::CROSSHAIR,
        MouseCursor::Hand => cursor::HAND,
        MouseCursor::Arrow => cursor::ARROW,
        MouseCursor::Move => cursor::MOVE,
        MouseCursor::Text => cursor::TEXT,
        MouseCursor::Wait => cursor::WAIT,
        MouseCursor::Help => cursor::HELP,
        MouseCursor::NotAllowed => cursor::NOT_ALLOWED,
        MouseCursor::Grab => cursor::GRAB,
        MouseCursor::Grabbing => cursor::GRABBING,
        MouseCursor::NResize => cursor::N_RESIZE,
        MouseCursor::NeResize => cursor::NE_RESIZE,
        MouseCursor::EResize => cursor::E_RESIZE,
        MouseCursor::SeResize => cursor::SE_RESIZE,
        MouseCursor::SResize => cursor::S_RESIZE,
        MouseCursor::SwResize => cursor::SW_RESIZE,
        MouseCursor::WResize => cursor::W_RESIZE,
        MouseCursor::NwResize => cursor::NW_RESIZE,
        MouseCursor::NsResize => cursor::NS_RESIZE,
        MouseCursor::NeswResize => cursor::NESW_RESIZE,
        MouseCursor::EwResize => cursor::EW_RESIZE,
        MouseCursor::NwseResize => cursor::NWSE_RESIZE,
        MouseCursor::ColResize => cursor::COL_RESIZE,
        MouseCursor::RowResize => cursor::ROW_RESIZE,
    }
}

#[cfg(test)]
mod tests {
    use crate::{cx::Cx, event::Event, makepad_math::dvec2, restart::RestartState, window::WindowHandle};
    use makepad_hal::{window_state, HalCmd};

    #[test]
    fn notice_kind_reaches_the_hal() {
        use crate::{CxOsOp, NoticePlace, ScreenCorner};
        use makepad_hal::{screen_corner, window_kind, Id};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let notice = WindowHandle::new(&mut cx);
        let regular = WindowHandle::new(&mut cx);
        cx.windows[notice.window_id()].notice = true;
        cx.hal_handle_platform_ops();
        assert!(!cx.windows[notice.window_id()].shown, "the notice starts hidden");
        assert!(cx.windows[regular.window_id()].shown, "the regular window starts visible");
        let place = NoticePlace { corner: ScreenCorner::BottomLeft, size: dvec2(320.0, 72.0), margin: 10.0 };
        cx.platform_ops.push_back(CxOsOp::ShowWindowNotice(notice.window_id(), place));
        cx.hal_handle_platform_ops();
        assert!(cx.windows[notice.window_id()].shown, "placing the notice shows it");
        let w = &cx.hal.frames.w;
        let creates: Vec<_> = w.cmds().iter().filter_map(|c| match c.decode(w.arena()) {
            Some(HalCmd::WindowCreate { kind, parent, adopt, .. }) => Some((kind & 0xff, parent, adopt)),
            _ => None,
        }).collect();
        assert_eq!(creates, [(window_kind::NOTICE, Id::NONE, false), (window_kind::NORMAL, Id::NONE, true)],
            "the notice is parentless and leaves the host window for the first regular window");
        assert!(w.cmds().iter().any(|c| c.decode(w.arena()) == Some(HalCmd::WindowAtCorner {
            id: super::hal_window_id(notice.window_id()), corner: screen_corner::BOTTOM_LEFT, w: 320.0, h: 72.0, margin: 10.0
        })), "the HAL receives the requested corner, size and margin");
        assert!(!w.cmds().iter().any(|c| matches!(c.decode(w.arena()), Some(HalCmd::ActivateApp {}))),
            "the show must leave the foreground app alone");
    }

    /// A restart in place reopens a window as the window system showed it, through the restart
    /// text the next run reads: a maximized window maximized (it came back as a plain window at
    /// its maximized frame), a fullscreen one fullscreen, a plain one with no state.
    #[test]
    fn a_restart_reopens_a_window_as_it_was_shown() {
        for (shown, sent) in [
            (window_state::MAXIMIZE, vec![window_state::MAXIMIZE]),
            (window_state::FULLSCREEN, vec![window_state::FULLSCREEN]),
            (window_state::RESTORE, vec![]),
        ] {
            let kept = {
                let mut old = Cx::new(Box::new(|_: &mut Cx, _: &Event| {}));
                let window = WindowHandle::new(&mut old);
                old.windows[window.window_id()].is_created = true;
                old.hal_window_geom(window.window_id(), dvec2(0.0, 25.0), dvec2(1512.0, 900.0), 1.0, shown);
                RestartState { windows: old.restart_window_frames(), ..Default::default() }.to_text()
            };
            let restored = RestartState::from_text(&kept).expect("the kept state reads back");
            let mut cx = Cx::new(Box::new(|_: &mut Cx, _: &Event| {}));
            let window = WindowHandle::new(&mut cx);
            cx.restart_apply_window_frames(&restored.windows);
            cx.hal_create_window(window.window_id(), None);
            let w = &cx.hal.frames.w;
            let states: Vec<u32> = w
                .cmds()
                .iter()
                .filter_map(|c| match c.decode(w.arena()) {
                    Some(HalCmd::WindowState { state, .. }) => Some(state),
                    _ => None,
                })
                .collect();
            assert_eq!(states, sent, "a window shown in state {shown} reopens with these window states");
        }
    }
}
