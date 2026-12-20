//! Desktop style orchestration. Application state stays in the existing clients;
//! shell presentation and the compositor's frozen framebuffer change together.
use crate::desk::ChromeHit;
use crate::desktop::{DesktopShelf, DesktopStyle, DockGrab, ShelfHit};
use crate::dock_layout::{DockDrop, DockSettings};
use std::sync::Arc;
use crate::*;
use makepad_wm_api::os_settings::{MenuBarModule, OsSettings, OsSettingsCommand, ThemeMode};

pub(super) fn desktop_gaps_out(style: DesktopStyle) -> f64 {
    match style {
        DesktopStyle::Windows | DesktopStyle::Windows2000 => 0.0,
        _ => desk::GAPS_OUT,
    }
}

/// Match the browser's initial page palette, including light Omarchy themes
/// and classic desktops that have no dark variant.
pub(super) fn browser_appearance(style: DesktopStyle, dark: bool, omarchy_source: &str) -> bool {
    if style == DesktopStyle::Omarchy {
        return scan_theme_color(omarchy_source, "background")
            .map(|c| 0.2126*c.x + 0.7152*c.y + 0.0722*c.z < 0.5)
            .unwrap_or(true);
    }
    style.supports_dark() && dark
}

/// `entry` as the desktop wears it: the catalogue's sheet with the own artwork of the
/// registry apps it has no icon for. Each call loads it (a source checkout hotloads it).
pub(super) fn load_desktop_sheet(entry: &'static desktop_style::SheetEntry) -> desktop_style::StyleSheet {
    crate::clients::with_app_artwork(desktop_style::StyleSheet::load(entry))
}

/// The sheet `entry` stands for in the appearance `dark`: `worn` when it is already that
/// sheet, loaded and installed (the startup look, which `script_mod` installs on the VM
/// before the widgets register), else `load`ed. A pick at run time has none worn and
/// loads, so a source checkout's edits to the sheet show on every pick.
pub(super) fn desktop_sheet(
    entry: &'static desktop_style::SheetEntry,
    dark: bool,
    worn: Option<desktop_style::StyleSheet>,
    load: impl FnOnce(&'static desktop_style::SheetEntry) -> desktop_style::StyleSheet,
) -> desktop_style::StyleSheet {
    let entry = entry.light().with_appearance(dark);
    match worn {
        Some(sheet) if sheet.name == entry.id => sheet,
        _ => load(entry),
    }
}

impl App {
    /// The family's own sheet.
    pub(super) fn set_desktop_style(&mut self, cx: &mut Cx, style: DesktopStyle) {
        self.set_desktop_sheet(cx, style.sheet(false));
    }
    /// A sheet of the catalogue, in the appearance the toggle has, laid out
    /// as its family.
    pub(super) fn set_desktop_sheet(&mut self, cx: &mut Cx, entry: &'static desktop_style::SheetEntry) {
        let sheet = desktop_sheet(entry, self.state_mut().style.dark, None, load_desktop_sheet);
        self.wear_desktop_sheet(cx, entry, sheet);
    }
    /// `sheet`, `entry` loaded in the toggle's appearance, as the desktop's: its shell, desk,
    /// hosted modules, clients and the environment of children to come. Startup passes the
    /// sheet `script_mod` loaded, so its look is loaded and applied once.
    pub(super) fn wear_desktop_sheet(&mut self, cx: &mut Cx, entry: &'static desktop_style::SheetEntry, sheet: desktop_style::StyleSheet) {
        let style = entry.family;
        let previous = self.state_mut().style.target;
        let changes_size = previous.mobile() != style.mobile() || (style.mobile() && previous != style);
        self.cancel_dock_grab(cx);
        self.close_shell_menu(cx);
        if let Some(mut scene) = self
            .ui
            .widget(cx, ids!(scene))
            .borrow_mut::<scene::WmScene>()
        {
            if changes_size { scene.cut(cx); } else { scene.transition(cx); }
        }
        self.drag = None;
        self.div_drag = None;
        self.state_mut().snap.clear();
        cx.stop_timer(self.snap_hover_timer);
        let area = self.desk_area(cx);
        // Every screen's layout switches presentation, each in its own area.
        let screen_count = self.state_mut().screens.screens.len();
        let areas: Vec<LRect> = (0..screen_count).map(|i| self.screen_area(cx, i)).collect();
        let dark = self.state_mut().style.dark;
        if let Some(mut desk) = self.desk(cx).borrow_mut::<WmDesk>() {desk.set_startup_style(cx, &sheet);}
        let sheet_name = sheet.name.clone();
        let sheet_ground = sheet.theme_color("color_bg_app");
        app_icon::install(cx, style, &sheet.icons);
        let state = self.state_mut();
        state.dragging.clear();
        state.style.select(style);
        crate::own_chrome::set_caption_style(style);
        state.gaps_out = desktop_gaps_out(style);
        if changes_size { state.style.step(1.0); }
        let shelf_reserve = state.shelf_reserve();
        for (i, s) in state.screens.screens.iter_mut().enumerate() {
            s.layout.desktop.enabled = style.floating();
            s.layout.desktop.shelf_reserve = shelf_reserve;
            let a = areas.get(i).copied().unwrap_or(area);
            for c in s.layout.all_clients() {
                s.layout.ensure_desktop(c, a);
            }
        }
        // Send the complete stylesheet, so already-running and warm applications
        // receive exactly the version selected in the WM, even across hosts. It is
        // serialized only when a client is ready to receive it (none at startup).
        let ready: Vec<ClientId> = state.clients.iter().filter(|(_, slot)| slot.ready).map(|(id, _)| *id).collect();
        if !ready.is_empty() {
            let json = sheet.to_json();
            for slot in state.clients.values().filter(|slot| slot.ready) {
                if let Some(sender) = &slot.sender {
                    send_to_app(sender, vec![StudioToApp::Custom(json.clone())]);
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            for client in ready { self.domains.send_message(client, json.clone()); }
        }
        self.module_host.apply_style(cx, &sheet);
        self.stylesheet = Some(sheet);
        // Its caption to running process clients, when there are any (else on first need).
        let ready: Vec<ClientId> = self.state_mut().clients.iter().filter(|(_, s)| s.ready && s.sender.is_some()).map(|(id, _)| *id).collect();
        if !ready.is_empty() {
            if let Some(caption) = self.caption_json(cx) {
                for client in ready {
                    if let Some(sender) = self.state_mut().clients.get(&client).and_then(|s| s.sender.as_ref()) {
                        send_to_app(sender, vec![StudioToApp::Custom(caption.clone())]);
                    }
                }
            }
        }
        // New child processes pick the style before their widget definitions load.
        host::set_child_env("MAKEPAD_WIDGET_STYLE", std::ffi::OsStr::new(&sheet_name));
        host::set_child_env("MAKEPAD_WIDGET_STYLE_FAMILY", std::ffi::OsStr::new(style.id()));
        let omarchy_source = if style == DesktopStyle::Omarchy {
            theme::load_theme_source(&self.state_mut().theme_name)
        } else { String::new() };
        self.refresh_shell_theme(cx, style, dark, &omarchy_source);
        self.refresh_warm_browser_appearance(cx, browser_appearance(style, dark, &omarchy_source));
        self.style_clock.stop();
        self.style_clock.arm(cx);
        if let Some(mut menu) = self
            .ui
            .widget(cx, ids!(shell_menu))
            .borrow_mut::<ShellMenu>()
        {
            menu.desktop_style = style;
            menu.dark = dark;
        }
        // Wallpaper is part of the framebuffer crossfade: the chosen one on
        // every style, over the style's ground where there is none.
        self.apply_background(cx);
        // A family's own sheet has the family's desktop behind it; any other
        // sheet's desktop is its own window ground (`theme.color_bg_app`), a
        // shade darker at the foot, so a tiled app sits on what it draws.
        let (top, bottom) = match style {
            _ if entry.light().id != style.id() => {
                let ground = sheet_ground.unwrap_or(0x101315ff);
                let [r, g, b] = [ground >> 24, ground >> 16, ground >> 8].map(|c| (c & 0xff) as u8);
                let shade = |c: u8| (c as f32 * 0.9) as u8;
                (shell::rgb(r, g, b), shell::rgb(shade(r), shade(g), shade(b)))
            }
            DesktopStyle::Omarchy => (shell::rgb(26, 27, 38), shell::rgb(19, 20, 28)),
            DesktopStyle::Macos if dark => (shell::rgb(12, 15, 36), shell::rgb(65, 36, 69)),
            DesktopStyle::Macos => (shell::rgb(39, 43, 87), shell::rgb(171, 109, 131)),
            DesktopStyle::Windows if dark => (shell::rgb(10, 20, 42), shell::rgb(24, 58, 108)),
            DesktopStyle::Windows => (shell::rgb(0, 72, 148), shell::rgb(48, 152, 232)),
            DesktopStyle::Windows2000 => (shell::rgb(58, 110, 165), shell::rgb(58, 110, 165)),
            DesktopStyle::Ios => (shell::rgb(38, 78, 137), shell::rgb(159, 207, 227)),
            DesktopStyle::Android => (shell::rgb(50, 46, 73), shell::rgb(158, 156, 204)),
        };
        let mut bg = self.ui.widget(cx, ids!(bg_fill));
        script_apply_eval!(cx,bg,{draw_bg +: {color_top: #(top) color_bottom: #(bottom)}});
        self.update_bar(cx);
        self.configure_phone_mode(cx,previous,style);
        self.redraw_all(cx);
        log!(
            "wm: desktop style {} applied to {} clients and {} modules",
            sheet_name,
            self.state_mut().clients.len(),
            self.module_host.len()
        );
    }
    /// The stock caption the WM's sheet resolves (`HostedCaption`), for what draws a caption
    /// without widgets (`makepad run`'s load screen): resolved once per sheet, on first need.
    pub(super) fn caption_json(&mut self, cx: &mut Cx) -> Option<String> {
        let sheet = self.stylesheet.as_ref()?;
        if self.caption.as_ref().is_some_and(|(name, _)| *name == sheet.name) {
            return self.caption.as_ref().map(|(_, json)| json.clone());
        }
        let name = sheet.name.clone();
        let look = desktop_style::caption_look_of(cx, &sheet.clone());
        let json = makepad_studio_protocol::HostedCaption {
            bar: look.bar,
            bar_unfocused: look.bar_unfocused,
            ink: look.ink,
            ink_unfocused: look.ink_unfocused,
            size: look.size as f32,
            button: look.button,
        }
        .to_json();
        self.caption = Some((name, json.clone()));
        Some(json)
    }
    pub(super) fn send_desktop_style(&mut self, cx: &mut Cx, client: ClientId) {
        let Some(json) = self.stylesheet.as_ref().map(|s| s.to_json()) else {
            return;
        };
        // with the dark/light it stands for (`HostedAppearance`), for a process client
        let appearance = self.warm_pool.browser_appearance().map(|dark| makepad_studio_protocol::HostedAppearance { dark }.to_json());
        #[cfg(not(target_arch = "wasm32"))]
        if self.domains.owns(client) {
            self.domains.send_message(client, json);
            return;
        }
        if let Some(sender) = self
            .state_mut()
            .clients
            .get(&client)
            .filter(|s| s.ready)
            .and_then(|s| s.sender.as_ref())
        {
            let mut msgs = vec![StudioToApp::Custom(json)];
            msgs.extend(appearance.map(StudioToApp::Custom));
            send_to_app(sender, msgs);
        } else {
            return;
        }
        if let Some(caption) = self.caption_json(cx) {
            if let Some(sender) = self.state_mut().clients.get(&client).and_then(|s| s.sender.as_ref()) {
                send_to_app(sender, vec![StudioToApp::Custom(caption)]);
            }
        }
    }
    pub(super) fn refresh_warm_browser_appearance(&mut self, cx: &mut Cx, dark: bool) {
        // browsers and other portal clients follow (Chromium: SettingChanged color-scheme)
        #[cfg(target_os = "linux")]
        if let Some(portal) = &self.portal {
            portal.set_color_scheme(if dark { crate::portal::PREFER_DARK } else { crate::portal::PREFER_LIGHT });
        }
        for client in self.warm_pool.set_browser_appearance(dark) {
            log!("wm: retiring warm browser {} for {} appearance", client, if dark {"dark"} else {"light"});
            self.request_close(cx, client);
        }
        // Running apps hear it too (`HostedAppearance`): what draws without a stylesheet, such
        // as `makepad run`'s load screen, follows it.
        let json = makepad_studio_protocol::HostedAppearance { dark }.to_json();
        let state = self.state_mut();
        for slot in state.clients.values().filter(|slot| slot.ready) {
            if let Some(sender) = &slot.sender {
                send_to_app(sender, vec![StudioToApp::Custom(json.clone())]);
            }
        }
        // Normal top-up runs after reaping; no new process overlaps the old
        // profile lock, and pages the user has opened stay in their process.
    }
    pub(super) fn toggle_desktop_appearance(&mut self, cx: &mut Cx) {
        self.state_mut().style.dark = !self.state_mut().style.dark;
        let entry = self.current_desktop_sheet();
        self.set_desktop_sheet(cx, entry);
        self.persist_desktop_look(cx);
    }
    /// Remember the sheet and appearance the desktop wears now.
    pub(super) fn persist_desktop_look(&mut self, cx: &mut Cx) {
        let id = self.current_desktop_sheet().id;
        let dark = self.state_mut().style.dark;
        host::persist_desktop_look(cx, id, dark);
        self.record_os_setting(OsSettingsCommand::SetDesktopSheet(id.to_string()));
        self.record_os_setting(OsSettingsCommand::SetThemeMode(if dark { ThemeMode::Dark } else { ThemeMode::Light }));
    }
    /// Applies a change to the settings, keeps it and acts on it; false
    /// when it changes nothing.
    pub(super) fn apply_os_settings_command(&mut self, cx: &mut Cx, command: OsSettingsCommand) -> bool {
        let before = self.os_settings.settings.clone();
        if !self.os_settings.apply(command) {
            return false;
        }
        self.enact_os_settings(cx, &before);
        self.push_os_settings();
        true
    }

    /// Keeps a choice the desk has already acted on.
    pub(super) fn record_os_setting(&mut self, command: OsSettingsCommand) {
        if self.os_settings.apply(command) {
            self.push_os_settings();
        }
    }

    pub(super) fn watch_os_settings(&mut self, client: ClientId) {
        if !self.settings_watchers.contains(&client) {
            self.settings_watchers.push(client);
        }
    }

    pub(super) fn push_os_settings(&mut self) {
        if self.settings_watchers.is_empty() {
            return;
        }
        let event = WmEvent::SettingsSnapshot { settings_json: self.os_settings.settings.to_json() };
        let mut watchers = std::mem::take(&mut self.settings_watchers);
        watchers.retain(|&client| self.send_wm_event(client, event.clone()));
        self.settings_watchers = watchers;
    }

    /// Makes the desk match what changed since `before`.
    fn enact_os_settings(&mut self, cx: &mut Cx, before: &OsSettings) {
        let now = self.os_settings.settings.clone();
        let (look, was) = (&now.appearance, &before.appearance);
        if (look.reduce_transparency, look.reduce_motion) != (was.reduce_transparency, was.reduce_motion) {
            let accessibility = &mut self.state_mut().accessibility;
            accessibility.reduce_transparency = look.reduce_transparency;
            accessibility.reduce_motion = look.reduce_motion;
        }
        // only a theme that is installed: the name comes from a client
        if look.omarchy_theme != was.omarchy_theme && theme::installed_themes().contains(&look.omarchy_theme) {
            self.set_theme(cx, &look.omarchy_theme);
        }
        let changed_look = look.desktop_sheet != was.desktop_sheet || look.theme_mode != was.theme_mode;
        if changed_look && !self.state_mut().style.target.mobile() {
            let entry = desktop_style::find(&look.desktop_sheet).unwrap_or_else(|| self.current_desktop_sheet());
            match look.theme_mode {
                ThemeMode::Light => self.state_mut().style.dark = false,
                ThemeMode::Dark => self.state_mut().style.dark = true,
                ThemeMode::Auto => {}
            }
            self.set_desktop_sheet(cx, entry);
            let (id, dark) = (self.current_desktop_sheet().id, self.state_mut().style.dark);
            host::persist_desktop_look(cx, id, dark);
        }
        if now.desktop_dock.dock_auto_hide != before.desktop_dock.dock_auto_hide {
            self.set_dock_autohide(cx, now.desktop_dock.dock_auto_hide);
        }
        for (touchpad, on, was) in [
            (true, now.input.natural_scroll_touchpad, before.input.natural_scroll_touchpad),
            (false, now.input.natural_scroll_mouse, before.input.natural_scroll_mouse),
        ] {
            if on != was {
                host::persist_natural_scroll(touchpad, on);
                host::apply_natural_scroll(touchpad, on);
            }
        }
        if now.input.tap_to_click != before.input.tap_to_click {
            host::persist_tap_to_click(now.input.tap_to_click);
            host::apply_tap_to_click(now.input.tap_to_click);
        }
        if now.wallpaper.source != before.wallpaper.source {
            self.apply_background(cx);
        }
        self.update_bar(cx);
        self.redraw_all(cx);
    }

    /// Which tray icons are the node services' own.
    pub(super) fn service_trays(&self, trays: &[shell::bar::BarTray]) -> Vec<(shell::bar::TrayId, MenuBarModule)> {
        let Some(state) = self.state.as_ref() else { return Vec::new() };
        trays.iter().filter_map(|tray| {
            let shell::bar::TrayId::App { client, .. } = tray.id else { return None };
            let module = match state.clients.get(&client)?.app.as_str() {
                clients::HUB_SERVICE_APP => MenuBarModule::AiHub,
                clients::DEVHUB_SERVICE_APP => MenuBarModule::Devhub,
                _ => return None,
            };
            Some((tray.id, module))
        }).collect()
    }

    /// Hands the Control Center what only the WM knows.
    pub(super) fn sync_control_center(&mut self, cx: &mut Cx) {
        // it can open before the first tick has looked at the JIT
        #[cfg(not(target_arch = "wasm32"))]
        if self.domains.jit.report().is_none() && jit_cache::prewarm_o3_available() { return self.look_at_jit(cx); }
        let running = |app: &str| self.state.as_ref().is_some_and(|state| {
            state.clients.values().any(|s| s.service && s.app == app && s.closing.is_none())
        });
        let status = shell::panels::ControlCenterStatus {
            ai_hub_running: running(clients::HUB_SERVICE_APP),
            devhub_running: running(clients::DEVHUB_SERVICE_APP),
            do_not_disturb: self.do_not_disturb,
            voice_listening: self.voice.ctl.mic_live(),
            #[cfg(not(target_arch = "wasm32"))]
            prewarm: self.domains.jit.report().map(str::to_string),
            #[cfg(target_arch = "wasm32")]
            prewarm: None,
            #[cfg(not(target_arch = "wasm32"))]
            jit_launches: self.domains.jit.launches().cloned().collect(),
            #[cfg(target_arch = "wasm32")]
            jit_launches: Vec::new(),
        };
        if let Some(mut panel) = self.ui.widget(cx, ids!(shell_panel)).borrow_mut::<shell::panels::ShellPanel>() {
            if panel.control != status {
                panel.control = status;
                // drawn only by the panels that show it
                use crate::shell::panels::PanelKind;
                if matches!(panel.open, Some(PanelKind::ControlCenter | PanelKind::Jit)) {
                    panel.redraw(cx);
                }
            }
        }
    }

    /// The JIT is looked at on the WM's one-second tick, and on a quicker timer of its own while it
    /// compiles or Control Center shows it.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn jit_status_event(&mut self, cx: &mut Cx, event: &Event) {
        let Event::Timer(timer) = event else { return };
        let own = self.domains.jit.timer.is_timer(timer).is_some();
        if own { self.domains.jit.timer = Timer::empty(); }
        let idle = self.domains.jit.timer.is_empty() && self.tick.is_timer(timer).is_some();
        if jit_cache::prewarm_o3_available() && (own || idle) { self.look_at_jit(cx); }
    }

    /// Reads the JIT's report now, where there is a pre-warm to ask, and shows it.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn look_at_jit(&mut self, cx: &mut Cx) {
        if jit_cache::prewarm_o3_available() { self.domains.jit.look(host::now()); }
        self.show_jit(cx);
    }

    /// Shows the JIT as last seen in the menu bar, Control Center and the JIT panel, and looks
    /// again soon while it compiles or a panel shows it. At rest only the WM's tick looks.
    #[cfg(not(target_arch = "wasm32"))]
    fn show_jit(&mut self, cx: &mut Cx) {
        let jit = &mut self.domains.jit;
        let shown = matches!(self.shell_panel_open, Some(BarModule::ControlCenter | BarModule::Jit));
        if (jit.active() || shown) && jit.timer.is_empty() && jit_cache::prewarm_o3_available() {
            jit.timer = cx.start_timeout(jit_cache::JIT_POLL_ACTIVE);
        }
        if jit.badge() != self.bar_sample.jit.as_ref() {
            self.bar_sample.jit = jit.badge().cloned();
            self.refresh_bar(cx);
        }
        self.sync_control_center(cx);
    }

    /// A domain's launch as the JIT's item and panel show it: compiling, waiting for the JIT,
    /// or (`None`) running on its own, ended or closed.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn jit_launch(&mut self, cx: &mut Cx, domain: u32, launch: Option<jit_cache::JitLaunch>) {
        if self.domains.jit.set_launch(domain, launch, host::now()) { self.show_jit(cx); }
    }

    /// A pre-warm button (the JIT panel's, the Control Center card's): ask the host, then look
    /// again so the panels show its answer.
    pub(super) fn run_prewarm(&mut self, cx: &mut Cx, action: jit_cache::PrewarmAction) {
        if let Err(e) = action.run() { log!("wm: O3 pre-warm: {e}"); }
        #[cfg(not(target_arch = "wasm32"))]
        self.look_at_jit(cx);
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
    }

    /// The sheet the desktop wears, as a picker offers it (its light one).
    pub(super) fn current_desktop_sheet(&mut self) -> &'static desktop_style::SheetEntry {
        let family = self.state_mut().style.target;
        self.stylesheet
            .as_ref()
            .and_then(|sheet| desktop_style::find(&sheet.name))
            .map(|entry| entry.light())
            .unwrap_or_else(|| family.sheet(false))
    }
    pub(super) fn load_dock(&mut self, cx: &mut Cx) {
        self.dock_request = Some(cx.storage(host::STORAGE).get(cx, dock_layout::DOCK_KEY));
        let state = self.state_mut();
        let launchers = shell::launcher::apps(&state.launchable);
        let dock = Arc::make_mut(&mut state.style.dock);
        for id in &mut dock.dock_pinned {
            if id == "browser" && launchers.iter().any(|a| a.id == "apps.wl.chromium") {
                *id = "wl.chromium".into();
            }
        }
        dock.dock_pinned.retain(|id| launchers.iter().any(|a| a.id.strip_prefix("apps.") == Some(id.as_str())));
    }

    pub(super) fn dock_response(&mut self, cx: &mut Cx, responses: &[StorageResponse]) {
        let Some(id) = self.dock_request else { return };
        let Some(response) = responses.iter().find(|r| r.request_id == id) else { return };
        self.dock_request = None;
        let Ok(StorageResult::Value(Some(bytes))) = &response.result else { return };
        let Some(dock) = DockSettings::from_document(bytes) else { return };
        self.cancel_dock_grab(cx);
        self.state_mut().style.dock = Arc::new(dock);
        self.apply_shelf_reserve(cx);
        self.redraw_all(cx);
    }

    fn save_dock(&mut self, cx: &mut Cx) {
        self.dock_request = None;
        let doc = self.state_mut().style.dock.serialize_json();
        cx.storage(host::STORAGE).set(cx, dock_layout::DOCK_KEY, doc.into_bytes());
    }

    pub(super) fn edit_dock(&mut self, cx: &mut Cx, app: &str, change: DockDrop) {
        if change == DockDrop::Cancel { return; }
        Arc::make_mut(&mut self.state_mut().style.dock).apply(app, change);
        self.save_dock(cx);
        self.redraw_all(cx);
    }

    fn resize_dock(&mut self, cx: &mut Cx, size: f64) {
        let state = self.state_mut();
        if state.style.dock.dock_icon_size == size { return; }
        Arc::make_mut(&mut state.style.dock).dock_icon_size = size;
        let reserve = state.shelf_reserve();
        for screen in &mut state.screens.screens {
            screen.layout.desktop.shelf_reserve = reserve;
        }
        self.redraw_all(cx);
    }

    fn cancel_dock_grab(&mut self, cx: &mut Cx) -> bool {
        let shelf = self.ui.widget(cx, ids!(desktop_shelf));
        let Some(grab) = shelf.borrow_mut::<DesktopShelf>().and_then(|mut s| s.grab.take()) else { return false };
        if let DockGrab::Resize { size, .. } = grab { self.resize_dock(cx, size); }
        cx.set_cursor(MouseCursor::Default);
        self.dock_autohide_refresh(cx);
        self.redraw_all(cx);
        true
    }

    /// Keep a pressed icon or divider ahead of the VR mapper, snap targets
    /// and client input, even when the pointer leaves the glass.
    pub(super) fn dock_grab_event(&mut self, cx: &mut Cx, event: &Event) -> bool {
        let (p, release) = match event {
            Event::WindowLostFocus(_) => { self.cancel_dock_grab(cx); return false; }
            Event::KeyDown(e) if e.key_code == KeyCode::Escape => return self.cancel_dock_grab(cx),
            Event::MouseMove(e) => (e.abs, false),
            Event::MouseUp(e) if e.button.contains(MouseButton::PRIMARY) => (e.abs, true),
            Event::MouseDown(_) | Event::MouseUp(_) | Event::Scroll(_) => {
                return self.ui.widget(cx, ids!(desktop_shelf)).borrow::<DesktopShelf>().is_some_and(|s| s.grab.is_some());
            }
            _ => return false,
        };
        let shelf = self.ui.widget(cx, ids!(desktop_shelf));
        let Some(mut s) = shelf.borrow_mut::<DesktopShelf>() else { return false };
        let Some(grab) = s.grab.as_mut() else { return false };
        grab.update(p);
        cx.set_cursor(grab.cursor());
        let resize = match *grab {
            DockGrab::Resize { start_y, size } => Some(dock_layout::resized_icon(size, p.y - start_y)),
            _ => None,
        };
        s.redraw(cx);
        let released = if release { s.grab.take() } else { None };
        drop(s);
        if let Some(size) = resize { self.resize_dock(cx, size); }
        let Some(grab) = released else { return true };
        cx.set_cursor(MouseCursor::Default);
        match grab {
            DockGrab::Resize { size, .. } => {
                if self.state_mut().style.dock.dock_icon_size != size { self.save_dock(cx); }
            }
            DockGrab::Icon { app, target: Some(target), .. } => self.edit_dock(cx, &app, target),
            DockGrab::Icon { app, .. } => self.activate_shelf(cx, ShelfHit::App(app)),
        }
        self.dock_autohide_refresh(cx);
        true
    }

    /// Switch the dock's auto-hide, and remember it.
    pub(super) fn set_dock_autohide(&mut self, cx: &mut Cx, on: bool) {
        let now = host::now();
        self.state_mut().dock_autohide.set_enabled(on, now);
        host::persist_dock_autohide(cx, on);
        self.record_os_setting(OsSettingsCommand::SetDockAutoHide(on));
        self.apply_shelf_reserve(cx);
        self.dock_autohide_refresh(cx);
        self.redraw_all(cx);
    }
    /// Every screen's maximised windows follow the dock's reserve.
    fn apply_shelf_reserve(&mut self, cx: &mut Cx) {
        let area = self.desk_area(cx);
        let state = self.state_mut();
        let reserve = state.shelf_reserve();
        for s in state.screens.screens.iter_mut() {
            s.layout.desktop.shelf_reserve = reserve;
            for c in s.layout.all_clients() {
                s.layout.ensure_desktop(c, area);
            }
        }
    }
    /// The pointer and the dock's timer, before anything else sees the event.
    pub(super) fn dock_autohide_event(&mut self, cx: &mut Cx, event: &Event) {
        if self.state.is_none() {
            return;
        }
        // A delay armed before any pointer event (the dock of a restart).
        if self.dock_autohide_timer.is_empty() {
            if let Some(at) = self.state_mut().dock_autohide.deadline() {
                self.dock_autohide_timer = cx.start_timeout((at - host::now()).max(0.0));
            }
        }
        match event {
            Event::MouseMove(e) => {
                self.dock_pointer = e.abs;
                self.dock_autohide_refresh(cx);
            }
            Event::MouseUp(_) => self.dock_autohide_refresh(cx),
            Event::Timer(t) if self.dock_autohide_timer.is_timer(t).is_some() => {
                self.dock_autohide_timer = Timer::empty();
                self.state_mut().dock_autohide.fire(host::now());
                self.dock_autohide_refresh(cx);
                self.redraw_all(cx);
            }
            _ => {}
        }
    }
    /// Tell the dock's auto-hide where the pointer is and whether a menu or
    /// a drag holds it, then wake for its next deadline.
    pub(super) fn dock_autohide_refresh(&mut self, cx: &mut Cx) {
        let Some(state) = self.state.as_ref().filter(|s| s.dock_autohides()) else { return };
        let shelf = self.ui.widget(cx, ids!(desktop_shelf));
        let Some((zone, grabbed)) = shelf.borrow::<DesktopShelf>()
            .filter(|s| s.screen_rect().size.x > 0.0 && s.screen_rect().size.y > 0.0)
            .map(|s| (s.dock_zone(state), s.grab.is_some())) else { return };
        let menu_open = self.ui.widget(cx, ids!(shell_menu)).borrow::<ShellMenu>().is_some_and(|m| m.is_open());
        let busy = grabbed || menu_open || self.drag.is_some() || self.div_drag.is_some();
        let p = self.dock_pointer;
        let now = host::now();
        let state = self.state_mut();
        let was = state.dock_autohide.deadline();
        let over = zone.over(state.dock_autohide.is_out(), p.x, p.y);
        state.dock_autohide.update(now, over, busy);
        let due = state.dock_autohide.deadline();
        if due != was || due.is_none() != self.dock_autohide_timer.is_empty() {
            cx.stop_timer(self.dock_autohide_timer);
            self.dock_autohide_timer = match due {
                Some(at) => cx.start_timeout((at - now).max(0.0)),
                None => Timer::empty(),
            };
        }
    }
    /// The WM supplies commands it can dispatch to the focused window or
    /// the desktop. Hosted apps need not publish a native menu.
    pub(super) fn open_menu_bar_menu(&mut self, cx: &mut Cx, seg: usize, module: BarModule) {
        use shell::bar::AppMenu;
        use shell::menu::{MenuKind, MenuRow};
        let Some(anchor) = self.bar_module_rect(cx, seg, module) else { return };
        let widget = self.ui.widget(cx, ids!(shell_menu));
        if widget.borrow::<ShellMenu>().is_some_and(|m| m.is_open() && m.anchor == Some(anchor)) {
            return self.close_shell_menu(cx);
        }
        let client = self.bar_focused_client(seg);
        let mut rows = Vec::new();
        let mut add = |title: &str, target: &str, needs_window: bool| rows.push(MenuRow {
            label: title.into(), detail: String::new(), icon: None, target: target.into(),
            kind: MenuKind::Action, disabled: needs_window && client.is_none(), has_children: false, divider: false,
        });
        match module {
            BarModule::Menu | BarModule::AppMenu(AppMenu::Application) => {
                add("Applications…", "menubar.apps", false);
                add("System Settings…", "system.settings", false);
                add("Theme…", "menubar.theme", false);
                if let Some(id) = client {
                    add("Hide Window", &format!("window-menu.hide:{id}"), true);
                    add("Close Window", &format!("window-menu.close:{id}"), true);
                }
            }
            BarModule::AppMenu(AppMenu::File) => {
                add("Open Files", "apps.files", false);
                if let Some(id) = client {
                    if let Some(slot) = self.state_mut().clients.get(&id) {
                        add("New Window", &format!("window-menu.new:{}", slot.app), true);
                    }
                    add("Close Window", &format!("window-menu.close:{id}"), true);
                }
            }
            BarModule::AppMenu(AppMenu::Edit) => {
                add("Undo", "menubar.undo", true);
                add("Redo", "menubar.redo", true);
                add("Select All", "menubar.select-all", true);
            }
            BarModule::AppMenu(AppMenu::View) => {
                add("Toggle Dark Mode", "desktop.appearance", false);
                add("Change Background", "style.background", false);
                let autohide = self.state_mut().dock_autohide.enabled;
                add(if autohide { "Keep Dock Visible" } else { "Auto-Hide Dock" }, "desktop.autohide-dock", false);
                add("Enter Full Screen", "desktop.window-fullscreen", true);
            }
            BarModule::AppMenu(AppMenu::Window) => {
                add("Maximize", "desktop.window-maximise", true);
                add("Restore", "desktop.window-restore", true);
                for (id, slot) in crate::desktop::dock_windows(self.state_mut()) {
                    add(slot.display_title(), &format!("window-menu.show:{id}"), false);
                }
            }
            BarModule::AppMenu(AppMenu::Help) => add("Keyboard Shortcuts", "menubar.keys", false),
            _ => return,
        }
        self.bar_press_segment = seg;
        self.open_shell_menu(cx, "menubar", MenuSkin::Menu);
        self.menu_screen = self.bar_screen(seg);
        let Some(mut menu) = widget.borrow_mut::<ShellMenu>() else { return };
        menu.anchor = Some(anchor);
        menu.model.rows = rows;
    }

    pub(super) fn menu_bar_command(&mut self, cx: &mut Cx, command: &str) {
        self.close_shell_menu(cx);
        let key_code = match command {
            "apps" => return self.toggle_launcher(cx),
            "theme" => return self.open_style_menu(cx),
            "keys" => return self.do_action(cx, WmAction::Keybindings),
            "undo" | "redo" => KeyCode::KeyZ,
            "select-all" => KeyCode::KeyA,
            _ => return,
        };
        let logo = cfg!(target_vendor = "apple");
        let key = KeyEvent {
            key_code, modifiers: KeyModifiers { logo, control: !logo, shift: command == "redo", alt: false },
            ..Default::default()
        };
        let desk = self.desk(cx);
        let mut scope = Scope::with_data(self.state_mut());
        desk.handle_event(cx, &Event::KeyDown(key), &mut scope);
        desk.handle_event(cx, &Event::KeyUp(key), &mut scope);
    }

    pub(super) fn open_style_menu(&mut self, cx: &mut Cx) {
        {
            let state = self.state_mut();
            let (autohide, dark) = (state.dock_autohide.enabled, state.style.target.supports_dark().then_some(state.style.dark));
            if let Some(mut menu) = self.ui.widget(cx, ids!(shell_menu)).borrow_mut::<ShellMenu>() {
                menu.model.dock_autohide = autohide;
                menu.model.dark_choice = dark;
                menu.model.tap_to_click = host::load_tap_to_click();
            }
        }
        let style = self.state_mut().style.target;
        let anchor = if style.mobile() {
            self.ui.widget(cx, ids!(phone_controls)).borrow::<crate::mobile_surface::PhoneSurface>()
                .and_then(|bar| bar.hit_rect(&crate::mobile::PhoneHit::Style))
        } else if style == DesktopStyle::Macos {
            self.bar_module_rect(cx, self.bar_press_segment, BarModule::Menu)
        } else if style == DesktopStyle::Windows {
            self.bar_module_rect(cx, self.bar_press_segment, BarModule::ControlCenter)
        } else {
            self.bar_module_rect(cx, self.bar_press_segment, BarModule::Style)
        };
        self.open_shell_menu(cx, "desktop", MenuSkin::Menu);
        if anchor.is_some() {
            self.menu_screen = self.bar_screen(self.bar_press_segment);
        }
        let active = format!("desktop.{}", self.current_desktop_sheet().id);
        if let Some(mut menu) = self.ui.widget(cx, ids!(shell_menu)).borrow_mut::<ShellMenu>() {
            menu.anchor = anchor;
            if let Some(index) = menu.model.rows.iter().position(|row| row.target == active) {
                menu.model.sel = index;
            }
        }
    }
    pub(super) fn toggle_launcher(&mut self, cx: &mut Cx) {
        let open = self
            .ui
            .widget(cx, ids!(shell_menu))
            .borrow::<ShellMenu>()
            .is_some_and(|m| m.is_open());
        if open {
            self.close_shell_menu(cx);
        } else {
            let path = match self.state_mut().style.target {
                DesktopStyle::Omarchy => "",
                DesktopStyle::Windows2000 => "start",
                _ => "apps",
            };
            self.open_shell_menu(cx, path, MenuSkin::Launcher);
        }
    }
    pub(super) fn minimize_desktop(&mut self, cx: &mut Cx, client: ClientId) {
        let layout = self.state_mut().layout_of_mut(client);
        if let Some(w) = layout.desktop.get_mut(client) {
            w.minimized = true;
        }
        let next = layout
            .desktop
            .windows
            .iter()
            .rev()
            .find(|w| !w.minimized && layout.workspace_of(w.client) == Some(layout.active))
            .map(|w| w.client);
        layout.workspaces[layout.active].focus = next;
        if let Some(next) = next {
            self.focus_client(cx, next);
        }
        self.update_bar(cx);
        self.redraw_all(cx);
    }
    pub(super) fn apply_snap(&mut self, cx: &mut Cx, client: ClientId, zone: crate::snap::Zone) {
        if let Some(w)=self.state_mut().layout_of_mut(client).desktop.get_mut(client) {
            w.maximized=zone==crate::snap::Zone::Maximize;
            w.snap=(!w.maximized).then_some(zone);
            w.minimized=false;
        }
        self.state_mut().snap.clear();
        self.focus_client(cx,client);
        self.redraw_all(cx);
        log!("wm: snapped client {} to {:?}",client,zone);
    }
    pub(super) fn snap_event(&mut self, cx: &mut Cx, event: &Event) -> bool {
        if !crate::snap::zones_enabled(self.state_mut().style.target) || self.drag.is_some() || self.div_drag.is_some() {return false;}
        if let Some(client)=self.state_mut().snap.picker.as_ref().map(|p|p.client) {
            let state=self.state_mut();
            let layout=state.layout_of(client);
            if layout.workspace_of(client)!=Some(layout.active) || layout.desktop.minimized(client) {
                state.snap.clear();cx.stop_timer(self.snap_hover_timer);self.redraw_all(cx);
            }
        }
        if self.snap_hover_timer.is_event(event).is_some() {
            if let Some((client,anchor))=self.state_mut().snap.hovered {
                let screen = self.state_mut().screen_under(anchor.pos.x, anchor.pos.y);
                let area = self.screen_area(cx, screen);
                self.state_mut().snap.picker=Some(crate::snap::Picker::new(client,area,Some(anchor)));
                self.state_mut().snap.area=Some(area);
                self.redraw_all(cx);
            }
            return false;
        }
        if matches!(event,Event::KeyDown(e) if e.key_code==KeyCode::Escape) && self.state_mut().snap.picker.is_some() {
            self.state_mut().snap.clear();cx.stop_timer(self.snap_hover_timer);self.redraw_all(cx);return true;
        }
        let p=match event {Event::MouseMove(e)=>e.abs,Event::MouseDown(e)=>e.abs,Event::MouseUp(e)=>e.abs,_=>return false};
        if matches!(event,Event::MouseDown(_)) {cx.stop_timer(self.snap_hover_timer);}
        let picker=self.state_mut().snap.picker.clone();
        if let Some(picker)=picker {
            if picker.bounds.contains(p) {
                let hit=picker.hit(p);
                if self.state_mut().snap.preview!=hit {self.state_mut().snap.preview=hit;self.redraw_all(cx);}
                if matches!(event,Event::MouseDown(e) if e.button.contains(MouseButton::PRIMARY)) {
                    if let Some(zone)=hit {self.apply_snap(cx,picker.client,zone);}
                }
                return true;
            }
            let on_anchor=self.state_mut().snap.hovered.is_some_and(|(client,r)|client==picker.client && r.contains(p));
            if (!picker.near(p) && !on_anchor) || matches!(event,Event::MouseDown(_)) {
                self.state_mut().snap.clear();self.redraw_all(cx);
            }
        }
        let focused = self.state_mut().layout().focused_client();
        let hovered = self.desk(cx).borrow::<WmDesk>().and_then(|desk| desk.snap_anchor(p, focused));
        if self.state_mut().snap.hovered!=hovered {
            cx.stop_timer(self.snap_hover_timer);
            self.state_mut().snap.hovered=hovered;
            if hovered.is_some() && matches!(event,Event::MouseMove(_)) {self.snap_hover_timer=cx.start_timeout(0.45);}
        }
        false
    }
    pub(super) fn activate_shelf(&mut self, cx: &mut Cx, hit: ShelfHit) {
        match hit {
            ShelfHit::Launcher => self.toggle_launcher(cx),
            ShelfHit::Module(module) => {
                let seg = self.state_mut().screens.main;
                let shelf = self.ui.widget(cx, ids!(desktop_shelf));
                cx.widget_action(shelf.widget_uid(), ShellBarAction::Press(seg, module));
            }
            ShelfHit::Splitter => {}
            ShelfHit::App(app) => {
                let existing = {
                    let s = self.state_mut();
                    // The app's window on any screen, the active one first.
                    let active = s.screens.active;
                    std::iter::once(active)
                        .chain((0..s.screens.live_count()).filter(|i| *i != active))
                        .find_map(|i| {
                            s.layout_at(i)
                                .desktop
                                .windows
                                .iter()
                                .rev()
                                .find(|w| s.clients.get(&w.client).is_some_and(|c| c.app == app
                                    && c.is_dock_instance() && !c.is_preview && c.closing.is_none()))
                                .map(|w| w.client)
                        })
                };
                if let Some(c) = existing {
                    self.restore_desktop(cx, c);
                } else {
                    self.launch_app(cx, &app);
                }
            }
            ShelfHit::More(shown) => self.open_dock_overflow(cx, shown),
            ShelfHit::Window(c) => {
                if self.state_mut().layout().focused_client() == Some(c)
                    && !self.state_mut().layout_of(c).desktop.minimized(c)
                {
                    self.minimize_desktop(cx, c);
                } else {
                    self.restore_desktop(cx, c);
                }
            }
            ShelfHit::ShowDesktop => {
                let layout = self.state_mut().layout_mut();
                let clients = layout.clients_on(layout.active);
                let hide = clients.iter().any(|c| !layout.desktop.minimized(*c));
                for c in clients {
                    if let Some(w) = layout.desktop.get_mut(c) {
                        w.minimized = hide;
                    }
                }
                self.redraw_all(cx);
            }
        }
    }

    fn open_shelf_window_menu(&mut self, cx: &mut Cx, hit: ShelfHit, anchor: Rect) {
        let state = self.state_mut();
        let windows: Vec<_> = desktop::dock_windows(state).into_iter().filter(|(client, slot)| {
            match &hit {
                ShelfHit::App(app) => slot.app == *app,
                ShelfHit::Window(window) => *client == *window,
                _ => false,
            }
        }).map(|(client, slot)| (client, slot.display_title().to_string())).collect();
        let app = if let ShelfHit::App(id) = &hit {
            let pinned = (state.style.target == DesktopStyle::Macos).then(|| state.style.dock.dock_pinned.contains(id));
            // Foreign launchers always focus an existing window.
            let launchable = clients::find_app(id).is_some_and(|app| state.launchable.allows(&app))
                || (windows.is_empty() && wayland_host::menu_apps().iter().any(|(app, _)| app == id));
            Some(shell::menu::DockMenu { id, pinned, launchable })
        } else { None };
        if windows.is_empty() && app.as_ref().is_none_or(|a| a.pinned.is_none() && !a.launchable) { return; }
        self.menu_screen = state.screens.main;
        if let Some(mut menu) = self.ui.widget(cx, ids!(shell_menu)).borrow_mut::<ShellMenu>() {
            menu.open_window_menu(cx, &windows, app, anchor);
        }
        self.dock_autohide_refresh(cx);
        self.redraw_all(cx);
    }
    pub(super) fn restore_desktop(&mut self, cx: &mut Cx, client: ClientId) {
        if let Some(w) = self.state_mut().layout_of_mut(client).desktop.get_mut(client) {
            w.minimized = false;
        }
        self.state_mut().layout_of_mut(client).raise_float(client);
        self.focus_client(cx, client);
        self.redraw_all(cx);
    }
    pub(super) fn desktop_key(&mut self, cx: &mut Cx, e: &KeyEvent) -> bool {
        let style = self.state_mut().style.target;
        if !style.floating() {
            return false;
        }
        if e.key_code == KeyCode::Escape && e.modifiers.control {
            self.toggle_launcher(cx);
            return true;
        }
        if e.key_code == KeyCode::F4 && e.modifiers.alt {
            if let Some(c) = self.state_mut().layout().focused_client() {
                self.request_close(cx, c);
            }
            return true;
        }
        if style == DesktopStyle::Macos
            && e.modifiers.control
            && !e.modifiers.logo
            && !e.modifiers.alt
            && !e.modifiers.shift
        {
            match e.key_code {
                KeyCode::ArrowUp => {
                    self.spaces_strip_toggle(cx);
                    return true;
                }
                KeyCode::ArrowLeft | KeyCode::ArrowRight if self.state_mut().layout().spaces.len() > 1 => {
                    self.spaces_slide(cx, if e.key_code == KeyCode::ArrowRight { 1 } else { -1 });
                    return true;
                }
                _ => {}
            }
        }
        if !super_chord(&e.modifiers) {
            return false;
        }
        if e.key_code == KeyCode::KeyD && style != DesktopStyle::Macos {
            self.activate_shelf(cx, ShelfHit::ShowDesktop);
            return true;
        }
        let Some(client) = self.state_mut().layout().focused_client() else {
            return false;
        };
        if e.key_code == KeyCode::KeyM {
            self.minimize_desktop(cx, client);
            return true;
        }
        // Super+Z is the app's undo (the Mac-style editing keys): the snap
        // picker opens from the maximise button.
        if style == DesktopStyle::Windows {
            match e.key_code {
                KeyCode::ArrowUp => self.maximise_toggle(cx, client),
                KeyCode::ArrowDown => {
                    if self
                        .state_mut()
                        .layout()
                        .desktop
                        .get(client)
                        .is_some_and(|w| w.maximized)
                    {
                        self.maximise_toggle(cx, client);
                    } else {
                        self.minimize_desktop(cx, client);
                    }
                }
                KeyCode::ArrowLeft | KeyCode::ArrowRight => {
                    self.apply_snap(cx,client,if e.key_code==KeyCode::ArrowRight {crate::snap::Zone::Right}else{crate::snap::Zone::Left});
                }
                _ => return false,
            }
            return true;
        }
        false
    }
    /// Called before child input dispatch; coordinates are from the last drawn
    /// frame, including the interpolated title bar and shelf rectangles.
    pub(super) fn desktop_pointer(&mut self, cx: &mut Cx, event: &Event, physical: Option<Vec2d>) -> bool {
        if matches!(event, Event::TextInput(_) | Event::KeyUp(_)) && self.state_mut().style.target == DesktopStyle::Windows {
            let consumed = self.ui.widget(cx, ids!(shell_menu)).borrow_mut::<ShellMenu>()
                .is_some_and(|mut menu| menu.start_input(cx, event));
            // Like shell_menu_key, invalidate the desktop's cached overlay.
            if consumed { self.redraw_all(cx); }
            return consumed;
        }
        if let Event::Actions(actions) = event {
            // Quick Settings and the Control Center
            if matches!(self.state_mut().style.target, DesktopStyle::Windows | DesktopStyle::Macos) {
                if !self.prewarm_card_action(cx, actions) { self.quick_settings_actions(cx, actions); }
            }
            return false;
        }
        if self.drag.is_some() || self.div_drag.is_some() {
            return false;
        }
        let p = match event {
            Event::MouseDown(e) => e.abs,
            Event::MouseMove(e) => e.abs,
            Event::MouseUp(e) => e.abs,
            Event::Scroll(e) => e.abs,
            _ => return false,
        };
        let shelf = self.ui.widget(cx, ids!(desktop_shelf));
        // Window input may have passed through the VR desktop camera;
        // the shell's shelf keeps its ordinary screen coordinates.
        let shelf_point = physical.unwrap_or(p);
        let (hit, inside) = if let Some(mut s) = shelf.borrow_mut::<DesktopShelf>() {
            (s.hover_at(cx, shelf_point), s.contains(shelf_point))
        } else {
            (None, false)
        };
        let chrome_hit = self.desk(cx).borrow_mut::<WmDesk>()
            .and_then(|mut d| d.chrome_pointer(cx, (!inside).then_some(p)));
        if let Event::MouseUp(e) = event {
            if e.button.contains(MouseButton::PRIMARY) {
                let pressed = self.desk(cx).borrow_mut::<WmDesk>()
                    .and_then(|mut d| d.release_chrome(cx));
                if let Some((client, control)) = pressed {
                    if chrome_hit == Some((client, control)) {
                        match control {
                            ChromeHit::Close => self.request_close(cx, client),
                            ChromeHit::Minimize => self.minimize_desktop(cx, client),
                            // Use the same maximise policy as an app-drawn caption.
                            ChromeHit::Maximize => {
                                let state = self.own_chrome_state(client);
                                self.window_action(cx, client, crate::own_chrome::green_button(state));
                            }
                            _ => {}
                        }
                    }
                    return true;
                }
            }
        }
        if inside {
            cx.set_cursor(match hit {
                Some(ShelfHit::Splitter) => MouseCursor::NsResize,
                Some(ShelfHit::App(_) | ShelfHit::Module(_)) => MouseCursor::Hand,
                _ => MouseCursor::Default,
            });
            if let (Event::MouseDown(e), Some(hit)) = (event, hit) {
                if e.button.contains(MouseButton::PRIMARY) {
                    let dock = &self.state_mut().style.dock;
                    if shelf.borrow_mut::<DesktopShelf>().is_some_and(|mut s| s.begin_grab(cx, &hit, shelf_point, dock)) {
                        self.dock_autohide_refresh(cx);
                    } else {
                        self.activate_shelf(cx, hit);
                    }
                } else if e.button.contains(MouseButton::SECONDARY) {
                    let anchor = shelf.borrow_mut::<DesktopShelf>().and_then(|mut s| {
                        s.clear_hover(cx);
                        s.anchor(&hit)
                    });
                    if let Some(anchor) = anchor { self.open_shelf_window_menu(cx, hit, anchor); }
                }
            }
            return true;
        }
        let Some((client, hit)) = chrome_hit else { return false };
        // A boot card may be a floating window even on a tiling desktop.
        let state = self.state_mut();
        if state.style.target.mobile() || (!state.style.target.floating() && !state.layout_of(client).is_float(client)) {
            return false;
        }
        if let Event::MouseMove(_) = event {
            cx.set_cursor(match hit {
                ChromeHit::Resize(0, _) => MouseCursor::NsResize,
                ChromeHit::Resize(_, 0) => MouseCursor::EwResize,
                ChromeHit::Resize(x, y) if x == y => MouseCursor::NwseResize,
                ChromeHit::Resize(_, _) => MouseCursor::NeswResize,
                _ => MouseCursor::Default,
            });
        }
        if let Event::MouseDown(e) = event {
            if e.button.contains(MouseButton::PRIMARY) {
                match hit {
                    ChromeHit::Close | ChromeHit::Minimize | ChromeHit::Maximize => {
                        if let Some(mut desk) = self.desk(cx).borrow_mut::<WmDesk>() {
                            desk.press_chrome(cx, (client, hit));
                        }
                    }
                    ChromeHit::Title => {
                        let now = crate::host::now();
                        let double = self.title_press.is_some_and(|(c, time, pos)| {
                            c == client && now - time < 0.35 && (pos - p).length() < 5.0
                        });
                        self.title_press = Some((client, now, p));
                        if double {
                            // Maximise in place, as on every caption (own_chrome.rs).
                            let state = self.own_chrome_state(client);
                            self.window_action(cx, client, crate::own_chrome::caption_double_click(state));
                        } else {
                            self.begin_drag_on(cx, client, p, false, false);
                        }
                    }
                    ChromeHit::Resize(x, y) => {
                        self.begin_drag_on(cx, client, p, true, false);
                        if let Some(d) = &mut self.drag {
                            d.resize_x = x != 0;
                            d.resize_y = y != 0;
                            d.grab_left = x < 0;
                            d.grab_top = y < 0;
                        }
                    }
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod appearance_tests {
    use super::*;

    #[test]
    fn maximized_windows_reach_the_top_without_a_bar() {
        let screen = LRect::new(0.0, 0.0, 1280.0, 720.0);
        for style in [DesktopStyle::Windows, DesktopStyle::Windows2000] {
            let area = screens::screen_area(screen, style.shelf_height(), desktop_gaps_out(style));
            let mut windows = desktop_layout::DesktopWindows::default();
            windows.ensure(1, area);
            windows.get_mut(1).unwrap().maximized = true;
            let shown = windows.rects(&[1], area)[0].1;
            assert_eq!(shown, LRect::new(0.0, 0.0, screen.w, screen.h - style.shelf_height()));
        }
        assert_eq!(desktop_gaps_out(DesktopStyle::Omarchy), desk::GAPS_OUT);
        assert_eq!(desktop_gaps_out(DesktopStyle::Macos), desk::GAPS_OUT);
    }

    #[test]
    fn warm_browser_appearance_matches_classic_and_omarchy_palettes() {
        assert!(!browser_appearance(DesktopStyle::Windows2000,true,""));
        for style in [DesktopStyle::Macos,DesktopStyle::Windows,DesktopStyle::Ios,DesktopStyle::Android] {
            assert!(browser_appearance(style,true,""));
            assert!(!browser_appearance(style,false,""));
        }
        assert!(browser_appearance(DesktopStyle::Omarchy,false,"background: #121212"));
        assert!(!browser_appearance(DesktopStyle::Omarchy,true,"background: #eeeeee"));
    }

    /// Startup applies the sheet `script_mod` installed without loading it again; a pick
    /// at run time loads its sheet each time, another look or the one worn now.
    #[test]
    fn startup_wears_the_installed_sheet_and_each_pick_loads_its_own() {
        // A sheet without files, so the test reads no checkout.
        fn bare(entry: &'static desktop_style::SheetEntry) -> desktop_style::StyleSheet {
            desktop_style::StyleSheet { name: entry.id.into(), family: entry.family, resources: String::new(),
                theme: format!("// {}", entry.id), widgets: String::new(), icons: Vec::new() }
        }
        let loads = std::cell::RefCell::new(Vec::new());
        let load = |entry: &'static desktop_style::SheetEntry| { loads.borrow_mut().push(entry.id); bare(entry) };
        let macos = DesktopStyle::Macos.sheet(false);
        let macos_dark = DesktopStyle::Macos.sheet(true);
        let windows = DesktopStyle::Windows.sheet(false);
        assert_ne!(macos_dark.id, macos.id, "the macOS family has a dark sheet");

        // What `script_mod` installs before the widgets register, read back as startup does.
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| desktop_style::install(vm, bare(macos_dark)));
        let worn = cx.with_vm(|vm| desktop_style::current(vm));
        assert_eq!(desktop_sheet(macos_dark, true, worn.clone(), load), bare(macos_dark));
        assert_eq!(desktop_sheet(macos, true, worn.clone(), load).name, macos_dark.id, "a look named by its light sheet resolves to the same worn one");
        assert!(loads.borrow().is_empty(), "the startup look is not loaded a second time");
        // A VM wearing another sheet than the look leaves the look to be loaded.
        assert_eq!(desktop_sheet(macos, false, worn, load).name, macos.id);
        assert_eq!(loads.take(), vec![macos.id]);

        // At run time: another look, the dark toggle, then the look worn now again.
        assert_eq!(desktop_sheet(windows, false, None, load).name, windows.id);
        assert_eq!(desktop_sheet(macos, true, None, load).name, macos_dark.id);
        assert_eq!(desktop_sheet(macos_dark, true, None, load).name, macos_dark.id);
        assert_eq!(loads.take(), vec![windows.id, macos_dark.id, macos_dark.id], "each pick loads its sheet once");
    }
}
