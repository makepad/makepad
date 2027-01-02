//! The desktop's settings as plain data: what the window manager persists,
//! what a settings app shows and what both send each other. No UI types.
//!
//! The wire and file form is JSON. A document from another version may lack
//! fields or carry extra ones: [`OsSettings::from_json`] reads it over the
//! defaults, so nothing is lost to a schema change.
//!
//! Changes travel as an [`OsSettingsCommand`]; the window manager applies
//! them and sends the result back.

#![forbid(unsafe_code)]

use makepad_widgets_core::makepad_micro_serde::*;

pub const OS_SETTINGS_SCHEMA_VERSION: u32 = 1;

/// Where a status module may show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SerJson, DeJson)]
pub enum MenuBarVisibility {
    #[default]
    Always,
    /// Only while the module has something to say (a viewer, a controller, a
    /// thermal warning, a running job).
    WhenActive,
    ControlCenterOnly,
    Hidden,
}

impl MenuBarVisibility {
    /// Whether the menu bar or tray shows the module.
    pub fn in_bar(self, active: bool) -> bool {
        match self {
            Self::Always => true,
            Self::WhenActive => active,
            Self::ControlCenterOnly | Self::Hidden => false,
        }
    }
}

/// The status modules with a visibility of their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, SerJson, DeJson)]
pub enum MenuBarModule {
    Network,
    Bluetooth,
    Sound,
    Battery,
    Displays,
    DeskLink,
    AiHub,
    Devhub,
    Temps,
    Gamepad,
    O3Prewarm,
    VaultLock,
    PerfHud,
    Weather,
    KeyboardLayout,
    Printers,
}

#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct ClockFormatSettings {
    pub use_24h: bool,
    pub show_weekday: bool,
    pub show_date: bool,
    pub show_seconds: bool,
    pub show_week_number: bool,
}

impl Default for ClockFormatSettings {
    fn default() -> Self {
        Self { use_24h: true, show_weekday: true, show_date: true, show_seconds: false, show_week_number: false }
    }
}

#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct MenuBarSettings {
    pub network: MenuBarVisibility,
    pub bluetooth: MenuBarVisibility,
    pub sound: MenuBarVisibility,
    pub battery: MenuBarVisibility,
    pub battery_percentage: bool,
    pub displays: MenuBarVisibility,
    pub desk_link: MenuBarVisibility,
    pub ai_hub: MenuBarVisibility,
    pub devhub: MenuBarVisibility,
    pub temps: MenuBarVisibility,
    pub gamepad: MenuBarVisibility,
    pub o3_prewarm: MenuBarVisibility,
    pub vault_lock: MenuBarVisibility,
    pub perf_hud: MenuBarVisibility,
    pub weather: MenuBarVisibility,
    pub keyboard_layout: MenuBarVisibility,
    pub printers: MenuBarVisibility,
    pub clock: ClockFormatSettings,
    pub auto_hide_menu_bar: bool,
}

impl Default for MenuBarSettings {
    fn default() -> Self {
        use MenuBarVisibility::*;
        Self {
            network: Always,
            bluetooth: ControlCenterOnly,
            sound: WhenActive,
            // shown only where there is a battery at all
            battery: Always,
            battery_percentage: true,
            displays: ControlCenterOnly,
            desk_link: WhenActive,
            ai_hub: WhenActive,
            devhub: ControlCenterOnly,
            temps: WhenActive,
            gamepad: WhenActive,
            // the JIT's chip, a pill while it compiles; only where a JIT reports
            o3_prewarm: Always,
            vault_lock: WhenActive,
            perf_hud: Hidden,
            weather: ControlCenterOnly,
            keyboard_layout: WhenActive,
            printers: WhenActive,
            clock: Default::default(),
            auto_hide_menu_bar: false,
        }
    }
}

impl MenuBarSettings {
    fn slot(&mut self, module: MenuBarModule) -> &mut MenuBarVisibility {
        match module {
            MenuBarModule::Network => &mut self.network,
            MenuBarModule::Bluetooth => &mut self.bluetooth,
            MenuBarModule::Sound => &mut self.sound,
            MenuBarModule::Battery => &mut self.battery,
            MenuBarModule::Displays => &mut self.displays,
            MenuBarModule::DeskLink => &mut self.desk_link,
            MenuBarModule::AiHub => &mut self.ai_hub,
            MenuBarModule::Devhub => &mut self.devhub,
            MenuBarModule::Temps => &mut self.temps,
            MenuBarModule::Gamepad => &mut self.gamepad,
            MenuBarModule::O3Prewarm => &mut self.o3_prewarm,
            MenuBarModule::VaultLock => &mut self.vault_lock,
            MenuBarModule::PerfHud => &mut self.perf_hud,
            MenuBarModule::Weather => &mut self.weather,
            MenuBarModule::KeyboardLayout => &mut self.keyboard_layout,
            MenuBarModule::Printers => &mut self.printers,
        }
    }

    pub fn visibility(&self, module: MenuBarModule) -> MenuBarVisibility {
        match module {
            MenuBarModule::Network => self.network,
            MenuBarModule::Bluetooth => self.bluetooth,
            MenuBarModule::Sound => self.sound,
            MenuBarModule::Battery => self.battery,
            MenuBarModule::Displays => self.displays,
            MenuBarModule::DeskLink => self.desk_link,
            MenuBarModule::AiHub => self.ai_hub,
            MenuBarModule::Devhub => self.devhub,
            MenuBarModule::Temps => self.temps,
            MenuBarModule::Gamepad => self.gamepad,
            MenuBarModule::O3Prewarm => self.o3_prewarm,
            MenuBarModule::VaultLock => self.vault_lock,
            MenuBarModule::PerfHud => self.perf_hud,
            MenuBarModule::Weather => self.weather,
            MenuBarModule::KeyboardLayout => self.keyboard_layout,
            MenuBarModule::Printers => self.printers,
        }
    }

    pub fn set_visibility(&mut self, module: MenuBarModule, visibility: MenuBarVisibility) {
        *self.slot(module) = visibility;
    }

    /// Whether the bar shows `module`, given whether it is `active` now.
    pub fn is_visible(&self, module: MenuBarModule, active: bool) -> bool {
        self.visibility(module).in_bar(active)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SerJson, DeJson)]
pub enum ThemeMode {
    #[default]
    Light,
    Dark,
    /// Follows the host; where nothing reports one, the appearance stays.
    Auto,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SerJson, DeJson)]
pub enum AccentColor {
    #[default]
    Blue,
    Purple,
    Pink,
    Red,
    Orange,
    Yellow,
    Green,
    Graphite,
    /// `0xRRGGBB`.
    Custom(u32),
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct AppearanceSettings {
    /// A style sheet id; empty keeps the build's own.
    pub desktop_sheet: String,
    pub theme_mode: ThemeMode,
    pub accent_color: AccentColor,
    /// The Omarchy palette; empty keeps the default.
    pub omarchy_theme: String,
    pub reduce_transparency: bool,
    pub reduce_motion: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SerJson, DeJson)]
pub enum DesktopSort {
    #[default]
    Name,
    Kind,
    DateModified,
    Size,
    Manual,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SerJson, DeJson)]
pub enum DockPosition {
    #[default]
    Bottom,
    Left,
    Right,
}

#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct DesktopDockSettings {
    pub show_desktop_icons: bool,
    pub desktop_icon_size: u16,
    pub desktop_sort: DesktopSort,
    pub dock_icon_size: u16,
    pub dock_magnification: bool,
    pub dock_auto_hide: bool,
    pub dock_position: DockPosition,
    pub show_running_dots: bool,
    pub window_snap_enabled: bool,
}

impl Default for DesktopDockSettings {
    fn default() -> Self {
        Self {
            show_desktop_icons: true,
            desktop_icon_size: 64,
            desktop_sort: Default::default(),
            dock_icon_size: 54,
            dock_magnification: true,
            dock_auto_hide: false,
            dock_position: Default::default(),
            show_running_dots: true,
            window_snap_enabled: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub enum WallpaperSource {
    /// The desktop's own: the theme's pictures on Omarchy, the style's
    /// gradient elsewhere.
    #[default]
    Theme,
    StyleGradient,
    /// A procedural background by name.
    Shader(String),
    Image(String),
    AiGenerated(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SerJson, DeJson)]
pub enum WallpaperFit {
    #[default]
    Fill,
    Fit,
    Center,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SerJson, DeJson)]
pub enum AiWallpaperStyle {
    #[default]
    MinimalistGlass,
    AlpineLandscape,
    AbstractFluid,
    JapaneseArchitecture,
    SpaceNebula,
    IsometricStudio,
    Custom,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SerJson, DeJson)]
pub enum AiWallpaperSchedule {
    #[default]
    Off,
    Hourly,
    Daily,
    OnBoot,
    TimeOfDay { hour: u8, minute: u8 },
}

#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct AiWallpaperSettings {
    pub enabled: bool,
    pub prompt: String,
    pub style_preset: AiWallpaperStyle,
    /// Empty picks an installed model.
    pub model: String,
    pub upscale_4k: bool,
    pub schedule: AiWallpaperSchedule,
    pub match_appearance: bool,
    pub last_generated_unix: u64,
    pub last_generated_path: String,
    pub max_history_unfavorited: u32,
}

impl Default for AiWallpaperSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            prompt: String::new(),
            style_preset: Default::default(),
            model: String::new(),
            upscale_4k: false,
            schedule: Default::default(),
            match_appearance: true,
            last_generated_unix: 0,
            last_generated_path: String::new(),
            max_history_unfavorited: 24,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct WallpaperSettings {
    pub source: WallpaperSource,
    pub fit: WallpaperFit,
    pub dim_in_dark_mode: bool,
    pub ai: AiWallpaperSettings,
}

#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct InputSettings {
    pub natural_scroll_mouse: bool,
    pub natural_scroll_touchpad: bool,
    pub tap_to_click: bool,
}

impl Default for InputSettings {
    fn default() -> Self {
        Self { natural_scroll_mouse: true, natural_scroll_touchpad: true, tap_to_click: false }
    }
}

#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct PrivacyAiSettings {
    pub ai_hub_enabled: bool,
    pub allow_lan_models: bool,
}

impl Default for PrivacyAiSettings {
    fn default() -> Self {
        Self { ai_hub_enabled: true, allow_lan_models: false }
    }
}

#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct UpdateSettings {
    pub check_automatically: bool,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self { check_automatically: true }
    }
}

#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct OsSettings {
    pub schema_version: u32,
    pub appearance: AppearanceSettings,
    pub wallpaper: WallpaperSettings,
    pub menu_bar: MenuBarSettings,
    pub desktop_dock: DesktopDockSettings,
    pub input: InputSettings,
    pub privacy_ai: PrivacyAiSettings,
    pub updates: UpdateSettings,
}

impl Default for OsSettings {
    fn default() -> Self {
        Self {
            schema_version: OS_SETTINGS_SCHEMA_VERSION,
            appearance: Default::default(),
            wallpaper: Default::default(),
            menu_bar: Default::default(),
            desktop_dock: Default::default(),
            input: Default::default(),
            privacy_ai: Default::default(),
            updates: Default::default(),
        }
    }
}

impl OsSettings {
    pub fn to_json(&self) -> String {
        self.serialize_json()
    }

    /// Reads a settings document over the defaults: a missing field keeps
    /// its default, an unknown one is ignored, and a field whose value no
    /// longer parses falls back alone. `None` when this is no JSON object.
    pub fn from_json(json: &str) -> Option<OsSettings> {
        let JsonValue::Object(found) = JsonValue::deserialize_json(json).ok()? else { return None };
        let mut merged = JsonValue::deserialize_json(&Self::default().to_json()).ok()?;
        let JsonValue::Object(base) = &mut merged else { return None };
        overlay(base, found, &mut |base| {
            OsSettings::deserialize_json_lenient(&JsonValue::Object(base.clone()).serialize_json()).is_ok()
        });
        let mut settings = OsSettings::deserialize_json_lenient(&merged.serialize_json()).ok()?;
        settings.schema_version = OS_SETTINGS_SCHEMA_VERSION;
        Some(settings)
    }
}

type Object = std::collections::HashMap<String, JsonValue>;

/// Lays `found` over `base` one leaf at a time, keeping each change only if
/// the whole document (`valid`) still reads.
fn overlay(base: &mut Object, found: Object, valid: &mut dyn FnMut(&Object) -> bool) {
    fn walk(root: &mut Object, path: &mut Vec<String>, found: Object, valid: &mut dyn FnMut(&Object) -> bool) {
        for (key, value) in found {
            path.push(key);
            match (at(root, path), value) {
                // A struct merges field by field; an enum (`{"Variant": [..]}`) is one value.
                (Some(JsonValue::Object(old)), JsonValue::Object(new)) if old.len() > 1 => {
                    walk(root, path, new, valid);
                }
                (Some(_), value) => {
                    if let Some(slot) = at(root, path) {
                        let old = std::mem::replace(slot, value);
                        if !valid(root) {
                            if let Some(slot) = at(root, path) {
                                *slot = old;
                            }
                        }
                    }
                }
                (None, _) => {}
            }
            path.pop();
        }
    }
    fn at<'a>(root: &'a mut Object, path: &[String]) -> Option<&'a mut JsonValue> {
        let (first, rest) = path.split_first()?;
        let mut slot = root.get_mut(first)?;
        for key in rest {
            let JsonValue::Object(map) = slot else { return None };
            slot = map.get_mut(key)?;
        }
        Some(slot)
    }
    walk(base, &mut Vec::new(), found, valid);
}

/// Whole sections to replace at once; an absent one is left alone.
#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct OsSettingsPatch {
    pub appearance: Option<AppearanceSettings>,
    pub wallpaper: Option<WallpaperSettings>,
    pub menu_bar: Option<MenuBarSettings>,
    pub desktop_dock: Option<DesktopDockSettings>,
    pub input: Option<InputSettings>,
    pub privacy_ai: Option<PrivacyAiSettings>,
    pub updates: Option<UpdateSettings>,
}

/// One change to the settings (`WmRequest::SettingsApply`'s `patch_json`).
#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub enum OsSettingsCommand {
    SetMenuBar { module: MenuBarModule, visibility: MenuBarVisibility },
    SetBatteryPercentage(bool),
    SetClock(ClockFormatSettings),
    SetDesktopSheet(String),
    SetThemeMode(ThemeMode),
    SetAccent(AccentColor),
    SetOmarchyTheme(String),
    SetReduceTransparency(bool),
    SetReduceMotion(bool),
    SetDockAutoHide(bool),
    SetWallpaperSource(WallpaperSource),
    SetNaturalScroll { touchpad: bool, on: bool },
    SetTapToClick(bool),
    Patch(OsSettingsPatch),
}

impl OsSettingsCommand {
    pub fn to_json(&self) -> String {
        self.serialize_json()
    }

    pub fn from_json(json: &str) -> Option<Self> {
        Self::deserialize_json(json).ok()
    }
}

// ---- printing ----
//
// The window manager owns the print queue. A settings window drives it with
// [`PrintAction`]s (the `patch_json` of a `SettingsApply`) and hears
// [`PrintStatus`] as one extra field of the `settings_json` of a
// `SettingsSnapshot`, which readers of plain settings ignore.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SerJson, DeJson)]
pub enum PrinterCondition {
    /// Not asked yet.
    #[default]
    Unknown,
    Idle,
    Printing,
    Stopped,
    Attention,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SerJson, DeJson)]
pub enum PrinterLink {
    /// IPP or IPPS on the network.
    #[default]
    Network,
    /// Raw JetDirect (port 9100).
    Raw,
    Usb,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct InkLevel {
    pub name: String,
    /// `0xRRGGBB`.
    pub color: u32,
    /// 0 to 100; negative when the printer does not say.
    pub percent: i32,
    pub low: bool,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct PrinterRow {
    pub id: String,
    pub name: String,
    /// Model and location, as far as the printer says.
    pub detail: String,
    pub uri: String,
    pub link: PrinterLink,
    /// In the person's printer list; otherwise only discovered.
    pub saved: bool,
    pub is_default: bool,
    pub condition: PrinterCondition,
    pub status: String,
    pub inks: Vec<InkLevel>,
    /// The connection is TLS.
    pub secure: bool,
    /// SHA-256 of the pinned certificate, hex; empty before first contact.
    pub pin: String,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct PrintJobRow {
    pub id: u64,
    pub printer: String,
    pub title: String,
    pub state: String,
    /// Progress, or why it stopped.
    pub detail: String,
    /// Still queued or printing: it can be canceled.
    pub active: bool,
    pub failed: bool,
}

/// A printer showed a certificate other than its pinned one.
#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct CertificateWarning {
    pub host_port: String,
    pub old_hex: String,
    pub new_hex: String,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct PrintStatus {
    pub printers: Vec<PrinterRow>,
    pub jobs: Vec<PrintJobRow>,
    pub certificate: Option<CertificateWarning>,
    /// The last thing that went wrong; empty when nothing did.
    pub message: String,
    /// The printer list on disk has been read.
    pub loaded: bool,
    /// Looking for printers on the local network.
    pub discovering: bool,
}

#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub enum PrintAction {
    /// The printers page opened or closed: look for printers while open.
    Watch(bool),
    /// A host, `host:port` or a full `ipp://`, `ipps://`, `socket://` URI.
    AddPrinter { address: String, raw: bool },
    /// Keep a discovered printer.
    Keep { printer: String },
    Remove { printer: String },
    SetDefault { printer: String },
    TestPage { printer: String },
    Cancel { job: u64 },
    ClearFinished,
    /// Pin exactly the certificate the warning showed.
    TrustCertificate { host_port: String, new_hex: String },
}

#[derive(SerJson, DeJson)]
struct PrintActionEnvelope {
    print_action: PrintAction,
}

#[derive(SerJson, DeJson)]
struct PrintStatusEnvelope {
    print_status: Option<PrintStatus>,
}

impl PrintAction {
    pub fn to_json(&self) -> String {
        PrintActionEnvelope { print_action: self.clone() }.serialize_json()
    }

    /// `None` for anything that is not a print action.
    pub fn from_json(json: &str) -> Option<PrintAction> {
        if !json.starts_with("{\"print_action\"") {
            return None;
        }
        PrintActionEnvelope::deserialize_json(json).ok().map(|e| e.print_action)
    }
}

impl PrintStatus {
    /// Adds this status to a settings document.
    pub fn attach(&self, settings_json: &str) -> String {
        let Some(body) = settings_json.strip_suffix('}') else { return settings_json.to_string() };
        let status = PrintStatusEnvelope { print_status: Some(self.clone()) }.serialize_json();
        format!("{body},{}", status.strip_prefix('{').unwrap_or(&status))
    }

    pub fn detach(snapshot_json: &str) -> Option<PrintStatus> {
        PrintStatusEnvelope::deserialize_json_lenient(snapshot_json).ok()?.print_status
    }
}

// ---- hardware ----
//
// The window manager owns the machine. It reports what it can actually read as
// [`HardwareStatus`], one extra field of a `SettingsSnapshot`, and takes
// [`HardwareAction`]s as the `patch_json` of a `SettingsApply`. A section or
// value that is `None` is one this desktop cannot read or change: a settings
// window says so and never shows a stand-in.

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct DisplayRow {
    /// The output name, as [`HardwareAction::SetDisplayMode`] takes it.
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// Zero when unknown.
    pub refresh_hz: u32,
    pub primary: bool,
    pub enabled: bool,
    /// `WIDTHxHEIGHT@HZ`; empty where the mode cannot be changed.
    pub modes: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct DisplayStatus {
    pub displays: Vec<DisplayRow>,
    /// The desktop's scale in percent.
    pub scale_pct: Option<u32>,
    pub can_scale: bool,
    pub brightness_pct: Option<u32>,
    pub night_light: Option<bool>,
    pub night_warmth_pct: Option<u32>,
    /// A tried mode reverts after this many seconds unless kept.
    pub revert_seconds: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct AudioRow {
    pub id: String,
    pub name: String,
    pub selected: bool,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct AudioStatus {
    pub outputs: Vec<AudioRow>,
    pub inputs: Vec<AudioRow>,
    pub output_volume: Option<u32>,
    pub output_muted: Option<bool>,
    pub input_volume: Option<u32>,
    pub input_muted: Option<bool>,
    pub alert_volume: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct InterfaceRow {
    pub name: String,
    pub wireless: bool,
    pub ipv4: String,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct NetworkStatus {
    /// Some network is up.
    pub online: Option<bool>,
    pub interfaces: Vec<InterfaceRow>,
    /// The Wi-Fi radio, where the desktop can switch it.
    pub wifi_on: Option<bool>,
    pub ssid: Option<String>,
    pub signal_dbm: Option<i32>,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct BluetoothRow {
    pub id: String,
    pub name: String,
    pub paired: bool,
    pub connected: bool,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct BluetoothStatus {
    pub on: bool,
    pub can_toggle: bool,
    pub devices: Vec<BluetoothRow>,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct ViewerRow {
    pub session: u32,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct DeskLinkStatus {
    pub enabled: bool,
    pub can_toggle: bool,
    pub port: u32,
    /// The codec the desktop is configured to offer.
    pub codec: String,
    pub viewers: Vec<ViewerRow>,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct VolumeRow {
    pub label: String,
    pub path: String,
    pub used_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub can_eject: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SerJson, DeJson)]
pub enum PrewarmState {
    #[default]
    Idle,
    Running,
    Paused,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct PrewarmStatus {
    pub state: PrewarmState,
    pub done: u32,
    pub total: u32,
    pub cached: u32,
}

/// Clearing the compile cache, as the host last reported it.
#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub enum CacheClear {
    Ready,
    Running,
    Done,
    /// Done, but some of its files stay until the running apps that use them end.
    Reclaiming,
    /// Why the last clear stopped.
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct JitStatus {
    /// Size of the compile cache; `None` while it is measured or unknown.
    pub cache_size: Option<String>,
    pub prewarm: Option<PrewarmStatus>,
    /// `None`: this desktop cannot clear its cache, or is from before it could.
    pub clear: Option<CacheClear>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SerJson, DeJson)]
pub enum VaultStatus {
    /// No vault has been created.
    #[default]
    Uninitialized,
    Locked,
    Unlocked,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct AiHubStatus {
    pub connected: bool,
    /// Installed models the hub has reported.
    pub models: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct PermissionRow {
    pub origin: String,
    pub grants: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct SandboxStatus {
    pub isolation: String,
    pub active: bool,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct AboutStatus {
    pub version: String,
    pub system: String,
    pub arch: String,
    pub board: Option<String>,
    /// `A` or `B`.
    pub boot_slot: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct PowerStatus {
    pub battery_pct: Option<u32>,
    pub charging: bool,
    pub can_restart: bool,
    pub can_shut_down: bool,
}

#[derive(Clone, Debug, Default, PartialEq, SerJson, DeJson)]
pub struct HardwareStatus {
    pub display: Option<DisplayStatus>,
    pub audio: Option<AudioStatus>,
    pub network: Option<NetworkStatus>,
    pub bluetooth: Option<BluetoothStatus>,
    pub desk_link: Option<DeskLinkStatus>,
    pub volumes: Option<Vec<VolumeRow>>,
    pub jit: Option<JitStatus>,
    pub vault: Option<VaultStatus>,
    pub ai_hub: Option<AiHubStatus>,
    pub permissions: Option<Vec<PermissionRow>>,
    pub sandbox: Option<SandboxStatus>,
    pub about: AboutStatus,
    pub power: PowerStatus,
    /// The machine's time zone, an IANA name or a POSIX rule; `None` where the desktop does not
    /// set it.
    pub time_zone: Option<String>,
    pub can_check_update: bool,
    /// Crash reports waiting; `None` where the desktop keeps none.
    pub crashes: Option<Vec<String>>,
    /// Why the last action did not happen; empty when it did.
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, SerJson, DeJson)]
pub enum PrewarmControl {
    Start,
    Pause,
    Resume,
    Cancel,
}

#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub enum HardwareAction {
    /// A hardware page opened or closed: keep the status current while open.
    Watch(bool),
    SetDisplayScale(u32),
    /// Tried, and reverted unless [`HardwareAction::KeepDisplay`] follows.
    SetDisplayMode { output: String, mode: String },
    KeepDisplay,
    RevertDisplay,
    SetBrightness(u32),
    SetNightLight(bool),
    SetNightWarmth(u32),
    SetOutputVolume(u32),
    SetOutputMuted(bool),
    SelectOutput(String),
    SetInputVolume(u32),
    SetInputMuted(bool),
    SelectInput(String),
    SetAlertVolume(u32),
    SetWifi(bool),
    SetBluetooth(bool),
    ConnectBluetooth { id: String, on: bool },
    SetDeskLink(bool),
    DisconnectViewer(u32),
    Eject(String),
    Prewarm(PrewarmControl),
    /// Drops the compiled code of every app but the running desktop.
    ClearCache,
    LockVault,
    /// Unlocks the vault, or sets it up, with the passphrase typed into System Settings, which the
    /// desktop takes from that window's own field (it is part of the desktop); the words never
    /// travel. Asked from anywhere else, it opens System Settings on the vault.
    UnlockVault,
    RevokeOrigin(String),
    /// An IANA name (`Europe/Amsterdam`) or a POSIX rule.
    SetTimeZone(String),
    CheckForUpdate,
    Restart,
    ShutDown,
    /// Opens System Settings on its crash reports, which read there in full.
    ViewCrash,
    ClearCrashes,
}

#[derive(SerJson, DeJson)]
struct HardwareActionEnvelope {
    hardware_action: HardwareAction,
}

#[derive(SerJson, DeJson)]
struct HardwareStatusEnvelope {
    hardware_status: Option<HardwareStatus>,
}

impl HardwareAction {
    pub fn to_json(&self) -> String {
        HardwareActionEnvelope { hardware_action: self.clone() }.serialize_json()
    }

    /// `None` for anything that is not a hardware action.
    pub fn from_json(json: &str) -> Option<HardwareAction> {
        if !json.starts_with("{\"hardware_action\"") {
            return None;
        }
        HardwareActionEnvelope::deserialize_json(json).ok().map(|e| e.hardware_action)
    }
}

impl HardwareStatus {
    /// Adds this status to a settings document.
    pub fn attach(&self, settings_json: &str) -> String {
        let Some(body) = settings_json.strip_suffix('}') else { return settings_json.to_string() };
        let status = HardwareStatusEnvelope { hardware_status: Some(self.clone()) }.serialize_json();
        format!("{body},{}", status.strip_prefix('{').unwrap_or(&status))
    }

    pub fn detach(snapshot_json: &str) -> Option<HardwareStatus> {
        HardwareStatusEnvelope::deserialize_json_lenient(snapshot_json).ok()?.hardware_status
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_tolerate_other_versions() {
        let mut s = OsSettings::default();
        s.appearance.accent_color = AccentColor::Custom(0x336699);
        s.wallpaper.source = WallpaperSource::Image("/pictures/a \"b\".png".into());
        s.wallpaper.ai.schedule = AiWallpaperSchedule::TimeOfDay { hour: 7, minute: 30 };
        s.menu_bar.gamepad = MenuBarVisibility::Hidden;
        assert_eq!(OsSettings::from_json(&s.to_json()), Some(s));

        // A short document from an older writer, an unknown field and a
        // value this version does not know: each costs only itself.
        let read = OsSettings::from_json(
            r#"{"schema_version":9,"future":{"a":1},"menu_bar":{"bluetooth":{"Always":[]},"sound":{"Sometimes":[]},"new_module":true},"wallpaper":{"source":{"Shader":["flow"]}}}"#,
        ).unwrap();
        assert_eq!(read.schema_version, OS_SETTINGS_SCHEMA_VERSION);
        assert_eq!(read.menu_bar.bluetooth, MenuBarVisibility::Always);
        assert_eq!(read.menu_bar.sound, MenuBarVisibility::WhenActive);
        assert_eq!(read.menu_bar.network, MenuBarVisibility::Always);
        assert_eq!(read.wallpaper.source, WallpaperSource::Shader("flow".into()));
        assert_eq!(OsSettings::from_json("not json"), None);
        assert_eq!(OsSettings::from_json("[1]"), None);
    }

    #[test]
    fn visibility_filter_and_default_matrix() {
        use MenuBarVisibility::*;
        for (visibility, idle, busy) in [(Always, true, true), (WhenActive, false, true), (ControlCenterOnly, false, false), (Hidden, false, false)] {
            assert_eq!((visibility.in_bar(false), visibility.in_bar(true)), (idle, busy), "{visibility:?}");
        }
        let m = MenuBarSettings::default();
        assert!(m.is_visible(MenuBarModule::Network, false));
        assert!(m.is_visible(MenuBarModule::Battery, false));
        assert!(m.is_visible(MenuBarModule::O3Prewarm, false), "the JIT's chip opens its panel at rest too");
        for module in [MenuBarModule::Gamepad, MenuBarModule::DeskLink, MenuBarModule::Temps, MenuBarModule::Printers, MenuBarModule::AiHub, MenuBarModule::Sound] {
            assert!(!m.is_visible(module, false), "{module:?} idle");
            assert!(m.is_visible(module, true), "{module:?} active");
        }
        for module in [MenuBarModule::Bluetooth, MenuBarModule::Displays, MenuBarModule::Devhub, MenuBarModule::PerfHud, MenuBarModule::Weather] {
            assert!(!m.is_visible(module, true), "{module:?}");
        }
    }

    #[test]
    fn print_messages_ride_the_settings_channel_without_disturbing_it() {
        let action = PrintAction::AddPrinter { address: "192.0.2.9:631".into(), raw: false };
        assert_eq!(PrintAction::from_json(&action.to_json()), Some(action.clone()));
        assert_eq!(OsSettingsCommand::from_json(&action.to_json()), None);
        assert_eq!(PrintAction::from_json(&OsSettingsCommand::SetReduceMotion(true).to_json()), None);
        let status = PrintStatus {
            printers: vec![PrinterRow { id: "a".into(), inks: vec![InkLevel { percent: -1, ..Default::default() }], ..Default::default() }],
            jobs: vec![PrintJobRow { id: 7, active: true, ..Default::default() }],
            loaded: true,
            ..Default::default()
        };
        let settings = OsSettings::default();
        let snapshot = status.attach(&settings.to_json());
        assert_eq!(PrintStatus::detach(&snapshot), Some(status));
        assert_eq!(OsSettings::from_json(&snapshot), Some(settings));
        assert_eq!(PrintStatus::detach(&OsSettings::default().to_json()), None);
        // a settings file from before printers had a place in the bar
        let old = OsSettings::from_json(r#"{"menu_bar":{"sound":{"Always":[]}}}"#).unwrap();
        assert_eq!(old.menu_bar.printers, MenuBarVisibility::WhenActive);
    }

    #[test]
    fn hardware_messages_ride_the_settings_channel_without_disturbing_it() {
        for action in [
            HardwareAction::Watch(true),
            HardwareAction::SetDisplayMode { output: "card0-DP-1".into(), mode: "3840x2160@60".into() },
            HardwareAction::Prewarm(PrewarmControl::Pause),
            HardwareAction::ClearCache,
            HardwareAction::RevokeOrigin("https://a \"b\".example".into()),
            HardwareAction::LockVault,
            HardwareAction::SetTimeZone("Europe/Amsterdam".into()),
        ] {
            let json = action.to_json();
            assert_eq!(HardwareAction::from_json(&json), Some(action));
            assert_eq!(OsSettingsCommand::from_json(&json), None);
            assert_eq!(PrintAction::from_json(&json), None);
        }
        assert_eq!(HardwareAction::from_json(&OsSettingsCommand::SetReduceMotion(true).to_json()), None);
        let status = HardwareStatus {
            display: Some(DisplayStatus { displays: vec![DisplayRow { id: "a".into(), ..Default::default() }], brightness_pct: Some(40), ..Default::default() }),
            volumes: Some(vec![VolumeRow { used_bytes: Some(1 << 40), ..Default::default() }]),
            vault: Some(VaultStatus::Locked),
            crashes: Some(Vec::new()),
            message: "no".into(),
            ..Default::default()
        };
        let settings = OsSettings::default();
        let print = PrintStatus { loaded: true, ..Default::default() };
        let snapshot = status.attach(&print.attach(&settings.to_json()));
        assert_eq!(HardwareStatus::detach(&snapshot), Some(status));
        assert_eq!(PrintStatus::detach(&snapshot), Some(print));
        assert_eq!(OsSettings::from_json(&snapshot).as_ref(), Some(&settings));
        assert_eq!(HardwareStatus::detach(&OsSettings::default().to_json()), None);
        // a desktop from before the cache could be cleared
        let mut jit = JitStatus { cache_size: Some("1.0 MB".into()), prewarm: None, clear: Some(CacheClear::Ready) };
        let now = HardwareStatus { jit: Some(jit.clone()), ..Default::default() }.attach(&settings.to_json());
        assert_eq!(HardwareStatus::detach(&now).unwrap().jit, Some(jit.clone()));
        let clear = format!(r#","clear":{}"#, CacheClear::Ready.serialize_json());
        assert!(now.contains(&clear), "{now}");
        jit.clear = None;
        assert_eq!(HardwareStatus::detach(&now.replace(&clear, "")).unwrap().jit, Some(jit));
    }
}
