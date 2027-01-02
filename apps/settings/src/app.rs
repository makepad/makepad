//! The settings window: a sidebar with search, the pages beside it (or in
//! its place when the window is narrow), and the talk with the window
//! manager.

use crate::panes::wallpaper::{self, PageState, SourceTab};
use crate::panes::{self, desktop_dock, hardware, menubar, printers, Model, Out, Pane};
use crate::wire::{AiAction, AiState};
use makepad_wm_api::os_settings::{HardwareAction, PrintAction};
use makepad_wm_api::{WmEvent, WmRequest};
use makepad_widgets::*;

const NAV: [(LiveId, Pane); 10] = [
    (id!(nav_wallpaper), Pane::Wallpaper),
    (id!(nav_menubar), Pane::MenuBar),
    (id!(nav_dock), Pane::DesktopDock),
    (id!(nav_displays), Pane::Displays),
    (id!(nav_sound), Pane::Sound),
    (id!(nav_network), Pane::Network),
    (id!(nav_printers), Pane::Printers),
    (id!(nav_storage), Pane::Storage),
    (id!(nav_privacy), Pane::Privacy),
    (id!(nav_general), Pane::General),
];

/// The cards the search can leave out, with the heading over each.
const CARDS: [(&str, LiveId, LiveId); 8] = [
    ("card_appearance", id!(card_appearance), id!(card_appearance_heading)),
    ("card_wallpaper", id!(card_wallpaper), id!(card_wallpaper_heading)),
    ("card_modules", id!(card_modules), id!(card_modules_heading)),
    ("card_clock", id!(card_clock), id!(card_clock_heading)),
    ("card_access", id!(card_access), id!(card_access_heading)),
    ("card_dock", id!(card_dock), id!(card_dock_heading)),
    ("card_desktop", id!(card_desktop), id!(card_desktop_heading)),
    ("card_input", id!(card_input), id!(card_input_heading)),
];

/// The pane that `WmEvent::Open` or a launch argument names: `pane:<name>`.
pub fn pane_of_path(path: &str) -> Option<Pane> {
    Pane::from_name(path.strip_prefix("pane:")?)
}

#[derive(Script, ScriptHook, Widget)]
pub struct SettingsView {
    #[deref]
    view: View,
    #[rust]
    pub model: Model,
    #[rust]
    pane: Pane,
    #[rust]
    wall: PageState,
    #[rust]
    printers: printers::PageState,
    #[rust]
    hardware: hardware::PageState,
    /// The desktop was told a hardware page is up, so it keeps it current.
    #[rust]
    watching_hardware: bool,
    /// Runs out as the minute the page's clocks show ends.
    #[rust]
    minute: Timer,
    /// The desktop was told the printers page is up, so it looks for printers.
    #[rust]
    watching: bool,
    #[rust]
    query: String,
    #[rust]
    narrow: bool,
    /// A narrow window shows the page, not the list.
    #[rust]
    on_page: bool,
    /// Seated inside the window manager's own process.
    #[rust]
    pub in_module: bool,
    #[rust]
    asked: bool,
    /// The widgets no longer show the state.
    #[rust(true)]
    stale: bool,
}

impl SettingsView {
    pub fn pane(&self) -> Pane {
        self.pane
    }

    pub fn open_pane(&mut self, cx: &mut Cx, pane: Pane) {
        self.pane = pane;
        self.on_page = true;
        self.stale = true;
        self.hardware.confirm = None;
        self.hardware.crash = None;
        self.view.portal_list(cx, ids!(hardware_list)).set_first_id_and_scroll(0, 0.0);
        self.watch_pages(cx);
        self.view.redraw(cx);
    }

    /// Shows one source of wallpaper without choosing it.
    pub fn open_tab(&mut self, cx: &mut Cx, tab: SourceTab) {
        self.wall.tab = Some(tab);
        self.open_pane(cx, Pane::Wallpaper);
    }

    /// The vault passphrase typed here, for the desktop this window is part of: it takes it when
    /// the window asks it to unlock the vault, so the words never travel.
    pub fn take_passphrase(&mut self) -> Option<String> {
        self.hardware.take_passphrase()
    }

    /// The read-only `settings.state` answer.
    pub fn summary(&self) -> String {
        format!(
            "Showing {}. {}. Style {}, appearance {:?}, wallpaper {:?}.",
            self.pane.title(),
            if self.model.connected { "Connected to the desktop" } else { "Not connected to the desktop" },
            if self.model.settings.appearance.desktop_sheet.is_empty() { "default" } else { &self.model.settings.appearance.desktop_sheet },
            self.model.settings.appearance.theme_mode,
            self.model.settings.wallpaper.source,
        )
    }

    fn ask(&self, cx: &mut Cx, request: WmRequest) {
        if self.in_module {
            cx.action(request);
        } else {
            makepad_wm_api::send(cx, &request);
        }
    }

    fn send(&self, cx: &mut Cx, out: Out) {
        let request = match out {
            Out::Command(command) => WmRequest::SettingsApply { patch_json: command.to_json() },
            Out::Ai(action) => WmRequest::SettingsApply { patch_json: action.to_json() },
            Out::Print(action) => WmRequest::SettingsApply { patch_json: action.to_json() },
            Out::Hardware(action) => WmRequest::SettingsApply { patch_json: action.to_json() },
        };
        self.ask(cx, request);
    }

    /// Says when the pages that need watching come and go.
    fn watch_pages(&mut self, cx: &mut Cx) {
        let on = self.model.connected && hardware::is_hardware(self.pane);
        if on != self.watching_hardware {
            self.watching_hardware = on;
            self.send(cx, Out::Hardware(HardwareAction::Watch(on)));
        }
        let on = self.model.connected && self.pane == Pane::Printers;
        if on != self.watching {
            self.watching = on;
            self.send(cx, Out::Print(PrintAction::Watch(on)));
        }
    }

    fn connect(&mut self, cx: &mut Cx) {
        if !self.asked {
            self.asked = true;
            self.ask(cx, WmRequest::SettingsGet);
        }
    }

    fn on_wm_event(&mut self, cx: &mut Cx, event: &WmEvent) {
        match event {
            WmEvent::SettingsSnapshot { settings_json } => {
                let was = (self.model.connected, self.model.ai.state, self.model.ai.gallery.len(), self.model.ai.shipped.len());
                if !self.model.apply_snapshot(settings_json) {
                    log!("settings: the desktop sent settings this app cannot read");
                    return;
                }
                let now = (self.model.connected, self.model.ai.state, self.model.ai.gallery.len(), self.model.ai.shipped.len());
                if was != now {
                    wallpaper::rescan(&mut self.wall, &self.model);
                }
                if !was.0 && self.wall.tab == Some(SourceTab::Ai) {
                    self.send(cx, Out::Ai(AiAction::Refresh));
                }
                self.watch_pages(cx);
                self.stale = true;
                self.view.redraw(cx);
            }
            WmEvent::Open { path } => {
                if let Some(pane) = pane_of_path(path) {
                    self.open_pane(cx, pane);
                }
            }
            _ => {}
        }
    }

    fn found(&self) -> Vec<panes::Found> {
        panes::search(&self.query)
    }

    fn sync(&mut self, cx: &mut Cx) {
        let found = self.found();
        for (id, pane) in NAV {
            let row = self.view.widget(cx, &[id]);
            let hit = found.iter().find(|f| f.pane == pane);
            row.set_visible(cx, hit.is_some());
            row.widget(cx, ids!(selected)).set_visible(cx, pane == self.pane && !self.narrow);
            let labels = hit.map(|f| f.labels.join(", ")).unwrap_or_default();
            row.widget(cx, ids!(hits)).set_visible(cx, !labels.is_empty());
            row.label(cx, ids!(hits)).set_text(cx, &labels);
        }
        self.view.widget(cx, ids!(no_results)).set_visible(cx, found.is_empty());
        for (id, on) in [
            (id!(page_wallpaper), self.pane == Pane::Wallpaper),
            (id!(page_menubar), self.pane == Pane::MenuBar),
            (id!(page_dock), self.pane == Pane::DesktopDock),
            (id!(page_printers), self.pane == Pane::Printers),
            (id!(page_hardware), hardware::is_hardware(self.pane)),
        ] {
            self.view.widget(cx, &[id]).set_visible(cx, on);
        }
        // While searching, a pane found by its settings shows those cards.
        let cards = found.iter().find(|f| f.pane == self.pane).map(|f| f.cards.clone()).unwrap_or_default();
        for (name, card, heading) in CARDS {
            let on = self.query.trim().is_empty() || cards.is_empty() || cards.contains(&name);
            self.view.widget(cx, &[card]).set_visible(cx, on);
            self.view.widget(cx, &[heading]).set_visible(cx, on);
        }
        let windows = self.model.settings.appearance.desktop_sheet.starts_with("windows");
        let title = match self.pane {
            Pane::MenuBar if windows => "Taskbar Tray & Quick Settings",
            pane => pane.title(),
        };
        self.view.label(cx, ids!(page_title)).set_text(cx, title);
        self.view.widget(cx, ids!(offline_note)).set_visible(cx, !self.model.connected);
        let hosted_dark = std::env::var("MAKEPAD_WIDGET_STYLE").is_ok_and(|s| s.ends_with("-dark"));
        menubar::sync(&self.view, cx, &self.model);
        desktop_dock::sync(&self.view, cx, &self.model);
        wallpaper::sync(&self.view, cx, &self.model, &mut self.wall, hosted_dark);
    }

    /// Fits the columns to `width`.
    fn layout_for(&mut self, cx: &mut Cx, width: f64) {
        let narrow = panes::is_narrow(width);
        if narrow != self.narrow {
            self.narrow = narrow;
            self.stale = true;
        }
        let sidebar = self.view.widget(cx, ids!(sidebar));
        sidebar.set_visible(cx, !narrow || !self.on_page);
        if let Some(mut inner) = sidebar.borrow_mut::<View>() {
            inner.walk.width = if narrow { Size::fill() } else { Size::Fixed(240.0) };
        }
        self.view.widget(cx, ids!(detail)).set_visible(cx, !narrow || self.on_page);
        self.view.widget(cx, ids!(separator)).set_visible(cx, !narrow);
        self.view.widget(cx, ids!(back)).set_visible(cx, narrow && self.on_page);
    }

    fn on_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        for action in actions {
            if let Some(event) = action.downcast_ref::<WmEvent>() {
                if self.in_module {
                    let event = event.clone();
                    self.on_wm_event(cx, &event);
                }
            }
        }
        let mut changed = false;
        if let Some(query) = self.view.text_input(cx, ids!(search)).changed(actions) {
            self.query = query;
            let found = self.found();
            if !found.iter().any(|f| f.pane == self.pane) {
                if let Some(first) = found.first() {
                    self.pane = first.pane;
                }
            }
            changed = true;
        }
        for (id, pane) in NAV {
            if self.view.widget(cx, &[id]).as_view().finger_up(actions).is_some_and(|e| e.is_over) {
                self.open_pane(cx, pane);
                if pane == Pane::Wallpaper && self.wall.tab == Some(SourceTab::Ai) {
                    self.send(cx, Out::Ai(AiAction::Refresh));
                }
                changed = true;
            }
        }
        if self.view.button(cx, ids!(back)).clicked(actions) {
            self.on_page = false;
            changed = true;
        }
        let out = match self.pane {
            Pane::Wallpaper => wallpaper::actions(&self.view, cx, actions, &mut self.model, &mut self.wall),
            Pane::MenuBar => menubar::actions(&self.view, cx, actions, &mut self.model),
            Pane::DesktopDock => desktop_dock::actions(&self.view, cx, actions, &mut self.model),
            Pane::Printers => printers::actions(&self.view, cx, actions, &self.model, &mut self.printers),
            _ => {
                let asked = self.hardware.confirm.clone();
                let out = hardware::actions(&self.view, cx, actions, &mut self.model, &mut self.hardware);
                changed |= asked != self.hardware.confirm;
                out
            }
        };
        changed |= !out.is_empty();
        for out in out {
            // a window of its own has no desktop to take the passphrase: the desktop's own
            // System Settings opens for it instead
            if !self.in_module && out == Out::Hardware(HardwareAction::UnlockVault) {
                self.hardware.forget_passphrase();
            }
            if out == Out::Ai(AiAction::Generate) && self.model.connected {
                self.model.ai.state = AiState::Generating;
                self.model.ai.permille = 0;
                self.model.ai.stage = "Starting…".into();
            }
            self.send(cx, out);
        }
        // A tab looked at changes what shows without changing a setting.
        let tab_picked = self.view.segmented_control(cx, ids!(source)).selected(actions).is_some();
        if changed || tab_picked {
            self.stale = true;
            self.view.redraw(cx);
        }
    }
}

impl Widget for SettingsView {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.connect(cx);
        match event {
            Event::Custom(json) if !self.in_module => {
                if let Some(event) = WmEvent::parse(json) {
                    self.on_wm_event(cx, &event);
                }
            }
            Event::Signal => {
                if wallpaper::poll_import(&mut self.wall, &self.model) {
                    self.stale = true;
                    self.view.redraw(cx);
                }
            }
            _ => {}
        }
        if self.minute.is_event(event).is_some() {
            self.minute = Timer::empty();
            self.view.widget(cx, ids!(hardware_list)).redraw(cx);
        }
        if self.pane == Pane::Wallpaper {
            if let Some(paths) = wallpaper::drop_on(&self.view, cx, event) {
                wallpaper::import(cx, &mut self.wall, &self.model, paths);
                self.stale = true;
                self.view.redraw(cx);
            }
        }
        // What the page's widgets say comes back as `Event::Actions`, and is answered only there:
        // one click, one request.
        self.view.handle_event(cx, event, scope);
        if let Event::Actions(actions) = event {
            self.on_actions(cx, actions);
        }
        self.watch_pages(cx);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let width = cx.peek_walk_turtle(walk).size.x;
        if width.is_finite() && width > 0.0 {
            self.layout_for(cx, width);
        }
        if self.stale {
            self.stale = false;
            self.sync(cx);
        }
        while let Some(item) = self.view.draw_walk(cx, scope, walk).step() {
            let uid = item.widget_uid();
            let printer_list = self.view.widget(cx, ids!(printer_list)).widget_uid();
            let hardware_list = self.view.widget(cx, ids!(hardware_list)).widget_uid();
            let only = self.found().into_iter().find(|f| f.pane == self.pane).map(|f| f.cards).unwrap_or_default();
            if let Some(mut list) = item.borrow_mut::<PortalList>() {
                if uid == printer_list {
                    printers::draw_list(cx, scope, &mut list, &self.model, &mut self.printers);
                } else if uid == hardware_list {
                    hardware::draw_list(cx, scope, &mut list, self.pane, &self.model, &only, &mut self.hardware);
                } else {
                    wallpaper::draw_list(&self.view, cx, scope, &mut list, uid, &self.model, &mut self.wall);
                }
            }
        }
        let clocks = self.pane == Pane::General && self.model.hardware.as_ref().is_some_and(|h| h.time_zone.is_some());
        if clocks && self.minute.is_empty() {
            self.minute = cx.start_timeout(60.05 - Cx::time_now().rem_euclid(60.0));
        }
        DrawStep::done()
    }
}

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    let NavRow = View{
        width: Fill height: Fit
        flow: Down
        cursor: MouseCursor.Hand
        line := View{
            width: Fill height: 34
            flow: Overlay
            selected := RoundedView{
                visible: false width: Fill height: Fill
                draw_bg +: {color: theme.color_surface_bright border_radius: 7.0 border_size: 1.0 border_color: theme.color_outline_variant}
            }
            body := View{
                width: Fill height: Fill
                flow: Right align: Align{y: 0.5} spacing: 9
                padding: Inset{left: 8 right: 8}
                badge := RoundedView{
                    width: 22 height: 22
                    align: Align{x: 0.5 y: 0.5}
                    draw_bg +: {border_radius: 6.0}
                    icon := Icon{width: 14 height: 14 icon_walk: Walk{width: 14 height: 14} draw_icon.color: #xffffff}
                }
                title := SettingsText{}
            }
        }
        hits := SettingsNote{visible: false padding: Inset{left: 39 right: 8 bottom: 4}}
    }

    mod.widgets.SettingsViewBase = #(SettingsView::register_widget(vm))
    mod.widgets.SettingsView = set_type_default() do mod.widgets.SettingsViewBase{
        width: Fill height: Fill
        flow: Right
        show_bg: true
        draw_bg.color: theme.color_bg_app

        sidebar := SolidView{
            width: 240 height: Fill
            flow: Down spacing: 8
            padding: Inset{left: 10 right: 10 top: 10 bottom: 10}
            draw_bg.color: theme.color_surface_container
            search := TextInput{width: Fill empty_text: "Search"}
            ScrollYView{
                width: Fill height: Fill
                flow: Down spacing: 2
                nav_wallpaper := NavRow{line.body.title.text: "Wallpaper & Appearance" line.body.badge.draw_bg.color: #x5e5ce6 line.body.badge.icon.draw_icon.svg: crate_resource("self:resources/icons/wallpaper.svg")}
                nav_menubar := NavRow{line.body.title.text: "Control Center & Menu Bar" line.body.badge.draw_bg.color: #x5b7083 line.body.badge.icon.draw_icon.svg: crate_resource("self:resources/icons/menubar.svg")}
                nav_dock := NavRow{line.body.title.text: "Desktop & Dock" line.body.badge.draw_bg.color: #x0a84ff line.body.badge.icon.draw_icon.svg: crate_resource("self:resources/icons/dock.svg")}
                View{width: Fill height: 10}
                nav_displays := NavRow{line.body.title.text: "Displays" line.body.badge.draw_bg.color: #x1a9cc7 line.body.badge.icon.draw_icon.svg: crate_resource("self:resources/icons/displays.svg")}
                nav_sound := NavRow{line.body.title.text: "Sound" line.body.badge.draw_bg.color: #xff375f line.body.badge.icon.draw_icon.svg: crate_resource("self:resources/icons/sound.svg")}
                nav_network := NavRow{line.body.title.text: "Network & Bluetooth" line.body.badge.draw_bg.color: #x2ea44f line.body.badge.icon.draw_icon.svg: crate_resource("self:resources/icons/network.svg")}
                nav_printers := NavRow{line.body.title.text: "Printers & Scanners" line.body.badge.draw_bg.color: #x636366 line.body.badge.icon.draw_icon.svg: crate_resource("self:resources/icons/printers.svg")}
                nav_storage := NavRow{line.body.title.text: "Storage & Relax" line.body.badge.draw_bg.color: #xe0871c line.body.badge.icon.draw_icon.svg: crate_resource("self:resources/icons/storage.svg")}
                nav_privacy := NavRow{line.body.title.text: "AI OS & Privacy" line.body.badge.draw_bg.color: #x8e5ad8 line.body.badge.icon.draw_icon.svg: crate_resource("self:resources/icons/privacy.svg")}
                nav_general := NavRow{line.body.title.text: "General & Updates" line.body.badge.draw_bg.color: #x8e8e93 line.body.badge.icon.draw_icon.svg: crate_resource("self:resources/icons/general.svg")}
                no_results := SettingsNote{visible: false text: "No settings found" padding: 8}
            }
        }
        separator := SolidView{width: 1 height: Fill draw_bg.color: theme.color_outline_variant}
        detail := View{
            width: Fill height: Fill
            flow: Down
            View{
                width: Fill height: 48
                flow: Right align: Align{y: 0.5} spacing: 8
                padding: Inset{left: 18 right: 18}
                back := ButtonFlat{visible: false text: "‹ Back"}
                page_title := Label{width: Fill draw_text +: {color: theme.color_text text_style: theme.font_bold{font_size: 13}}}
            }
            offline_note := View{
                visible: false width: Fill height: Fit
                padding: Inset{left: 22 right: 18 bottom: 4}
                SettingsNote{text: "Not connected to a MakepadOS desktop: changes here are not saved."}
            }
            page_wallpaper := ScrollYView{
                width: Fill height: Fill
                padding: Inset{left: 18 right: 18 bottom: 18}
                WallpaperPage{}
            }
            page_menubar := ScrollYView{
                visible: false width: Fill height: Fill
                padding: Inset{left: 18 right: 18 bottom: 18}
                MenuBarPage{}
            }
            page_dock := ScrollYView{
                visible: false width: Fill height: Fill
                padding: Inset{left: 18 right: 18 bottom: 18}
                DesktopDockPage{}
            }
            page_printers := View{
                visible: false width: Fill height: Fill
                padding: Inset{left: 18 right: 4}
                printer_list := PrintersList{}
            }
            page_hardware := View{
                visible: false width: Fill height: Fill
                padding: Inset{left: 18 right: 4}
                hardware_list := HardwareList{}
            }
        }
    }
}
