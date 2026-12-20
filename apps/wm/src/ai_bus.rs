//! The window manager's half of the AI services bus.
//!
//! The aichat child (the pane) is one client; every other client's AI
//! service reaches it through here. The WM parses only the envelope and
//! the routing fields, never the tools:
//!
//! - an up-frame from client C is stamped `from = endpoint(C)` (the WM's
//!   own id for that client — never the sender's claim) and forwarded to
//!   the pane; the last `Register` from each client is remembered so the
//!   pane gets a REPLAY of every registration when it (re)connects;
//! - a down-frame from the pane names a target endpoint: it goes to that
//!   client's socket, or, for the WM's own `os`, `print` and `settings`
//!   endpoints, is answered here;
//! - a client that dies produces a synthetic `Unregister` for the pane;
//! - the pane sliding in or out is broadcast as `ChatOpen` to every
//!   registered client, so an app's own embedded chat can step aside.
//!
//! The `os` service is the WM as an app: list, launch, focus, close,
//! arrange, clipboard, and open — a file in its associated app, through the
//! same typed `OpenRequest` a file browser's double-click takes. Its
//! `ui_inspect` / `ui_act` reach any hosted app through its semantic tree.
//!
//! The WM also says where the person is looking: a `Focused` frame for the
//! pane at each focus change, and the `os` context ([`OsContext`]).
//!
//! Each hosted client serves its own process `app` endpoint. The WM also
//! aggregates these services in its process registry ([`ServiceRegistry::process`])
//! under each client's `w<id>` endpoint. Desktop-wide callers use those endpoints
//! through the WM's `app` service, and the WM's AI pane uses them on the bus.
//! The WM routes calls from either source to the client and returns replies
//! to the caller. It answers each client's `Register` itself so the client
//! receives its endpoint even when the pane is closed.

use crate::ai_wallpaper::wire::AiAction;
use crate::snap::Zone;
use crate::App;
use makepad_app_host::ClientId;
use makepad_wm_api::os_settings::*;
use makepad_widgets::Cx;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use makepad_ai_services::engine::ServiceRegistry;
use makepad_ai_services::port::{ServiceConfirmations, ServiceLink, ServiceLinkHost};
use makepad_ai_services::wire::*;
use makepad_strict_json as json;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::TryRecvError;

/// The WM's own service endpoint.
pub const OS_ENDPOINT: &str = "os";

/// The print queue's endpoint: the WM answers it (`print_host`).
pub const PRINT_ENDPOINT: &str = "print";

/// The desktop's settings: the WM answers it with what a settings window uses.
pub const SETTINGS_ENDPOINT: &str = "settings";

/// The panes `settings.open` shows, as System Settings names them.
const PANES: [&str; 10] = ["wallpaper", "menubar", "dock", "displays", "sound", "network", "printers", "storage", "privacy", "general"];

const MODULES: [(&str, MenuBarModule); 16] = [
    ("network", MenuBarModule::Network),
    ("bluetooth", MenuBarModule::Bluetooth),
    ("sound", MenuBarModule::Sound),
    ("battery", MenuBarModule::Battery),
    ("displays", MenuBarModule::Displays),
    ("desk_link", MenuBarModule::DeskLink),
    ("ai_hub", MenuBarModule::AiHub),
    ("devhub", MenuBarModule::Devhub),
    ("temps", MenuBarModule::Temps),
    ("gamepad", MenuBarModule::Gamepad),
    ("o3_prewarm", MenuBarModule::O3Prewarm),
    ("vault_lock", MenuBarModule::VaultLock),
    ("perf_hud", MenuBarModule::PerfHud),
    ("weather", MenuBarModule::Weather),
    ("keyboard_layout", MenuBarModule::KeyboardLayout),
    ("printers", MenuBarModule::Printers),
];

/// What one `settings` call asks of the desktop: the same commands and
/// actions a settings window sends.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingsStep {
    /// Report a section.
    Get(String),
    Command(OsSettingsCommand),
    Hardware(HardwareAction),
    Ai(AiAction),
    Open(Option<String>),
}

/// The arguments of one call: each is absent or of the type asked for.
struct Args(Vec<(String, json::Value)>);

impl Args {
    fn parse(text: &str, known: &[&str]) -> Result<Args, String> {
        let text = if text.trim().is_empty() { "{}" } else { text };
        let Ok(json::Value::Obj(fields)) = json::parse(text.as_bytes()) else { return Err("the arguments are not a JSON object".into()) };
        if let Some((key, _)) = fields.iter().find(|(k, _)| !known.contains(&k.as_str())) {
            return Err(format!("unknown argument `{key}`"));
        }
        Ok(Args(fields))
    }

    fn typed<'a, T>(&'a self, key: &str, kind: &str, read: impl FnOnce(&'a json::Value) -> Option<T>) -> Result<Option<T>, String> {
        match self.0.iter().find(|(k, _)| k == key) {
            None => Ok(None),
            Some((_, value)) => read(value).map(Some).ok_or_else(|| format!("`{key}` must be {kind}")),
        }
    }

    fn str(&self, key: &str) -> Result<Option<&str>, String> {
        self.typed(key, "a string", |v| v.as_str())
    }

    fn bool(&self, key: &str) -> Result<Option<bool>, String> {
        self.typed(key, "true or false", |v| v.as_bool())
    }

    fn int(&self, key: &str, min: u64, max: u64) -> Result<Option<u32>, String> {
        self.typed(key, &format!("a whole number from {min} to {max}"), |v| v.as_u64().filter(|n| (min..=max).contains(n)).map(|n| n as u32))
    }

    /// One of `choices`, by name.
    fn choice<T: Clone>(&self, key: &str, choices: &[(&str, T)]) -> Result<Option<T>, String> {
        let Some(name) = self.str(key)? else { return Ok(None) };
        choices.iter().find(|(n, _)| *n == name).map(|(_, v)| Some(v.clone())).ok_or_else(|| {
            format!("`{key}` must be one of {}", choices.iter().map(|c| c.0).collect::<Vec<_>>().join(", "))
        })
    }
}

fn accent(name: &str) -> Option<AccentColor> {
    use AccentColor::*;
    if let Some(hex) = name.strip_prefix('#') {
        return (hex.len() == 6).then(|| u32::from_str_radix(hex, 16).ok().map(Custom))?;
    }
    [("blue", Blue), ("purple", Purple), ("pink", Pink), ("red", Red), ("orange", Orange), ("yellow", Yellow), ("green", Green), ("graphite", Graphite)]
        .into_iter()
        .find(|(n, _)| *n == name)
        .map(|(_, c)| c)
}

/// Turns a `settings` call into what it asks for, against the settings now.
/// Nothing is applied when any argument is wrong.
pub fn settings_steps(call: &ServiceCall, now: &OsSettings) -> Result<Vec<SettingsStep>, String> {
    use SettingsStep::{Command, Hardware};
    let args = |known: &[&str]| Args::parse(&call.args, known);
    let mut steps = Vec::new();
    match call.tool.as_str() {
        "get" => {
            let a = args(&["section"])?;
            let sections = ["appearance", "menubar", "dock", "wallpaper", "hardware", "all"].map(|s| (s, s));
            steps.push(SettingsStep::Get(a.choice("section", &sections)?.unwrap_or("all").into()));
        }
        "set_theme" => {
            let a = args(&["desktop_sheet", "theme_mode", "accent_color"])?;
            if let Some(sheet) = a.str("desktop_sheet")? {
                if makepad_widgets::desktop_style::find(sheet).is_none() {
                    return Err(format!("there is no desktop style `{sheet}`"));
                }
                steps.push(Command(OsSettingsCommand::SetDesktopSheet(sheet.into())));
            }
            if let Some(mode) = a.choice("theme_mode", &[("light", ThemeMode::Light), ("dark", ThemeMode::Dark), ("auto", ThemeMode::Auto)])? {
                steps.push(Command(OsSettingsCommand::SetThemeMode(mode)));
            }
            if let Some(name) = a.str("accent_color")? {
                let color = accent(name).ok_or("`accent_color` must be a colour name or #rrggbb")?;
                steps.push(Command(OsSettingsCommand::SetAccent(color)));
            }
        }
        "set_menubar" => {
            use MenuBarVisibility::*;
            let a = args(&["module", "visibility"])?;
            let visibilities = [("always", Always), ("when_active", WhenActive), ("control_center_only", ControlCenterOnly), ("hidden", Hidden)];
            let (Some(module), Some(visibility)) = (a.choice("module", &MODULES)?, a.choice("visibility", &visibilities)?) else {
                return Err("set_menubar needs `module` and `visibility`".into());
            };
            steps.push(Command(OsSettingsCommand::SetMenuBar { module, visibility }));
        }
        "set_dock" => {
            let a = args(&["auto_hide", "icon_size", "magnification", "show_desktop_icons", "position"])?;
            let mut dock = now.desktop_dock.clone();
            if let Some(on) = a.bool("magnification")? {
                dock.dock_magnification = on;
            }
            if let Some(on) = a.bool("show_desktop_icons")? {
                dock.show_desktop_icons = on;
            }
            if let Some(size) = a.int("icon_size", 36, 72)? {
                dock.dock_icon_size = size as u16;
            }
            if let Some(position) = a.choice("position", &[("bottom", DockPosition::Bottom), ("left", DockPosition::Left), ("right", DockPosition::Right)])? {
                dock.dock_position = position;
            }
            if dock != now.desktop_dock {
                steps.push(Command(OsSettingsCommand::Patch(OsSettingsPatch { desktop_dock: Some(dock), ..Default::default() })));
            }
            // after the patch, which still holds the old value
            if let Some(on) = a.bool("auto_hide")? {
                steps.push(Command(OsSettingsCommand::SetDockAutoHide(on)));
            }
        }
        "set_wallpaper" => {
            let a = args(&["source_kind", "value", "fit", "dim_in_dark_mode"])?;
            let value = a.str("value")?.filter(|v| !v.is_empty());
            let source = match a.str("source_kind")? {
                Some("theme") => WallpaperSource::Theme,
                Some("gradient") => WallpaperSource::StyleGradient,
                Some("shader") => {
                    let name = value.ok_or("a shader needs its name as `value`")?;
                    if crate::backdrop::Kind::from_name(name).is_none() {
                        return Err(format!("there is no wallpaper shader `{name}`"));
                    }
                    WallpaperSource::Shader(name.into())
                }
                Some("image") => {
                    let path = value.ok_or("an image needs its path as `value`")?;
                    if !std::path::Path::new(path).is_file() {
                        return Err(format!("there is no picture at {path}"));
                    }
                    WallpaperSource::Image(path.into())
                }
                _ => return Err("`source_kind` must be one of theme, gradient, shader, image".into()),
            };
            let fit = a.choice("fit", &[("fill", WallpaperFit::Fill), ("fit", WallpaperFit::Fit), ("center", WallpaperFit::Center)])?;
            let dim = a.bool("dim_in_dark_mode")?;
            let mut wallpaper = now.wallpaper.clone();
            wallpaper.source = source;
            wallpaper.fit = fit.unwrap_or(wallpaper.fit);
            wallpaper.dim_in_dark_mode = dim.unwrap_or(wallpaper.dim_in_dark_mode);
            steps.push(Command(OsSettingsCommand::Patch(OsSettingsPatch { wallpaper: Some(wallpaper), ..Default::default() })));
        }
        "generate_wallpaper" => {
            use AiWallpaperStyle::*;
            let a = args(&["prompt", "style", "upscale_4k"])?;
            let prompt = a.str("prompt")?.map(str::trim).filter(|p| !p.is_empty()).ok_or("generate_wallpaper needs a `prompt`")?;
            let styles = [
                ("minimalist_glass", MinimalistGlass),
                ("alpine_landscape", AlpineLandscape),
                ("abstract_fluid", AbstractFluid),
                ("japanese_architecture", JapaneseArchitecture),
                ("space_nebula", SpaceNebula),
                ("isometric_studio", IsometricStudio),
                ("custom", Custom),
            ];
            let mut wallpaper = now.wallpaper.clone();
            wallpaper.ai.prompt = prompt.into();
            wallpaper.ai.style_preset = a.choice("style", &styles)?.unwrap_or(wallpaper.ai.style_preset);
            wallpaper.ai.upscale_4k = a.bool("upscale_4k")?.unwrap_or(wallpaper.ai.upscale_4k);
            steps.push(Command(OsSettingsCommand::Patch(OsSettingsPatch { wallpaper: Some(wallpaper), ..Default::default() })));
            steps.push(SettingsStep::Ai(AiAction::Generate));
        }
        "set_audio" => {
            let a = args(&["volume_pct", "muted", "output_device"])?;
            if let Some(device) = a.str("output_device")? {
                steps.push(Hardware(HardwareAction::SelectOutput(device.into())));
            }
            if let Some(volume) = a.int("volume_pct", 0, 100)? {
                steps.push(Hardware(HardwareAction::SetOutputVolume(volume)));
            }
            if let Some(muted) = a.bool("muted")? {
                steps.push(Hardware(HardwareAction::SetOutputMuted(muted)));
            }
        }
        "set_display" => {
            let a = args(&["brightness_pct", "night_light", "scale"])?;
            if let Some(value) = a.int("brightness_pct", 0, 100)? {
                steps.push(Hardware(HardwareAction::SetBrightness(value)));
            }
            if let Some(on) = a.bool("night_light")? {
                steps.push(Hardware(HardwareAction::SetNightLight(on)));
            }
            let scale = a.typed("scale", "a factor from 1.0 to 3.0", |v| {
                let factor = match v {
                    json::Value::F64(f) => *f,
                    json::Value::Int(i) => *i as f64,
                    _ => return None,
                };
                (1.0..=3.0).contains(&factor).then(|| (factor * 100.0).round() as u32)
            })?;
            if let Some(scale) = scale {
                steps.push(Hardware(HardwareAction::SetDisplayScale(scale)));
            }
        }
        "open" => {
            let a = args(&["pane"])?;
            let pane = a.choice("pane", &PANES.map(|p| (p, p)))?;
            steps.push(SettingsStep::Open(pane.map(str::to_string)));
        }
        other => return Err(format!("settings has no tool `{other}`")),
    }
    if steps.is_empty() {
        return Err(format!("{} was given nothing to change", call.tool));
    }
    Ok(steps)
}

/// What the bus wants the WM to do with a frame.
pub enum Route {
    /// Send this JSON to that client's studio socket.
    ToClient(ClientId, String),
    /// Send this JSON to the pane client.
    ToPane(String),
    /// A call for the WM itself; answer with `os_reply`.
    Os(ServiceCall),
    /// A call of the print service; answer with `print_reply`.
    Print(ServiceCall),
    /// A call of the settings service; answer with `settings_reply`.
    Settings(ServiceCall),
    /// A prompt for a service executed in the WM, sent by its hosted pane.
    Confirm(EndpointId, ServiceDown),
    /// A frame for an IN-PROCESS instance (a module the WM hosts itself):
    /// the host runs its executor and answers with `local_reply`.
    Local(ClientId, ServiceDown),
    Drop,
}

#[derive(Default)]
pub struct AiBus {
    pub pane_client: Option<ClientId>,
    /// Clients whose first rejected AI frame has already been logged.
    logged_rejections: HashSet<ClientId>,
    /// The last manifest each client registered, for replay.
    manifests: HashMap<ClientId, ServiceManifest>,
    /// Clients that are module instances in this process (`m<id>`
    /// endpoints): no socket, their frames are made and answered here.
    /// This leg is what the web superbuild runs everything on.
    locals: HashSet<ClientId>,
    /// The process registry the clients' services are bridged into; `None`
    /// keeps the bus to the pane alone (tests).
    registry: Option<ServiceRegistry>,
    /// Per process client: the host half of its link in the registry.
    links: HashMap<ClientId, ServiceLinkHost>,
    /// Calls the registry sent down: their answers go back to it.
    registry_calls: HashMap<String, (ClientId, RegistryReply)>,
    pane_confirms: HashMap<EndpointId, ServiceConfirmations>,
    /// Frames for clients made by the bus itself (`Registered` answers).
    outbox: Vec<(ClientId, String)>,
    /// Clients that registered since the last look (the WM adds their pid).
    joined: Vec<ClientId>,
    /// The window the person is in, and the desktop's context line, both
    /// replayed to a pane that connects later.
    focused: Option<ClientId>,
    os_context: String,
}

#[derive(PartialEq)]
enum RegistryReply { Confirmation, Execution }

impl AiBus {
    /// A bus that also serves its clients through `registry`.
    pub fn with_registry(registry: ServiceRegistry) -> AiBus {
        AiBus { registry: Some(registry), ..Default::default() }
    }

    pub fn registry(&self) -> Option<&ServiceRegistry> {
        self.registry.as_ref()
    }

    /// Frames the bus made for clients, to put on their sockets.
    pub fn take_client_frames(&mut self) -> Vec<(ClientId, String)> {
        std::mem::take(&mut self.outbox)
    }

    /// Clients that registered since the last call.
    pub fn take_joined(&mut self) -> Vec<ClientId> {
        std::mem::take(&mut self.joined)
    }

    /// What the registry sent down since the last drain: calls and cancels
    /// for the clients, readdressed to their `w<id>` endpoints.
    pub fn drain_registry(&mut self) -> Vec<(ClientId, String)> {
        let mut out = Vec::new();
        let mut gone = Vec::new();
        for (client, host) in &self.links {
            loop {
                match host.down.try_recv() {
                    Ok(HostedDown { msg, .. }) => {
                        match &msg {
                            ServiceDown::Call(call) => {
                                self.registry_calls.insert(call.call_id.clone(), (*client, RegistryReply::Execution));
                            }
                            ServiceDown::Confirm { call_id, .. } => {
                                self.registry_calls.insert(call_id.clone(), (*client, RegistryReply::Confirmation));
                            }
                            ServiceDown::Cancel { call_id } => {
                                self.registry_calls.remove(call_id);
                            }
                            // the registry's own bookkeeping; the WM answered Register itself
                            _ => continue,
                        }
                        out.push((*client, HostedDown { to: Some(Self::endpoint_of(*client)), msg }.to_json()));
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        gone.push(*client);
                        break;
                    }
                }
            }
        }
        for client in gone {
            self.links.remove(&client);
        }
        out
    }

    pub fn handle_pane_confirm(&mut self, cx: &mut makepad_widgets::Cx, to: EndpointId, msg: ServiceDown) {
        match msg {
            ServiceDown::Confirm { call_id, tool, args } => {
                let label = if to.as_str() == OS_ENDPOINT {
                    Self::os_manifest(&[]).label
                } else if to.as_str() == PRINT_ENDPOINT {
                    Self::print_manifest().label
                } else if to.as_str() == SETTINGS_ENDPOINT {
                    Self::settings_manifest().label
                } else {
                    let Some(manifest) = Self::client_of(&to).and_then(|(_, c)| self.manifests.get(&c)) else { return };
                    manifest.label.clone()
                };
                self.pane_confirms.entry(to).or_default().ask(cx, &label, call_id, tool, args);
            }
            ServiceDown::Cancel { call_id } => {
                if let Some(prompts) = self.pane_confirms.get_mut(&to) { prompts.withdraw(cx, &call_id); }
            }
            _ => {}
        }
    }

    /// What a person calls the app behind an endpoint.
    pub fn label_of(&self, endpoint: &EndpointId) -> String {
        if endpoint.as_str() == OS_ENDPOINT {
            return "The desktop".into();
        }
        if endpoint.as_str() == PRINT_ENDPOINT {
            return Self::print_manifest().label;
        }
        if endpoint.as_str() == SETTINGS_ENDPOINT {
            return Self::settings_manifest().label;
        }
        Self::client_of(endpoint)
            .and_then(|(_, c)| self.manifests.get(&c))
            .map_or_else(|| "An app".into(), |m| m.label.clone())
    }

    /// The pane's frame for the person's answer to a confirmation it asked of
    /// `from`.
    pub fn confirm_answer_frame(from: EndpointId, call_id: String, allow: bool) -> String {
        HostedUp { from: Some(from), msg: ServiceUp::ConfirmAnswer { call_id, allow } }.to_json()
    }

    pub fn pane_confirm_answers(&mut self, cx: &mut makepad_widgets::Cx) -> Vec<String> {
        let mut frames = Vec::new();
        self.pane_confirms.retain(|from, prompts| {
            prompts.answers(cx, |msg| frames.push(HostedUp { from: Some(from.clone()), msg }.to_json()));
            !prompts.is_empty()
        });
        frames
    }

    /// A client's frame into its registry link: a registration opens the
    /// link; an answer to a registry call goes there and nowhere else.
    /// True when the frame is the registry's alone.
    fn to_registry(&mut self, client: ClientId, up: &HostedUp) -> bool {
        let Some(registry) = &self.registry else { return false };
        let endpoint = Self::endpoint_of(client);
        match &up.msg {
            ServiceUp::Register { manifest, port_tag } => {
                self.outbox.push((
                    client,
                    HostedDown { to: Some(endpoint.clone()), msg: ServiceDown::Registered { port_tag: *port_tag, endpoint: endpoint.clone() } }.to_json(),
                ));
                match self.links.get(&client) {
                    Some(host) => {
                        let _ = host.up.send(HostedUp { from: None, msg: up.msg.clone() });
                    }
                    None => {
                        let (link, host) = ServiceLink::pair(manifest.clone());
                        let _ = host.up.send(HostedUp { from: None, msg: up.msg.clone() });
                        match registry.register_as(link, endpoint, "hosted by the window manager", None) {
                            Ok(()) => {
                                self.links.insert(client, host);
                                self.joined.push(client);
                            }
                            Err(e) => makepad_widgets::log!("wm: the registry refused client {client}: {e}"),
                        }
                    }
                }
                false
            }
            ServiceUp::Unregister => {
                self.registry_calls.retain(|_, (owner, _)| *owner != client);
                if self.links.remove(&client).is_some() {
                    registry.unregister(&endpoint);
                }
                false
            }
            ServiceUp::ConfirmAnswer { call_id, .. } => {
                self.forward_registry_answer(client, call_id, true, up)
            }
            ServiceUp::Result(r) => self.forward_registry_answer(client, &r.call_id.clone(), true, up),
            ServiceUp::Progress { call_id, .. } => self.forward_registry_answer(client, &call_id.clone(), false, up),
            ServiceUp::Context(_) => {
                if let Some(host) = self.links.get(&client) {
                    let _ = host.up.send(HostedUp { from: None, msg: up.msg.clone() });
                }
                false
            }
            ServiceUp::Message { .. } => false,
            // never a client's to send (`on_custom` drops it first)
            ServiceUp::Focused => true,
        }
    }

    /// The pane's frame for focus moving to `client`, whether or not it
    /// serves tools: the assistant must not keep the last app that did.
    pub fn focus_frame(&mut self, client: ClientId) -> String {
        self.focused = Some(client);
        HostedUp { from: Some(self.endpoint_for(client)), msg: ServiceUp::Focused }.to_json()
    }

    pub fn focused(&self) -> Option<ClientId> {
        self.focused
    }

    /// The pane's frame for a new desktop context; `None` when it is unchanged.
    pub fn os_context_frame(&mut self, text: String) -> Option<String> {
        if text == self.os_context {
            return None;
        }
        self.os_context = text;
        Some(Self::context_frame(&self.os_context))
    }

    fn context_frame(text: &str) -> String {
        HostedUp {
            from: Some(EndpointId(OS_ENDPOINT.into())),
            msg: ServiceUp::Context(ServiceContext { text: text.into() }),
        }
        .to_json()
    }

    fn forward_registry_answer(&mut self, client: ClientId, call_id: &str, last: bool, up: &HostedUp) -> bool {
        let Some((owner, expected)) = self.registry_calls.get(call_id) else { return false };
        if *owner != client { return false }
        if (*expected == RegistryReply::Confirmation) != matches!(up.msg, ServiceUp::ConfirmAnswer { .. }) {
            return true; // Out of order: keep the route for the expected reply.
        }
        if last {
            self.registry_calls.remove(call_id);
        }
        if let Some(host) = self.links.get(&client) {
            let _ = host.up.send(HostedUp { from: None, msg: up.msg.clone() });
        }
        true
    }

    pub fn endpoint_of(client: ClientId) -> EndpointId {
        EndpointId(format!("w{client}"))
    }

    /// `w<id>` for a process client, `m<id>` for an in-process instance.
    pub fn endpoint_for(&self, client: ClientId) -> EndpointId {
        if self.locals.contains(&client) {
            EndpointId(format!("m{client}"))
        } else {
            Self::endpoint_of(client)
        }
    }

    /// (is local, client) from an endpoint string; `None` for neither kind.
    fn client_of(endpoint: &EndpointId) -> Option<(bool, ClientId)> {
        let s = endpoint.as_str();
        let local = match s.chars().next() {
            Some('w') => false,
            Some('m') => true,
            _ => return None,
        };
        s[1..].parse::<ClientId>().ok().map(|c| (local, c))
    }

    /// An in-process instance joins the bus: remembered like any client's
    /// registration (so the replay carries it) and announced to the pane
    /// now with the frame this returns.
    pub fn register_local(&mut self, client: ClientId, manifest: ServiceManifest) -> String {
        self.locals.insert(client);
        self.manifests.insert(client, manifest.clone());
        HostedUp { from: Some(self.endpoint_for(client)), msg: ServiceUp::Register { manifest, port_tag: 0 } }.to_json()
    }

    /// An in-process instance's answer, as a frame for the pane.
    pub fn local_reply(&self, client: ClientId, result: ToolResult) -> String {
        self.local_up(client, ServiceUp::Result(result))
    }

    /// An in-process instance's asynchronous publication, stamped with the
    /// same module endpoint as its call results.
    pub fn local_message(&self, client: ClientId, sub_id: String, message: Message) -> String {
        self.local_up(
            client,
            ServiceUp::Message {
                sub_id,
                topic: message.topic,
                text: message.text,
                data: message.data,
                final_: message.final_,
            },
        )
    }

    fn local_up(&self, client: ClientId, msg: ServiceUp) -> String {
        HostedUp { from: Some(self.endpoint_for(client)), msg }.to_json()
    }

    pub fn local_clients(&self) -> Vec<ClientId> {
        let mut out: Vec<ClientId> = self.locals.iter().copied().collect();
        out.sort_unstable();
        out
    }

    pub fn is_pane(&self, client: ClientId) -> bool {
        self.pane_client == Some(client)
    }

    /// Every client with a live registration, oldest first.
    pub fn registered_clients(&self) -> Vec<ClientId> {
        let mut clients: Vec<ClientId> = self.manifests.keys().copied().collect();
        clients.sort_unstable();
        clients
    }

    /// The `os` manifest the pane learns about the WM from.
    pub fn os_manifest(apps: &[(String, String)]) -> ServiceManifest {
        let mut brief = String::from(
            "The desktop itself: which apps exist and run, starting and focusing them. \
             Apps that are not running have no tools until `os.launch` starts them; a running app's \
             tools are already in your table — call them, never launch it again. Known apps: ",
        );
        brief.push_str(
            &apps.iter().map(|(id, label)| format!("{label} (`{id}`)")).collect::<Vec<_>>().join(", "),
        );
        brief.push('.');
        ServiceManifest::new(OS_ENDPOINT, "Desktop", brief)
            .with_tool(ToolDef::new(
                "list",
                "The apps this desktop knows (its own and the Wayland apps of its launcher), and which are running.",
                r#"{"type":"object","properties":{}}"#,
                Risk::Read,
            ))
            .with_tool(ToolDef::new(
                "launch",
                "Start an app that is NOT running (see the running list), by its id from os.list (`wl.<name>` ids are Wayland apps). A running app's tools are already available — call them directly instead of launching.",
                r#"{"type":"object","properties":{"app":{"type":"string","description":"the app id from os.list"}},"required":["app"]}"#,
                Risk::Act,
            ))
            .with_tool(ToolDef::new(
                "run",
                "Run a program (a command line) as a Wayland window on this desktop. Only for programs os.list does not have.",
                r#"{"type":"object","properties":{"command":{"type":"string","description":"the program and its arguments"}},"required":["command"]}"#,
                Risk::Destructive,
            ))
            .with_tool(ToolDef::new(
                "focus",
                "Bring a running app to the front.",
                r#"{"type":"object","properties":{"app":{"type":"string"}},"required":["app"]}"#,
                Risk::Act,
            ))
            .with_tool(ToolDef::new(
                "maximize",
                "Make a running app's window fill the desktop (a new window may open small).",
                r#"{"type":"object","properties":{"app":{"type":"string"}},"required":["app"]}"#,
                Risk::Act,
            ))
            .with_tool(ToolDef::new(
                "close",
                "Close a running app's window.",
                r#"{"type":"object","properties":{"app":{"type":"string"}},"required":["app"]}"#,
                Risk::Act,
            ))
            .with_tool(ToolDef::new(
                "open",
                "Open a file in its associated app (images, video, csv, pdf, html) as a new window; `app` overrides the association.",
                r#"{"type":"object","properties":{"path":{"type":"string","description":"absolute path of the file"},"app":{"type":"string","description":"an app id from os.list, optional"}},"required":["path"]}"#,
                Risk::Act,
            ))
            .with_tool(ToolDef::new(
                "prewarm_o3",
                "Pre-warm the MakepadOS Relax JIT full-O3 cache for an app (`all`, `wm`, or comma-separated app ids), or query/pause/resume/cancel background pre-warming.",
                r#"{"type":"object","properties":{"action":{"type":"string","description":"start, status, pause, resume, or cancel"},"app":{"type":"string","description":"all, wm, or comma-separated MakepadOS app ids"}}}"#,
                Risk::Act,
            ))
            .with_tool(ToolDef::new(
                "state",
                "The desktop now: workspaces, windows (endpoint, app, title, rectangle, focused), screen, audio level and whether a text field has focus.",
                r#"{"type":"object","properties":{}}"#,
                Risk::Read,
            ))
            .with_tool(ToolDef::new(
                "arrange",
                "Place a running app's window: `place` is left, right, top, bottom, maximize, float or tile; `split_with` puts another running app beside it; `workspace` (from 1) moves it there.",
                r#"{"type":"object","properties":{"app":{"type":"string"},"place":{"type":"string"},"split_with":{"type":"string"},"workspace":{"type":"integer"}},"required":["app"]}"#,
                Risk::Act,
            ))
            .with_tool(ToolDef::new(
                "handoff",
                "Hand a file or text to an app, starting it if needed: `path` opens there; `text` is put on the clipboard and the app comes to the front.",
                r#"{"type":"object","properties":{"app":{"type":"string"},"path":{"type":"string"},"text":{"type":"string"}},"required":["app"]}"#,
                Risk::Act,
            ))
            .with_tool(ToolDef::new(
                "clipboard",
                "Read the text last copied on this desktop (`op`: read), or replace it (`op`: write with `text`). Not readable while a password field or vault app has focus.",
                r#"{"type":"object","properties":{"op":{"type":"string","description":"read or write"},"text":{"type":"string"}},"required":["op"]}"#,
                Risk::Act,
            ))
            .with_tool(ToolDef::new(
                "notify",
                "Show a notification on the desktop.",
                r#"{"type":"object","properties":{"title":{"type":"string"},"body":{"type":"string"}},"required":["title"]}"#,
                Risk::Act,
            ))
            .with_tool(ToolDef::new(
                "ui_inspect",
                "The semantic UI tree of a running app (node ids, roles, names, values): the way into an app with no tool for the job. `query` narrows it, e.g. `role=button name=Save`.",
                r#"{"type":"object","properties":{"app":{"type":"string","description":"an app id from os.list, or `shell`"},"query":{"type":"string"}},"required":["app"]}"#,
                Risk::Read,
            ))
            .with_tool(ToolDef::new(
                "ui_act",
                "Act on one node of a running app's UI, by the `node_id` os.ui_inspect gave: `action` is press, focus, set_value or type_text (the last two take `value`). Not available on the desktop's own UI or the chat.",
                r#"{"type":"object","properties":{"app":{"type":"string"},"node_id":{"type":"string"},"action":{"type":"string"},"value":{"type":"string"}},"required":["app","node_id","action"]}"#,
                Risk::Destructive,
            ))
    }

    /// The `print` service. Reading is free; whatever puts ink on paper or
    /// takes a job away is confirmed by the person each time.
    pub fn print_manifest() -> ServiceManifest {
        ServiceManifest::new(
            PRINT_ENDPOINT,
            "Printing",
            "The desktop's printers and print queue. `list_printers` names the printers and their ids.",
        )
        .with_tool(ToolDef::new(
            "list_printers",
            "The printers set up and those found on the local network, with their ids and state.",
            r#"{"type":"object","properties":{}}"#,
            Risk::Read,
        ))
        .with_tool(ToolDef::new(
            "queue_status",
            "The print jobs, their state, and anything stopping them (paper jam, out of paper).",
            r#"{"type":"object","properties":{}}"#,
            Risk::Read,
        ))
        .with_tool(ToolDef::new(
            "printer_ink",
            "Ink or toner levels of a printer (the default one without `printer_id`).",
            r#"{"type":"object","properties":{"printer_id":{"type":"string"}}}"#,
            Risk::Read,
        ))
        .with_tool(ToolDef::new(
            "print_file",
            "Print a PDF or image file.",
            r#"{"type":"object","properties":{"path":{"type":"string","description":"absolute path of the file"},"printer_id":{"type":"string","description":"from list_printers; the default printer when absent"},"copies":{"type":"integer"},"pages":{"type":"string","description":"like 1-3,5"},"duplex":{"type":"string","enum":["one-sided","long-edge","short-edge"]},"color":{"type":"string","enum":["auto","color","monochrome"]},"paper":{"type":"string","description":"A4, Letter, Legal, 4x6 or 5x7"}},"required":["path"]}"#,
            Risk::Destructive,
        ))
        .with_tool(ToolDef::new(
            "test_page",
            "Print a test page.",
            r#"{"type":"object","properties":{"printer_id":{"type":"string"}}}"#,
            Risk::Destructive,
        ))
        .with_tool(ToolDef::new(
            "cancel_job",
            "Cancel a print job that is waiting or printing.",
            r#"{"type":"object","properties":{"job_id":{"type":"integer","description":"from queue_status"}},"required":["job_id"]}"#,
            Risk::Destructive,
        ))
    }

    /// The `settings` service: what System Settings shows and changes. Every
    /// change is one the person can change back.
    pub fn settings_manifest() -> ServiceManifest {
        ServiceManifest::new(SETTINGS_ENDPOINT, "Settings", "The desktop's settings. `get` reads them; the others change them as System Settings does.")
        .with_tool(ToolDef::new(
            "get",
            "The desktop's settings: appearance, menu bar, Dock, wallpaper, and what the machine reports of its hardware.",
            r#"{"type":"object","properties":{"section":{"type":"string","enum":["appearance","menubar","dock","wallpaper","hardware","all"]}},"additionalProperties":false}"#,
            Risk::Read,
        ))
        .with_tool(ToolDef::new(
            "set_theme",
            "Change the desktop style (a style sheet id), light/dark/auto, or the accent colour (a name or #rrggbb).",
            r#"{"type":"object","properties":{"desktop_sheet":{"type":"string"},"theme_mode":{"type":"string","enum":["light","dark","auto"]},"accent_color":{"type":"string"}},"additionalProperties":false}"#,
            Risk::Act,
        ))
        .with_tool(ToolDef::new(
            "set_menubar",
            "Choose when a status module shows in the menu bar or tray.",
            r#"{"type":"object","properties":{"module":{"type":"string","enum":["network","bluetooth","sound","battery","displays","desk_link","ai_hub","devhub","temps","gamepad","o3_prewarm","vault_lock","perf_hud","weather","keyboard_layout","printers"]},"visibility":{"type":"string","enum":["always","when_active","control_center_only","hidden"]}},"required":["module","visibility"],"additionalProperties":false}"#,
            Risk::Act,
        ))
        .with_tool(ToolDef::new(
            "set_dock",
            "Change the Dock and the desktop's icons.",
            r#"{"type":"object","properties":{"auto_hide":{"type":"boolean"},"icon_size":{"type":"integer","minimum":36,"maximum":72},"magnification":{"type":"boolean"},"show_desktop_icons":{"type":"boolean"},"position":{"type":"string","enum":["bottom","left","right"]}},"additionalProperties":false}"#,
            Risk::Act,
        ))
        .with_tool(ToolDef::new(
            "set_wallpaper",
            "Show the theme's wallpaper, the style's gradient, a procedural shader by name, or a picture by absolute path.",
            r#"{"type":"object","properties":{"source_kind":{"type":"string","enum":["theme","gradient","shader","image"]},"value":{"type":"string"},"fit":{"type":"string","enum":["fill","fit","center"]},"dim_in_dark_mode":{"type":"boolean"}},"required":["source_kind"],"additionalProperties":false}"#,
            Risk::Act,
        ))
        .with_tool(ToolDef::new(
            "generate_wallpaper",
            "Make a wallpaper with an installed image model and show it when done. Progress appears in System Settings.",
            r#"{"type":"object","properties":{"prompt":{"type":"string"},"style":{"type":"string","enum":["minimalist_glass","alpine_landscape","abstract_fluid","japanese_architecture","space_nebula","isometric_studio","custom"]},"upscale_4k":{"type":"boolean"}},"required":["prompt"],"additionalProperties":false}"#,
            Risk::Act,
        ))
        .with_tool(ToolDef::new(
            "set_audio",
            "Set the output volume or mute, or pick an output device by the id or name `get` reports.",
            r#"{"type":"object","properties":{"volume_pct":{"type":"integer","minimum":0,"maximum":100},"muted":{"type":"boolean"},"output_device":{"type":"string"}},"additionalProperties":false}"#,
            Risk::Act,
        ))
        .with_tool(ToolDef::new(
            "set_display",
            "Set brightness, Night Light or the desktop scale (a factor, 1.0 to 3.0), where this desktop can.",
            r#"{"type":"object","properties":{"brightness_pct":{"type":"integer","minimum":0,"maximum":100},"night_light":{"type":"boolean"},"scale":{"type":"number","minimum":1,"maximum":3}},"additionalProperties":false}"#,
            Risk::Act,
        ))
        .with_tool(ToolDef::new(
            "open",
            "Open System Settings, on a pane when given.",
            r#"{"type":"object","properties":{"pane":{"type":"string","enum":["wallpaper","menubar","dock","displays","sound","network","printers","storage","privacy","general"]}},"additionalProperties":false}"#,
            Risk::Act,
        ))
    }

    /// The settings service's answer, as a frame for the pane.
    pub fn settings_reply(result: ToolResult) -> String {
        HostedUp { from: Some(EndpointId(SETTINGS_ENDPOINT.into())), msg: ServiceUp::Result(result) }.to_json()
    }

    /// The frames the pane must see when it connects: the WM's own
    /// registrations, then every client's last one.
    pub fn replay(&self, os_manifest: ServiceManifest) -> Vec<String> {
        let mut out = vec![HostedUp {
            from: Some(EndpointId(OS_ENDPOINT.into())),
            msg: ServiceUp::Register { manifest: os_manifest, port_tag: 0 },
        }
        .to_json(),
        HostedUp {
            from: Some(EndpointId(PRINT_ENDPOINT.into())),
            msg: ServiceUp::Register { manifest: Self::print_manifest(), port_tag: 0 },
        }
        .to_json(),
        HostedUp {
            from: Some(EndpointId(SETTINGS_ENDPOINT.into())),
            msg: ServiceUp::Register { manifest: Self::settings_manifest(), port_tag: 0 },
        }
        .to_json()];
        for client in self.registered_clients() {
            out.push(
                HostedUp {
                    from: Some(self.endpoint_for(client)),
                    msg: ServiceUp::Register { manifest: self.manifests[&client].clone(), port_tag: 0 },
                }
                .to_json(),
            );
        }
        if !self.os_context.is_empty() {
            out.push(Self::context_frame(&self.os_context));
        }
        if let Some(client) = self.focused {
            out.push(HostedUp { from: Some(self.endpoint_for(client)), msg: ServiceUp::Focused }.to_json());
        }
        out
    }

    /// The pane-state broadcast: one `ChatOpen` frame per registered
    /// PROCESS client, addressed to its endpoint (an in-process instance
    /// hears it from the host directly).
    pub fn chat_open_frames(&self, open: bool) -> Vec<(ClientId, String)> {
        self.registered_clients()
            .into_iter()
            .filter(|client| !self.locals.contains(client))
            .map(|client| {
                let frame = HostedDown { to: Some(Self::endpoint_of(client)), msg: ServiceDown::ChatOpen { open } };
                (client, frame.to_json())
            })
            .collect()
    }

    /// A `Custom` frame from `client`. The WM's own `WmRequest` envelope is
    /// not ours and yields `Drop`.
    pub fn on_custom(&mut self, client: ClientId, json: &str) -> Route {
        if self.is_pane(client) {
            let down = match HostedDown::parse_checked(json) {
                Some(Ok(down)) => down,
                Some(Err(rejected)) => return self.rejected_route(client, rejected),
                None => return Route::Drop,
            };
            let Some(to) = down.to.clone() else { return Route::Drop };
            let local = [OS_ENDPOINT, PRINT_ENDPOINT, SETTINGS_ENDPOINT].contains(&to.as_str()) || Self::client_of(&to).is_some_and(|(local, id)| local && self.locals.contains(&id));
            if local && (matches!(&down.msg, ServiceDown::Confirm { .. }) ||
                matches!(&down.msg, ServiceDown::Cancel { call_id } if self.pane_confirms.get(&to).is_some_and(|p| p.contains(call_id)))) {
                return Route::Confirm(to, down.msg);
            }
            if to.as_str() == OS_ENDPOINT {
                return match down.msg {
                    ServiceDown::Call(call) => Route::Os(call),
                    _ => Route::Drop,
                };
            }
            if to.as_str() == PRINT_ENDPOINT {
                return match down.msg {
                    ServiceDown::Call(call) => Route::Print(call),
                    _ => Route::Drop,
                };
            }
            if to.as_str() == SETTINGS_ENDPOINT {
                return match down.msg {
                    ServiceDown::Call(call) => Route::Settings(call),
                    _ => Route::Drop,
                };
            }
            return match Self::client_of(&to) {
                Some((true, target)) if self.locals.contains(&target) => Route::Local(target, down.msg),
                Some((false, target)) if !self.locals.contains(&target) && self.manifests.contains_key(&target) => {
                    Route::ToClient(target, down.to_json())
                }
                _ => Route::Drop,
            };
        }
        let mut up = match HostedUp::parse_checked(json) {
            Some(Ok(up)) => up,
            Some(Err(rejected)) => return self.rejected_route(client, rejected),
            None => return Route::Drop,
        };
        // The sender's claim is never used: the link IS the identity.
        up.from = Some(Self::endpoint_of(client));
        // Focus is the WM's own word; a client that sends it is dropped.
        if up.msg == ServiceUp::Focused {
            if self.logged_rejections.insert(client) {
                makepad_widgets::error!("wm rejected a focus frame from client {client}: only the desktop says what has focus");
            }
            return Route::Drop;
        }
        // once per app open (and per re-announce): whether the WM knows an app's tools
        if let ServiceUp::Register { manifest, .. } = &up.msg {
            makepad_widgets::log!("wm: client {client} joined the AI bus as `{}` ({} tools)", manifest.id, manifest.tools.len());
        }
        if self.to_registry(client, &up) {
            return Route::Drop;
        }
        match &up.msg {
            ServiceUp::Register { manifest, .. } => {
                self.manifests.insert(client, manifest.clone());
            }
            ServiceUp::Unregister => {
                self.manifests.remove(&client);
            }
            _ => {}
        }
        Route::ToPane(up.to_json())
    }

    fn rejected_route(&mut self, client: ClientId, rejected: RejectedFrame) -> Route {
        if self.logged_rejections.insert(client) {
            makepad_widgets::error!("wm rejected an AI service frame from client {client}: {}", rejected.error);
        }
        let terminal = if self.is_pane(client) {
            rejected.kind == RejectedKind::Call
        } else {
            rejected.kind == RejectedKind::Result
        };
        if !rejected.mismatch && !terminal {
            return Route::Drop;
        }
        let Some(call_id) = rejected.call_id.filter(|id| is_opaque_id(id)) else {
            return Route::Drop;
        };
        let from = if self.is_pane(client) {
            let Some(to) = rejected.endpoint.filter(|ep| is_opaque_id(ep)) else {
                return Route::Drop;
            };
            EndpointId(to)
        } else {
            Self::endpoint_of(client)
        };
        let mut result = if rejected.mismatch {
            ToolResult::unavailable(call_id, HOSTED_BUILD_MISMATCH)
        } else if rejected.kind == RejectedKind::Result {
            ToolResult::failed(call_id, format!("tool reply rejected: {}", rejected.error))
        } else {
            ToolResult::failed(call_id, rejected.error)
        };
        result.bound();
        let up = HostedUp { from: Some(from), msg: ServiceUp::Result(result) };
        if !self.is_pane(client) && self.to_registry(client, &up) {
            return Route::Drop;
        }
        Route::ToPane(up.to_json())
    }

    /// A client died: the pane hears an `Unregister` on its behalf.
    pub fn client_died(&mut self, client: ClientId) -> Option<String> {
        self.logged_rejections.remove(&client);
        if self.focused == Some(client) {
            self.focused = None;
        }
        if self.is_pane(client) {
            self.pane_client = None;
            self.pane_confirms.clear();
            return None;
        }
        self.registry_calls.retain(|_, (owner, _)| *owner != client);
        if self.links.remove(&client).is_some() {
            if let Some(registry) = &self.registry {
                registry.unregister(&Self::endpoint_of(client));
            }
        }
        self.manifests.remove(&client)?;
        let endpoint = self.endpoint_for(client);
        self.pane_confirms.remove(&endpoint);
        let from = Some(endpoint);
        self.locals.remove(&client);
        Some(HostedUp { from, msg: ServiceUp::Unregister }.to_json())
    }

    /// The WM's answer to one of its own calls, as a frame for the pane.
    pub fn os_reply(result: ToolResult) -> String {
        HostedUp { from: Some(EndpointId(OS_ENDPOINT.into())), msg: ServiceUp::Result(result) }.to_json()
    }

    /// The print service's answer, as a frame for the pane.
    pub fn print_reply(result: ToolResult) -> String {
        HostedUp { from: Some(EndpointId(PRINT_ENDPOINT.into())), msg: ServiceUp::Result(result) }.to_json()
    }

    /// A string argument of an os call, trimmed. `None` when absent or
    /// not a string — the caller refuses, it never guesses.
    pub fn str_arg(call: &ServiceCall, key: &str) -> Option<String> {
        match json::parse(call.args.as_bytes()) {
            Ok(json::Value::Obj(fields)) => fields
                .into_iter()
                .find(|(k, _)| k == key)
                .and_then(|(_, v)| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty()),
            _ => None,
        }
    }

    /// The `app` argument, lowercased like a registry id.
    pub fn app_arg(call: &ServiceCall) -> Option<String> {
        Self::str_arg(call, "app").map(|s| s.to_lowercase())
    }
}

/// One window as the `os` context and `os.state` name it.
#[derive(Clone, Debug, Default)]
pub struct OsWindow {
    pub endpoint: String,
    pub app: String,
    pub label: String,
    pub title: String,
    pub cwd: Option<String>,
}

/// Bytes of clipboard text the context line previews.
const CLIPBOARD_PREVIEW_BYTES: usize = 60;

/// What the desktop tells the assistant about itself.
#[derive(Clone, Debug, Default)]
pub struct OsContext {
    pub focused: Option<OsWindow>,
    pub windows: Vec<OsWindow>,
    /// The shown workspace (from 1) and how many there are.
    pub workspace: (usize, usize),
    pub style: String,
    pub text_input_focused: bool,
    /// The text last copied on this desktop.
    pub clipboard: Option<String>,
    /// A password field or a vault app has, or may have, the focus.
    pub sensitive: bool,
    pub volume: Option<u32>,
    pub ai_hub: bool,
}

/// An app whose whole window is private.
pub fn sensitive_app(app: &str) -> bool {
    ["secrets", "vault", "password", "keychain"].iter().any(|word| app.contains(word))
}

impl OsContext {
    pub fn clipboard_line(&self) -> String {
        match &self.clipboard {
            None => "empty".into(),
            Some(_) if self.sensitive => "<redacted: sensitive focus>".into(),
            Some(text) => {
                let mut preview = text.clone();
                truncate_to_char_boundary(&mut preview, CLIPBOARD_PREVIEW_BYTES);
                let more = if preview.len() < text.len() { "..." } else { "" };
                // escaped, so copied text cannot write lines of its own
                format!("text ({} bytes, preview={preview:?}{more})", text.len())
            }
        }
    }

    /// The context lines, at most [`MAX_CONTEXT_BYTES`]. Titles and paths are
    /// escaped: they are the apps' words, not the desktop's.
    pub fn to_text(&self) -> String {
        let focused = match &self.focused {
            None => "nothing".to_string(),
            Some(w) => {
                let mut line = format!("{} ({}, app={}, title={:?}", w.label, w.endpoint, w.app, w.title);
                if let Some(cwd) = &w.cwd {
                    line.push_str(&format!(", cwd={cwd:?}"));
                }
                line.push_str(&format!(", text_input_focused={})", self.text_input_focused));
                line
            }
        };
        let windows = self
            .windows
            .iter()
            .map(|w| format!("{}({}:{:?})", w.label, w.endpoint, w.title))
            .collect::<Vec<_>>()
            .join(", ");
        let volume = self.volume.map_or("unknown".to_string(), |v| format!("{v}%"));
        let mut text = format!(
            "focused: {focused}\nclipboard: {} | audio: {volume} | ai_hub: {}\nworkspace: {}/{} | style: {} | windows: {windows}",
            self.clipboard_line(),
            if self.ai_hub { "running" } else { "off" },
            self.workspace.0,
            self.workspace.1,
            self.style,
        );
        truncate_to_char_boundary(&mut text, MAX_CONTEXT_BYTES);
        text
    }
}

/// What the desktop last told the assistant, and what it needs to tell it
/// again: the copied text, and whether the focused field holds a password.
#[derive(Default)]
pub struct OsSync {
    fingerprint: u64,
    /// The text last copied, and whether it was copied from somewhere private.
    clipboard: Option<(String, bool)>,
    clipboard_seq: u64,
    /// The text field last asked about: (client, its caret line).
    probed: Option<(ClientId, u64)>,
    /// Bumps with each question; an older answer is stale.
    generation: u64,
    /// The focused field is known not to be a password field.
    plain_field: bool,
    #[cfg(not(target_arch = "wasm32"))]
    jobs: ui::UiJobs,
}

impl App {
    fn text_input(&mut self, client: ClientId) -> Option<u64> {
        self.state_mut().phone.ime.get(&client).filter(|ime| ime.visible).map(|ime| (ime.y as f64).to_bits())
    }

    /// The focus is, or may be, on something private. Fail closed: a client
    /// whose fields cannot be asked (a module, a foreign app) counts, and so
    /// does a text field not yet known to be an ordinary one.
    fn focus_is_sensitive(&mut self) -> bool {
        let Some(client) = self.state_mut().screens.focused_client() else { return false };
        let Some(slot) = self.state_mut().clients.get(&client) else { return false };
        if sensitive_app(&slot.app) || slot.sender.is_none() {
            return true;
        }
        self.text_input(client).is_some() && !self.os_sync.plain_field
    }

    /// Text reached the desktop's clipboard.
    pub(crate) fn note_clipboard(&mut self, text: &str) {
        if self.state.is_none() || text.is_empty() {
            return;
        }
        let private = self.focus_is_sensitive();
        self.os_sync.clipboard = Some((text.to_string(), private));
        self.os_sync.clipboard_seq += 1;
    }

    /// The windows the person can reach, in launch order.
    fn os_windows(&mut self) -> Vec<(ClientId, OsWindow)> {
        let state = self.state_mut();
        let mut ids: Vec<ClientId> = state
            .clients
            .iter()
            .filter(|(id, s)| !s.warm && !s.pane && s.closing.is_none() && state.screens.screen_of(**id).is_some())
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids.into_iter()
            .filter_map(|id| {
                let endpoint = self.ai_bus.endpoint_for(id).0;
                let slot = self.state_mut().clients.get(&id)?;
                let private = sensitive_app(&slot.app);
                let window = OsWindow {
                    endpoint,
                    app: slot.app.clone(),
                    label: crate::clients::find_app(&slot.app).map_or_else(|| slot.app.clone(), |a| a.label),
                    title: if private { String::new() } else { slot.title.clone() },
                    cwd: slot.pwd.as_ref().filter(|_| !private).map(|p| p.to_string_lossy().into_owned()),
                };
                Some((id, window))
            })
            .collect()
    }

    fn os_context(&mut self) -> OsContext {
        let focused = self.state_mut().screens.focused_client();
        let sensitive = self.focus_is_sensitive() || self.os_sync.clipboard.as_ref().is_some_and(|(_, private)| *private);
        let text_input_focused = focused.is_some_and(|c| self.text_input(c).is_some());
        let windows = self.os_windows();
        let volume = self.bar_sample.volume;
        let ai_hub = self.hub_link.app_pid().is_some();
        let state = self.state_mut();
        let spaces = &state.layout().spaces;
        let shown = spaces.items().iter().take(spaces.cur() + 1).filter(|s| s.is_desktop()).count().max(1);
        let count = spaces.desktop_count();
        let style = format!("{:?} ({})", state.style.target, if state.style.dark { "dark" } else { "light" });
        OsContext {
            focused: windows.iter().find(|(id, _)| Some(*id) == focused).map(|(_, w)| w.clone()),
            windows: windows.into_iter().map(|(_, w)| w).collect(),
            workspace: (shown, count),
            style,
            text_input_focused,
            clipboard: self.os_sync.clipboard.as_ref().map(|(text, _)| text.clone()),
            sensitive,
            volume,
            ai_hub,
        }
    }

    /// Everything the context is made of, hashed without allocating: the
    /// context is built only when this moves.
    fn os_fingerprint(&mut self) -> u64 {
        let seq = self.os_sync.clipboard_seq;
        let plain = self.os_sync.plain_field;
        let volume = self.bar_sample.volume;
        let hub = self.hub_link.app_pid();
        let state = self.state_mut();
        let mut windows = 0u64;
        for (id, slot) in &state.clients {
            if !slot.warm && !slot.pane && slot.closing.is_none() {
                let mut h = DefaultHasher::new();
                (id, &slot.title, &slot.pwd, slot.sender.is_some()).hash(&mut h);
                windows ^= h.finish();
            }
        }
        let focused = state.screens.focused_client();
        let ime = focused.and_then(|c| state.phone.ime.get(&c)).map(|ime| (ime.visible, (ime.y as f64).to_bits()));
        let spaces = &state.layout().spaces;
        let mut h = DefaultHasher::new();
        (windows, focused, ime, spaces.cur(), spaces.len(), state.screens.active).hash(&mut h);
        (std::mem::discriminant(&state.style.target), state.style.dark, seq, plain, volume, hub).hash(&mut h);
        h.finish() | 1
    }

    /// Once an event: whatever moved the focus or changed the desktop, the
    /// assistant hears it.
    pub(crate) fn sync_ai_context(&mut self, cx: &mut Cx) {
        #[cfg(not(target_arch = "wasm32"))]
        self.drain_ui_jobs(cx);
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
        if self.state.is_none() {
            return;
        }
        let focused = self.state_mut().screens.focused_client();
        if let Some(client) = focused {
            if self.ai_bus.focused() != Some(client) {
                self.announce_focus(client);
            }
            self.probe_field(cx, client);
        }
        let fingerprint = self.os_fingerprint();
        if fingerprint == self.os_sync.fingerprint {
            return;
        }
        self.os_sync.fingerprint = fingerprint;
        let text = self.os_context().to_text();
        if let Some(registry) = self.ai_bus.registry() {
            for endpoint in registry.instances_of(OS_ENDPOINT) {
                registry.set_context(&endpoint, &text);
            }
        }
        if let Some(frame) = self.ai_bus.os_context_frame(text) {
            self.send_to_pane(frame);
        }
    }

    pub(crate) fn announce_focus(&mut self, client: ClientId) {
        let frame = self.ai_bus.focus_frame(client);
        self.send_to_pane(frame);
        if let Some(registry) = self.ai_bus.registry() {
            registry.focus(&AiBus::endpoint_of(client));
        }
    }

    /// Asks the app once per text field whether it is a password field.
    fn probe_field(&mut self, cx: &mut Cx, client: ClientId) {
        let Some(line) = self.text_input(client) else {
            if self.os_sync.probed.take().is_some() {
                self.os_sync.plain_field = false;
                self.os_sync.generation += 1;
            }
            return;
        };
        if self.os_sync.probed == Some((client, line)) {
            return;
        }
        self.os_sync.probed = Some((client, line));
        self.os_sync.plain_field = false;
        self.os_sync.generation += 1;
        #[cfg(not(target_arch = "wasm32"))]
        {
            let req = ui::ui_inspect_request(&client.to_string(), Some("role=password_field states=focused"));
            let job = ui::UiJob::SecureProbe { generation: self.os_sync.generation };
            self.os_sync.jobs.send(&cx.thread_spawner(), job, req);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn drain_ui_jobs(&mut self, cx: &mut Cx) {
        for done in self.os_sync.jobs.drain() {
            match done.job {
                ui::UiJob::SecureProbe { generation } => {
                    if generation == self.os_sync.generation {
                        self.os_sync.plain_field = done.ok && done.text.ends_with("-- 0 matches");
                    }
                }
                ui::UiJob::Call { call_id, in_process } => {
                    let mut result = match done.ok {
                        true => ToolResult::ok(&call_id, done.text, "ui"),
                        false => ToolResult::failed(&call_id, done.text),
                    };
                    result.bound();
                    if in_process {
                        self.pane_links.reply_os(result);
                    } else {
                        self.send_to_pane(AiBus::os_reply(result));
                    }
                }
            }
        }
        let _ = cx;
    }

    /// An `os` call: `None` when the answer comes later, from the worker that
    /// waits on the app.
    pub(crate) fn os_call(&mut self, cx: &mut Cx, call: &ServiceCall, in_process: bool) -> Option<ToolResult> {
        if !matches!(call.tool.as_str(), "ui_inspect" | "ui_act") {
            return Some(self.answer_os_call(cx, call));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let req = match self.ui_call_request(call) {
                Ok(req) => req,
                Err(reason) => return Some(ToolResult::refused(&call.call_id, reason)),
            };
            let job = ui::UiJob::Call { call_id: call.call_id.clone(), in_process };
            if self.os_sync.jobs.send(&cx.thread_spawner(), job, req) {
                return None;
            }
        }
        let _ = in_process;
        Some(ToolResult::unavailable(&call.call_id, "this desktop cannot reach app UIs"))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn ui_call_request(&mut self, call: &ServiceCall) -> Result<makepad_remote::Req, String> {
        let app = AiBus::app_arg(call).ok_or("needs an `app` id from os.list")?;
        let acting = call.tool == "ui_act";
        // The model may not press its way through the desktop's or the chat's
        // own UI: that is where the person approves what it asks to do.
        if acting && matches!(app.as_str(), "shell" | "aichat") {
            return Err(format!("os.ui_act does not reach `{app}`: the person acts there"));
        }
        let target = if app == "shell" {
            app.clone()
        } else {
            let client = self.client_for_app(&app).ok_or_else(|| format!("{app} is not running"))?;
            if sensitive_app(&app) {
                return Err(format!("{app} holds private data: its UI is not readable"));
            }
            client.to_string()
        };
        if !acting {
            return Ok(ui::ui_inspect_request(&target, AiBus::str_arg(call, "query").as_deref()));
        }
        let node = AiBus::str_arg(call, "node_id").ok_or("ui_act needs a `node_id` from os.ui_inspect")?;
        let action = AiBus::str_arg(call, "action").ok_or("ui_act needs an `action`")?;
        ui::ui_act_request(&target, &node, &action, AiBus::str_arg(call, "value").as_deref())
    }

    /// The desktop as `os.state` reports it.
    pub(crate) fn os_state(&mut self, cx: &mut Cx) -> String {
        let screen = self.state_mut().screens.active;
        let area = self.screen_area(cx, screen);
        let context = self.os_context();
        let windows = self.os_windows();
        let state = self.state_mut();
        let layout = state.layout();
        let rects = match layout.desktop.enabled {
            true => layout.desktop.rects(&layout.clients_on(layout.active), area),
            false => layout.rects(area, state.gap),
        };
        let rows = windows
            .iter()
            .map(|(id, w)| {
                let rect = rects.iter().find(|(c, _)| c == id).map_or("null".to_string(), |(_, r)| {
                    format!("[{:.0},{:.0},{:.0},{:.0}]", r.x, r.y, r.w, r.h)
                });
                format!(
                    "{{\"endpoint\":{},\"app\":{},\"title\":{},\"rect\":{rect},\"focused\":{}}}",
                    quote(&w.endpoint),
                    quote(&w.app),
                    quote(&w.title),
                    context.focused.as_ref().is_some_and(|f| f.endpoint == w.endpoint),
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "{{\"workspace\":{},\"workspaces\":{},\"style\":{},\"screen\":[{:.0},{:.0},{:.0},{:.0}],\"volume\":{},\"text_input_focused\":{},\"clipboard\":{},\"windows\":[{rows}]}}",
            context.workspace.0,
            context.workspace.1,
            quote(&context.style),
            area.x,
            area.y,
            area.w,
            area.h,
            context.volume.map_or("null".to_string(), |v| v.to_string()),
            context.text_input_focused,
            quote(&context.clipboard_line()),
        )
    }

    /// `os.arrange`: every step asked for, or the reason the first one that
    /// cannot be done cannot.
    pub(crate) fn os_arrange(&mut self, cx: &mut Cx, call: &ServiceCall) -> Result<String, String> {
        let app = AiBus::app_arg(call).ok_or("arrange needs an `app` id from os.list")?;
        let client = self.client_for_app(&app).ok_or_else(|| format!("{app} is not running"))?;
        let mut done = Vec::new();
        let screen = self.state_mut().screens.screen_of(client).unwrap_or(0);
        let area = self.screen_area(cx, screen);
        let gap = self.state_mut().gap;
        let floating = self.state_mut().layout_of(client).desktop.enabled;
        if let Some(n) = call_number(call, "workspace") {
            let layout = self.state_mut().layout_of_mut(client);
            let index = layout
                .spaces
                .items()
                .iter()
                .enumerate()
                .filter(|(_, s)| s.is_desktop())
                .nth((n as usize).wrapping_sub(1))
                .map(|(i, _)| i)
                .ok_or_else(|| format!("there is no workspace {n}"))?;
            if !layout.move_client_to_space(client, index, area, gap) {
                return Err(format!("{app} cannot move to workspace {n}"));
            }
            done.push(format!("on workspace {n}"));
        }
        if let Some(other) = AiBus::str_arg(call, "split_with") {
            let beside = self.client_for_app(&other).ok_or_else(|| format!("{other} is not running"))?;
            if !floating {
                return Err("the tiling layout already splits the windows of a workspace".into());
            }
            self.apply_snap(cx, beside, Zone::Right);
            self.apply_snap(cx, client, Zone::Left);
            done.push(format!("beside {other}"));
        }
        if let Some(place) = AiBus::str_arg(call, "place") {
            let zone = match place.as_str() {
                "left" => Some(Zone::Left),
                "right" => Some(Zone::Right),
                "top" => Some(Zone::Top),
                "bottom" => Some(Zone::Bottom),
                "maximize" => Some(Zone::Maximize),
                "float" | "tile" => None,
                _ => return Err(format!("no place `{place}`: left, right, top, bottom, maximize, float, tile")),
            };
            match zone {
                Some(zone) if floating => self.apply_snap(cx, client, zone),
                Some(_) => return Err(format!("{place} needs floating windows; this desktop is tiling")),
                None if floating => return Err("this desktop's windows always float".into()),
                None => {
                    let layout = self.state_mut().layout_of_mut(client);
                    if layout.is_float(client) != (place == "float") && !layout.toggle_float(client, area, gap) {
                        return Err(format!("{app} cannot {place}"));
                    }
                }
            }
            done.push(place);
        }
        if done.is_empty() {
            return Err("arrange needs `place`, `split_with` or `workspace`".into());
        }
        self.redraw_all(cx);
        Ok(format!("{app}: {}", done.join(", ")))
    }

    /// `os.clipboard`: the desktop's own copy of the text, and every place a
    /// paste may come from.
    pub(crate) fn os_clipboard(&mut self, cx: &mut Cx, call: &ServiceCall) -> Result<String, String> {
        match AiBus::str_arg(call, "op").as_deref() {
            Some("read") => {
                if self.focus_is_sensitive() || self.os_sync.clipboard.as_ref().is_some_and(|(_, private)| *private) {
                    return Err("the clipboard is private here: a password field or vault has the focus".into());
                }
                self.os_sync.clipboard.as_ref().map(|(text, _)| text.clone()).ok_or_else(|| "nothing has been copied".into())
            }
            Some("write") => {
                let text = AiBus::str_arg(call, "text").ok_or("write needs `text`")?;
                self.set_clipboard(cx, &text);
                Ok(format!("copied {} bytes", text.len()))
            }
            _ => Err("`op` is read or write".into()),
        }
    }

    pub(crate) fn set_clipboard(&mut self, cx: &mut Cx, text: &str) {
        cx.copy_to_clipboard(text);
        self.desk_link.clipboard_changed(text);
        crate::wayland_host::send(crate::wayland_host::ViewCmd::Selection { primary: false, text: text.to_string() });
        self.note_clipboard(text);
    }
}

fn call_number(call: &ServiceCall, name: &str) -> Option<u64> {
    let value = json::parse(call.args.as_bytes()).ok()?;
    value.get(name)?.as_u64()
}

fn quote(text: &str) -> String {
    json::s(text).to_json()
}

/// Hosted apps' semantic trees, for `os.ui_inspect` / `os.ui_act`. The web
/// build hosts no processes and has no remote endpoint.
#[cfg(not(target_arch = "wasm32"))]
pub mod ui {
    use makepad_remote::{Out, Req};
    use makepad_widgets::makepad_platform::thread::{SignalToUI, ThreadOptions, ThreadSpawner};
    use std::sync::mpsc::{channel, Receiver, Sender};

    /// How long one semantic query or action waits for its app.
    const UI_TIMEOUT_MS: &str = "3000";

    fn ui_request(target: &str, pos: &[&str], more: &[(&str, &str)]) -> Req {
        let mut kv = vec![("app".to_string(), target.to_string()), ("timeout_ms".to_string(), UI_TIMEOUT_MS.to_string())];
        kv.extend(more.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        Req { cmd: "ui".into(), pos: pos.iter().map(|p| p.to_string()).collect(), kv }
    }

    /// `os.ui_inspect` on `target` (a client id, or `shell`): the whole tree, or
    /// the nodes `query` matches.
    pub fn ui_inspect_request(target: &str, query: Option<&str>) -> Req {
        match query {
            Some(query) => ui_request(target, &["find"], &[("q", query)]),
            None => ui_request(target, &[], &[]),
        }
    }

    /// `os.ui_act` on one node of `target`.
    pub fn ui_act_request(target: &str, node: &str, action: &str, value: Option<&str>) -> Result<Req, String> {
        let node = node.trim().trim_start_matches('#');
        Ok(match (action, value) {
            ("press" | "focus", _) => ui_request(target, &["act", action], &[("node", node)]),
            ("set_value", Some(value)) => ui_request(target, &["act", "set_value"], &[("node", node), ("v", value)]),
            ("type_text", Some(value)) => ui_request(target, &["type"], &[("node", node), ("t", value)]),
            ("set_value" | "type_text", None) => return Err(format!("{action} needs a `value`")),
            _ => return Err(format!("no action `{action}`: press, focus, set_value, type_text")),
        })
    }

    /// Asks the hosted app and waits for its answer: never on the UI thread,
    /// which is the one that carries the question there.
    pub fn run_ui(req: &Req) -> (bool, String) {
        let mut bytes = Vec::new();
        let handled = crate::a11y::dispatch(req, &mut Out::new(&mut bytes));
        let text = String::from_utf8_lossy(&bytes).trim_end().to_string();
        (handled && !text.starts_with("{\"err\""), text)
    }

    /// What a UI query was for.
    pub enum UiJob {
        /// An `os` tool call, to answer on the bus (or the in-process link).
        Call { call_id: String, in_process: bool },
        /// Whether the focused field is a password field; stale answers are dropped.
        SecureProbe { generation: u64 },
    }

    pub struct UiDone {
        pub job: UiJob,
        pub ok: bool,
        pub text: String,
    }

    /// The one worker that waits on hosted apps' semantic trees, started at its
    /// first job.
    #[derive(Default)]
    pub struct UiJobs {
        to_worker: Option<Sender<(UiJob, Req)>>,
        done: Option<Receiver<UiDone>>,
    }

    impl UiJobs {
        /// False, logged, when there is no worker to run it.
        pub fn send(&mut self, spawner: &ThreadSpawner, job: UiJob, req: Req) -> bool {
            if self.to_worker.is_none() {
                let (to_worker, jobs) = channel::<(UiJob, Req)>();
                let (answers, done) = channel();
                let options = ThreadOptions { name: Some("wm-ui-query".into()), ..Default::default() };
                match spawner.spawn_worker(options, move || {
                    while let Ok((job, req)) = jobs.recv() {
                        let (ok, text) = run_ui(&req);
                        if answers.send(UiDone { job, ok, text }).is_err() {
                            break;
                        }
                        SignalToUI::set_ui_signal();
                    }
                }) {
                    Ok(worker) => worker.detach(),
                    Err(e) => {
                        makepad_widgets::log!("wm: cannot start the UI query worker: {e}");
                        return false;
                    }
                }
                self.to_worker = Some(to_worker);
                self.done = Some(done);
            }
            self.to_worker.as_ref().is_some_and(|tx| tx.send((job, req)).is_ok())
        }

        pub fn drain(&self) -> Vec<UiDone> {
            self.done.as_ref().map_or_else(Vec::new, |done| done.try_iter().collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ui::*;
    use super::*;
    use makepad_ai_services::engine::{RegistryUp, ServiceRegistry};
    use makepad_ai_services::port::ServiceLink;

    fn files() -> ServiceManifest {
        ServiceManifest::new("files", "Files", "The file browser.").with_tool(ToolDef::new(
            "stat",
            "Stat a path.",
            r#"{"type":"object","properties":{"path":{"type":"string"}}}"#,
            Risk::Read,
        ))
    }

    #[test]
    fn the_settings_service_reads_freely_and_changes_as_the_settings_window_does() {
        let manifest = AiBus::settings_manifest();
        assert_eq!((manifest.id.as_str(), manifest.tools.len()), (SETTINGS_ENDPOINT, 9));
        manifest.validate().unwrap();
        for tool in &manifest.tools {
            assert_eq!(tool.risk, if tool.name == "get" { Risk::Read } else { Risk::Act }, "{}", tool.name);
        }
        let mut bus = AiBus { pane_client: Some(9), ..Default::default() };
        let to = EndpointId(SETTINGS_ENDPOINT.into());
        let down = HostedDown { to: Some(to.clone()), msg: ServiceDown::Call(call("get", "{}")) };
        assert!(matches!(bus.on_custom(9, &down.to_json()), Route::Settings(c) if c.tool == "get"));
        assert_eq!(bus.label_of(&to), "Settings");

        let now = OsSettings::default();
        let steps = |tool: &str, args: &str| settings_steps(&call(tool, args), &now);
        assert_eq!(steps("get", ""), Ok(vec![SettingsStep::Get("all".into())]));
        assert_eq!(
            steps("set_menubar", r#"{"module":"ai_hub","visibility":"hidden"}"#),
            Ok(vec![SettingsStep::Command(OsSettingsCommand::SetMenuBar { module: MenuBarModule::AiHub, visibility: MenuBarVisibility::Hidden })])
        );
        assert_eq!(
            steps("set_theme", r##"{"theme_mode":"dark","accent_color":"#336699"}"##),
            Ok(vec![
                SettingsStep::Command(OsSettingsCommand::SetThemeMode(ThemeMode::Dark)),
                SettingsStep::Command(OsSettingsCommand::SetAccent(AccentColor::Custom(0x336699))),
            ])
        );
        // a name the desktop does not have is an error, not a quiet success
        assert!(steps("set_theme", r#"{"desktop_sheet":"no_such_style"}"#).is_err());
        assert!(steps("set_wallpaper", r#"{"source_kind":"shader","value":"no_such_shader"}"#).is_err());
        // the dock patch must not undo the auto-hide that goes with it
        let dock = steps("set_dock", r#"{"auto_hide":true,"icon_size":48,"position":"left"}"#).unwrap();
        let [SettingsStep::Command(OsSettingsCommand::Patch(patch)), SettingsStep::Command(OsSettingsCommand::SetDockAutoHide(true))] = dock.as_slice() else { panic!("{dock:?}") };
        let patched = patch.desktop_dock.as_ref().unwrap();
        assert_eq!((patched.dock_icon_size, patched.dock_position), (48, DockPosition::Left));
        let wallpaper = steps("set_wallpaper", r#"{"source_kind":"shader","value":"flow","fit":"center"}"#).unwrap();
        let [SettingsStep::Command(OsSettingsCommand::Patch(patch))] = wallpaper.as_slice() else { panic!("{wallpaper:?}") };
        assert_eq!(patch.wallpaper.as_ref().unwrap().source, WallpaperSource::Shader("flow".into()));
        assert_eq!(steps("generate_wallpaper", r#"{"prompt":"fjords","style":"space_nebula"}"#).unwrap().last(), Some(&SettingsStep::Ai(AiAction::Generate)));
        assert_eq!(
            steps("set_display", r#"{"scale":1.5,"night_light":true}"#),
            Ok(vec![SettingsStep::Hardware(HardwareAction::SetNightLight(true)), SettingsStep::Hardware(HardwareAction::SetDisplayScale(150))])
        );
        assert_eq!(steps("set_audio", r#"{"volume_pct":40}"#), Ok(vec![SettingsStep::Hardware(HardwareAction::SetOutputVolume(40))]));
        assert_eq!(steps("open", r#"{"pane":"sound"}"#), Ok(vec![SettingsStep::Open(Some("sound".into()))]));
        for (tool, args) in [
            ("set_audio", r#"{"volume_pct":101}"#),
            ("set_audio", r#"{"volume_pct":"40"}"#),
            ("set_audio", "{}"),
            ("set_theme", r#"{"theme_mode":"dark","accent_color":"mauve"}"#),
            ("set_dock", r#"{"icon":48}"#),
            ("set_menubar", r#"{"module":"sound"}"#),
            ("set_wallpaper", r#"{"source_kind":"image","value":"/no/such/picture.png"}"#),
            ("generate_wallpaper", r#"{"prompt":"  "}"#),
            ("open", r#"{"pane":"nowhere"}"#),
            ("reboot", "{}"),
        ] {
            assert!(steps(tool, args).is_err(), "{tool} {args}");
        }
    }

    fn call(tool: &str, args: &str) -> ServiceCall {
        ServiceCall { call_id: "c".into(), tool: tool.into(), args: args.into(), caller: None, origin: CallOrigin::Conversation }
    }

    #[test]
    fn focus_frame_reaches_pane_and_updates_dynamic_context() {
        let mut bus = AiBus { pane_client: Some(9), ..Default::default() };
        let up = HostedUp { from: None, msg: ServiceUp::Register { manifest: files(), port_tag: 3 } };
        assert!(matches!(bus.on_custom(4, &up.to_json()), Route::ToPane(_)));
        // A client cannot claim the focus.
        let forged = HostedUp { from: Some(EndpointId("w4".into())), msg: ServiceUp::Focused };
        assert!(matches!(bus.on_custom(4, &forged.to_json()), Route::Drop));
        let frame = bus.focus_frame(4);
        assert_eq!(HostedUp::parse(&frame), Some(forged));
        let context = bus.os_context_frame("focused: Files".into()).unwrap();
        assert!(bus.os_context_frame("focused: Files".into()).is_none(), "unchanged context is not sent again");
        // A pane that connects later gets both after the registrations.
        let replay = bus.replay(AiBus::os_manifest(&[]));
        assert_eq!(&replay[replay.len() - 2..], &[context, frame]);
        // What the pane does with them.
        let registry = ServiceRegistry::new();
        let (link, _host) = ServiceLink::pair(files());
        registry.register_as(link, EndpointId("w4".into()), "", None).unwrap();
        registry.focus(&EndpointId("w4".into()));
        assert!(registry.dynamic_context().starts_with("Focused now: Files (w4, app=files)"));
        bus.client_died(4);
        assert_eq!(bus.focused(), None);
    }

    #[test]
    fn os_context_redacts_clipboard_on_password_focus() {
        let window = OsWindow { endpoint: "w4".into(), app: "files".into(), label: "Files".into(), title: "Down\nloads".into(), cwd: None };
        let mut context = OsContext {
            focused: Some(window.clone()),
            windows: vec![window],
            workspace: (1, 4),
            style: "Macos (dark)".into(),
            clipboard: Some("hunter2".into()),
            ..Default::default()
        };
        let open = context.to_text();
        assert!(open.contains("text (7 bytes, preview=\"hunter2\")"), "{open}");
        assert!(open.contains("title=\"Down\\nloads\""), "a title cannot add a line: {open}");
        context.sensitive = true;
        let private = context.to_text();
        assert!(private.contains("clipboard: <redacted: sensitive focus>") && !private.contains("hunter2"), "{private}");
        assert!(sensitive_app("secrets") && sensitive_app("password_safe") && !sensitive_app("files"));
        context.windows = (0..200).map(|_| OsWindow { title: "界".repeat(40), ..Default::default() }).collect();
        assert!(context.to_text().len() <= MAX_CONTEXT_BYTES);
    }

    #[test]
    fn os_ui_tools_are_declared_and_dispatch_to_the_hosted_app() {
        let manifest = AiBus::os_manifest(&[]);
        manifest.validate().unwrap();
        assert_eq!(manifest.tool("ui_inspect").unwrap().risk, Risk::Read);
        assert_eq!(manifest.tool("ui_act").unwrap().risk, Risk::Destructive);
        for name in ["state", "arrange", "handoff", "clipboard", "notify"] {
            assert!(manifest.tool(name).is_some(), "{name}");
        }
        let req = ui_act_request("7", "#12", "type_text", Some("two words")).unwrap();
        assert_eq!((req.pos.as_slice(), req.get("node"), req.get("t"), req.get("app")),
            (&["type".to_string()][..], Some("12"), Some("two words"), Some("7")));
        assert!(ui_act_request("7", "12", "set_value", None).is_err());
        assert!(ui_act_request("7", "12", "delete", None).is_err());
        assert_eq!(ui_inspect_request("7", Some("role=button")).get("q"), Some("role=button"));
        // The request reaches the hosted-app router, which knows no client 7.
        let (ok, text) = run_ui(&ui_inspect_request("4000000000", None));
        assert!(!ok && text.contains("no such hosted app"), "{text}");
    }

    #[test]
    fn up_frames_are_stamped_and_replayed_and_down_frames_are_routed() {
        let mut bus = AiBus { pane_client: Some(9), ..Default::default() };
        // A client registers: stamped with the WM's endpoint, forwarded.
        let up = HostedUp { from: Some(EndpointId("lie".into())), msg: ServiceUp::Register { manifest: files(), port_tag: 3 } };
        match bus.on_custom(4, &up.to_json()) {
            Route::ToPane(json) => {
                let parsed = HostedUp::parse(&json).unwrap();
                assert_eq!(parsed.from, Some(EndpointId("w4".into())), "the sender's claim is overwritten");
            }
            _ => panic!("expected ToPane"),
        }
        assert_eq!(bus.registered_clients(), vec![4]);
        // Replay carries os first, then the client.
        let replay = bus.replay(AiBus::os_manifest(&[("files".into(), "Files".into())]));
        assert_eq!(replay.len(), 4);
        assert!(replay[0].contains("\"os\"") && replay[1].contains("\"print\"") && replay[2].contains("\"settings\"") && replay[3].contains("\"w4\""));
        // The pane addresses the client; the WM routes by endpoint.
        let down = HostedDown { to: Some(EndpointId("w4".into())), msg: ServiceDown::Call(call("stat", "{}")) };
        assert!(matches!(bus.on_custom(9, &down.to_json()), Route::ToClient(4, _)));
        for call_id in ["p1", "p2"] {
            let request = ServiceCall { call_id: call_id.into(), ..call("stat", "{}") };
            let missing_origin = HostedDown { to: down.to.clone(), msg: ServiceDown::Call(request) }
                .to_json().replace(r#","origin":{"Conversation":[]}"#, "");
            let Route::ToPane(answer) = bus.on_custom(9, &missing_origin) else {
                panic!("expected a mismatch answer for {call_id}");
            };
            assert_eq!(HostedUp::parse(&answer), Some(HostedUp {
                from: down.to.clone(),
                msg: ServiceUp::Result(ToolResult::unavailable(call_id, HOSTED_BUILD_MISMATCH)),
            }));
        }
        // An os call is the WM's own.
        let os = HostedDown { to: Some(EndpointId("os".into())), msg: ServiceDown::Call(call("launch", r#"{"app":"Route"}"#)) };
        match bus.on_custom(9, &os.to_json()) {
            Route::Os(call) => assert_eq!(AiBus::app_arg(&call).as_deref(), Some("route")),
            _ => panic!("expected Os"),
        }
        // A frame to an unknown endpoint, or the WM's own envelope, drops.
        let stray = HostedDown { to: Some(EndpointId("w77".into())), msg: ServiceDown::ChatOpen { open: true } };
        assert!(matches!(bus.on_custom(9, &stray.to_json()), Route::Drop));
        assert!(matches!(bus.on_custom(4, r#"{"wm":{"Close":{}}}"#), Route::Drop));
        // Death → synthetic Unregister; the pane's own death clears the pane.
        let bye = bus.client_died(4).unwrap();
        assert!(bye.contains("Unregister") && bye.contains("\"w4\""));
        assert!(bus.client_died(4).is_none());
        assert!(bus.client_died(9).is_none());
        assert_eq!(bus.pane_client, None);
    }

    #[test]
    fn rejected_terminal_frames_answer_pane_and_registry_without_failing_progress() {
        let registry = ServiceRegistry::new();
        let mut bus = AiBus::with_registry(registry.clone());
        bus.pane_client = Some(9);
        let w4 = AiBus::endpoint_of(4);
        let register = HostedUp { from: None, msg: ServiceUp::Register { manifest: files(), port_tag: 3 } };
        assert!(matches!(bus.on_custom(4, &register.to_json()), Route::ToPane(_)), "the client registration reaches the pane");
        let oversized_result = |id: &str| HostedUp {
            from: None,
            msg: ServiceUp::Result(ToolResult::ok(id, "x".repeat(MAX_RESULT_WIRE_BYTES + 1), "")),
        }.to_json();
        let failed = |id| ToolResult::failed(id, "tool reply rejected: result: payload over wire cap");

        let Route::ToPane(reply) = bus.on_custom(4, &oversized_result("p1")) else {
            panic!("the pane must receive a failure for its call");
        };
        assert_eq!(HostedUp::parse(&reply), Some(HostedUp {
            from: Some(w4.clone()), msg: ServiceUp::Result(failed("p1")),
        }), "the pane receives the client's endpoint, call id and refusal reason");

        let rx = registry.call_remote(&w4, call("stat", "{}")).expect("the registered client accepts a call");
        assert!(matches!(bus.drain_registry().as_slice(), [(4, _)]), "the WM sends the registry call to client 4");
        assert!(matches!(bus.on_custom(4, &oversized_result("c")), Route::Drop), "registry failures stay off the pane");
        registry.pump_remote();
        assert!(matches!(rx.try_recv(), Ok(RegistryUp::Result(from, r)) if from == w4 && r == failed("c")),
            "the registry caller receives the matching terminal failure");

        let progress = HostedUp {
            from: None,
            msg: ServiceUp::Progress { call_id: "p2".into(), note: String::new(), permille: 1001, task: None },
        };
        assert!(matches!(bus.on_custom(4, &progress.to_json()), Route::Drop), "bad progress leaves a pane call pending");
        assert!(matches!(bus.on_custom(4, &oversized_result("bad id")), Route::Drop), "an invalid call id cannot receive a reply");

        let down = HostedDown {
            to: Some(w4.clone()),
            msg: ServiceDown::Call(ServiceCall {
                call_id: "p3".into(), args: "x".repeat(MAX_ARGS_BYTES + 1), ..call("stat", "{}")
            }),
        };
        let Route::ToPane(reply) = bus.on_custom(9, &down.to_json()) else {
            panic!("the pane must receive a failure for its oversized call");
        };
        assert_eq!(HostedUp::parse(&reply), Some(HostedUp {
            from: Some(w4), msg: ServiceUp::Result(ToolResult::failed("p3", arguments_too_large(MAX_ARGS_BYTES + 1))),
        }), "the pane receives the argument limit and its original call id");
    }

    #[test]
    fn focus_updates_registry_pick_instance_order() {
        let mut bus = AiBus::with_registry(ServiceRegistry::new());
        let register = HostedUp {
            from: None,
            msg: ServiceUp::Register { manifest: ServiceManifest::new("town", "Town", "A shared town."), port_tag: 0 },
        }.to_json();
        for client in [2, 1] {
            bus.on_custom(client, &register);
        }

        let registry = bus.registry().unwrap();
        for client in [1, 2] {
            let endpoint = AiBus::endpoint_of(client);
            registry.focus(&endpoint);
            assert_eq!(registry.pick_instance("town", None), Some(endpoint));
        }
    }

    #[test]
    fn focus_on_join_restores_a_focus_received_before_registration() {
        let registry = ServiceRegistry::new();
        let mut bus = AiBus::with_registry(registry.clone());
        let register = HostedUp {
            from: None,
            msg: ServiceUp::Register { manifest: ServiceManifest::new("town", "Town", "A shared town."), port_tag: 0 },
        }.to_json();
        let w1 = AiBus::endpoint_of(1);
        let w2 = AiBus::endpoint_of(2);

        bus.on_custom(1, &register);
        assert_eq!(bus.take_joined(), vec![1]);
        registry.focus(&w1);

        registry.focus(&w2);
        bus.on_custom(2, &register);
        assert_eq!(bus.take_joined(), vec![2]);
        assert_eq!(registry.pick_instance("town", None), Some(w1), "focus before registration is dropped");

        registry.focus(&w2);
        assert_eq!(registry.pick_instance("town", None), Some(w2), "focus on join selects the second Town");
    }

    #[test]
    fn hosted_services_are_served_through_the_process_registry() {
        let registry = ServiceRegistry::new();
        let mut bus = AiBus::with_registry(registry.clone());
        bus.pane_client = Some(9);
        // A client registers: the WM answers Registered itself and the
        // registry lists the service under the client's endpoint.
        let up = HostedUp { from: None, msg: ServiceUp::Register { manifest: files(), port_tag: 3 } };
        assert!(matches!(bus.on_custom(4, &up.to_json()), Route::ToPane(_)));
        let frames = bus.take_client_frames();
        assert_eq!(frames.len(), 1);
        let reg = HostedDown::parse(&frames[0].1).unwrap();
        assert_eq!(reg.msg, ServiceDown::Registered { port_tag: 3, endpoint: EndpointId("w4".into()) });
        assert_eq!(bus.take_joined(), vec![4]);
        let w4 = EndpointId("w4".into());
        assert_eq!(registry.manifest(&w4).map(|m| m.id), Some("files".into()));
        // A registry call goes down to the client, addressed to w4…
        let rx = registry.call_remote(&w4, ServiceCall { origin: CallOrigin::Remote, ..call("stat", "{}") }).unwrap();
        let down = bus.drain_registry();
        assert!(matches!(down.as_slice(), [(4, json)] if HostedDown::parse(json).unwrap().to == Some(w4.clone())));
        // …and its answer goes back to the registry, not to the pane.
        let answer = HostedUp { from: None, msg: ServiceUp::Result(ToolResult::ok("c", "a file", "")) };
        assert!(matches!(bus.on_custom(4, &answer.to_json()), Route::Drop));
        registry.pump_remote();
        assert!(matches!(rx.try_recv(), Ok(RegistryUp::Result(e, r)) if e == w4 && r.call_id == "c"));
        // External confirmations reach the same hosted process as its calls. An answer
        // from a different client cannot consume this client's outstanding request.
        assert!(registry.send(&w4, ServiceDown::Confirm {
            call_id: "held".into(), tool: "stat".into(), args: "{}".into(),
        }));
        let frames = bus.drain_registry();
        assert_eq!(frames.len(), 1);
        let prompt = HostedDown::parse(&frames[0].1).unwrap();
        assert_eq!(prompt.to, Some(w4.clone()));
        assert!(matches!(prompt.msg, ServiceDown::Confirm { call_id, .. } if call_id == "held"));
        let answer = HostedUp { from: None, msg: ServiceUp::ConfirmAnswer { call_id: "held".into(), allow: false } };
        assert!(!bus.to_registry(5, &answer));
        assert!(bus.to_registry(4, &answer));
        assert!(!bus.to_registry(4, &answer), "a decline consumes the confirm route");
        // The pane's own calls are answered to the pane as before.
        let pane_answer = HostedUp { from: None, msg: ServiceUp::Result(ToolResult::ok("p1", "x", "")) };
        assert!(matches!(bus.on_custom(4, &pane_answer.to_json()), Route::ToPane(_)));
        // The client dies: the registry forgets it.
        assert!(bus.client_died(4).is_some());
        assert!(registry.manifest(&w4).is_none());
    }

    #[test]
    fn chat_open_reaches_every_registered_client() {
        let mut bus = AiBus { pane_client: Some(9), ..Default::default() };
        assert!(bus.chat_open_frames(true).is_empty());
        for client in [6, 4] {
            let up = HostedUp { from: None, msg: ServiceUp::Register { manifest: files(), port_tag: 0 } };
            bus.on_custom(client, &up.to_json());
        }
        let frames = bus.chat_open_frames(true);
        assert_eq!(frames.iter().map(|(c, _)| *c).collect::<Vec<_>>(), vec![4, 6]);
        for (client, json) in frames {
            let down = HostedDown::parse(&json).unwrap();
            assert_eq!(down.to, Some(AiBus::endpoint_of(client)));
            assert_eq!(down.msg, ServiceDown::ChatOpen { open: true });
        }
    }

    #[test]
    fn pubsub_frames_cross_the_hosted_bus_in_both_directions() {
        let mut bus = AiBus { pane_client: Some(9), ..Default::default() };
        let manifest = files().with_topic(TopicDef::new("changes", "File changes."));
        let register = HostedUp {
            from: None,
            msg: ServiceUp::Register { manifest: manifest.clone(), port_tag: 0 },
        };
        let register = match bus.on_custom(4, &register.to_json()) {
            Route::ToPane(json) => HostedUp::parse(&json).expect("valid registration"),
            _ => panic!("expected the registration to reach the pane"),
        };

        // This is the aichat side of the same bridge: the registry owns
        // the engine half and the WM endpoint remains its routing identity.
        let registry = ServiceRegistry::new();
        let endpoint = EndpointId("w4".into());
        let (link, host) = ServiceLink::pair(manifest);
        registry.register_as(link, endpoint.clone(), "hosted by wm", None).unwrap();
        host.up.send(register).unwrap();
        assert!(registry.pump().is_empty());
        let _registered = host.down.try_recv().expect("registry acknowledgement");

        assert!(registry.send(
            &endpoint,
            ServiceDown::Subscribe {
                sub_id: "s1".into(),
                topic: "changes".into(),
                filter: Some(r#"{"kind":"done"}"#.into()),
            },
        ));
        let subscribe = host.down.try_recv().expect("subscription from engine");
        let routed = match bus.on_custom(9, &subscribe.to_json()) {
            Route::ToClient(4, json) => HostedDown::parse(&json).expect("valid down-frame"),
            _ => panic!("expected the subscription to reach client 4"),
        };
        assert_eq!(routed, subscribe);

        assert!(registry.send(&endpoint, ServiceDown::Unsubscribe { sub_id: "s1".into() }));
        let unsubscribe = host.down.try_recv().expect("unsubscription from engine");
        let routed = match bus.on_custom(9, &unsubscribe.to_json()) {
            Route::ToClient(4, json) => HostedDown::parse(&json).expect("valid down-frame"),
            _ => panic!("expected the unsubscription to reach client 4"),
        };
        assert_eq!(routed, unsubscribe);

        let message = HostedUp {
            from: Some(EndpointId("forged".into())),
            msg: ServiceUp::Message {
                sub_id: "s1".into(),
                topic: "changes".into(),
                text: "finished".into(),
                data: Some(r#"{"rows":3}"#.into()),
                final_: true,
            },
        };
        let message = match bus.on_custom(4, &message.to_json()) {
            Route::ToPane(json) => HostedUp::parse(&json).expect("valid up-frame"),
            _ => panic!("expected the message to reach the pane"),
        };
        assert_eq!(message.from, Some(endpoint.clone()));
        host.up.send(message).unwrap();
        assert!(matches!(
            registry.pump().as_slice(),
            [RegistryUp::Message { endpoint: from, sub_id, message }]
                if from == &endpoint
                    && sub_id == "s1"
                    && message.topic == "changes"
                    && message.text == "finished"
                    && message.final_
        ));
    }

    #[test]
    fn os_arguments_are_strings_or_nothing() {
        let c = call("open", r#"{"path":"  /tmp/a b.png ","app":"Image"}"#);
        assert_eq!(AiBus::str_arg(&c, "path").as_deref(), Some("/tmp/a b.png"));
        assert_eq!(AiBus::app_arg(&c).as_deref(), Some("image"));
        assert_eq!(AiBus::str_arg(&c, "missing"), None);
        // Wrong type, empty string, no object: refused upstream, never guessed.
        assert_eq!(AiBus::str_arg(&call("open", r#"{"path":7}"#), "path"), None);
        assert_eq!(AiBus::str_arg(&call("open", r#"{"path":"  "}"#), "path"), None);
        assert_eq!(AiBus::str_arg(&call("open", "[]"), "path"), None);
        // The manifest lists the fifteen tools with object schemas; `run`
        // starts any program, so it is declared destructive.
        let manifest = AiBus::os_manifest(&[]);
        assert!(manifest.validate().is_ok());
        assert!(manifest.tool("open").is_some());
        assert!(manifest.tool("prewarm_o3").is_some());
        assert_eq!(manifest.tool("run").map(|t| t.risk), Some(Risk::Destructive));
        assert_eq!(manifest.tools.len(), 15);
    }
}

#[cfg(test)]
mod local_tests {
    use super::*;

    fn sheets() -> ServiceManifest {
        ServiceManifest::new("sheets", "Sheets", "The spreadsheet.").with_tool(ToolDef::new(
            "summary",
            "The sheet on screen.",
            r#"{"type":"object","properties":{}}"#,
            Risk::Read,
        ))
    }

    #[test]
    fn an_in_process_instance_is_a_local_endpoint_on_the_same_bus() {
        let mut bus = AiBus { pane_client: Some(9), ..Default::default() };
        // Registering announces it with an `m` endpoint, and the replay
        // carries it like any client's registration.
        let announce = bus.register_local(4, sheets());
        let up = HostedUp::parse(&announce).unwrap();
        assert_eq!(up.from, Some(EndpointId("m4".into())));
        assert!(matches!(up.msg, ServiceUp::Register { .. }));
        assert_eq!(bus.local_clients(), vec![4]);
        let replay = bus.replay(AiBus::os_manifest(&[]));
        assert_eq!(replay.len(), 4);
        assert!(replay[3].contains("\"m4\""));
        // A call addressed to it is the host's to run; the wrong kind of
        // address for the same id drops.
        let call = ServiceCall { call_id: "c1".into(), tool: "summary".into(), args: "{}".into(), caller: None, origin: CallOrigin::Conversation };
        let down = HostedDown { to: Some(EndpointId("m4".into())), msg: ServiceDown::Call(call.clone()) };
        match bus.on_custom(9, &down.to_json()) {
            Route::Local(4, ServiceDown::Call(c)) => assert_eq!(c.call_id, "c1"),
            _ => panic!("expected Local"),
        }
        let wrong = HostedDown { to: Some(EndpointId("w4".into())), msg: ServiceDown::Call(call) };
        assert!(matches!(bus.on_custom(9, &wrong.to_json()), Route::Drop));
        // The answer goes up from the local endpoint.
        let reply = bus.local_reply(4, ToolResult::ok("c1", "Sheet 1", ""));
        let up = HostedUp::parse(&reply).unwrap();
        assert_eq!(up.from, Some(EndpointId("m4".into())));
        let publication = bus.local_message(4, "lease-s1".into(), Message::new("watch", "changed"));
        let up = HostedUp::parse(&publication).unwrap();
        assert!(matches!(
            up,
            HostedUp {
                from: Some(EndpointId(ref from)),
                msg: ServiceUp::Message { ref sub_id, ref text, .. },
            } if from == "m4" && sub_id == "lease-s1" && text == "changed"
        ));
        // ChatOpen goes to process clients only; the host tells locals itself.
        assert!(bus.chat_open_frames(true).is_empty());
        // Death: an Unregister from the local endpoint, then nothing.
        let bye = bus.client_died(4).unwrap();
        assert!(bye.contains("Unregister") && bye.contains("\"m4\""));
        assert!(bus.local_clients().is_empty());
        assert!(bus.client_died(4).is_none());
    }

    #[test]
    fn printing_is_confirmed_and_answered_by_the_desktop() {
        let manifest = AiBus::print_manifest();
        assert_eq!(manifest.id, PRINT_ENDPOINT);
        for tool in &manifest.tools {
            let changes = matches!(tool.name.as_str(), "print_file" | "test_page" | "cancel_job");
            assert_eq!(tool.risk == Risk::Destructive, changes, "{}", tool.name);
            assert_eq!(tool.risk == Risk::Read, !changes, "{}", tool.name);
        }
        assert_eq!(manifest.tools.len(), 6);
        let mut bus = AiBus { pane_client: Some(9), ..Default::default() };
        let to = EndpointId(PRINT_ENDPOINT.into());
        let down = HostedDown { to: Some(to.clone()), msg: ServiceDown::Call(ServiceCall { call_id: "t".into(), tool: "test_page".into(), args: "{}".into(), caller: None, origin: CallOrigin::Conversation }) };
        assert!(matches!(bus.on_custom(9, &down.to_json()), Route::Print(c) if c.tool == "test_page"));
        let confirm = ServiceDown::Confirm { call_id: "p".into(), tool: "print_file".into(), args: "{}".into() };
        let down = HostedDown { to: Some(to.clone()), msg: confirm };
        assert!(matches!(bus.on_custom(9, &down.to_json()), Route::Confirm(end, _) if end == to));
        assert_eq!(bus.label_of(&to), "Printing");
    }
}
