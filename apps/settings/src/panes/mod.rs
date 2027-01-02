//! The panes, what their pages share, and the pure rules of the window:
//! search, the narrow breakpoint and what a snapshot brings.

pub mod ai_privacy;
pub mod desktop_dock;
pub mod displays;
pub mod general_update;
pub mod hardware;
pub mod menubar;
pub mod network_bt;
pub mod printers;
pub mod sound;
pub mod storage_jit;
pub mod time_zone;
pub mod wallpaper;

use crate::wire::{AiAction, AiStatus};
use makepad_wm_api::os_settings::{HardwareAction, HardwareStatus, OsSettings, OsSettingsCommand, PrintAction, PrintStatus};
use makepad_widgets::*;

/// Below this window width the sidebar and the page take turns.
pub const NARROW_BELOW: f64 = 640.0;

pub fn is_narrow(width: f64) -> bool {
    width < NARROW_BELOW
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pane {
    #[default]
    Wallpaper,
    MenuBar,
    DesktopDock,
    Displays,
    Sound,
    Network,
    Printers,
    Storage,
    Privacy,
    General,
}

impl Pane {
    pub const ALL: [Pane; 10] = [
        Pane::Wallpaper,
        Pane::MenuBar,
        Pane::DesktopDock,
        Pane::Displays,
        Pane::Sound,
        Pane::Network,
        Pane::Printers,
        Pane::Storage,
        Pane::Privacy,
        Pane::General,
    ];

    /// The name a launch argument, a tool call or the window manager uses.
    pub fn name(self) -> &'static str {
        match self {
            Pane::Wallpaper => "wallpaper",
            Pane::MenuBar => "menubar",
            Pane::DesktopDock => "dock",
            Pane::Displays => "displays",
            Pane::Sound => "sound",
            Pane::Network => "network",
            Pane::Printers => "printers",
            Pane::Storage => "storage",
            Pane::Privacy => "privacy",
            Pane::General => "general",
        }
    }

    pub fn from_name(name: &str) -> Option<Pane> {
        Pane::ALL.into_iter().find(|p| p.name() == name)
    }

    pub fn title(self) -> &'static str {
        match self {
            Pane::Wallpaper => "Wallpaper & Appearance",
            Pane::MenuBar => "Control Center & Menu Bar",
            Pane::DesktopDock => "Desktop & Dock",
            Pane::Displays => "Displays",
            Pane::Sound => "Sound",
            Pane::Network => "Network & Bluetooth",
            Pane::Printers => "Printers & Scanners",
            Pane::Storage => "Storage & Relax",
            Pane::Privacy => "AI OS & Privacy",
            Pane::General => "General & Updates",
        }
    }
}

/// Every setting the search finds: the pane, the card it sits on, its label.
pub const SEARCH_INDEX: &[(Pane, &str, &str)] = &[
    (Pane::Wallpaper, "card_appearance", "Desktop Style"),
    (Pane::Wallpaper, "card_appearance", "Appearance Light Dark Auto"),
    (Pane::Wallpaper, "card_appearance", "Accent color"),
    (Pane::Wallpaper, "card_wallpaper", "Wallpaper source"),
    (Pane::Wallpaper, "card_wallpaper", "Fit mode"),
    (Pane::Wallpaper, "card_wallpaper", "Dim in Dark Mode"),
    (Pane::Wallpaper, "card_wallpaper", "AI Generated wallpaper"),
    (Pane::Wallpaper, "card_wallpaper", "Generation schedule"),
    (Pane::Wallpaper, "card_wallpaper", "4K upscale"),
    (Pane::MenuBar, "card_modules", "Wi-Fi & Network"),
    (Pane::MenuBar, "card_modules", "Bluetooth"),
    (Pane::MenuBar, "card_modules", "Sound"),
    (Pane::MenuBar, "card_modules", "Battery"),
    (Pane::MenuBar, "card_modules", "Displays"),
    (Pane::MenuBar, "card_modules", "Desk Link"),
    (Pane::MenuBar, "card_modules", "AI Hub"),
    (Pane::MenuBar, "card_modules", "Devhub"),
    (Pane::MenuBar, "card_modules", "Thermals"),
    (Pane::MenuBar, "card_modules", "Gamepads & Peripherals"),
    (Pane::MenuBar, "card_modules", "Relax O3 Pre-warm"),
    (Pane::MenuBar, "card_modules", "Vault Lock"),
    (Pane::MenuBar, "card_modules", "Performance HUD"),
    (Pane::MenuBar, "card_modules", "Weather"),
    (Pane::MenuBar, "card_modules", "Keyboard Layout"),
    (Pane::MenuBar, "card_modules", "Printers"),
    (Pane::MenuBar, "card_clock", "24-hour clock"),
    (Pane::MenuBar, "card_clock", "Show weekday"),
    (Pane::MenuBar, "card_clock", "Show date"),
    (Pane::MenuBar, "card_clock", "Show seconds"),
    (Pane::MenuBar, "card_clock", "Show week number"),
    (Pane::MenuBar, "card_access", "Auto-hide Menu Bar"),
    (Pane::MenuBar, "card_access", "Show battery percentage"),
    (Pane::MenuBar, "card_access", "Reduce transparency"),
    (Pane::DesktopDock, "card_dock", "Dock size"),
    (Pane::DesktopDock, "card_dock", "Magnification"),
    (Pane::DesktopDock, "card_dock", "Position on screen"),
    (Pane::DesktopDock, "card_dock", "Automatically hide the Dock"),
    (Pane::DesktopDock, "card_dock", "Show indicators for running apps"),
    (Pane::DesktopDock, "card_desktop", "Show desktop icons"),
    (Pane::DesktopDock, "card_desktop", "Desktop icon size"),
    (Pane::DesktopDock, "card_desktop", "Sort icons by"),
    (Pane::DesktopDock, "card_desktop", "Window snapping"),
    (Pane::DesktopDock, "card_desktop", "Window animations (reduce motion)"),
    (Pane::DesktopDock, "card_input", "Mouse natural scrolling"),
    (Pane::DesktopDock, "card_input", "Trackpad natural scrolling"),
    (Pane::DesktopDock, "card_input", "Tap to click"),
    (Pane::Printers, "card_default", "Default printer"),
    (Pane::Printers, "card_add", "Add Printer by IP / Raw 9100"),
    (Pane::Printers, "card_printers", "Ink and toner levels"),
    (Pane::Printers, "card_printers", "Print test page"),
    (Pane::Printers, "card_printers", "TLS certificate pin"),
    (Pane::Printers, "card_queue", "Print queue Cancel job"),
    (Pane::Displays, "card_monitors", "Monitors Arrangement Primary display"),
    (Pane::Displays, "card_monitors", "Resolution Refresh rate"),
    (Pane::Displays, "card_monitors", "Scale"),
    (Pane::Displays, "card_light", "Brightness"),
    (Pane::Displays, "card_light", "Night Light Warmth"),
    (Pane::Sound, "card_output", "Output device"),
    (Pane::Sound, "card_output", "Output volume Mute"),
    (Pane::Sound, "card_input", "Input device Microphone"),
    (Pane::Sound, "card_input", "Input level"),
    (Pane::Sound, "card_alerts", "Alert volume"),
    (Pane::Network, "card_network", "Ethernet IPv4 address"),
    (Pane::Network, "card_network", "Wi-Fi SSID signal"),
    (Pane::Network, "card_bluetooth", "Bluetooth devices Connect"),
    (Pane::Network, "card_desklink", "Desk Link remote desktop viewers"),
    (Pane::Storage, "card_storage", "Drives Storage use Safe Eject"),
    (Pane::Storage, "card_storage", "Relax cache"),
    (Pane::Storage, "card_prewarm", "Relax O3 Pre-warm"),
    (Pane::Storage, "card_vault", "Encrypted vault secrets Lock Unlock"),
    (Pane::Privacy, "card_hub", "AI Hub installed models"),
    (Pane::Privacy, "card_permissions", "Camera microphone location permissions Revoke"),
    (Pane::Privacy, "card_sandbox", "Linux virtual machine sandbox"),
    (Pane::General, "card_about", "About This Machine version boot slot"),
    (Pane::General, "card_time", "Time zone Date & Time clock local time"),
    (Pane::General, "card_updates", "Check for updates automatically"),
    (Pane::General, "card_power", "Power Sleep Restart Shut Down Battery"),
    (Pane::General, "card_crashes", "Crash Reports"),
];

/// A pane the search shows: itself, and the labels in it that matched.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub pane: Pane,
    pub labels: Vec<&'static str>,
    pub cards: Vec<&'static str>,
}

/// The panes `query` finds by title or by a setting's label; all of them
/// for an empty query. A title match keeps every card of its pane.
pub fn search(query: &str) -> Vec<Found> {
    let query = query.trim().to_lowercase();
    Pane::ALL
        .into_iter()
        .filter_map(|pane| {
            let mut found = Found { pane, labels: Vec::new(), cards: Vec::new() };
            if query.is_empty() {
                return Some(found);
            }
            for &(_, card, label) in SEARCH_INDEX.iter().filter(|e| e.0 == pane) {
                if label.to_lowercase().contains(&query) {
                    found.labels.push(label);
                    if !found.cards.contains(&card) {
                        found.cards.push(card);
                    }
                }
            }
            let title = pane.title().to_lowercase().contains(&query);
            (title || !found.labels.is_empty()).then_some(found)
        })
        .collect()
}

/// What the window shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Model {
    pub settings: OsSettings,
    pub ai: AiStatus,
    pub print: PrintStatus,
    /// What the desktop reports of the machine; `None` until it has.
    pub hardware: Option<HardwareStatus>,
    /// A snapshot has arrived from the window manager.
    pub connected: bool,
}

impl Model {
    /// Takes a `WmEvent::SettingsSnapshot`; false when it cannot be read.
    pub fn apply_snapshot(&mut self, settings_json: &str) -> bool {
        let Some(settings) = OsSettings::from_json(settings_json) else { return false };
        self.settings = settings;
        if let Some(ai) = AiStatus::detach(settings_json) {
            self.ai = ai;
        }
        if let Some(print) = PrintStatus::detach(settings_json) {
            self.print = print;
        }
        if let Some(hardware) = HardwareStatus::detach(settings_json) {
            self.hardware = Some(hardware);
        }
        self.connected = true;
        true
    }
}

/// What a page asks of the window manager.
#[derive(Clone, Debug, PartialEq)]
pub enum Out {
    Command(OsSettingsCommand),
    Ai(AiAction),
    Print(PrintAction),
    Hardware(HardwareAction),
}

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    mod.widgets.SettingsText = Label{
        width: Fill
        draw_text +: {color: theme.color_text text_style: theme.font_regular{font_size: 10}}
    }
    mod.widgets.SettingsNote = Label{
        width: Fill
        draw_text +: {color: theme.color_text_meta text_style: theme.font_regular{font_size: 9}}
    }
    mod.widgets.SettingsHeading = Label{
        width: Fill
        padding: Inset{left: 4 top: 6 bottom: 0}
        draw_text +: {color: theme.color_text_meta text_style: theme.font_bold{font_size: 9}}
    }
    mod.widgets.SettingsCard = RoundedView{
        width: Fill height: Fit
        flow: Down
        padding: Inset{top: 3 bottom: 3}
        draw_bg +: {
            color: theme.color_surface_container_low
            border_radius: 10.0
            border_size: 0.75
            border_color: theme.color_outline_variant
        }
    }
    mod.widgets.SettingsRow = View{
        width: Fill height: Fit
        flow: Right
        align: Align{y: 0.5}
        padding: Inset{left: 14 right: 14 top: 6 bottom: 6}
        spacing: 12
    }
    mod.widgets.SettingsRule = SolidView{
        width: Fill height: 1
        margin: Inset{left: 14 right: 14}
        draw_bg.color: theme.color_outline_variant
    }
    // A label that takes the room and a switch at the end.
    mod.widgets.SettingsSwitchRow = SettingsRow{
        title := SettingsText{}
        toggle := Toggle{text: "" width: 40 margin: 0}
    }
}
