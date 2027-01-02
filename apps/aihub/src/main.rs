//! AI Hub: the desktop app that serves this machine's AI to the fleet while it runs.
//!
//! It runs the hub in-process (the same `makepad-ai-hub` library as the headless
//! `makepad-app-ai-hub`): LAN-only bind, fleet-credential TLS front, the sandboxed,
//! tool-less Claude backend and the local models this machine has on disk, each with
//! its own switch and inactivity turn-off. Where the desktop gives a tray click to the app
//! (macOS, Windows) the hub lives in the tray: a click on its icon opens the control panel
//! as a dropdown under it, which closes on a click elsewhere or Esc; the icon's menu (right
//! click) has the switches, "Open in window" and Quit. Elsewhere the panel is the app's
//! window and the tray icon keeps it running with the window closed. Quitting stops
//! serving: no port, no beacon.
//!
//! On a makepad WM node the WM starts it at session start as the node's hub
//! (`MAKEPAD_AI_HUB_NODE_CONF` names the node's `ai-hub.conf`): it serves on the node's LAN
//! address and port with every local model of the node's registry, loads the node's chat
//! model and keeps the compute mode in that file. The WM keeps it running (a crash starts it
//! again). Its tray icon sits in the WM's tray area and its panel is the tray's dropdown, a
//! flyout the WM places under the icon (no window, no dock entry, no "Open in window"). Its
//! menu's Quit is deliberate: the app writes `enabled = off` into that file and the WM leaves
//! it off until the person starts it from the launcher.

pub use makepad_widgets;

/// Large blocks (a solve's matrices and node vectors) straight from the OS on macOS, so that a
/// freed one leaves the process (`makepad_large_alloc`).
#[global_allocator]
static ALLOC: makepad_large_alloc::LargeDirect<std::alloc::System> = makepad_large_alloc::LargeDirect(std::alloc::System);

mod ai;
mod demo;
mod login;
mod serve;
mod settings;
mod tray;
mod usage;
mod usage_claude;
mod usage_codex;
mod usage_agy;
mod usage_history;
mod view;

use makepad_ai_services::port::{AiServicePort, PortEvent};
use makepad_ai_hub::node_conf::{NodeConf, NODE_CONF_ENV};
use makepad_ai_hub_panel::hub_control::{parse_snapshot, HubCommand};
use makepad_compute_program_gpu::GpuDevice;
use std::path::PathBuf;
use makepad_shell_kit::tray_app::{DropdownChange, TrayDropdown};
use makepad_widgets::*;
use serve::{Phase, Plan, Published, Serve};
use settings::{apply_idle_offs, Backend, Settings};
use std::sync::Arc;
use usage::{ProviderState, UsageWorker};
use view::{HubAppAction, HubAppView, ViewState};

app_main!(App, font_assets: ["makepad_widgets/resources/jetbrains_mono_variable.ttf"]);

script_mod! {
    use mod.prelude.widgets.*
    startup() do #(App::script_component(vm)){
        ui: Root{
            // the regular window ("Open in window", or the whole UI where the desktop has no
            // tray): made when it is first shown
            main_window := Window{
                create_on_start: false
                window.title: "AI Hub"
                window.inner_size: vec2(560, 820)
                body +: {
                    hub_view := mod.widgets.HubAppView{}
                }
            }
            // the tray's dropdown: made on the first click, placed under the icon
            dropdown_window := Window{
                create_on_start: false
                show_caption_bar: false
                chrome: WindowChrome.None
                window.title: "AI Hub"
                window.dropdown: true
                window.transparent: true
                show_bg: false
                pass +: {clear_color: #x00000000}
                window.inner_size: vec2(500, 720)
                body +: {
                    // solid: nothing blurs the desktop behind a tray window
                    drop_view := mod.widgets.HubAppView{card: true tokens +: {popups +: {background_alpha: 1.0}}}
                }
            }
        }
    }
}

#[derive(Script, ScriptHook)]
pub struct App {
    #[live]
    ui: WidgetRef,
    #[rust]
    hub: Option<Hub>,
    #[rust(TrayDropdown::new("aihub", tray::TRAY, DROPDOWN_W))]
    dropdown: TrayDropdown,
    /// the regular window shows (no tray on this desktop, or "Open in window")
    #[rust]
    window_shown: bool,
    /// The GPU device compute programs use (where this GPU has compute): it runs on this Cx,
    /// on each signal.
    #[rust]
    gpu: Option<GpuDevice>,
    #[rust]
    ai_port: Option<AiServicePort>,
    /// the context last published to the assistant
    #[rust]
    ai_context: String,
}

/// The dropdown's width.
const DROPDOWN_W: f64 = 500.0;

/// The app's state next to the UI: the settings, the hub owner, the clocks.
struct Hub {
    settings: Settings,
    serve: Serve,
    timer: Timer,
    /// Unix ms each backend came on (or the app launched with it on).
    on_since: [(Backend, u64); Backend::ALL.len()],
    last_seq: u64,
    tray_key: String,
    /// A WM node's hub: its `ai-hub.conf` (path and what it said at start).
    node: Option<(PathBuf, NodeConf)>,
    /// The coding CLIs' usage readers while the Usage switch is on, and what each last said.
    usage: Option<UsageWorker>,
    usage_states: Vec<Arc<ProviderState>>,
    /// The minute the panel last drew its reset countdowns in.
    usage_minute: u64,
}

/// A node's LaunchAgent that runs its hub (`tools/devhub/install-node-mac.sh --ai-hub`), under
/// `~/Library/LaunchAgents`.
const NODE_AGENT: &str = "nl.makepad.ai-hub";

/// Whether this Mac's hub is its node's LaunchAgent's ([`NODE_AGENT`]).
fn node_agent_installed() -> bool {
    cfg!(target_os = "macos") && std::env::var_os("HOME").is_some_and(|home| PathBuf::from(home).join("Library/LaunchAgents").join(format!("{NODE_AGENT}.plist")).is_file())
}

/// Started by the app's own "Open at login" item (launchd names its job in `XPC_SERVICE_NAME`).
fn login_launch() -> bool {
    std::env::var("XPC_SERVICE_NAME").is_ok_and(|job| job == login::LABEL)
}

/// The node settings a launch of the app hands the hub's start to: on a Mac whose hub is a
/// LaunchAgent's, unless this is that agent's own start ([`NODE_CONF_ENV`]) or a launch that runs
/// on its own (an agent's, a test's, a host's). None elsewhere: there the app is the hub.
fn node_agent_conf() -> Option<PathBuf> {
    if std::env::var_os(NODE_CONF_ENV).is_some() || makepad_widgets::makepad_platform::app_open::launch_runs_on_its_own() {
        return None;
    }
    node_agent_installed().then(NodeConf::path)
}

/// What the dropdown does, for a tray selftest (`MAKEPAD_TRAY_SELFTEST`) to read.
fn selftest_note(what: &str) {
    makepad_shell_kit::tray_app::selftest_note("aihub", what);
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl Hub {
    fn start(cx: &mut Cx) -> Hub {
        let node = std::env::var_os(NODE_CONF_ENV).filter(|p| !p.is_empty()).map(PathBuf::from).map(|path| {
            let conf = NodeConf::load_from(&path);
            log!("aihub: this node's hub ({}): port {}, model {:?}", path.display(), conf.port, conf.model);
            (path, conf)
        });
        let settings = Settings::load(node.is_some());
        makepad_ai_hub::gpu_yield::set_log_sink(|line| log!("{line}"));
        let serve = Serve::start();
        serve.plan(Plan::of(&settings, node.as_ref().map(|(_, c)| c)));
        let now = now_ms();
        let usage = settings.usage.then(|| UsageWorker::start(cx, &Settings::dir()));
        Hub { settings, serve, timer: cx.start_interval(0.5), on_since: Backend::ALL.map(|b| (b, now)), last_seq: u64::MAX, tray_key: String::new(), node, usage, usage_states: Vec::new(), usage_minute: 0 }
    }

    /// The Usage switch: on starts the readers (one warm CLI per tool), off ends them.
    fn set_usage(&mut self, cx: &mut Cx, on: bool) {
        self.settings.usage = on;
        self.usage = on.then(|| UsageWorker::start(cx, &Settings::dir()));
        self.usage_states.clear();
        if let Err(e) = self.settings.save() {
            log!("aihub: settings not saved: {e}");
        }
    }

    /// The usage workers' new states; true when one changed, or a minute passed (the panel's
    /// countdowns).
    fn poll_usage(&mut self) -> bool {
        let mut changed = false;
        if let Some(worker) = self.usage.as_mut() {
            for state in worker.poll() {
                self.usage_states.retain(|s| s.provider != state.provider);
                self.usage_states.push(state);
                changed = true;
            }
        }
        let minute = now_ms() / 60_000;
        if self.usage.is_some() && minute != self.usage_minute {
            self.usage_minute = minute;
            changed = true;
        }
        changed
    }

    fn plan(&self) -> Plan {
        Plan::of(&self.settings, self.node.as_ref().map(|(_, c)| c))
    }

    fn save_and_plan(&mut self) {
        if let Err(e) = self.settings.save() {
            log!("aihub: settings not saved: {e}");
        }
        self.serve.plan(self.plan());
    }

    /// The panel's compute mode: on a WM node it is the node's (`ai-hub.conf` `compute`, the
    /// file as it is now with only this key changed), else the app's own setting.
    fn set_compute(&mut self, mode: makepad_ai_hub::activity::ComputeMode) {
        match self.node.as_mut() {
            Some((path, conf)) => {
                let mut now = NodeConf::load_or(path, conf);
                now.compute = mode;
                if let Err(e) = now.save_to(path) {
                    log!("aihub: {e}");
                }
                *conf = now;
                self.serve.plan(self.plan());
            }
            None => {
                self.settings.compute = mode;
                self.save_and_plan();
            }
        }
    }

    fn switched_on(&mut self, backend: Backend) {
        let now = now_ms();
        for (b, at) in &mut self.on_since {
            if *b == backend {
                *at = now;
            }
        }
    }

    fn set_enabled(&mut self, on: bool) {
        self.settings.enabled = on;
        if on {
            for b in Backend::ALL {
                self.switched_on(b);
            }
        }
        self.save_and_plan();
    }

    fn set_service(&mut self, backend: Backend, on: bool) {
        self.settings.set_service(backend, on);
        if on {
            self.switched_on(backend);
        }
        self.save_and_plan();
    }

    fn on_since(&self, backend: Backend) -> u64 {
        self.on_since.iter().find(|(b, _)| *b == backend).map_or(0, |(_, at)| *at)
    }

    /// A backend's last request, for its inactivity clock: each Claude switch its own (the
    /// hub's clock of that switch; a running fleet turn counts as now for the LAN), the local
    /// models their jobs.
    fn last_used(p: &Published, backend: Backend) -> Option<u64> {
        let now = now_ms();
        match backend {
            Backend::ClaudeLan => p.working(makepad_ai_hub::claude_cli::MODEL_ID).then_some(now).or(p.claude_used_ms(false)),
            Backend::ClaudeIntake => p.claude_used_ms(true),
            Backend::CodexLan => {
                let model = makepad_ai_hub::codex_hub::MODEL_ID;
                p.working(model).then_some(now).or_else(|| p.last_used_ms(model))
            }
            Backend::Local => p.local_models.iter().filter_map(|m| if p.working(m) { Some(now) } else { p.last_used_ms(m) }).max(),
        }
    }

    /// The inactivity turn-offs: a service idle past its limit switches off exactly like
    /// the person switching it, and says so until switched on again.
    fn idle_check(&mut self, p: &Published) -> bool {
        let on_since = self.on_since;
        let since = |b: Backend| on_since.iter().find(|(x, _)| *x == b).map_or(0, |(_, at)| *at);
        let off = apply_idle_offs(&mut self.settings, since, |b| Self::last_used(p, b), now_ms());
        for b in &off {
            log!("aihub: {} idle for {}: turned it off", b.label(), self.settings.service(*b).idle_off.label());
        }
        if !off.is_empty() {
            self.save_and_plan();
        }
        !off.is_empty()
    }

    fn off_at(&self, p: &Published) -> Vec<(Backend, u64)> {
        Backend::ALL
            .into_iter()
            .filter_map(|b| {
                let svc = self.settings.service(b);
                let limit = svc.idle_off.millis()?;
                (svc.on && self.settings.enabled).then(|| (b, Self::last_used(p, b).unwrap_or(0).max(self.on_since(b)) + limit))
            })
            .collect()
    }

    fn status(&self, p: &Published) -> (tray::Glyph, String) {
        let problem = !p.notes.is_empty();
        // While something serves, a local backend with no runnable model on disk is not a
        // problem of the icon (its note stays in the panel).
        let serving_problem = p.notes.iter().any(|(b, _)| *b != Backend::Local);
        let working = p.control.as_ref().and_then(|c| c.get("active")).and_then(|a| a.as_arr()).is_some_and(|a| !a.is_empty());
        match &p.phase {
            Phase::Serving if working => (tray::Glyph::Working, "Serving a request".to_string()),
            Phase::Serving if serving_problem => {
                let note = p.notes.iter().find(|(b, _)| *b != Backend::Local).map_or("", |n| n.1.as_str());
                (tray::Glyph::Problem, format!("Serving, {}", note.lines().next().unwrap_or("")))
            }
            Phase::Serving => (tray::Glyph::Serving, p.addr.map_or("Serving".to_string(), |a| format!("Serving on {a}"))),
            Phase::Starting => (tray::Glyph::Serving, "Starting".to_string()),
            Phase::Stopping => (tray::Glyph::Off, "Stopping".to_string()),
            Phase::Failed(why) => (tray::Glyph::Problem, format!("Not serving: {}", why.lines().next().unwrap_or(""))),
            Phase::Off if problem => (tray::Glyph::Problem, format!("Not serving: {}", p.notes[0].1.lines().next().unwrap_or(""))),
            Phase::Off if !self.settings.enabled => (tray::Glyph::Off, "Off".to_string()),
            Phase::Off => (tray::Glyph::Off, "Not serving: no backend is on".to_string()),
        }
    }
}

impl App {
    fn refresh(&mut self, cx: &mut Cx, force: bool) {
        let Some(hub) = self.hub.as_mut() else { return };
        let p = hub.serve.published();
        let turned_off = hub.idle_check(&p);
        let usage_changed = hub.poll_usage();
        // The tray: set only when what it shows changed.
        let (glyph, status) = hub.status(&p);
        let key = format!("{glyph:?}|{status}|{}", hub.settings.render());
        if key != hub.tray_key {
            hub.tray_key = key;
            cx.set_tray(tray::icon(&hub.settings, glyph, &status, !(cfg!(target_os = "linux") && cx.desktop_has_tray_dropdown())));
        }
        if !(force || turned_off || usage_changed || p.seq != hub.last_seq || glyph == tray::Glyph::Working) {
            return;
        }
        hub.last_seq = p.seq;
        if let Some(port) = self.ai_port.as_ref() {
            let context = ai::context_line(&hub.settings, &p);
            if context != self.ai_context {
                port.set_context(&context);
                self.ai_context = context;
            }
        }
        let mut snapshot = p.control.as_ref().map(parse_snapshot).unwrap_or_default();
        // Every local model this machine can run, downloaded or not.
        snapshot.catalogue = Some(serve::panel_catalogue(&p));
        // A WM node's compute mode is its file's (the hub's admission says the same).
        let mut settings = hub.settings.clone();
        if let Some((_, conf)) = &hub.node {
            settings.compute = conf.compute;
        }
        let state = Arc::new(ViewState { settings, off_at: hub.off_at(&p), published: p, snapshot, now_ms: now_ms(), login: login::state(), usage: hub.usage_states.clone() });
        // only what shows draws; opening either refreshes it first
        if self.dropdown.is_open() {
            if let Some(mut v) = self.ui.widget(cx, ids!(drop_view)).borrow_mut::<HubAppView>() {
                v.set_state(cx, state.clone());
            }
        }
        if self.window_shown {
            if let Some(mut v) = self.ui.widget(cx, ids!(hub_view)).borrow_mut::<HubAppView>() {
                v.set_state(cx, state);
            }
        }
    }

    /// The panel's height (the last draw's; before its first draw the window's panel, the same
    /// content, says it).
    fn content_height(&self, cx: &mut Cx) -> f64 {
        [ids!(drop_view), ids!(hub_view)].into_iter().map(|id| self.ui.widget(cx, id).borrow::<HubAppView>().map_or(0.0, |v| v.content_height())).find(|h| *h > 1.0).unwrap_or(0.0)
    }

    fn close_dropdown(&mut self, cx: &mut Cx, why: &str) {
        let window = self.ui.window(cx, ids!(dropdown_window));
        self.dropdown.close(cx, &window, why);
    }

    /// The regular window ("Open in window"); with it the app has a Dock / taskbar entry.
    fn open_window(&mut self, cx: &mut Cx) {
        self.close_dropdown(cx, "open in window");
        cx.show_in_dock(true);
        self.window_shown = true;
        if let Some(mut view) = self.ui.widget(cx, ids!(hub_view)).borrow_mut::<HubAppView>() {
            view.open(view::Tab::Usage);
        }
        self.ui.window(cx, ids!(main_window)).show(cx);
        self.refresh(cx, true);
    }

    fn quit(&mut self, cx: &mut Cx) {
        selftest_note("quit from the tray");
        login::clear_pid();
        if let Some(mut hub) = self.hub.take() {
            // A node's Quit is deliberate: `enabled = off` in the node's settings is what the WM
            // reads, so it does not start the hub again until the person starts it.
            if let Some((path, _)) = &hub.node {
                let mut conf = NodeConf::load_from(path);
                conf.enabled = false;
                match conf.save_to(path) {
                    Ok(()) => log!("aihub: quit from the tray: {} says off; the WM leaves the hub off", path.display()),
                    Err(e) => log!("aihub: quit from the tray, but {e}"),
                }
            }
            hub.serve.quit();
        }
        cx.remove_tray(tray::TRAY);
        cx.quit();
    }

    fn drain_ai_port(&mut self, cx: &mut Cx, event: &Event) {
        let Some(port) = self.ai_port.as_mut() else { return };
        for event in port.handle_event(cx, event) {
            match event {
                PortEvent::Registered(_) => {
                    self.ai_context.clear();
                    self.refresh(cx, true);
                }
                PortEvent::Call(call) => {
                    let Some(hub) = self.hub.as_mut() else { continue };
                    let (result, action) = ai::answer(&call, &hub.settings, &hub.serve.published());
                    match action {
                        Some(ai::Action::Enabled(on)) => hub.set_enabled(on),
                        Some(ai::Action::Service(backend, on)) => hub.set_service(backend, on),
                        Some(ai::Action::Compute(mode)) => hub.set_compute(mode),
                        None => {}
                    }
                    if let Some(port) = self.ai_port.as_ref() {
                        port.reply(result);
                    }
                    if action.is_some() {
                        self.refresh(cx, true);
                    }
                }
                PortEvent::Cancel { .. } | PortEvent::ChatOpen { .. } => {}
                PortEvent::Subscribe { .. } | PortEvent::Unsubscribe { .. } => {}
            }
        }
    }

    fn hub_command(&mut self, command: HubCommand) {
        let Some(hub) = self.hub.as_mut() else { return };
        match command {
            HubCommand::SetCompute(mode) => hub.set_compute(mode),
            // The hosting WM's report: never the panel's.
            HubCommand::LocalUse { .. } => {}
            // The catalogue: the owner downloads, cancels and deletes (the window may close).
            HubCommand::Download { id, confirmed } => hub.serve.download(&id, confirmed),
            HubCommand::CancelDownload(id) => hub.serve.cancel_download(&id),
            HubCommand::Delete(id) => hub.serve.delete(&id),
            other => {
                if let Some((path, body)) = makepad_ai_hub_panel::hub_control::command_request("", &other) {
                    hub.serve.control(&path, body.to_json().into_bytes());
                }
            }
        }
    }
}

impl MatchEvent for App {
    fn handle_startup(&mut self, cx: &mut Cx) {
        if demo::enabled() {
            if let Some(mut view) = self.ui.widget(cx, ids!(drop_view)).borrow_mut::<HubAppView>() {
                view.preview(cx);
            }
            // Exercise the real card and content fitting without installing a tray icon.
            self.dropdown.max = 1.0;
            let window = self.ui.window(cx, ids!(dropdown_window));
            self.dropdown.open(cx, &window, 0.0);
            return;
        }
        if let Some(conf) = node_agent_conf() {
            // On a box whose hub is its LaunchAgent's, this app serves nothing: one hub per box,
            // the node's. Its login item leaves the hub to that agent, which starts it at login
            // unless a Quit said off.
            if login_launch() {
                log!("aihub: this box's hub is its LaunchAgent's ({NODE_AGENT}): the login item leaves it to it");
                cx.quit();
                return;
            }
            // A person's launch: with that hub running, the launch went to it (the single
            // instance). It is not running, so the person starts it its owner's way, as the WM's
            // launcher does: `enabled = on` in the node's settings, which launchd watches.
            let mut node = NodeConf::load_from(&conf);
            node.enabled = true;
            match node.save_to(&conf) {
                Ok(()) => log!("aihub: this box's hub is its LaunchAgent's ({NODE_AGENT}): {} says on, and launchd starts it", conf.display()),
                Err(e) => log!("aihub: this box's hub is its LaunchAgent's ({NODE_AGENT}), but {e}"),
            }
            cx.quit();
            return;
        }
        login::write_pid();
        // compute programs' GPU work runs on this Cx: the sessions the hub opens get it
        match GpuDevice::new(cx) {
            Ok((device, link)) => {
                makepad_ai_hub::program_serve::service().set_gpu(link);
                self.gpu = Some(device);
            }
            Err(e) => log!("aihub: compute programs run on the CPU alone: {e}"),
        }
        let hub = Hub::start(cx);
        self.hub = Some(hub);
        self.ai_port = AiServicePort::open(cx, ai::manifest());
        // sets the tray
        self.refresh(cx, true);
        if cx.desktop_has_tray_dropdown() {
            // the hub lives in the tray; its dropdown is the panel, and the regular window (made
            // when first shown) waits for "Open in window" (not offered on a WM node)
            cx.show_in_dock(false);
        } else if !cx.has_tray() {
            // no tray here: the window is the app
            self.window_shown = true;
            self.ui.window(cx, ids!(main_window)).show(cx);
            self.refresh(cx, true);
        }
        // `MAKEPAD_AI_HUB_OPEN=1`: the panel opens as a window at start (a frame grab, a check
        // by hand), as devhub's `MAKEPAD_DEVHUB_OPEN`
        if !self.window_shown && std::env::var_os("MAKEPAD_AI_HUB_OPEN").is_some_and(|v| v == "1") {
            self.open_window(cx);
        }
    }

    fn handle_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        for action in actions {
            let Some(wa) = action.as_widget_action() else { continue };
            let Some(hub) = self.hub.as_mut() else { return };
            match wa.cast::<HubAppAction>() {
                HubAppAction::SetEnabled(on) => hub.set_enabled(on),
                HubAppAction::SetService(b, on) => hub.set_service(b, on),
                HubAppAction::SetIdleOff(b, idle) => {
                    hub.settings.service_mut(b).idle_off = idle;
                    hub.save_and_plan();
                }
                HubAppAction::SetLogin(on) => match login::set(on) {
                    Ok(()) => selftest_note(&format!("open at login {}", if on { "on" } else { "off" })),
                    Err(e) => log!("aihub: open at login: {e}"),
                },
                HubAppAction::SetUsage(on) => hub.set_usage(cx, on),
                HubAppAction::Reconnect(provider) => {
                    if let Some(worker) = hub.usage.as_mut() {
                        worker.reconnect(provider);
                    }
                }
                HubAppAction::RefreshAll => {
                    if let Some(worker) = hub.usage.as_mut() {
                        for provider in usage::Provider::ALL {
                            worker.reconnect(provider);
                        }
                    }
                }
                HubAppAction::ResetLimits(provider, account) => {
                    if let Some(worker) = hub.usage.as_mut() {
                        worker.reset_limits(provider, account);
                    }
                }
                HubAppAction::Hub(command) => self.hub_command(command),
                HubAppAction::None => continue,
            }
            self.refresh(cx, true);
        }
    }
}

impl AppMain for App {
    /// A service in the WM's tray: it keeps serving, with its models loaded, when the WM restarts
    /// and comes back on the next one.
    fn outlives_window_manager() -> bool {
        true
    }

    /// One hub per box: a later launch of any build (a Dock entry's, while the node's LaunchAgent
    /// runs its kept copy) opens the running hub's panel and exits, rather than serve beside it.
    /// A second hub ran beside a node's, and the update roll read the wrong one's pid (11-24).
    /// (Not the login item's launch on a node's box: the node's hub then needs no panel opened
    /// at login, and that launch only ends, [`App::handle_startup`].)
    fn single_instance() -> bool {
        !demo::enabled() && !(login_launch() && node_agent_installed())
    }

    fn single_instance_across_builds() -> bool {
        true
    }

    fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        if demo::enabled() {
            let dark = std::env::var("MAKEPAD_AI_HUB_THEME").as_deref() != Ok("light");
            desktop_style::install(vm, desktop_style::StyleSheet::load(desktop_style::DesktopStyle::Macos.sheet(dark)));
        }
        makepad_shell_kit::tray_app::script_mod(vm);
        crate::view::script_mod(vm);
        self::script_mod(vm)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        makepad_shell_kit::tray_app::handle_appearance(cx, event);
        self.drain_ai_port(cx, event);
        if let (Event::Signal, Some(gpu)) = (event, self.gpu.as_mut()) {
            gpu.handle(cx);
        }
        // a usage worker published: show it now rather than at the next tick
        if matches!(event, Event::Signal) && self.hub.as_mut().is_some_and(|h| h.poll_usage()) {
            self.refresh(cx, true);
        }
        match event {
            Event::Timer(t) if self.hub.as_ref().is_some_and(|h| h.timer.is_timer(t).is_some()) => self.refresh(cx, false),
            Event::TrayMenu(e) if e.tray == tray::TRAY => {
                let Some(hub) = self.hub.as_mut() else { return };
                match e.item {
                    id if id == tray::OPEN => self.open_window(cx),
                    id if id == tray::ENABLED => hub.set_enabled(!hub.settings.enabled),
                    id if id == tray::CLAUDE_LAN => hub.set_service(Backend::ClaudeLan, !hub.settings.claude_lan.on),
                    id if id == tray::CODEX_LAN => hub.set_service(Backend::CodexLan, !hub.settings.codex_lan.on),
                    id if id == tray::CLAUDE_INTAKE => hub.set_service(Backend::ClaudeIntake, !hub.settings.claude_intake.on),
                    id if id == tray::LOCAL => hub.set_service(Backend::Local, !hub.settings.local.on),
                    id if id == tray::QUIT => return self.quit(cx),
                    _ => {}
                }
                self.refresh(cx, true);
            }
            // a desktop whose tray click is no dropdown's: the window
            Event::TrayClick(e) if e.tray == tray::TRAY && !cx.has_tray_dropdown() => self.open_window(cx),
            // Closing the window keeps the hub in the tray where the desktop has one; where it
            // has none, closing is quitting (and quitting stops serving).
            Event::WindowCloseRequested(e) if self.hub.is_some() && cx.has_tray() => {
                e.accept_close.set(false);
                self.ui.window(cx, ids!(main_window)).set_visible(cx, false);
                self.window_shown = false;
                cx.show_in_dock(false);
                selftest_note("window closed: hidden, the hub stays in the tray");
            }
            Event::Shutdown => {
                if let Some(mut hub) = self.hub.take() {
                    login::clear_pid();
                    hub.serve.quit();
                }
            }
            _ => {}
        }
        // the icon's click toggles the dropdown; a click elsewhere or Esc closes it
        let window = self.ui.window(cx, ids!(dropdown_window));
        let content = self.content_height(cx);
        match self.dropdown.handle_event(cx, event, &window, content) {
            Some(DropdownChange::Opened) => {
                if let Some(mut view) = self.ui.widget(cx, ids!(drop_view)).borrow_mut::<HubAppView>() {
                    view.open(view::Tab::Usage);
                }
                self.refresh(cx, true);
            }
            Some(DropdownChange::Closed) if demo::enabled() => cx.quit(),
            _ => {}
        }
        self.match_event(cx, event);
        self.ui.handle_event(cx, event, &mut Scope::empty());
        if let Event::Draw(_) = event {
            let content = self.content_height(cx);
            self.dropdown.fit(cx, &window, content);
        }
    }
}
