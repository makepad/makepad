//! devhub, one app: the fleet panel on MakepadOS, a **node** when the desktop WM names its conf
//! (`MAKEPAD_DEVHUB_NODE_CONF`, the way it starts the AI Hub), the **master** otherwise.
//!
//! - Master (the user's Mac): the master itself and its menu-bar icon, in one process; the glyph
//!   (devhub's eye) says idle, busy or needs a look. A click on it drops the fleet panel down
//!   under it (apps/devhub_panel's `DevhubPanel` as a flyout card, as the AI Hub's panel drops
//!   down), closed by a click elsewhere, Esc or another click on the icon; the panel asks the
//!   master only while it shows. The icon's menu (the secondary click): how the master is, Open in
//!   window (the same panel in a window of devhub's own: [`panel_window`]), Pause landing, Run
//!   verify now, Mark all read, each node's dev switch, Open at login and Quit. On the Mac the
//!   item, its dropdown and the panel's window are its helper's ([`menu_item`]), a child that
//!   never execs. It listens on nothing but its control socket and
//!   dials the nodes with the Mac's fleet identity. It is a native build, never under the JIT it
//!   schedules: the Dock wrapper builds it in its own target dir and runs it there, and its
//!   self-update execs into the next build there (`makepad_devhub::orch::roll::MasterBin`); "Open
//!   at login" makes the per-user LaunchAgent that starts that wrapper at login and again after a
//!   crash ([`installed`]).
//! - Node (a Linux WM): a tray icon in the WM's bar with a status menu; it serves this machine's
//!   JITs to the master. Quit writes `enabled = off` into its conf, so the WM leaves it off until
//!   the person starts it from the launcher.
//! - Node (Windows): the same tray, in the notification area, started at logon by the per-user
//!   task `tools/devhub/windows/install-node.ps1` makes (through `cargo run`, under a headless
//!   console: no window); its conf is `%USERPROFILE%\.makepad\devhub\node.conf` unless the env
//!   names one.
//!
//! - The panel alone (MakepadOS or `MAKEPAD_DEVHUB_PANEL=1`): its window and nothing else, no master and no
//!   tray (a frame grab, CI's smoke test; `DEVHUB_PANEL_DEMO=1` shows its demo fleet);
//!   `MAKEPAD_DEVHUB_PANEL=card` shows it as the dropdown's card instead. On MakepadOS the JIT
//!   host already runs the node and this window reads the master at `MAKEPAD_DEVHUB_MASTER`.
//!
//! Without the fleet identity (`~/.makepad/fleet`, tools/fleet-identity.md) both serve this
//! machine's JITs only. `makepad devhub serve [--node <conf>]` runs the same core without a
//! window or tray (tests, ssh).

pub use makepad_widgets;

/// counted, so `devhub heap <node>` can say what holds the hub's memory
#[global_allocator]
static HEAP: makepad_devhub::heap::Counted = makepad_devhub::heap::Counted;

use makepad_devhub_conf::tray_glyph as glyph;
mod ai;
mod graph;
mod installed;
mod live;
mod menu_item;
mod panel_window;
mod taskview;

use makepad_ai_services::port::{AiServicePort, PortEvent};
use makepad_app_devhub_panel::panel::{DevhubPanel, DevhubPanelAction};
use makepad_devhub::glance::Glance;
use makepad_devhub::master::Master;
use makepad_devhub::node::Node;
use makepad_devhub_conf::{NodeConf, NODE_CONF_ENV};
use makepad_devhub::trust::{FleetTrust, Trust};
use makepad_devhub::lease::sched::{Lease, State};
use makepad_devhub::proto;
use makepad_widgets::*;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use live::{Sampler, Watch};
use makepad_shell_kit::tray_app::{DropdownChange, TrayDropdown};
use panel_window::{PanelWindow, Said};
use std::sync::atomic::AtomicU64;
use taskview::{DevhubTasks, Head, TasksAction};

app_main!(App);

script_mod! {
    use mod.prelude.widgets.*
    startup() do #(App::script_component(vm)){
        ui: Root{
            // the fleet panel (apps/devhub_panel) in a window: Open in window, in the menu-bar
            // item's menu or the dropdown's header
            panel_window := Window{
                create_on_start: false
                window.title: "devhub panel"
                window.inner_size: vec2(1440, 860)
                pass +: {clear_color: theme.color_chart_ground}
                body +: {
                    padding: 0 spacing: 0
                    fleet_panel := mod.widgets.DevhubPanel{}
                }
            }
            // the master's tray dropdown: the same panel as a flyout card, made on the first
            // click and placed under the icon
            dropdown_window := Window{
                create_on_start: false
                show_caption_bar: false
                chrome: WindowChrome.None
                window.title: "devhub"
                window.dropdown: true
                window.transparent: true
                show_bg: false
                pass +: {clear_color: #x00000000}
                window.inner_size: vec2(1220, 720)
                body +: {
                    padding: 0 spacing: 0
                    drop_panel := mod.widgets.DevhubPanel{card: true}
                }
            }
            // a node's tray dropdown: the task-manager view of this machine's JITs
            node_window := Window{
                create_on_start: false
                show_caption_bar: false
                chrome: WindowChrome.None
                window.title: "devhub"
                window.dropdown: true
                window.transparent: true
                show_bg: false
                pass +: {clear_color: #x00000000}
                window.inner_size: vec2(560, 640)
                body +: {
                    // solid: nothing blurs the desktop behind a tray window
                    tasks := mod.widgets.DevhubTasks{tokens +: {popups +: {background_alpha: 1.0}}}
                }
            }
        }
    }
}

const TRAY: LiveId = id!(devhub_tray);
const QUIT: LiveId = id!(quit_devhub);
const SEEN: LiveId = id!(seen_all);
const DEVSW: LiveId = id!(dev_switch);
/// Open in window: the fleet panel's window
const PANEL: LiveId = id!(open_panel);
const LOGIN: LiveId = id!(open_at_login);
const PAUSE: LiveId = id!(pause_landing);
const VERIFY: LiveId = id!(verify_now);
/// how often the fleet identity is looked for again (a file read and a key parse)
const FLEET_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
/// the master's tray menu: node `i`'s dev switch is item `DEV_BASE + i`
const DEV_BASE: u64 = 0x6465_7600_0000;
const NODE_DROPDOWN_W: f64 = 560.0;
/// The master's dropdown: the fleet panel's card, as wide as the timeline wants (cut to the
/// screen's width) and this tall, at most this part of the screen's height.
const PANEL_DROPDOWN_W: f64 = 1220.0;
const PANEL_DROPDOWN_H: f64 = 720.0;
const PANEL_DROPDOWN_MAX: f64 = 0.78;
/// the live view's redraw rate while it shows
const LIVE_HZ: f64 = 30.0;

/// The master's exit code when a signal ended it (128 + SIGTERM): not a clean exit, so its login
/// item starts it again.
const SIGNALLED_EXIT: i32 = 143;

fn log_line(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{line}");
}

fn trust(name: &str) -> Option<Arc<dyn Trust>> {
    match FleetTrust::load(name) {
        Ok(t) => Some(Arc::new(t)),
        Err(e) => {
            log_line(&format!("devhub: {e}: this machine's Relax apps only"));
            None
        }
    }
}

/// A scheduler lease as the assistant's row.
fn lease_row(l: &Lease, now: u64) -> ai::LeaseRow {
    let waiting = l.state == State::Queued;
    ai::LeaseRow {
        node: l.node.clone().or_else(|| l.req.node.clone()).unwrap_or_default(),
        lane: l.req.lane.to_string(),
        agent: l.req.agent.as_deref().unwrap_or_default().to_string(),
        kind: l.req.kind.as_str().to_string(),
        waiting,
        since_s: now.saturating_sub(if waiting { l.asked_ms } else { l.granted_ms.unwrap_or(l.asked_ms) }) / 1000,
    }
}

/// What runs behind the UI.
enum Core {
    Master(Arc<Master>),
    Node(NodeCore),
}

struct NodeCore {
    node: Node,
    conf_path: PathBuf,
    /// the task view's JIT cache clear (answers come from a worker thread)
    cache: Arc<Mutex<taskview::CacheUi>>,
}

impl NodeCore {
    fn lan(&self) -> String {
        makepad_devhub::node::lan_said(&self.node.lan)
    }

    /// this machine's JITs (the scan's list: no JIT is asked)
    fn jit_count(&self) -> usize {
        self.node.local.jits().iter().filter(|j| j.run.is_some()).count()
    }
}

/// This machine's `jitcache` service on its control socket: its answer lines, an error as an
/// `err` line.
fn jitcache_ask(line: &str) -> Vec<String> {
    let c = makepad_remote::link::Client::new(makepad_remote::link::Target::Unix(proto::control_socket()), "devhub-tasks");
    makepad_devhub::cli::ask(&c, None, "jitcache", line).unwrap_or_else(|e| vec![format!("{{\"err\":{}}}", makepad_remote::json_str(&e))])
}

/// The question that confirms a JIT cache clear, from its plan (what goes, who runs on it), and
/// whether the clear is forced (something runs on it).
fn jitcache_question(machine: &str, plan: &[String]) -> Result<(String, bool), String> {
    let (mut bytes, mut caches, mut users, mut unannounced, mut dirs) = (0u64, 0u64, Vec::<String>::new(), false, Vec::<String>::new());
    for l in plan {
        let v = makepad_strict_json::parse(l.as_bytes()).map_err(|_| format!("{machine}: {l}"))?;
        if let Some(e) = v.get("err").and_then(|x| x.as_str()) {
            return Err(format!("{machine}: {e}"));
        }
        if let Some(t) = v.get("total_bytes").and_then(|x| x.as_u64()) {
            bytes = t;
            caches = v.get("caches").and_then(|x| x.as_u64()).unwrap_or(0);
        }
        if let Some(d) = v.get("dir").and_then(|x| x.as_str()) {
            dirs.push(d.to_string());
        }
        if let Some(u) = v.get("users").and_then(|x| x.as_arr()) {
            users.extend(u.iter().filter_map(|x| Some(format!("{}#{}", x.get("app")?.as_str()?.trim_start_matches("makepad-app-"), x.get("pid")?.as_u64()?))));
            unannounced |= u.is_empty() && v.get("held").and_then(|x| x.as_u64()).unwrap_or(0) > 0;
        }
    }
    if caches == 0 {
        return Err(format!("{machine}: no Relax cache here"));
    }
    if unannounced {
        users.push("a makepad check/test".into());
    }
    let busy = if users.is_empty() { String::new() } else { format!(" Running on it (keeps running): {}.", users.join(", ")) };
    let question = format!(
        "Clear {machine}'s Relax cache? Frees {}; the next start is cold.{busy} Removes only: {}. Keeps ~/.cargo, every target/ build, downloaded packages and sources.",
        makepad_devhub::jitcache::human(bytes),
        dirs.iter().map(|d| format!("{d}/{{{}}}", makepad_devhub::jitcache::CLEARED.join(","))).collect::<Vec<_>>().join(", ")
    );
    Ok((question, !users.is_empty()))
}

/// The node's own JIT cache clear from its task view: sized, confirmed, cleared, on a worker
/// thread (a walk of the cache), through the node's own control socket.
fn node_clear_jit(n: &NodeCore, a: TasksAction) {
    let (cache, machine) = (n.cache.clone(), n.node.conf.name.clone());
    let line = match a {
        TasksAction::ClearJitCancel => {
            let mut c = cache.lock().unwrap();
            c.ask = None;
            c.note.clear();
            return;
        }
        TasksAction::ClearJit => "jitcache plan".to_string(),
        TasksAction::ClearJitConfirmed(force) => format!("jitcache clear{}", if force { " force" } else { "" }),
        _ => return,
    };
    {
        let mut c = cache.lock().unwrap();
        c.note = if c.ask.take().is_some() { "clearing\u{2026}".into() } else { "sizing\u{2026}".into() };
    }
    std::thread::spawn(move || {
        let out = jitcache_ask(&line);
        let mut c = cache.lock().unwrap();
        if line == "jitcache plan" {
            match jitcache_question(&machine, &out) {
                Ok(ask) => {
                    c.ask = Some(ask);
                    c.note.clear();
                }
                Err(e) => c.note = e,
            }
            return;
        }
        let get = |k: &str| out.iter().find_map(|l| makepad_strict_json::parse(l.as_bytes()).ok()?.get(k)?.as_str().map(str::to_string));
        c.note = get("err").or_else(|| get("line")).unwrap_or_else(|| "no answer".into());
    });
}

/// A menu item's name for the log.
fn item_name(item: LiveId) -> String {
    match item {
        id if id == PANEL => "open in window".into(),
        id if id == QUIT => "quit".into(),
        id => format!("{id}"),
    }
}

/// The panel's window asked open from outside its menu (a launch of devhub beside the running
/// master, through the control socket's `app open panel`; `MAKEPAD_DEVHUB_OPEN=1` at the master's
/// start): when, in wall ms (0: never).
static PANEL_ASKED: AtomicU64 = AtomicU64::new(0);

/// A launch of devhub outside its LaunchAgent (the Dock, Spotlight, a shell) handed to that agent:
/// while the agent's master runs, a person's launch opens its panel's window, as the menu's Open
/// in window does, and this copy ends. It touches no log: the master's own start alone moves one to `.old`. Each launch opened
/// nothing while a master ran, and its Dock wrapper moved the running master's log away (11-19).
/// While the agent's master starts (its wrapper builds it first), nothing answers yet: its
/// menu-bar item comes when it is up. A person's launch is LaunchServices's (the Dock, Spotlight,
/// Finder, `open`): one from a shell or a script leaves the panel as it is.
fn launched_beside_master() {
    let socket = proto::control_socket();
    let Some(who) = makepad_devhub::node::who_serves(&socket) else {
        return log_line(&format!("devhub: the master starts under {}", makepad_devhub::master::AGENT));
    };
    if !makepad_devhub::master::launched_by_person() {
        return log_line(&format!(
            "devhub: the master runs (pid {}); this launch came from a shell or a script, not the Dock, Spotlight or Finder: its panel stays as it is (its menu's Open in window, or `open -a devhub`, opens it)",
            who.pid
        ));
    }
    let c = makepad_remote::link::Client::new(makepad_remote::link::Target::Unix(socket), "devhub-launch");
    match makepad_devhub::cli::ask(&c, None, "app", "open panel") {
        Ok(_) => log_line(&format!("devhub: the master runs (pid {}): its panel opens", who.pid)),
        Err(e) => log_line(&format!("devhub: the master runs (pid {}); its panel did not open: {e}", who.pid)),
    }
}

/// The master app's own control service, `app`: `open panel` opens its panel's window (on the Mac
/// its menu-bar item's helper does, with the next state it gets).
fn register_app_service(master: &Master) {
    master.control.register("app", 1, makepad_remote::lines::service("app", Arc::new(|line, out| match line.trim() {
        "open panel" => {
            PANEL_ASKED.store(proto::wall_ms(), Ordering::Relaxed);
            makepad_widgets::makepad_platform::thread::SignalToUI::set_ui_signal();
            out.push("{\"line\":\"the panel opens\"}".into());
        }
        other => out.push(format!("{{\"err\":{}}}", makepad_remote::json_str(&format!("app: {other:?}: the line is `open panel`")))),
    })));
}

/// How the panel shows alone, with no master and no tray ([`App::panel_only`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Alone {
    /// `MAKEPAD_DEVHUB_PANEL=1`: in its window
    Window,
    /// `MAKEPAD_DEVHUB_PANEL=card`: as the tray dropdown's card
    Card,
}

impl Alone {
    fn from_env(value: Option<&std::ffi::OsStr>, makepad_os: bool) -> Option<Alone> {
        match value.and_then(std::ffi::OsStr::to_str) {
            Some("1") => Some(Alone::Window),
            Some("card") => Some(Alone::Card),
            _ if makepad_os => Some(Alone::Window),
            _ => None,
        }
    }
}

fn start_master() -> Result<Arc<Master>, String> {
    // a self-update's exec keeps this process: the children the last image started (its git,
    // cargo and lease children) are reaped as they end, before this image starts any
    makepad_devhub::procinfo::reap_inherited();
    // what the platform holds by this pid (the App Nap activity) goes before a self-update's exec,
    // which keeps the pid, and comes back when the exec fails
    makepad_devhub::node::set_exec_hooks(makepad_widgets::makepad_platform::makepad_hal::before_exec, makepad_widgets::makepad_platform::makepad_hal::exec_failed);
    // its log with the time on every line, by a stamper that outlives its exec and a crash
    #[cfg(unix)]
    if let Err(e) = makepad_devhub::logstamp::stamp_output(makepad_devhub::logstamp::stamper, &proto::home().join("master.log")) {
        log_line(&format!("devhub: the master's log goes on without times: {e}"));
    }
    let name = std::env::var("MAKEPAD_DEVHUB_NAME").ok().filter(|n| makepad_devhub_conf::valid_name(n)).unwrap_or_else(|| "mac".into());
    let master = Master::start(&name, makepad_devhub_conf::HITCH_MS, trust(&name), Arc::new(|_r| {}))?;
    register_app_service(&master);
    log_line(&format!("devhub: master {name} up; control {}", proto::control_socket().display()));
    if let Some(why) = makepad_devhub::master::unsupervised() {
        log_line(&format!("devhub: {why}"));
    }
    Ok(master)
}

fn start_node(conf_path: PathBuf) -> Result<Option<NodeCore>, String> {
    use makepad_devhub::node::start_step;
    // (a node's start says where its time went, and how long the app ran before it)
    makepad_devhub::node::start_timing();
    let conf = start_step("its conf", || NodeConf::load(&conf_path));
    if !conf.enabled {
        log_line("devhub: node is off in its conf");
        return Ok(None);
    }
    let t = start_step("its trust", || trust(&conf.name));
    let node = Node::start(conf, t, Arc::new(|l: &str| log_line(l)))?;
    log_line(&format!(
        "devhub: node {} up; control {}; {}",
        node.conf.name,
        proto::control_socket().display(),
        makepad_devhub::node::lan_said(&node.lan)
    ));
    Ok(Some(NodeCore { node, conf_path, cache: Arc::new(Mutex::new(Default::default())) }))
}

fn start_core() -> Result<Option<Core>, String> {
    // before it starts anything: a run gets the handles it is given, never one of the hub's
    makepad_devhub::os::keep_handles_to_self();
    let conf = std::env::var_os(NODE_CONF_ENV).filter(|p| !p.is_empty()).map(|p| std::path::absolute(PathBuf::from(p)).map_err(|e| format!("{NODE_CONF_ENV}: {e}"))).transpose()?;
    proto::settle_cwd()?;
    match conf {
        Some(p) => Ok(start_node(p)?.map(Core::Node)),
        // the master is the Mac's: on Windows devhub is always a node (its logon task's tray)
        None if cfg!(windows) => Ok(start_node(proto::home().join("node.conf"))?.map(Core::Node)),
        None => {
            // started outside its LaunchAgent (the Dock, a shell): launchd starts the master, so
            // that a crash is started again (11-17: one stayed down until a person came by)
            match makepad_devhub::master::hand_to_agent() {
                Ok(true) => {
                    launched_beside_master();
                    return Ok(None);
                }
                Ok(false) => {}
                Err(e) => log_line(&format!("devhub: {e}; the master starts here, and nothing starts it again after a crash")),
            }
            Ok(Some(Core::Master(start_master()?)))
        }
    }
}

#[derive(Script, ScriptHook)]
pub struct App {
    #[live]
    ui: WidgetRef,
    #[rust]
    core: Option<Core>,
    #[rust]
    timer: Timer,
    /// the live view's redraws (only while it shows)
    #[rust]
    live_timer: Timer,
    /// the live graphs' sampler (parked while nothing shows them)
    #[rust]
    sampler: Option<Sampler>,
    /// a node's tray dropdown
    #[rust(TrayDropdown::new("devhub", TRAY, NODE_DROPDOWN_W))]
    node_drop: TrayDropdown,
    /// the master's tray dropdown, the fleet panel's card: its helper's on the Mac
    #[rust(TrayDropdown::new("devhub", TRAY, PANEL_DROPDOWN_W))]
    panel_drop: TrayDropdown,
    #[rust]
    live_on: bool,
    #[rust]
    tray_key: String,
    /// the node names behind the tray menu's dev switches, in menu order
    #[rust]
    dev_nodes: Vec<String>,
    /// "Open at login": None = not offered (not an installed bundle)
    #[rust]
    login: Option<bool>,
    /// whether the fleet identity is here, and when that was looked at
    #[rust]
    fleet: Option<(std::time::Instant, bool)>,
    /// the master's menu-bar item on the Mac, shown by its helper process ([`menu_item`])
    #[rust]
    item_link: Option<menu_item::ItemLink>,
    /// this process as that helper (`--menu-bar-item`): it shows the item, its dropdown and the
    /// panel's window
    #[rust]
    item_host: Option<menu_item::Host>,
    /// the fleet panel's window: the helper's on the Mac, else the master's
    #[rust]
    panel: PanelWindow,
    /// the newest [`PANEL_ASKED`] this master acted on
    #[rust]
    panel_asked: u64,
    /// the panel alone (`MAKEPAD_DEVHUB_PANEL`): no master, no tray
    #[rust]
    panel_only: Option<Alone>,
    #[rust]
    ai_port: Option<AiServicePort>,
    /// the context last published to the assistant
    #[rust]
    ai_context: String,
}

/// The tray icon's menu (its secondary click; the primary click is the dropdown's): the status
/// line, then the master's actions (with its `glance`: the fleet panel's window, the landing
/// pause, a verify, the inbox read, each node's dev switch, Open at login) or a node's own dev
/// switch (`dev`), then Quit.
fn tray_menu(status: &str, glance: Option<&Glance>, nodes: &[(String, bool)], login: Option<bool>, dev: Option<bool>) -> Vec<TrayMenuItem> {
    let mut menu = vec![TrayMenuItem::Item { id: id!(status), label: status.to_string(), enabled: false, checked: None }, TrayMenuItem::Line];
    if let Some(gl) = glance {
        menu.push(TrayMenuItem::item(PANEL, "Open in window"));
        menu.push(TrayMenuItem::check(PAUSE, "Pause landing", gl.land_paused.is_some()));
        if gl.verify != makepad_devhub::glance::Verify::None {
            menu.push(TrayMenuItem::item(VERIFY, "Run verify now"));
        }
        // (the panel only reads: this is what quiets the glyph's "needs a look" for problems seen)
        if gl.unseen > 0 {
            menu.push(TrayMenuItem::item(SEEN, "Mark all read"));
        }
        menu.push(TrayMenuItem::Line);
        for (i, (name, dev)) in nodes.iter().enumerate() {
            menu.push(TrayMenuItem::check(LiveId(DEV_BASE + i as u64), format!("Dev on {name}"), *dev));
        }
        if !nodes.is_empty() {
            menu.push(TrayMenuItem::Line);
        }
        if let Some(on) = login {
            menu.push(TrayMenuItem::Item { id: LOGIN, label: "Open at login".into(), enabled: true, checked: Some(on) });
        }
    }
    if let Some(on) = dev {
        // the node's own dev switch (the master keeps it; this asks it)
        menu.push(TrayMenuItem::Item { id: DEVSW, label: "Dev: this machine takes work from the network".into(), enabled: true, checked: Some(on) });
    }
    menu.push(TrayMenuItem::item(QUIT, "Quit devhub"));
    menu
}

impl App {
    /// The master at a glance (the fleet identity looked for at most every `FLEET_EVERY`).
    fn glance(&mut self) -> Option<Glance> {
        let Some(Core::Master(m)) = &self.core else { return None };
        let fleet = match self.fleet {
            Some((at, on)) if at.elapsed() < FLEET_EVERY => on,
            _ => {
                let on = makepad_devhub::trust::FleetTrust::load(&m.name).is_ok();
                self.fleet = Some((std::time::Instant::now(), on));
                on
            }
        };
        Some(Glance::collect(m, fleet))
    }

    fn status(&self, glance: Option<&Glance>) -> (glyph::Glyph, String) {
        match &self.core {
            Some(Core::Master(m)) => {
                let g = glance.cloned().unwrap_or_default();
                (g.glyph(), format!("master {} \u{b7} {} \u{b7} {}", m.name, g.word(), g.lines().first().cloned().unwrap_or_default()))
            }
            Some(Core::Node(n)) => (if n.node.lan.lock().unwrap().is_ok() { glyph::Glyph::Quiet } else { glyph::Glyph::Off }, format!("node {} \u{b7} {} Relax apps \u{b7} {}", n.node.conf.name, n.jit_count(), n.lan())),
            None => (glyph::Glyph::Off, "off".into()),
        }
    }

    fn jit_count(&self) -> usize {
        match &self.core {
            Some(Core::Node(n)) => n.jit_count(),
            _ => 0,
        }
    }

    fn drain_ai_port(&mut self, cx: &mut Cx, event: &Event) {
        let Some(port) = self.ai_port.as_mut() else { return };
        for event in port.handle_event(cx, event) {
            match event {
                PortEvent::Registered(_) => {
                    self.ai_context.clear();
                    self.refresh(cx);
                }
                PortEvent::Call(call) => {
                    let mut facts = ai::Facts { glance: self.glance(), jits: self.jit_count(), nodes: Vec::new(), leases: Vec::new() };
                    if let Some(Core::Master(m)) = &self.core {
                        let now = proto::wall_ms();
                        facts.nodes = m.leases.nodes().into_iter().map(|n| (n.name.clone(), n.dev)).collect();
                        facts.leases = m.leases.view().iter().map(|l| lease_row(l, now)).collect();
                    }
                    let (mut result, action) = ai::answer(&call, &facts);
                    if let (Some(action), Some(Core::Master(m))) = (&action, &self.core) {
                        let done = match action {
                            ai::Action::LandingPaused(paused) => m.land.set_paused(paused.then_some("by the assistant")).map(|_| ()).map_err(|e| e.to_string()),
                            ai::Action::NodeDev(node, on) => m.leases.set_dev(node, *on).map(|_| ()).map_err(|e| e.to_string()),
                        };
                        if let Err(e) = done {
                            result = makepad_ai_services::wire::ToolResult::failed(&call.call_id, e);
                        }
                    }
                    if let Some(port) = self.ai_port.as_ref() {
                        port.reply(result);
                    }
                    if action.is_some() {
                        self.refresh(cx);
                    }
                }
                PortEvent::Cancel { .. } | PortEvent::ChatOpen { .. } => {}
                PortEvent::Subscribe { .. } | PortEvent::Unsubscribe { .. } => {}
            }
        }
    }

    fn refresh(&mut self, cx: &mut Cx) {
        let glance = self.glance();
        let (g, status) = self.status(glance.as_ref());
        if let Some(port) = self.ai_port.as_ref() {
            let context = ai::context_line(glance.as_ref(), self.jit_count());
            if context != self.ai_context {
                port.set_context(&context);
                self.ai_context = context;
            }
        }
        // name, dev switch (the only thing that takes a box out of the pool)
        let nodes: Vec<(String, bool)> = match &self.core {
            Some(Core::Master(m)) => m.leases.nodes().into_iter().map(|n| (n.name.clone(), n.dev)).collect(),
            _ => Vec::new(),
        };
        let dev = matches!(self.core, Some(Core::Node(_))).then(makepad_devhub::lease::exec::writes_allowed);
        let menu = tray_menu(&status, glance.as_ref(), &nodes, self.login, dev);
        // the tray is set only when what it shows changed
        let key = format!("{g:?}|{menu:?}|{}", self.panel_asked);
        if key != self.tray_key {
            self.tray_key = key;
            self.dev_nodes = nodes.into_iter().map(|(name, _)| name).collect();
            // the primary click is the dropdown's (the master's fleet panel, a node's task view);
            // no tooltip: AppKit shows a status item's changed tooltip wherever the pointer is
            let icon = TrayIcon { id: TRAY, image: TrayImage { width: glyph::SIZE, height: glyph::SIZE, alpha: glyph::alpha(g) }, tooltip: String::new(), menu, dropdown: true };
            match &self.item_link {
                Some(link) => link.show(&icon, self.panel_asked),
                None => cx.set_tray(icon),
            }
        }
        if let Some(Core::Node(n)) = &self.core {
            if self.node_drop.is_open() {
                let head = Head { name: n.node.conf.name.clone(), lan: n.lan(), dev: makepad_devhub::lease::exec::writes_allowed(), leases: makepad_devhub::lease::exec::held(), cache: n.cache.lock().unwrap().clone() };
                if let Some(mut v) = self.ui.widget(cx, ids!(tasks)).borrow_mut::<DevhubTasks>() {
                    v.head = head;
                    v.redraw(cx);
                }
            }
        }
    }

    /// Whether a window shows live graphs now: a node's open dropdown.
    fn live_shown(&self) -> bool {
        matches!(self.core, Some(Core::Node(_))) && self.node_drop.is_open()
    }

    /// Sampling and the live redraws run only while a window shows the graphs.
    fn sync_live(&mut self, cx: &mut Cx) {
        let on = self.live_shown();
        if on && self.sampler.is_none() {
            let sampler = Sampler::start();
            if let Some(mut v) = self.ui.widget(cx, ids!(tasks)).borrow_mut::<DevhubTasks>() {
                v.board = Some(sampler.board.clone());
            }
            self.sampler = Some(sampler);
        }
        if let Some(s) = &self.sampler {
            if let Some(Core::Node(n)) = &self.core {
                s.set_watch(Watch::Local(n.node.local.clone()));
            }
            s.set_visible(on);
        }
        if on != self.live_on {
            self.live_on = on;
            if on {
                self.live_timer = cx.start_interval(1.0 / LIVE_HZ);
            } else {
                cx.stop_timer(self.live_timer);
            }
        }
    }

    fn quit(&mut self, cx: &mut Cx) {
        if let Some(Core::Node(n)) = &self.core {
            // the person's Quit: the WM leaves the node off until it is started from the launcher
            let text = std::fs::read_to_string(&n.conf_path).unwrap_or_default();
            let kept: Vec<&str> = text.lines().filter(|l| !l.trim_start().starts_with("enabled")).collect();
            let _ = std::fs::write(&n.conf_path, format!("enabled = off\n{}\n", kept.join("\n")));
        }
        let _ = std::fs::remove_file(proto::control_socket());
        let _ = std::fs::remove_file(proto::home().join("node.pid"));
        if matches!(self.core, Some(Core::Master(_))) {
            let _ = std::fs::remove_file(makepad_devhub::master::pid_file());
        }
        cx.remove_tray(TRAY);
        cx.quit();
    }

    /// An item chosen in the master's menu-bar menu (its own tray's, or its helper's); true when
    /// it quit.
    fn tray_item(&mut self, cx: &mut Cx, item: LiveId) -> bool {
        match item {
            id if id == QUIT => {
                self.quit(cx);
                return true;
            }
            id if id == LOGIN => {
                let on = !self.login.unwrap_or(false);
                match installed::set_login(on) {
                    Ok(()) => log_line(&format!("devhub: open at login {}", if on { "on" } else { "off" })),
                    Err(e) => log_line(&format!("devhub: open at login: {e}")),
                }
                self.login = installed::login();
                self.refresh(cx);
            }
            id if id.0 >= DEV_BASE && id.0 < DEV_BASE + 4096 => {
                let i = (id.0 - DEV_BASE) as usize;
                if let (Some(Core::Master(m)), Some(name)) = (&self.core, self.dev_nodes.get(i)) {
                    let on = !m.leases.nodes().iter().any(|n| &n.name == name && n.dev);
                    if let Err(e) = m.leases.set_dev(name, on) {
                        log_line(&format!("devhub: dev {name}: {e}"));
                    }
                }
                self.refresh(cx);
            }
            id if id == DEVSW => {
                makepad_devhub::lease::exec::request_dev(!makepad_devhub::lease::exec::writes_allowed());
                self.refresh(cx);
            }
            id if id == PAUSE => {
                if let Some(Core::Master(m)) = &self.core {
                    let resume = m.land.paused().is_some();
                    if let Err(e) = m.land.set_paused(if resume { None } else { Some("from the menu bar") }) {
                        log_line(&format!("devhub: land pause: {e}"));
                    }
                }
                self.refresh(cx);
            }
            id if id == VERIFY => {
                // the newest landed pair, queued for the verifier (it says so on the feed)
                if let Some(ctx) = makepad_devhub::orch::ctx() {
                    if let Err(e) = makepad_devhub::orch::verify::serve(ctx, "verify kick") {
                        log_line(&format!("devhub: verify kick: {e}"));
                    }
                }
                self.refresh(cx);
            }
            id if id == SEEN => {
                if let Some(Core::Master(m)) = &self.core {
                    m.inbox.lock().unwrap().mark_seen("all");
                }
                self.refresh(cx);
            }
            // (on the Mac the menu is the helper's, and so is the panel: it opened it already)
            id if id == PANEL => {
                if self.item_link.is_none() {
                    self.open_in_window(cx);
                }
            }
            _ => {}
        }
        false
    }

    /// Whether the app lives in the menu bar or tray (its own, or its helper's): a closed window
    /// then hides, and the app outlives its last one.
    fn in_tray(&self, cx: &Cx) -> bool {
        cx.has_tray() || self.item_link.is_some()
    }

    fn quit_from_view(&mut self, cx: &mut Cx) {
        let window = self.ui.window(cx, ids!(node_window));
        self.node_drop.close(cx, &window, "quit");
        self.sync_live(cx);
        self.quit(cx);
    }

    /// Open in window (the menu's, or the dropdown card's header): the dropdown closes and the
    /// panel's window opens, as the AI Hub's.
    fn open_in_window(&mut self, cx: &mut Cx) {
        let window = self.ui.window(cx, ids!(dropdown_window));
        self.panel_drop.close(cx, &window, "open in window");
        self.drop_panel_shown(cx, false);
        self.panel.open(cx, &self.ui);
    }

    /// The dropdown's panel shows (its source starts asking the master) or no longer shows (it
    /// asks nothing).
    fn drop_panel_shown(&self, cx: &mut Cx, shown: bool) {
        if let Some(mut p) = self.ui.widget(cx, ids!(drop_panel)).borrow_mut::<DevhubPanel>() {
            p.set_shown(cx, shown);
        }
    }

    /// The master's dropdown (its helper's on the Mac): the icon's click toggles it, a click
    /// elsewhere or Esc closes it. A desktop whose tray click is no dropdown's opens the window.
    fn handle_panel_dropdown(&mut self, cx: &mut Cx, event: &Event) {
        if let Event::TrayClick(e) = event {
            if e.tray == TRAY && !cx.has_tray_dropdown() {
                return self.open_in_window(cx);
            }
        }
        let window = self.ui.window(cx, ids!(dropdown_window));
        if let Some(change) = self.panel_drop.handle_event(cx, event, &window, PANEL_DROPDOWN_H) {
            self.drop_panel_shown(cx, change == DropdownChange::Opened);
        }
    }

    /// The menu-bar item's helper: the master's newest state, the items chosen in its menu, its
    /// dropdown and the panel's window.
    fn handle_helper_event(&mut self, cx: &mut Cx, event: &Event) {
        let Some(host) = &self.item_host else { return };
        let open = match event {
            Event::Signal => host.take(TRAY).is_some_and(|(icon, open)| {
                cx.set_tray(icon);
                open
            }),
            Event::TrayMenu(e) if e.tray == TRAY => {
                host.say(menu_item::Answer::Item(e.item));
                e.item == PANEL
            }
            _ => false,
        };
        if open {
            self.open_in_window(cx);
        }
        self.handle_panel_dropdown(cx, event);
        self.panel.handle_event(cx, &self.ui, event, true);
        self.match_event(cx, event);
        self.ui.handle_event(cx, event, &mut Scope::empty());
        self.panel.after_event(event);
        let Some(host) = &self.item_host else { return };
        for said in self.panel.said() {
            host.say(match said {
                Said::Opened => menu_item::Answer::Panel(true),
                Said::Closed => menu_item::Answer::Panel(false),
                Said::Ready => menu_item::Answer::Ready,
            });
        }
    }
}

impl MatchEvent for App {
    fn handle_startup(&mut self, cx: &mut Cx) {
        self.panel_drop.max = PANEL_DROPDOWN_MAX;
        // the master's menu-bar item's helper: the item, its dropdown and the panel's window,
        // nothing of the master; the panel shows again if it showed (the helper this one replaces
        // goes once it does)
        if !cfg!(makepad_os) && std::env::args().any(|a| a == menu_item::FLAG) {
            let host = match menu_item::Host::start() {
                Ok(host) => host,
                Err(e) => {
                    log_line(&format!("devhub: menu-bar item: {e}; this helper ends"));
                    std::process::exit(0);
                }
            };
            cx.show_in_dock(false);
            self.panel = PanelWindow::new(Some(panel_window::kept()));
            if !self.panel.restore(cx, &self.ui) {
                host.say(menu_item::Answer::Ready);
            }
            self.item_host = Some(host);
            return;
        }
        if let Some(alone) = Alone::from_env(std::env::var_os("MAKEPAD_DEVHUB_PANEL").as_deref(), cfg!(makepad_os)) {
            self.panel_only = Some(alone);
            match alone {
                Alone::Window => self.panel.open(cx, &self.ui),
                // the dropdown's card with no tray: where the window system puts it
                Alone::Card => {
                    let window = self.ui.window(cx, ids!(dropdown_window));
                    self.panel_drop.open(cx, &window, PANEL_DROPDOWN_H);
                    self.drop_panel_shown(cx, true);
                }
            }
            return;
        }
        match start_core() {
            Ok(core) => self.core = core,
            Err(e) => {
                // with an error code: its start wrapper (a Windows box's logon task) waits longer
                // before each next try, and says why
                log_line(&format!("devhub: {e}"));
                std::process::exit(2);
            }
        }
        if self.core.is_none() {
            cx.quit();
            return;
        }
        if matches!(self.core, Some(Core::Node(_))) {
            // what stops this node by pid (a Windows logon task's hub, a test by hand)
            let _ = std::fs::write(proto::home().join("node.pid"), format!("{}\n", std::process::id()));
        }
        self.login = installed::login();
        // the master's menu-bar item is its helper's on the Mac: an exec'd process gets none
        if matches!(self.core, Some(Core::Master(_))) {
            self.item_link = menu_item::ItemLink::start();
            if self.item_link.is_none() {
                self.panel = PanelWindow::new(Some(panel_window::kept()));
            }
        }
        self.ai_port = AiServicePort::open(cx, ai::manifest());
        self.timer = cx.start_interval(0.5);
        if cx.desktop_has_tray_dropdown() {
            cx.show_in_dock(false);
        }
        let open = std::env::var_os("MAKEPAD_DEVHUB_OPEN").is_some_and(|v| v == "1");
        // `MAKEPAD_DEVHUB_OPEN=1`: the master's panel opens in its window at start (a terminal
        // master, a desktop without a tray, a frame grab); a node's task view opens below
        if open && matches!(self.core, Some(Core::Master(_))) {
            self.panel.open(cx, &self.ui);
        }
        self.refresh(cx);
        // a node's task view the same way, as its dropdown (a frame grab, a check by hand)
        if open && matches!(self.core, Some(Core::Node(_))) {
            let window = self.ui.window(cx, ids!(node_window));
            self.node_drop.open(cx, &window, 0.0);
            self.sync_live(cx);
            self.refresh(cx);
        }
    }

    fn handle_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        // the dropdown card's Open in window
        if actions.iter().filter_map(|a| a.as_widget_action()).any(|wa| matches!(wa.cast::<DevhubPanelAction>(), DevhubPanelAction::OpenInWindow)) {
            self.open_in_window(cx);
        }
        if self.panel_only.is_some() {
            return;
        }
        for action in actions {
            match action.as_widget_action().map(|wa| wa.cast::<TasksAction>()) {
                Some(TasksAction::Quit) => return self.quit_from_view(cx),
                Some(TasksAction::ToggleDev) => {
                    makepad_devhub::lease::exec::request_dev(!makepad_devhub::lease::exec::writes_allowed());
                    self.refresh(cx);
                }
                Some(a @ (TasksAction::ClearJit | TasksAction::ClearJitConfirmed(_) | TasksAction::ClearJitCancel)) => {
                    if let Some(Core::Node(n)) = &self.core {
                        node_clear_jit(n, a);
                    }
                    self.refresh(cx);
                }
                _ => {}
            }
        }
    }
}

impl AppMain for App {
    /// the master lives in the menu bar: no Dock icon until its panel window opens
    fn menu_bar_app() -> bool {
        !cfg!(makepad_os)
    }

    fn outlives_window_manager() -> bool {
        !cfg!(makepad_os)
    }

    fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        makepad_shell_kit::tray_app::script_mod(vm);
        crate::taskview::script_mod(vm);
        makepad_app_devhub_panel::script_mod(vm);
        self::script_mod(vm)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        makepad_shell_kit::tray_app::handle_appearance(cx, event);
        if self.item_host.is_some() {
            return self.handle_helper_event(cx, event);
        }
        if self.panel_only.is_some() {
            self.panel.handle_event(cx, &self.ui, event, false);
            self.match_event(cx, event);
            self.ui.handle_event(cx, event, &mut Scope::empty());
            return;
        }
        self.drain_ai_port(cx, event);
        match event {
            // SIGTERM to a node (the WM that replaces it, a service stop): its hub finishes the
            // lease start in flight and exits itself, refusing new ones
            Event::QuitRequested(e) if e.reason == QuitReason::Signal && matches!(self.core, Some(Core::Node(_))) => {
                if makepad_devhub::lease::exec::drain_and_exit() { e.handle(); }
            }
            // SIGTERM to the master (a stop by pid) exits with an error code: its login item
            // (`installed`: KeepAlive unless it exits cleanly) starts it again through the Dock
            // wrapper, which builds the tip first. Quit in its menu exits cleanly and stays quit.
            // 11-17: a master stopped by pid to take the tip quit cleanly and stayed down until a
            // hand `master start`.
            Event::QuitRequested(e) if e.reason == QuitReason::Signal && matches!(self.core, Some(Core::Master(_))) => {
                log_line(&format!("devhub: the master quits on a signal with exit code {SIGNALLED_EXIT}: its login item starts it again (Quit in its menu stays quit)"));
                std::process::exit(SIGNALLED_EXIT);
            }
            Event::Timer(t) if self.timer.is_timer(t).is_some() => self.refresh(cx),
            Event::Timer(t) if self.live_on && self.live_timer.is_timer(t).is_some() => self.ui.widget(cx, ids!(tasks)).redraw(cx),
            Event::TrayMenu(e) if e.tray == TRAY => {
                if self.tray_item(cx, e.item) {
                    return;
                }
            }
            Event::Signal => {
                // an ask to open the panel from outside the menu: the helper's next state carries
                // it, or the master opens its own
                let asked = PANEL_ASKED.load(Ordering::Relaxed);
                if asked > self.panel_asked {
                    self.panel_asked = asked;
                    match self.item_link {
                        Some(_) => self.refresh(cx),
                        None => self.open_in_window(cx),
                    }
                }
                let chosen = self.item_link.as_ref().map(|l| l.chosen()).unwrap_or_default();
                for item in chosen {
                    // (a choice in the helper's menu is seen in the log)
                    log_line(&format!("devhub: the menu-bar item: {} chosen", item_name(item)));
                    if self.tray_item(cx, item) {
                        return;
                    }
                }
            }
            _ => {}
        }
        // the master's own tray (no helper: not the Mac): its click drops the fleet panel down
        if matches!(self.core, Some(Core::Master(_))) && self.item_link.is_none() {
            self.handle_panel_dropdown(cx, event);
        }
        // a node's tray click toggles its task view; a click elsewhere or Esc closes it
        if matches!(self.core, Some(Core::Node(_))) {
            let window = self.ui.window(cx, ids!(node_window));
            let content = self.ui.widget(cx, ids!(tasks)).borrow::<DevhubTasks>().map_or(0.0, |v| v.content_h);
            if let Some(change) = self.node_drop.handle_event(cx, event, &window, content) {
                self.sync_live(cx);
                if change == DropdownChange::Opened {
                    self.refresh(cx);
                }
            }
        }
        let in_tray = self.in_tray(cx);
        self.panel.handle_event(cx, &self.ui, event, in_tray);
        self.match_event(cx, event);
        self.ui.handle_event(cx, event, &mut Scope::empty());
        for said in self.panel.said() {
            log_line(&format!("devhub: the panel: {said:?}"));
        }
        if let (Event::Draw(_), Some(Core::Node(_))) = (event, &self.core) {
            let window = self.ui.window(cx, ids!(node_window));
            let content = self.ui.widget(cx, ids!(tasks)).borrow::<DevhubTasks>().map_or(0.0, |v| v.content_h);
            self.node_drop.fit(cx, &window, content);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(menu: &[TrayMenuItem]) -> Vec<String> {
        menu.iter().map(|m| match m {
            TrayMenuItem::Item { label, .. } => label.clone(),
            TrayMenuItem::Line => "--".into(),
        }).collect()
    }

    /// The master's menu is short: one status line, Open in window first among its actions (no
    /// old "Open devhub", no wall of fleet lines), the dev switches, Open at login, Quit.
    #[test]
    fn the_masters_menu_is_one_status_line_then_its_actions() {
        let mut glance = Glance { fleet: true, unseen: 3, ..Glance::default() };
        glance.events = vec!["an event".into(); 8];
        let nodes = [("box1".to_string(), true), ("box2".to_string(), false)];
        let menu = tray_menu("master mac \u{b7} idle \u{b7} Nodes 2/2 up", Some(&glance), &nodes, Some(false), None);
        assert_eq!(
            labels(&menu),
            ["master mac \u{b7} idle \u{b7} Nodes 2/2 up", "--", "Open in window", "Pause landing", "Mark all read", "--", "Dev on box1", "Dev on box2", "--", "Open at login", "Quit devhub"]
        );
        let disabled = menu.iter().filter(|m| matches!(m, TrayMenuItem::Item { enabled: false, .. })).count();
        assert_eq!(disabled, 1, "the status line is the only line that is no action");
        assert!(matches!(&menu[2], TrayMenuItem::Item { id, enabled: true, .. } if *id == PANEL), "Open in window is the first action");
        assert!(matches!(&menu[6], TrayMenuItem::Item { id, checked: Some(true), .. } if *id == LiveId(DEV_BASE)));
        // all read, no nodes, not a bundle: nothing to say for them
        let quiet = tray_menu("master mac \u{b7} idle", Some(&Glance::default()), &[], None, None);
        assert_eq!(labels(&quiet), ["master mac \u{b7} idle", "--", "Open in window", "Pause landing", "--", "Quit devhub"]);
    }

    /// A node's menu is its status, its own dev switch and Quit (its click is its task view).
    #[test]
    fn a_nodes_menu_is_its_status_its_dev_switch_and_quit() {
        let menu = tray_menu("node box \u{b7} 2 Relax apps", None, &[], None, Some(true));
        assert_eq!(labels(&menu), ["node box \u{b7} 2 Relax apps", "--", "Dev: this machine takes work from the network", "Quit devhub"]);
        assert!(!menu.iter().any(|m| matches!(m, TrayMenuItem::Item { id, .. } if *id == PANEL)));
    }

    #[test]
    fn the_panel_alone_shows_in_its_window_or_as_the_card() {
        let from = |v: &str| Alone::from_env(Some(std::ffi::OsStr::new(v)), false);
        assert_eq!(from("1"), Some(Alone::Window));
        assert_eq!(from("card"), Some(Alone::Card));
        assert_eq!(from("0"), None);
        assert_eq!(Alone::from_env(None, false), None);
    }

    #[test]
    fn makepados_launches_only_the_panel_even_without_an_override() {
        assert_eq!(Alone::from_env(None, true), Some(Alone::Window));
        assert_eq!(Alone::from_env(Some(std::ffi::OsStr::new("0")), true), Some(Alone::Window));
        assert_eq!(Alone::from_env(Some(std::ffi::OsStr::new("card")), true), Some(Alone::Card));
    }
}
