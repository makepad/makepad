//! The macOS style's corner overlay and the Omarchy Waybar.
//!
//! The macOS desktop has no bar: its status icons and clock sit in a small inset
//! hanging from the screen's top right corner, over the windows ([`corner_layout`]).
//!
//! The Waybar module list and its order are `config/omarchy/shell.json`:
//! left `[menu, workspaces]`, center `[indicators, clock, keyboard-layout,
//! weather, system-update]` with `centerAnchor: omarchy.clock`, right
//! `[tray, agents, bluetooth, network, audio, monitor, power]`.
//!
//! Geometry from `Bar.qml` + `Ui/WidgetButton.qml` / `BarIconButton.qml`:
//! the strip is `Style.bar.sizeHorizontal` (26) tall and filled with
//! `Color.bar.background` at α 1.0 — no border, no separators; the left and
//! right clusters sit `space(8)` off their edge, modules inside a cluster
//! touch (`Row{spacing: 0}`) and pad themselves; the center anchor module
//! is centered on the SCREEN with the modules before it flush against its
//! left edge and the ones after flush against its right. Icon buttons are a
//! 27px slot around a 16px canvas, indicators a 21px status slot at
//! `caption` 10, the clock a label with 8.75px side margins, workspace
//! pills 20 wide with 1px between them, and the module whose panel is open
//! wears a 2px accent pill inset 2px from the bar's inner edge, 15 long.
//!
//! Mouse: a press on the menu button opens the menu, a press on a
//! workspace focuses it, a press on a tray/status module opens its panel,
//! and the wheel over audio steps the volume — the same
//! gestures as the original.

use makepad_widgets::*;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;

use crate::jit_cache::{JitBadge, JitTone};
use super::ui::{contains, rect, DrawShellFill, Ico, ShellDraw};
use super::{alpha, fade, ShellTokens};
use crate::spaces::ClientId;
use makepad_wm_api::os_settings::{MenuBarModule, MenuBarSettings};
use crate::DesktopStyle;
use super::ui::HAlign;

/// Every clickable thing in the bar, in `shell.json` id terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BarModule {
    Menu,
    ControlCenter,
    /// The theme button: opens the Theme dropdown.
    Style,
    Space(usize),
    /// `widgets/ActiveWindow.qml` — not in the stock `shell.json` center
    /// list, but our bar carries it right after the workspaces.
    ActiveWindow,
    Indicator(usize),
    Clock,
    KeyboardLayout,
    Weather,
    SystemUpdate,
    Tray(usize),
    /// The Relax JIT: a pill while it compiles (an app starting, the O3 pre-warm), the chip
    /// alone otherwise; its flyout follows the work (`shell/jit_panel.rs`).
    Jit,
    /// The thermometer: the temperature graphs (`shell/temps.rs`), shown where sensors report.
    Temps,
    /// The print queue: shown while a job waits or a printer needs someone.
    Printers,
    Bluetooth,
    Gamepad,
    Network,
    /// Someone is viewing this desktop over Desk Link: shown only then, never silent.
    DeskLink,
    Audio,
    Monitor,
    Power,
    /// The window's own controls, at the far right where Windows and most
    /// Linux desktops put them: the omarchy bar IS this window's caption,
    /// and a client-sized frame draws none of its own. macOS keeps its
    /// traffic lights on the left instead.
    WindowMin,
    WindowMax,
    WindowClose,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CellTarget {
    Desktop(usize),
    Fullscreen(ClientId),
}

/// One workspace pill.
#[derive(Clone, Debug)]
pub struct WorkspaceCell {
    pub target: CellTarget,
    pub fullscreen_title: Option<String>,
    pub label: String,
    pub occupied: bool,
    pub focused: bool,
}

/// One screen's share of the bar strip on a multi-screen desktop: the
/// screen's x range (desk coordinates, which the strip shares), what it
/// shows, and whether it is the active screen's (only that one wears the
/// focused workspace at full strength).
#[derive(Clone, Debug)]
pub struct BarSegment {
    pub x0: f64,
    pub x1: f64,
    pub data: BarData,
    pub active: bool,
    /// A span's window covers this screen: its segment is not drawn and
    /// takes no input (the window's own top edge shows through).
    pub hidden: bool,
}

/// Where the bar sits, from whether it is cut into per-screen segments,
/// whether it is shown at all, and its height.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BarPlacement {
    /// The strip above the desk: a spacer of the bar's height pushes the
    /// desk down (one screen, a mobile style, nested, the gallery).
    /// `None`: the desk starts at the window's top edge.
    pub strip: Option<f64>,
    /// What every screen not covered by a span reserves at its top for
    /// the bar floating over it (`ScreenSet::bar_top`).
    pub reserved_top: f64,
    /// The height the bar draws in, 0 while it is hidden.
    pub height: f64,
}

/// One segment (or none) keeps the bar a strip above the desk, as it
/// always was; per-screen segments float it over the top of the scene,
/// where each screen reserves its height and a span can cover it. A
/// hidden bar takes nothing either way, and neither does the macOS corner
/// overlay, which lies over the windows.
pub fn bar_placement(style: DesktopStyle, segmented: bool, visible: bool, chrome: f64) -> BarPlacement {
    let height = if !visible || !(style.has_top_bar() || style.mobile()) {
        0.0
    } else if style == DesktopStyle::Macos {
        CORNER_HEIGHT
    } else {
        chrome.max(26.0)
    };
    let strip = height > 0.0 && style != DesktopStyle::Macos;
    BarPlacement {
        strip: (strip && !segmented).then_some(height),
        reserved_top: if strip && segmented { height } else { 0.0 },
        height,
    }
}

/// The segments drawn across the strip `r`, as (segment index, rect):
/// every one of `segment_rects`, minus the hidden ones. No segment, or
/// one, is the whole strip and never hidden (one screen's fullscreen
/// hides the whole bar instead).
pub fn drawn_segments(r: Rect, segments: &[BarSegment]) -> Vec<(usize, Rect)> {
    let spans: Vec<(f64, f64)> = segments.iter().map(|s| (s.x0, s.x1)).collect();
    let rects = segment_rects(r, &spans);
    let one = rects.len() <= 1;
    rects
        .into_iter()
        .enumerate()
        .filter(|(i, _)| one || !segments[*i].hidden)
        .collect()
}

/// One display's space cluster: every space in order, the shown one as a dot
/// (even when empty), the others by number ("F" for a fullscreen space); the
/// second Vec is the space index each cell stands for, what a click on it
/// maps to.
pub fn workspace_cells(
    layout: &crate::layout::WmLayout,
    fullscreen_title: impl Fn(ClientId) -> Option<String>,
) -> (Vec<WorkspaceCell>, Vec<usize>) {
    let mut cells = Vec::new();
    let mut shown = Vec::new();
    for (i, sp) in layout.spaces.items().iter().enumerate() {
        shown.push(i);
        let (target, label, title) = match sp.fullscreen_client() {
            Some(client) => (CellTarget::Fullscreen(client), "F".into(), fullscreen_title(client)),
            None => {
                let n = layout.spaces.desktop_number(i).expect("desktop has a number");
                (CellTarget::Desktop(n), n.to_string(), None)
            }
        };
        cells.push(WorkspaceCell {
            target,
            fullscreen_title: title,
            label,
            occupied: !layout.clients_on(sp.slot).is_empty(),
            focused: i == layout.spaces.cur(),
        });
    }
    (cells, shown)
}

/// A bar indicator (`plugins/bar/indicators/`): one glyph with an active
/// and an inactive reading. Inactive ones are hidden until the pointer is
/// over the indicator block, then shown at α .45.
#[derive(Clone, Debug)]
pub struct Indicator {
    pub icon: Ico,
    pub active_icon: Ico,
    pub active: bool,
    pub tooltip: &'static str,
}

/// What the bar shows. The WM fills it from real state; the gallery fills
/// it with fixtures. Nothing in here is sampled by the widget itself.
#[derive(Clone, Debug, Default)]
pub struct BarData {
    pub screen: Option<String>,
    pub workspaces: Vec<WorkspaceCell>,
    pub indicators: Vec<Indicator>,
    /// The focused window's title (`ActiveWindow.qml`).
    pub active_window: Option<String>,
    /// Already formatted — `dddd HH:mm`, or the alt `d MMMM 'W'ww yyyy`.
    pub clock: String,
    pub keyboard_layout: Option<String>,
    pub weather: Option<String>,
    pub system_update: bool,
    /// The apps' tray icons (`ChildRelay::SetTray`, `crate::trays`), in the order they came.
    pub tray: Vec<BarTray>,
    /// The print queue's jobs and trouble.
    pub printing: PrintBadge,
    /// The thermometer's reading; `None` where no sensor reports (no item).
    pub temps: Option<super::temps::Badge>,
    /// `None` renders the module in its "unavailable" reading: the icon at
    /// α .45, which is what an omarchy indicator does when its service is
    /// not there.
    pub bluetooth: Option<bool>,
    pub network: Option<bool>,
    pub volume: Option<u32>,
    pub muted: bool,
    pub battery: Option<Battery>,
    /// The module whose panel is open — it wears the accent pill.
    pub open_panel: Option<BarModule>,
    /// The window is maximized: the middle control shows "restore".
    pub maximized: bool,
    /// Desk Link viewers right now (`name`, address); the bar shows its item while any is
    /// connected.
    pub desk_link: Vec<(String, String)>,
    /// What the menu bar and the taskbar show; Omarchy's bar shows all.
    pub menu_bar: MenuBarSettings,
    /// What the JIT is doing; `None` where there is none to ask.
    pub jit: Option<JitBadge>,
    /// Game controllers connected.
    pub gamepads: usize,
    /// Which of `tray` are the node services' own, and as which module.
    pub service_trays: Vec<(TrayId, MenuBarModule)>,
    /// The desktop's voice has the mic open. Its orange dot is no module:
    /// no setting hides it.
    pub mic_live: bool,
}

/// What the print queue's item shows (`crate::print_host`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrintBadge {
    /// Jobs queued or printing.
    pub jobs: usize,
    /// A jam, empty tray or failed job, in words.
    pub fault: Option<String>,
}

impl PrintBadge {
    pub fn active(&self) -> bool {
        self.jobs > 0 || self.fault.is_some()
    }

    fn tooltip(&self) -> String {
        match (&self.fault, self.jobs) {
            (Some(fault), _) => fault.clone(),
            (None, 0) => "Printers".into(),
            (None, 1) => "Printing 1 job".into(),
            (None, n) => format!("Printing {n} jobs"),
        }
    }
}

/// A printer drawn from rects in a `size` square centred in `cell` (the
/// shell's icon set has none): paper in, the body, the sheet coming out, and
/// a dot when there are jobs (blue) or trouble (orange).
pub(crate) fn printer_glyph(cx: &mut Cx2d, d: &mut ShellDraw, badge: &PrintBadge, cell: Rect, size: f64, color: Vec4f) {
    let at = centered(cell, size, size);
    let u = size / 16.0;
    let part = |x: f64, y: f64, w: f64, h: f64| rect(at.pos.x + x * u, at.pos.y + y * u, w * u, h * u);
    let line = 1.3;
    // the sheet going in
    d.solid(cx, part(4.0, 1.5, 8.0, line), color);
    d.solid(cx, part(4.0, 1.5, line, 3.5), color);
    d.solid(cx, part(12.0 - line, 1.5, line, 3.5), color);
    // the body, open at the bottom for the sheet coming out
    d.rounded(cx, part(1.5, 5.0, 13.0, 4.0), color, (1.2 * u) as f32);
    d.solid(cx, part(1.5, 8.0, 2.5, 4.0), color);
    d.solid(cx, part(12.0, 8.0, 2.5, 4.0), color);
    d.solid(cx, part(4.5, 10.0, line, 4.5), color);
    d.solid(cx, part(11.5 - line, 10.0, line, 4.5), color);
    d.solid(cx, part(4.5, 14.5 - line, 7.0, line), color);
    if badge.active() {
        let dot = if badge.fault.is_some() { super::rgb(255, 149, 0) } else { super::rgb(10, 132, 255) };
        d.rounded(cx, part(10.0, 0.0, 6.0, 6.0), dot, (3.0 * u) as f32);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrayId {
    App { client: u64, tray: u64 },
    Off(u8),
}

/// One app's tray icon in the bar: its glyph (an alpha texture the bar tints with its text
/// colour) and its tooltip.
#[derive(Clone, Debug)]
pub struct BarTray {
    pub id: TrayId,
    pub glyph: Option<Texture>,
    pub tooltip: String,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Battery {
    pub percent: u32,
    pub charging: bool,
}

impl BarData {
    /// The fixture the gallery (and `plugins/dev-gallery`) draws with.
    pub fn fixture() -> Self {
        Self {
            screen: None,
            workspaces: vec![
                WorkspaceCell {
                    target: CellTarget::Desktop(1),
                    fullscreen_title: None,
                    label: "1".into(),
                    occupied: true,
                    focused: true,
                },
                WorkspaceCell {
                    target: CellTarget::Desktop(2),
                    fullscreen_title: None,
                    label: "2".into(),
                    occupied: true,
                    focused: false,
                },
                WorkspaceCell {
                    target: CellTarget::Desktop(3),
                    fullscreen_title: None,
                    label: "3".into(),
                    occupied: false,
                    focused: false,
                },
                WorkspaceCell {
                    target: CellTarget::Desktop(4),
                    fullscreen_title: None,
                    label: "4".into(),
                    occupied: false,
                    focused: false,
                },
                WorkspaceCell {
                    target: CellTarget::Desktop(5),
                    fullscreen_title: None,
                    label: "5".into(),
                    occupied: false,
                    focused: false,
                },
            ],
            indicators: default_indicators(),
            active_window: Some("terminal — ~/makepad".into()),
            clock: "Thursday 21:34".into(),
            keyboard_layout: Some("en".into()),
            weather: None,
            system_update: false,
            tray: vec![],
            temps: Some(super::temps::Badge { heat: super::temps::Heat::Normal, level: 0.45, tooltip: "CPU 58\u{b0}C \u{b7} GPU 44\u{b0}C".into() }),
            bluetooth: Some(true),
            network: Some(true),
            volume: Some(62),
            muted: false,
            battery: Some(Battery {
                percent: 87,
                charging: true,
            }),
            open_panel: None,
            maximized: false,
            desk_link: vec![],
            menu_bar: Default::default(),
            mic_live: false,
            jit: None,
            gamepads: 0,
            printing: Default::default(),
            service_trays: Vec::new(),
        }
    }
}

/// `defaultIndicatorEntries` — Dictation, ScreenRecording, Reminder,
/// NightLight, Dnd, StayAwake — with the ones we can actually mean.
pub fn default_indicators() -> Vec<Indicator> {
    vec![
        Indicator {
            icon: Ico::Record,
            active_icon: Ico::Record,
            active: false,
            tooltip: "Screen Recording",
        },
        Indicator {
            icon: Ico::Moon,
            active_icon: Ico::Moon,
            active: false,
            tooltip: "Night Light",
        },
        Indicator {
            icon: Ico::Bell,
            active_icon: Ico::BellOff,
            active: false,
            tooltip: "Silence Notifications",
        },
    ]
}

/// The volume glyph ladder: muted, then ≤33 / ≤66 / above.
pub fn volume_icon(level: Option<u32>, muted: bool) -> Ico {
    match level {
        _ if muted => Ico::Volume0,
        None => Ico::Volume0,
        Some(0) => Ico::Volume0,
        Some(v) if v <= 33 => Ico::Volume1,
        Some(v) if v <= 66 => Ico::Volume2,
        Some(_) => Ico::Volume3,
    }
}

// ======================================================================
// Cheap real data (macOS)
// ======================================================================

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (cmd, args);
        None
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut command = std::process::Command::new(cmd);
        crate::host::no_console_window(&mut command);
        makepad_app_registry::child_env::scrub(&mut command);
        let out = command.args(args).output().ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8(out.stdout).ok()
    }
}

/// The wall clock in local time, read in-process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i64,
    /// 1–12.
    pub month: u32,
    /// 1–31.
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    /// 0 = Monday.
    pub weekday: u32,
}

/// Now, in the local time zone, from the shared host clock
/// (`localtime_r` on Unix, `SystemTimeToTzSpecificLocalTime` on Windows).
/// The sampler used to run `date` twice a second; on the phone each
/// fork+exec of a process with the WM's address space cost about 5% of a
/// core and showed up in every swipe profile as `execve`.
pub fn local_now() -> Option<LocalTime> {
    Some(makepad_civil_time::local(makepad_civil_time::now_secs())?.into())
}

impl From<makepad_civil_time::LocalDateTime> for LocalTime {
    fn from(now: makepad_civil_time::LocalDateTime) -> Self {
        LocalTime {
            year: now.year as i64,
            month: now.month,
            day: now.day,
            hour: now.hour,
            minute: now.minute,
            weekday: now.weekday(),
        }
    }
}

/// English full weekday names, Monday first — `date`'s `%A`.
const WEEKDAY_FULL: [&str; 7] =
    ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

/// `%A %H:%M` — omarchy's `dddd HH:mm`; `alt` is `%-d %B W%V %Y`.
pub fn sample_clock(alt: bool) -> String {
    local_now().map(|now| clock_text(&now, alt)).unwrap_or_default()
}

pub fn clock_text(now: &LocalTime, alt: bool) -> String {
    if alt {
        format!(
            "{} {} W{:02} {}",
            now.day,
            super::panels::MONTH_NAMES[(now.month - 1) as usize],
            super::panels::iso_week(now.year, now.month, now.day),
            now.year
        )
    } else {
        format!("{} {:02}:{:02}", WEEKDAY_FULL[now.weekday as usize], now.hour, now.minute)
    }
}

/// Everything the bar reads from the OS, gathered OFF the main thread.
///
/// Every sampler below is a `fork+exec+wait` (`osascript`, `date`, `pmset`,
/// `route`, `defaults`) that can take hundreds of milliseconds under load.
/// Running them on the main thread's 1s status timer blocked the whole
/// event loop ~0.5s every second — which starved the 8ms Ticks that drive
/// every hosted tile, freezing all child apps in visible hiccups (the
/// "0.5s of nothing while dragging" report; a `sample` showed 614/1646
/// main-thread samples inside update_status, 326 in sample_volume).
#[derive(Clone, Default)]
pub struct SampledStatus {
    pub volume: Option<u32>,
    pub muted: bool,
    pub clock: String,
    pub clock_alt: String,
    pub battery: Option<Battery>,
    pub network: Option<bool>,
    pub bluetooth: Option<bool>,
}

/// Spawn the lifetime sampler worker: refreshes the cheap facts every second
/// and the slow ones every fifth round, then sends an immutable snapshot to
/// the UI. Dropping the receiver ends the worker.
pub fn start_status_sampler(
    spawner: &makepad_widgets::makepad_platform::thread::ThreadSpawner,
) -> Result<
    (
        std::sync::mpsc::Receiver<SampledStatus>,
        makepad_widgets::makepad_platform::thread::TaskHandle<()>,
    ),
    makepad_widgets::makepad_platform::thread::SpawnError,
> {
    use makepad_widgets::makepad_platform::thread::{CancellationToken, ThreadOptions};
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = spawner.spawn_worker(
        ThreadOptions {
            name: Some("wm-status".into()),
            ..Default::default()
        },
        move || {
            let mut round: u32 = 0;
            let mut status = SampledStatus::default();
            let wait = CancellationToken::new();
            loop {
                let (volume, muted) = sample_volume();
                status.volume = volume;
                status.muted = muted;
                // The clock is not sampled here: `localtime_r` reads the
                // process environment, which the UI thread writes (child
                // env, MAKEPAD_WM_ROOT); the UI thread formats it itself.
                if round % 5 == 0 {
                    status.battery = sample_battery();
                    status.network = sample_network();
                    status.bluetooth = sample_bluetooth();
                }
                // No UI signal: the WM's second tick takes the newest
                // sample (`update_status`); waking it for each one woke an
                // idle desktop once a second for nothing.
                if tx.send(status.clone()).is_err() {
                    break;
                }
                round = round.wrapping_add(1);
                let _ = wait.wait_until(makepad_widgets::Cx::monotonic_now() + 1.0);
            }
        },
    )?;
    Ok((rx, worker))
}

/// Output volume and mute, from the shared system mixer.
pub fn sample_volume() -> (Option<u32>, bool) {
    #[cfg(target_os = "macos")]
    {
        let level = run(
            "osascript",
            &["-e", "output volume of (get volume settings)"],
        )
        .and_then(|s| s.trim().parse::<u32>().ok());
        let muted = run("osascript", &["-e", "output muted of (get volume settings)"])
            .map(|s| s.trim() == "true")
            .unwrap_or(false);
        (level, muted)
    }
    #[cfg(not(target_os = "macos"))]
    {
        (None, false)
    }
}

/// `pmset -g batt` — percent plus whether it is charging.
pub fn sample_battery() -> Option<Battery> {
    #[cfg(target_os = "macos")]
    {
        let out = run("pmset", &["-g", "batt"])?;
        let percent = out
            .split('\t')
            .nth(1)
            .or_else(|| out.split(';').next())
            .and_then(|s| s.split('%').next())
            .and_then(|s| s.rsplit(|c: char| !c.is_ascii_digit()).next())
            .and_then(|s| s.parse::<u32>().ok())?;
        let charging = out.contains("AC Power") || out.contains("charging");
        Some(Battery { percent, charging })
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Whether we have a default route with an address on it.
pub fn sample_network() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        let iface = run("route", &["-n", "get", "default"])?;
        let dev = iface
            .lines()
            .find_map(|l| l.trim().strip_prefix("interface: "))
            .map(|s| s.trim().to_string())?;
        Some(run("ipconfig", &["getifaddr", &dev]).map(|s| !s.trim().is_empty()) == Some(true))
    }
    #[cfg(target_os = "linux")]
    {
        // A default route in the kernel's table, read straight from procfs:
        // no process, no daemon. Wired or wireless alike — the Wi-Fi
        // dropdown says which.
        let table = std::fs::read_to_string("/proc/net/route").ok()?;
        Some(table.lines().skip(1).any(|line| {
            let mut fields = line.split_whitespace();
            fields.next().is_some() && fields.next() == Some("00000000")
        }))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// The bluetooth controller's power state — the one bluetooth fact that is
/// cheap to read here (no device list, so the panel says so).
pub fn sample_bluetooth() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        let out = run(
            "defaults",
            &[
                "read",
                "/Library/Preferences/com.apple.Bluetooth",
                "ControllerPowerState",
            ],
        )?;
        Some(out.trim() == "1")
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

// ======================================================================
// The surface
// ======================================================================

/// `Bar.qml`: the clusters sit `space(8)` off their edge.
const EDGE_MARGIN: f64 = 8.0;
/// `WidgetButton.horizontalMargin` for the menu button.
const MENU_MARGIN: f64 = 7.5;
/// `WidgetButton.horizontalMargin` for the clock.
const CLOCK_MARGIN: f64 = 8.75;
/// `Workspaces.qml`: `Style.space(20)` per pill, 1px column spacing, and
/// `space(1.5)` of trailing gap after the grid.
const WS_WIDTH: f64 = 20.0;
const WS_SPACING: f64 = 1.0;
const WS_TRAILING: f64 = 1.5;
/// The open-panel pill: 2px thick, inset 2px, `max(10, round(slot*0.55))`.
const PANEL_PILL_THICKNESS: f64 = 2.0;
const PANEL_PILL_INSET: f64 = 2.0;
/// `ActiveWindow.qml`: the title never grows past 280px.
const ACTIVE_WINDOW_MAX: f64 = 280.0;
/// `Ui/Button.qml` tooltip `delay` — 400ms of hover before it shows.
const TOOLTIP_DELAY: f64 = 0.4;
/// The window controls: three slots of this width at the bar's far right,
/// the usual caption-button proportion (wider than an icon slot, so a
/// close is an easy target), a gap before the status modules.
const WINDOW_CONTROL_WIDTH: f64 = 36.0;
const WINDOW_CONTROL_GAP: f64 = 6.0;

/// The segment and module whose recorded hit rect holds `p` — what the
/// WM's drag query asks (`shell_bar_claims`): a claimed point is a button,
/// not a drag.
pub fn hit_at_in(hits: &[(usize, BarModule, Rect)], p: Vec2d) -> Option<(usize, BarModule)> {
    hits.iter().find(|(_, _, r)| contains(*r, p)).map(|(s, m, _)| (*s, *m))
}

/// A bar module with a flyout was pressed in segment `seg` while
/// `same_open` (its own flyout is already up) in segment `open_seg`: true
/// when the press should move that flyout to `seg` rather than toggle it
/// closed (the same module on another screen's segment).
pub fn flyout_press_moves(same_open: bool, open_seg: usize, seg: usize) -> bool {
    same_open && seg != open_seg
}

/// Each segment's rect across the strip `r`, from the screens' x ranges
/// (`spans`, left to right): the first starts at the strip's left edge
/// (the AI pane may clip the leftmost screen, never the bar), each ends
/// where the next begins, and the last ends at the strip's right edge.
/// No segment, or one, is the whole strip — today's bar.
pub fn segment_rects(r: Rect, spans: &[(f64, f64)]) -> Vec<Rect> {
    if spans.len() <= 1 {
        return vec![r];
    }
    let left = r.pos.x;
    let right = r.pos.x + r.size.x;
    let mut starts: Vec<f64> = Vec::with_capacity(spans.len());
    for (i, (x0, _)) in spans.iter().enumerate() {
        let prev = starts.last().copied().unwrap_or(left);
        starts.push(if i == 0 { left } else { x0.clamp(prev, right) });
    }
    (0..spans.len())
        .map(|i| {
            let x1 = starts.get(i + 1).copied().unwrap_or(right);
            rect(starts[i], r.pos.y, x1 - starts[i], r.size.y)
        })
        .collect()
}

/// Waybar launcher and workspace hit rects, followed by the title's start.
pub fn left_cluster(
    seg: usize,
    r: Rect,
    pad_left: f64,
    canvas: f64,
    workspaces: usize,
    launcher: bool,
) -> (Vec<(usize, BarModule, Rect)>, f64) {
    let mut hits = Vec::with_capacity(workspaces + 1);
    let mut x = r.pos.x + pad_left.max(EDGE_MARGIN);
    if !launcher {
        return (hits, x);
    }
    let menu_w = (canvas + MENU_MARGIN * 2.0).max(12.0);
    hits.push((seg, BarModule::Menu, rect(x, r.pos.y, menu_w, r.size.y)));
    x += menu_w;
    for i in 0..workspaces {
        hits.push((seg, BarModule::Space(i), rect(x, r.pos.y, WS_WIDTH, r.size.y)));
        x += WS_WIDTH + WS_SPACING;
    }
    (hits, x + WS_TRAILING)
}

/// Whether this platform draws its window controls in the bar: every
/// platform but macOS, whose traffic lights sit natively on the left.
pub const fn window_controls_default() -> bool {
    !cfg!(target_os = "macos")
}

/// Where the right side of the bar starts, given the strip's right edge:
/// the x the window controls occupy from (`None` without them) and the x
/// the status modules are laid out leftwards from. Pure, so the layout is
/// tested without a window.
pub fn right_cluster_layout(bar_right: f64, controls: bool) -> (Option<f64>, f64) {
    let edge = bar_right - EDGE_MARGIN;
    if !controls {
        return (None, edge);
    }
    let controls_left = edge - 3.0 * WINDOW_CONTROL_WIDTH;
    (Some(controls_left), controls_left - WINDOW_CONTROL_GAP)
}

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    set_type_default() do #(DrawCorner::script_shader(vm)) {
        ..mod.draw.DrawQuad
        color: #1c1c20
        rim: #ffffff
        shade: 0.3
        pixel: fn() {
            // the overlay's left tip and height within the quad (CORNER_SHADOW, CORNER_WING,
            // CORNER_HEIGHT)
            let p = self.pos * self.rect_size - vec2(14.0, 0.0)
            let t = clamp(p.x / 30.0, 0.0, 1.0)
            let depth = 28.0 * t * t * (3.0 - 2.0 * t)
            let slope = 28.0 * 6.0 * t * (1.0 - t) / 30.0
            // the distance to the curve, negative inside
            let d = (p.y - depth) / sqrt(1.0 + slope * slope)
            let px = 1.0 / max(self.draw_pass.dpi_factor, 0.5)
            let inside = clamp(0.5 - d / px, 0.0, 1.0)
            // the hairline and the shadow fade in from the tip, where the overlay has no depth
            let body = clamp(depth / 6.0, 0.0, 1.0)
            let line = clamp(0.5 + (d + 1.0) / px, 0.0, 1.0) * inside * body
            let away = clamp(1.0 - max(d, 0.0) / 14.0, 0.0, 1.0)
            let shadow = self.shade * away * away * away * body * (1.0 - inside)
            let fill = Pal.premul(self.color) * inside
            let edge = Pal.premul(self.rim) * line
            return fill * (1.0 - edge.a) + edge + vec4(0.0, 0.0, 0.0, shadow)
        }
    }

    mod.widgets.ShellBarBase = #(ShellBar::register_widget(vm))
    mod.widgets.ShellBar = set_type_default() do mod.widgets.ShellBarBase {
        width: Fill
        height: 26
        clip_y: false
        align: Align{y: 0.5}
        draw_bg +: {}
        d +: {}
        corner +: {}
        switches +: {}
    }
}

/// The corner overlay's height.
pub const CORNER_HEIGHT: f64 = 28.0;
/// The width of its sloped left side.
const CORNER_WING: f64 = 30.0;
/// How far the first item reaches into the slope, where it is already deep enough.
const CORNER_TUCK: f64 = 8.0;
/// An icon's slot, and the clock's margins (the right one runs to the screen's edge).
const CORNER_SLOT: f64 = 27.0;
const CORNER_CLOCK: (f64, f64) = (7.0, 12.0);
/// How far the overlay's shadow reaches.
const CORNER_SHADOW: f64 = 14.0;

/// How deep the overlay hangs `x` points from its left tip: the slope leaves the screen's top
/// edge and runs into the flat bottom without a corner. The shader draws the same curve.
fn corner_depth(x: f64) -> f64 {
    let t = (x / CORNER_WING).clamp(0.0, 1.0);
    CORNER_HEIGHT * t * t * (3.0 - 2.0 * t)
}

/// `p` is on the overlay drawn in `r`, its slope included; beside or under it, the window
/// below has the pointer.
pub fn corner_contains(r: Rect, p: Vec2d) -> bool {
    contains(r, p) && p.y - r.pos.y <= corner_depth(p.x - r.pos.x)
}

/// The overlay in the top right corner of `screen` around items `widths` wide, left to right,
/// and each item's cell. The first `kept` items always have theirs; where the screen is too
/// narrow for all, the first of the others get none.
pub fn corner_layout(screen: Rect, widths: &[f64], kept: usize) -> (Rect, Vec<Option<Rect>>) {
    let lead = CORNER_WING - CORNER_TUCK;
    let end = screen.pos.x + screen.size.x;
    let reserved = lead + widths[..kept].iter().sum::<f64>();
    let mut left = end;
    let mut cells = vec![None; widths.len()];
    let mut full = false;
    for (i, width) in widths.iter().enumerate().rev() {
        full |= i >= kept && left - width - reserved < screen.pos.x;
        if full && i >= kept { continue; }
        left -= width;
        cells[i] = Some(rect(left, screen.pos.y, *width, CORNER_HEIGHT));
    }
    let left = (left - lead).max(screen.pos.x);
    (rect(left, screen.pos.y, end - left, CORNER_HEIGHT), cells)
}

/// What the overlay shows, left to right.
#[derive(Clone, Copy, PartialEq)]
enum CornerItem {
    Mic,
    Status(BarModule, Ico),
    Clock,
}

/// The corner overlay's surface: its fill, the hairline along its slope and bottom, and the
/// shadow under it, in one quad `CORNER_SHADOW` larger to the left and below.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawCorner {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    color: Vec4f,
    #[live]
    rim: Vec4f,
    /// The shadow's strength.
    #[live]
    shade: f32,
}

fn centered(cell: Rect, width: f64, height: f64) -> Rect {
    rect((cell.pos.x + (cell.size.x - width) * 0.5).floor(),
        (cell.pos.y + (cell.size.y - height) * 0.5).floor(), width, height)
}

fn menu_clock(clock: &str) -> String {
    if let Some((day, time)) = clock.split_once(' ') {
        if time.contains(':') { return format!("{:.3} {time}", day); }
    }
    clock.to_string()
}

impl BarData {
    /// Whether the menu bar or taskbar of `style` shows `module` now: the
    /// settings' word, given what the module has to say. A service that is
    /// off has no slot there (the launcher starts it).
    pub(crate) fn shows(&self, module: BarModule, style: DesktopStyle) -> bool {
        use MenuBarModule as M;
        let (module, active) = match module {
            BarModule::DeskLink => (M::DeskLink, !self.desk_link.is_empty()),
            BarModule::Jit => match &self.jit {
                Some(badge) => (M::O3Prewarm, badge.worth_showing()),
                None => return false,
            },
            BarModule::Temps => (M::Temps, self.temps.as_ref().is_some_and(|t| t.heat != super::temps::Heat::Normal)),
            BarModule::Printers => (M::Printers, self.printing.active()),
            BarModule::Bluetooth => (M::Bluetooth, self.bluetooth == Some(true)),
            BarModule::Gamepad => (M::Gamepad, self.gamepads > 0),
            BarModule::Network => (M::Network, self.network == Some(true)),
            // the Windows trays always carry the volume, a menu bar only says it is muted
            BarModule::Audio => (M::Sound, style != DesktopStyle::Macos || self.muted),
            BarModule::Power => (M::Battery, true),
            BarModule::Tray(i) => {
                let Some(tray) = self.tray.get(i) else { return false };
                if matches!(tray.id, TrayId::Off(_)) { return false; }
                match self.service_trays.iter().find(|(id, _)| *id == tray.id) {
                    Some(&(_, module)) => (module, true),
                    None => return true,
                }
            }
            _ => return true,
        };
        self.menu_bar.is_visible(module, active)
    }

    /// The JIT's item as a pill, where it has words; else it takes an icon's slot.
    fn jit_pill(&self) -> Option<&JitBadge> {
        self.jit.as_ref().filter(|badge| badge.pill())
    }
}

/// The JIT pill's height and the size of its text.
const JIT_PILL: f64 = 18.0;
const JIT_TEXT: f64 = 11.0;

/// The room the JIT's pill takes in a bar, the same for every percentage.
fn jit_pill_width(cx: &mut Cx2d, d: &mut ShellDraw, badge: &JitBadge) -> f64 {
    (d.measure(cx, false, JIT_TEXT, &badge.widest()) + 32.0).ceil().min(160.0)
}

/// A chip and its label in a pill that fills as the work goes on: in the accent while the JIT
/// compiles, quiet while the work waits. It stands still between two percents: an animation here
/// would keep the desktop drawing, which holds the pre-warm back.
fn draw_jit_pill(cx: &mut Cx2d, d: &mut ShellDraw, badge: &JitBadge, cell: Rect, hot: bool, fg: Vec4f, accent: Vec4f) {
    let pill = centered(cell, (cell.size.x - 4.0).max(0.0), JIT_PILL);
    let radius = (JIT_PILL * 0.5) as f32;
    d.rounded(cx, pill, alpha(fg, if hot { 0.20 } else { 0.11 }), radius);
    let (fill, ink) = if badge.active() { (alpha(accent, 0.38), fg) } else { (alpha(fg, 0.14), alpha(fg, 0.72)) };
    let filled = match badge.percent {
        Some(percent) => percent as f64 / 100.0,
        None => if badge.active() { 1.0 } else { 0.0 },
    };
    if filled > 0.0 {
        let width = JIT_PILL + (pill.size.x - JIT_PILL).max(0.0) * filled;
        d.rounded(cx, rect(pill.pos.x, pill.pos.y, width, JIT_PILL), fill, radius);
    }
    d.icon_centered(cx, Ico::Cpu, rect(pill.pos.x + 5.0, pill.pos.y, 13.0, JIT_PILL), 12.0, ink);
    let text = rect(pill.pos.x + 20.0, pill.pos.y, (pill.size.x - 26.0).max(0.0), JIT_PILL);
    d.label_elided(cx, text, false, JIT_TEXT, ink, HAlign::Left, &badge.label());
}

/// The JIT's chip alone, where the item has no words or no room for them (the taskbars): in the
/// accent while it compiles, orange when the pre-warm stopped, dimmed where none answers.
pub(crate) fn jit_chip(cx: &mut Cx2d, d: &mut ShellDraw, badge: &JitBadge, cell: Rect, size: f64, color: Vec4f) {
    let color = match badge.tone {
        JitTone::Busy => super::rgb(10, 132, 255),
        JitTone::Failed => super::rgb(255, 149, 0),
        JitTone::Unavailable => fade(color, 0.45),
        JitTone::Paused | JitTone::Idle => color,
    };
    d.icon_centered(cx, Ico::Cpu, cell, size, color);
}

/// Status items common to the menu bar and the bottom taskbar. Tray indices
/// always address the host's tray list, including its offline service slots.
/// The width the mic dot takes in a bar.
pub(crate) const MIC_DOT_SLOT: f64 = 16.0;

/// The privacy dot: orange `#FF9500`, centred in `slot`, the same in every style.
pub(crate) fn mic_dot(cx: &mut Cx2d, d: &mut ShellDraw, slot: Rect) {
    d.rounded(cx, centered(slot, 8.0, 8.0), super::rgb(255, 149, 0), 4.0);
}

fn status_icons(data: &BarData, style: DesktopStyle) -> Vec<(BarModule, Ico)> {
    let mut icons = Vec::with_capacity(data.tray.len() + 8);
    icons.push((BarModule::DeskLink, Ico::Record));
    icons.extend((0..data.tray.len()).map(|i| (BarModule::Tray(i), Ico::Dot)));
    // first after the apps' trays: a pill that grows and shrinks moves the fewest icons there
    icons.push((BarModule::Jit, Ico::Cpu));
    if data.temps.is_some() { icons.push((BarModule::Temps, Ico::Thermometer)); }
    icons.push((BarModule::Printers, Ico::Dot));
    icons.push((BarModule::Bluetooth, if data.bluetooth == Some(true) { Ico::Bluetooth } else { Ico::BluetoothOff }));
    icons.push((BarModule::Gamepad, Ico::Gamepad));
    icons.push((BarModule::Network, if data.network == Some(false) { Ico::WifiOff } else { Ico::Wifi }));
    icons.push((BarModule::Audio, volume_icon(data.volume, data.muted)));
    if data.battery.is_some() { icons.push((BarModule::Power, Ico::Battery)); }
    // Display menu (Virtual / Physical output, resolution, scale, arrangement)
    icons.push((BarModule::Monitor, Ico::Monitor));
    if style == DesktopStyle::Macos {
        icons.push((BarModule::ControlCenter, Ico::Monitor));
    }
    icons.retain(|(module, _)| data.shows(*module, style));
    icons
}

fn status_icon(cx: &mut Cx2d, d: &mut ShellDraw, data: &BarData, module: BarModule, icon: Ico, cell: Rect, size: f64, color: Vec4f) {
    if let BarModule::Tray(i) = module {
        if let Some(glyph) = data.tray.get(i).and_then(|t| t.glyph.as_ref()) {
            d.glyph(cx, glyph, centered(cell, size, size), color);
            return;
        }
    }
    if module == BarModule::Printers {
        printer_glyph(cx, d, &data.printing, cell, size, color);
        return;
    }
    if let (BarModule::Jit, Some(badge)) = (module, data.jit.as_ref()) {
        jit_chip(cx, d, badge, cell, size, color);
        return;
    }
    d.icon_centered(cx, icon, cell, size, color);
}

impl BarData {
    /// The shelf reserves the trailing Show Desktop button and a leading Start.
    pub(crate) fn taskbar_cells(&self, style: DesktopStyle, shelf: Rect) -> impl Iterator<Item = (BarModule, Ico, Rect)> {
        let icons = status_icons(self, style);
        let available = (shelf.size.x - 26.0 - 86.0).max(0.0);
        let clock = 56.0f64.min(available * 0.5);
        let pitch = if style == DesktopStyle::Windows2000 { 22.0f64 } else { 30.0 };
        let slot = pitch.min((available - clock) / icons.len().max(1) as f64);
        let left = shelf.pos.x + shelf.size.x - 26.0 - clock - slot * icons.len() as f64;
        icons.into_iter().chain([(BarModule::Clock, Ico::Calendar)]).enumerate().map(move |(i, (module, icon))| {
            let width = if module == BarModule::Clock { clock } else { slot };
            (module, icon, rect(left + i as f64 * slot, shelf.pos.y, width, shelf.size.y))
        })
    }

    pub(crate) fn draw_taskbar_tray(&self, cx: &mut Cx2d, d: &mut ShellDraw, shelf: Rect,
        style: DesktopStyle, dark: bool, hover: Option<&crate::desktop::ShelfHit>, hits: &mut Vec<(Rect, crate::desktop::ShelfHit)>) -> f64 {
        use crate::desktop::ShelfHit;
        let classic = style == DesktopStyle::Windows2000;
        let ink = if classic { super::rgb(0, 0, 0) } else if dark { super::rgb(255, 255, 255) } else { super::rgb(26, 26, 26) };
        let mut left = shelf.size.x;
        for (module, icon, cell) in self.taskbar_cells(style, shelf) {
            left = left.min(cell.pos.x - shelf.pos.x);
            let hit = ShelfHit::Module(module);
            if hover == Some(&hit) || self.open_panel == Some(module) {
                d.rounded(cx, super::ui::inset(cell, 2.0), alpha(ink, 0.10), if classic { 0.0 } else { 4.0 });
            }
            if module == BarModule::Clock {
                let time = self.clock.split_whitespace().find(|s| s.contains(':')).unwrap_or(&self.clock);
                d.label_elided(cx, cell, false, 12.0, ink, HAlign::Center, time);
            } else {
                status_icon(cx, d, self, module, icon, cell, 16.0f64.min(cell.size.x), ink);
            }
            hits.push((cell, hit));
        }
        left
    }
}

/// The presses carry the segment they landed in (0 on a one-segment bar):
/// on a multi-screen desktop segment `i` is live screen `i`'s.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum ShellBarAction {
    /// A module was pressed (left button).
    Press(usize, BarModule),
    /// A module was right-pressed — the clock cycles its format, audio
    /// mutes, power toggles the percentage.
    RightPress(usize, BarModule),
    /// A module was middle-pressed (`ActiveWindow.qml`'s
    /// `Qt.MiddleButton` arm: only the active-window title answers to
    /// this, closing the focused client exactly like a right click does).
    MiddlePress(usize, BarModule),
    /// Wheel over a module: +1 / -1 notch.
    Wheel(BarModule, f64),
    #[default]
    None,
}

/// `MouseDown.button` -> the press action it raises. Middle is checked
/// before secondary — a mouse reporting both bits on the same event (some
/// drivers do, for a chorded click) still reads as the tertiary button,
/// matching `ActiveWindow.qml`'s own `Qt.MiddleButton` branch order.
use crate::scroll_gesture::Gesture as ScrollGesture;

fn mix_color(a: Vec4f, b: Vec4f, t: f32) -> Vec4f {
    let t = t.clamp(0.0, 1.0);
    vec4(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t, a.z + (b.z - a.z) * t, a.w + (b.w - a.w) * t)
}

pub(crate) fn press_action(seg: usize, module: BarModule, button: MouseButton) -> ShellBarAction {
    if button.contains(MouseButton::MIDDLE) {
        ShellBarAction::MiddlePress(seg, module)
    } else if button.contains(MouseButton::SECONDARY) {
        ShellBarAction::RightPress(seg, module)
    } else {
        ShellBarAction::Press(seg, module)
    }
}

#[derive(Clone, Hash)]
enum ScreenId {
    Connector(Rc<str>),
    Unnamed(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum PartTarget {
    Module(BarModule),
    Space(CellTarget),
    Tray(TrayId),
}

struct BarPart {
    key: u64,
    seg: usize,
    screen: ScreenId,
    module: BarModule,
    target: PartTarget,
    role: a11y_tree::Role,
    rect: Rect,
}

fn screen_data<'a>(data: &'a BarData, segments: &'a [BarSegment]) -> impl Iterator<Item = &'a BarData> + Clone {
    segments.is_empty().then_some(data).into_iter().chain(segments.iter().map(|s| &s.data))
}

fn connector_counts<'a>(datas: impl Iterator<Item = &'a BarData>) -> HashMap<&'a str, usize> {
    let mut counts = HashMap::new();
    for d in datas {
        *counts.entry(d.screen.as_deref().unwrap_or("")).or_default() += 1;
    }
    counts
}

fn has_unnamed<'a>(datas: impl Iterator<Item = &'a BarData>) -> bool {
    connector_counts(datas).into_iter().any(|(name, count)| name.is_empty() || count > 1)
}

/// Hits are in draw order. A module's label and glyph are recorded consecutively.
fn bar_parts(hits: &[(usize, BarModule, Rect)], datas: &[BarData]) -> Vec<BarPart> {
    use a11y_tree::Role;
    let counts = connector_counts(datas.iter());
    let screens: Vec<_> = datas.iter().enumerate().map(|(seg, data)| {
        let screen = match data.screen.as_deref() {
            Some(name) if !name.is_empty() && counts[name] == 1 => ScreenId::Connector(Rc::from(name)),
            _ => ScreenId::Unnamed(seg),
        };
        let mut prefix = DefaultHasher::new();
        screen.hash(&mut prefix);
        (screen, prefix)
    }).collect();
    let mut parts: Vec<BarPart> = Vec::with_capacity(hits.len());
    for &(seg, module, rect) in hits {
        if let Some(last) = parts.last_mut().filter(|p| p.seg == seg && p.module == module) {
            last.rect = last.rect.hull(rect);
            continue;
        }
        let data = &datas[seg];
        let target = match module {
            BarModule::Space(i) => PartTarget::Space(data.workspaces[i].target),
            BarModule::Tray(i) => PartTarget::Tray(data.tray[i].id),
            module => PartTarget::Module(module),
        };
        let role = match module {
            BarModule::Indicator(_) | BarModule::KeyboardLayout | BarModule::Weather | BarModule::SystemUpdate => Role::StaticText,
            _ => Role::Button,
        };
        let (screen, prefix) = &screens[seg];
        let mut key = prefix.clone();
        target.hash(&mut key);
        parts.push(BarPart { key: key.finish(), seg, screen: screen.clone(), module, target, role, rect });
    }
    parts
}

#[derive(Script, ScriptHook, Widget)]
pub struct ShellBar {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    #[live]
    draw_bg: DrawShellFill,
    #[live]
    d: ShellDraw,
    #[live]
    corner: DrawCorner,
    #[live]
    switches: DrawSvg,
    #[live]
    tokens: ShellTokens,
    #[rust]
    pub data: BarData,
    /// One per live screen on a multi-screen desktop, left to right; empty
    /// (or one) draws `data` across the whole strip, as always.
    #[rust]
    pub segments: Vec<BarSegment>,
    /// Content starts here, so the OS window buttons stay clear.
    #[rust]
    pub pad_left: f64,
    /// The whole strip, in every style: only the Waybar draws `draw_bg`.
    #[redraw]
    #[area]
    #[rust]
    area: Area,
    /// The rect the bar was last drawn into — the gallery drives these
    /// surfaces directly, without a turtle of their own.
    #[rust]
    screen: Rect,
    /// (segment, module, rect), recorded by the last draw.
    #[rust]
    hits: Vec<(usize, BarModule, Rect)>,
    #[rust]
    parts: Vec<BarPart>,
    /// The segment rects the last draw painted (hidden ones left out).
    #[rust]
    drawn: Vec<Rect>,
    #[rust]
    hover: Option<(usize, BarModule)>,
    #[rust]
    hover_time: f64,
    /// The hovered module was pressed: what it opens takes the tooltip's place.
    #[rust]
    hover_pressed: bool,
    #[rust]
    next_frame: NextFrame,
    #[rust]
    last_time: f64,
    /// The indicator block reveals its inactive glyphs while hovered (in
    /// the hovered segment only).
    #[rust]
    reveal_indicators: Option<usize>,
    #[rust]
    pub inert: bool,
    /// Draw the window's min/max/close at the far right
    /// ([`window_controls_default`]; the gallery turns it on to show them).
    #[rust]
    pub window_controls: bool,
    #[rust]
    style: DesktopStyle,
    /// The Waybar's left cluster, also used by the gallery.
    #[rust]
    pub launcher: bool,
    /// One wheel action per scroll gesture (touchpad flicks and momentum).
    #[rust]
    wheel: ScrollGesture,
    /// The last draw's dpi factor: what a device pixel is ([`Self::show`]).
    #[rust]
    dpi: f64,
    /// The thermometer column's drawn height in device pixels, held while readings stay near
    /// it ([`hold_column`]).
    #[rust]
    column: Option<f64>,
}

impl ShellBar {
    /// Forgets the hovered module, for when a modal surface took the pointer
    /// away without the bar seeing it leave.
    pub fn clear_hover(&mut self, cx: &mut Cx) {
        if self.hover.is_some() || self.reveal_indicators.is_some() {
            self.hover = None;
            self.reveal_indicators = None;
            self.hover_time = 0.0;
            self.redraw(cx);
        }
    }

    /// Workspace data the widget draws from, including hidden segments.
    pub(crate) fn shown(&self) -> Vec<(&BarData, bool, bool)> {
        if self.segments.is_empty() {
            vec![(&self.data, true, false)]
        } else {
            self.segments.iter().map(|s| (&s.data, s.active, s.hidden)).collect()
        }
    }

    /// What the WM shows in the bar (`refresh_bar`): true when that changes what the bar draws,
    /// and only then it redraws. A thermometer reading moves its column only past a device
    /// pixel, and a tooltip only a hover shows (the thermometer's, a tray's) shows only while
    /// hovered: each second's reading changed the bar's data and redrew an idle desktop once a
    /// second (11-07). The data goes in either way, for the next draw and the a11y names.
    pub fn show(&mut self, cx: &mut Cx, data: BarData, segments: Vec<BarSegment>, window_controls: bool, style: DesktopStyle) -> bool {
        let retire = {
            let old = screen_data(&self.data, &self.segments);
            let new = screen_data(&data, &segments);
            let changed = old.clone().map(|d| &d.screen).ne(new.clone().map(|d| &d.screen));
            changed && (has_unnamed(old) || has_unnamed(new))
        };
        if self.style != style {
            self.hits.clear();
            self.drawn.clear();
            self.hover = None;
            self.reveal_indicators = None;
        }
        if retire {
            cx.a11y.retire_parts(self.uid.0);
            self.parts.clear();
        }
        let before = self.drawn_key();
        let canvas = self.canvas_px();
        self.column = data.temps.as_ref().map(|b| hold_column(self.column, b.level, canvas));
        self.data = data;
        self.segments = segments;
        self.window_controls = window_controls;
        self.style = style;
        self.launcher = style == DesktopStyle::Omarchy;
        let after = self.drawn_key();
        let changed = retire || after != before;
        if changed {
            // MAKEPAD_TRACE=bar: what changed in what the bar draws, at each redraw
            if makepad_error_log::trace_enabled("bar") {
                log!("bar redraw: {}", key_change(&before, &after));
            }
            self.redraw(cx);
        }
        changed
    }

    /// An icon's size in device pixels, at the last draw's dpi.
    fn canvas_px(&self) -> f64 {
        self.tokens.bar.icon_canvas * if self.dpi > 0.0 { self.dpi } else { 1.0 }
    }

    /// What a draw of the current data shows, as text to compare ([`drawn_part`]).
    fn drawn_key(&self) -> String {
        let hovered = |seg: usize| self.hover.filter(|(s, _)| *s == seg).map(|(_, m)| m);
        let segments: Vec<String> = self.segments.iter().enumerate()
            .map(|(i, s)| format!("{} {} {} {} {}", s.x0, s.x1, s.active, s.hidden, drawn_part(&s.data, self.column, hovered(i))))
            .collect();
        format!("{} {segments:?} {} {:?}", drawn_part(&self.data, self.column, hovered(0)), self.window_controls, self.style)
    }

    fn icon_slot(&self) -> f64 {
        self.tokens.bar.icon_slot
    }

    fn status_slot(&self) -> f64 {
        self.tokens.bar.status_slot
    }

    /// The status modules on the right, in `shell.json` order, with the
    /// icon each one shows right now.
    fn right_modules(data: &BarData) -> Vec<(BarModule, Ico, bool)> {
        let mut v: Vec<(BarModule, Ico, bool)> = Vec::new();
        if !data.desk_link.is_empty() {
            v.push((BarModule::DeskLink, Ico::Record, true));
        }
        for i in 0..data.tray.len() {
            v.push((BarModule::Tray(i), Ico::Dot, true));
        }
        if data.shows(BarModule::Jit, DesktopStyle::Omarchy) {
            v.push((BarModule::Jit, Ico::Cpu, true));
        }
        v.push((BarModule::Style, Ico::Palette, true));
        if data.temps.is_some() {
            v.push((BarModule::Temps, Ico::Thermometer, true));
        }
        // no system item of omarchy's: it follows the setting like the other desktops'
        if data.shows(BarModule::Printers, DesktopStyle::Omarchy) {
            v.push((BarModule::Printers, Ico::Dot, true));
        }
        v.push((
            BarModule::Bluetooth,
            match data.bluetooth {
                Some(true) => Ico::Bluetooth,
                _ => Ico::BluetoothOff,
            },
            data.bluetooth.is_some(),
        ));
        v.push((BarModule::Gamepad, Ico::Gamepad, true));
        v.push((
            BarModule::Network,
            match data.network {
                Some(true) => Ico::Wifi,
                _ => Ico::WifiOff,
            },
            data.network.is_some(),
        ));
        v.push((
            BarModule::Audio,
            volume_icon(data.volume, data.muted),
            data.volume.is_some(),
        ));
        v.push((
            BarModule::Monitor,
            Ico::Monitor,
            true,
        ));
        v.push((
            BarModule::Power,
            if data.battery.is_some() {
                Ico::Battery
            } else {
                Ico::Power
            },
            data.battery.is_some(),
        ));
        v
    }

    /// Draw the bar into `r`: `data` across the whole strip, or with two
    /// or more `segments` each screen's share of it. Hit rects are recorded
    /// for the next event pass.
    pub fn draw_bar(&mut self, cx: &mut Cx2d, r: Rect) {
        self.draw_segments(cx, r);
    }

    fn draw_segments(&mut self, cx: &mut Cx2d, r: Rect) {
        self.hits.clear();
        self.screen = r;
        let segments = std::mem::take(&mut self.segments);
        let spans: Vec<(f64, f64)> = segments.iter().map(|s| (s.x0, s.x1)).collect();
        let rects = segment_rects(r, &spans);
        let drawn = drawn_segments(r, &segments);
        let datas: Vec<BarData> = if segments.len() <= 1 {
            vec![segments.first().map_or_else(|| self.data.clone(), |s| s.data.clone())]
        } else {
            segments.iter().map(|s| s.data.clone()).collect()
        };
        let last = rects.len() - 1;
        self.drawn.clear();
        for &(i, sr) in &drawn {
            // One segment is the whole bar and always the active one.
            let active = last == 0 || segments[i].active;
            match self.style {
                DesktopStyle::Macos => {
                    let overlay = self.draw_corner(cx, i, &datas[i], sr);
                    self.drawn.push(overlay);
                    continue;
                }
                DesktopStyle::Omarchy => self.draw_omarchy_waybar(cx, i, &datas[i], sr, i == 0, i == last, active),
                _ => {}
            }
            self.drawn.push(sr);
        }
        // The hover tooltip, once the pointer has rested 400ms, over
        // everything else.
        if let Some((seg, module)) = self.hover {
            if self.hover_time >= TOOLTIP_DELAY && !self.hover_pressed {
                if let (Some(sr), Some(data)) = (rects.get(seg), datas.get(seg)) {
                    if drawn.iter().any(|(i, _)| *i == seg) {
                        self.draw_tooltip(cx, *sr, data, seg, module);
                    }
                }
            }
        }
        self.parts = bar_parts(&self.hits, &datas);
        self.segments = segments;
    }

    /// The macOS style's status icons and clock, in the overlay at the top right corner of `r`;
    /// returns the overlay's rect.
    fn draw_corner(&mut self, cx: &mut Cx2d, seg: usize, data: &BarData, r: Rect) -> Rect {
        let dark = self.tokens.is_dark > 0.5;
        let fg = self.tokens.bar.text;
        let clock = menu_clock(&data.clock);
        let clock_width = self.d.measure(cx, false, 13.0, &clock).ceil();
        let mut items = Vec::new();
        // the privacy dot is never the item a narrow screen leaves out
        let kept = data.mic_live as usize;
        if data.mic_live { items.push(CornerItem::Mic); }
        items.extend(status_icons(data, DesktopStyle::Macos).into_iter().map(|(module, icon)| CornerItem::Status(module, icon)));
        items.push(CornerItem::Clock);
        let pill = data.jit_pill().map(|badge| (badge, jit_pill_width(cx, &mut self.d, badge)));
        let widths = |pill: Option<f64>| -> Vec<f64> {
            items.iter().map(|item| match item {
                CornerItem::Mic => MIC_DOT_SLOT,
                CornerItem::Status(BarModule::Jit, _) => pill.unwrap_or(CORNER_SLOT),
                CornerItem::Status(..) => CORNER_SLOT,
                CornerItem::Clock => clock_width + CORNER_CLOCK.0 + CORNER_CLOCK.1,
            }).collect()
        };
        // a pill that would push an item off the screen shows as the chip
        let wide = widths(pill.as_ref().map(|(_, width)| *width));
        let (mut overlay, mut cells) = corner_layout(r, &wide, kept);
        let pill = pill.filter(|_| cells.iter().all(Option::is_some));
        if pill.is_none() { (overlay, cells) = corner_layout(r, &widths(None), kept); }

        let (fill, rim) = if dark {
            (alpha(super::rgb(24, 24, 28), 0.88), alpha(super::rgb(255, 255, 255), 0.18))
        } else {
            (alpha(super::rgb(244, 244, 247), 0.90), alpha(super::rgb(0, 0, 0), 0.14))
        };
        self.corner.color = fill;
        self.corner.rim = rim;
        self.corner.shade = if dark { 0.34 } else { 0.18 };
        self.corner.draw_abs(cx, rect(overlay.pos.x - CORNER_SHADOW, overlay.pos.y,
            overlay.size.x + CORNER_SHADOW, overlay.size.y + CORNER_SHADOW));

        for (item, cell) in items.into_iter().zip(cells) {
            let Some(cell) = cell else { continue };
            let (module, icon) = match item {
                CornerItem::Mic => {
                    mic_dot(cx, &mut self.d, cell);
                    continue;
                }
                CornerItem::Clock => {
                    self.menu_cell(cx, seg, data, BarModule::Clock, cell);
                    let label = rect(cell.pos.x + CORNER_CLOCK.0, cell.pos.y, clock_width, cell.size.y);
                    self.d.label(cx, label, false, 13.0, fg, HAlign::Center, &clock);
                    continue;
                }
                CornerItem::Status(module, icon) => (module, icon),
            };
            if let (BarModule::Jit, Some((badge, _))) = (module, &pill) {
                let hot = self.hover == Some((seg, module)) || data.open_panel == Some(module);
                draw_jit_pill(cx, &mut self.d, badge, cell, hot, fg, super::rgb(10, 132, 255));
                self.hits.push((seg, module, cell));
                continue;
            }
            self.menu_cell(cx, seg, data, module, cell);
            if module == BarModule::ControlCenter {
                if self.switches.svg_doc.is_none() {
                    self.switches.load_from_str(r#"<svg viewBox="0 0 18 16"><path fill-rule="evenodd" d="M4 1H14A3 3 0 0 1 14 7H4A3 3 0 0 1 4 1Z M4 2.4A1.6 1.6 0 1 0 4 5.6A1.6 1.6 0 1 0 4 2.4Z M4 9H14A3 3 0 0 1 14 15H4A3 3 0 0 1 4 9Z M14 10.4A1.6 1.6 0 1 0 14 13.6A1.6 1.6 0 1 0 14 10.4Z"/></svg>"#);
                }
                self.switches.color = fg;
                self.switches.draw_abs(cx, centered(cell, 16.0, 14.0));
            } else {
                status_icon(cx, &mut self.d, data, module, icon, cell, 16.0, fg);
            }
        }
        overlay
    }

    fn menu_cell(&mut self, cx: &mut Cx2d, seg: usize, data: &BarData, module: BarModule, cell: Rect) {
        if self.hover == Some((seg, module)) || data.open_panel == Some(module) {
            self.d.rounded(cx, super::ui::inset(cell, 2.0), alpha(self.tokens.bar.text, 0.12), 5.0);
        }
        self.hits.push((seg, module, cell));
    }

    /// One segment: menu, workspaces and the window title on
    /// the left, the clock centred on the segment, the status modules on
    /// the right. The OS caption inset (`pad_left`) applies to the first
    /// segment only and the window controls to the last; an inactive
    /// segment dims its focused workspace.
    #[allow(clippy::too_many_arguments)]
    fn draw_omarchy_waybar(
        &mut self,
        cx: &mut Cx2d,
        seg: usize,
        data: &BarData,
        r: Rect,
        first: bool,
        last: bool,
        active: bool,
    ) {
        let tok = self.tokens;
        let fg = tok.bar.text;
        let accent = tok.notifications.countdown;
        let slot = self.icon_slot();
        let canvas = tok.bar.icon_canvas;
        let hit_start = self.hits.len();

        // The strip itself: `Color.bar.background`, no border.
        self.draw_bg.color = alpha(tok.bar.background, tok.bar.background_alpha);
        self.draw_bg.draw_abs(cx, r);

        // ---- left: menu, workspaces
        let pad_left = if first { self.pad_left } else { 0.0 };
        let (left, x) = left_cluster(seg, r, pad_left, canvas, data.workspaces.len(), self.launcher);
        if let Some((_, _, menu_rect)) = left.first().copied() {
            self.d.icon_centered(cx, Ico::Menu, menu_rect, canvas, fg);
        }
        for (ws, (_, _, cell)) in data.workspaces.iter().zip(left.iter().skip(1)) {
            let cell = *cell;
            let lit = ws.occupied || ws.focused;
            let color = fade(fg, if lit { 1.0 } else { 0.5 });
            if ws.focused {
                // The focused workspace is a dot, not its number; another
                // screen's focused workspace is a dimmed one.
                let color = if active { color } else { fade(fg, 0.45) };
                self.d
                    .icon_centered(cx, Ico::Dot, cell, tok.bar.icon_font * 0.5, color);
            } else {
                self.d.label(
                    cx,
                    cell,
                    false,
                    tok.bar.icon_font,
                    color,
                    super::ui::HAlign::Center,
                    &ws.label,
                );
            }
        }
        self.hits.extend(left);
        // ---- center: the clock is the anchor, centered on the bar itself
        let clock_w = self
            .d
            .measure(cx, false, tok.font.body, &data.clock)
            + CLOCK_MARGIN * 2.0;
        let clock_rect = rect(
            (r.pos.x + (r.size.x - clock_w) * 0.5).floor(),
            r.pos.y,
            clock_w,
            r.size.y,
        );
        let visible = data.indicators.iter().filter(|i| i.active || self.reveal_indicators == Some(seg)).count();
        let title_room = clock_rect.pos.x - self.status_slot() * visible as f64 - x - tok.spacing.control_padding_x * 2.0;
        // The active window's title: `min(280, implicitWidth) + controlPaddingX*2`,
        // `body` at α .85, elided right, with the full title in the tooltip.
        if let Some(title) = data.active_window.as_deref().filter(|_| self.launcher && title_room > 0.0) {
            let text_w = self
                .d
                .measure(cx, false, tok.font.body, title)
                .min(ACTIVE_WINDOW_MAX).min(title_room);
            let w = text_w + tok.spacing.control_padding_x * 2.0;
            let cell = rect(x, r.pos.y, w, r.size.y);
            self.d.label_elided(
                cx,
                rect(
                    cell.pos.x + tok.spacing.control_padding_x,
                    cell.pos.y,
                    text_w,
                    cell.size.y,
                ),
                false,
                tok.font.body,
                fade(fg, 0.85),
                super::ui::HAlign::Left,
                title,
            );
            self.hits.push((seg, BarModule::ActiveWindow, cell));
        }

        self.d.label(
            cx,
            clock_rect,
            false,
            tok.font.body,
            fg,
            super::ui::HAlign::Center,
            &data.clock,
        );
        self.hits.push((seg, BarModule::Clock, clock_rect));

        if data.mic_live {
            // just past the clock and what follows it on the right
            let x = clock_rect.pos.x - MIC_DOT_SLOT - self.status_slot() * visible as f64;
            mic_dot(cx, &mut self.d, rect(x, r.pos.y, MIC_DOT_SLOT, r.size.y));
        }

        // Indicators sit flush against the anchor's left edge.
        let status = self.status_slot();
        let indicators = &data.indicators;
        let mut ix = clock_rect.pos.x;
        for (i, ind) in indicators.iter().enumerate().rev() {
            let visible = ind.active || self.reveal_indicators == Some(seg);
            if !visible {
                continue;
            }
            ix -= status;
            let cell = rect(ix, r.pos.y, status, r.size.y);
            let color = if ind.active {
                accent
            } else {
                fade(fg, 0.45)
            };
            let ico = if ind.active { ind.active_icon } else { ind.icon };
            self.d
                .icon_centered(cx, ico, cell, tok.font.caption * 1.3, color);
            self.hits.push((seg, BarModule::Indicator(i), cell));
        }

        // Keyboard layout, weather and the update dot follow the anchor.
        let mut cx_right = clock_rect.pos.x + clock_rect.size.x;
        if let Some(layout) = data.keyboard_layout.as_deref() {
            let w = self.d.measure(cx, false, tok.font.caption, layout) + 6.0 * 2.0;
            let cell = rect(cx_right, r.pos.y, w, r.size.y);
            self.d.label(
                cx,
                cell,
                false,
                tok.font.caption,
                fg,
                super::ui::HAlign::Center,
                layout,
            );
            self.hits.push((seg, BarModule::KeyboardLayout, cell));
            cx_right += w;
        }
        if let Some(weather) = data.weather.as_deref() {
            let w = self.d.measure(cx, false, tok.font.caption, weather) + 6.0 * 2.0;
            let cell = rect(cx_right, r.pos.y, w, r.size.y);
            self.d.label(
                cx,
                cell,
                false,
                tok.font.caption,
                fg,
                super::ui::HAlign::Center,
                weather,
            );
            self.hits.push((seg, BarModule::Weather, cell));
            cx_right += w;
        }
        if data.system_update {
            let cell = rect(cx_right, r.pos.y, status, r.size.y);
            self.d
                .icon_centered(cx, Ico::Refresh, cell, tok.font.caption * 1.3, accent);
            self.hits.push((seg, BarModule::SystemUpdate, cell));
            cx_right += status;
        }

        // ---- right: the window controls at the very edge (where the
        // platform draws none), then tray and the status modules, laid out
        // right to left
        let (controls_left, modules_right) =
            right_cluster_layout(r.pos.x + r.size.x, self.window_controls && last);
        if let Some(mut cx_ctrl) = controls_left {
            let controls = [
                (BarModule::WindowMin, Ico::WindowMin),
                (
                    BarModule::WindowMax,
                    if data.maximized { Ico::WindowRestore } else { Ico::WindowMax },
                ),
                (BarModule::WindowClose, Ico::Close),
            ];
            for (module, ico) in controls {
                let cell = rect(cx_ctrl, r.pos.y, WINDOW_CONTROL_WIDTH, r.size.y);
                if self.hover == Some((seg, module)) {
                    // The hovered control lights its slot, a close in the
                    // accent, like every desktop's caption buttons.
                    let wash = if module == BarModule::WindowClose { accent } else { fg };
                    self.d.solid(cx, cell, fade(wash, 0.18));
                }
                self.d.icon_centered(cx, ico, cell, canvas * 0.8, fg);
                self.hits.push((seg, module, cell));
                cx_ctrl += WINDOW_CONTROL_WIDTH;
            }
        }
        let modules = Self::right_modules(data);
        let mut rx = modules_right;
        for (module, ico, available) in modules.iter().rev() {
            #[cfg(target_os = "linux")]
            if *module == BarModule::Power {
                if let Some(battery) = data.battery {
                    let label = format!("{}%{}", battery.percent, if battery.charging { " +" } else { "" });
                    let width = self.d.measure(cx, false, tok.font.caption, &label) + 8.0;
                    rx -= width;
                    let label_rect = rect(rx, r.pos.y, width, r.size.y);
                    self.d.label(cx, label_rect, false, tok.font.caption, fg, super::ui::HAlign::Center, &label);
                    self.hits.push((seg, *module, label_rect));
                }
            }
            if let (BarModule::Jit, Some(badge)) = (*module, data.jit.as_ref()) {
                let hot = self.hover == Some((seg, *module)) || data.open_panel == Some(*module);
                // a pill that would run into the centre modules shows as the chip
                let pill = data.jit_pill().map(|badge| jit_pill_width(cx, &mut self.d, badge)).filter(|width| rx - width >= cx_right);
                let width = pill.unwrap_or(slot);
                rx -= width;
                let cell = rect(rx, r.pos.y, width, r.size.y);
                if pill.is_some() {
                    draw_jit_pill(cx, &mut self.d, badge, cell, hot, fg, accent);
                } else {
                    jit_chip(cx, &mut self.d, badge, cell, canvas, fg);
                }
                self.hits.push((seg, *module, cell));
                continue;
            }
            if *module == BarModule::DeskLink {
                // who is looking: the first viewer's address (+N more), then the live dot. Static:
                // an animation here would repaint the very desktop the viewer is streaming
                let first = &data.desk_link[0].1;
                let label = if data.desk_link.len() > 1 { format!("{first} +{}", data.desk_link.len() - 1) } else { first.clone() };
                let width = self.d.measure(cx, false, tok.font.caption, &label) + 6.0;
                rx -= width;
                let label_rect = rect(rx, r.pos.y, width, r.size.y);
                self.d.label(cx, label_rect, false, tok.font.caption, fg, super::ui::HAlign::Left, &label);
                self.hits.push((seg, *module, label_rect));
            }
            rx -= slot;
            let cell = rect(rx, r.pos.y, slot, r.size.y);
            let mut color = if *available { fg } else { fade(fg, 0.45) };
            if *module == BarModule::DeskLink {
                color = accent;
            }
            // The battery goes urgent below 20% on battery power.
            if *module == BarModule::Power {
                if let Some(b) = data.battery {
                    if !b.charging && b.percent <= 20 {
                        color = accent;
                    }
                }
            }
            if *module == BarModule::Audio && data.muted {
                color = fade(fg, 0.45);
            }
            // The thermometer: its column shows the hottest sensor's place between 30 °C and
            // its limit, amber near a limit and red while one is over it.
            if let (BarModule::Temps, Some(badge)) = (module, data.temps.as_ref()) {
                use super::temps::Heat;
                color = match badge.heat {
                    Heat::Normal => fg,
                    Heat::Warm => super::rgb(0xed, 0xa1, 0x00),
                    Heat::Alarm => super::rgb(0xe3, 0x49, 0x48),
                };
                let g = rect(
                    (cell.pos.x + (cell.size.x - canvas) * 0.5).floor(),
                    (cell.pos.y + (cell.size.y - canvas) * 0.5).floor(),
                    canvas,
                    canvas,
                );
                self.d.icon(cx, Ico::Thermometer, g, color);
                // the svg is 16 units: the tube's inside runs from 3.2 to the bulb at 11
                let u = canvas / 16.0;
                let dpi = cx.current_dpi_factor();
                let top = match self.column {
                    Some(px) if u > 0.0 && dpi > 0.0 => 11.2 - px / (u * dpi),
                    _ => column_top(badge.level),
                };
                self.d.solid(cx, rect(g.pos.x + 7.35 * u, g.pos.y + top * u, 1.3 * u, (11.2 - top) * u), color);
                self.hits.push((seg, *module, cell));
                continue;
            }
            status_icon(cx, &mut self.d, data, *module, *ico, cell, canvas, color);
            self.hits.push((seg, *module, cell));
        }

        // The open-panel pill, at the bar's inner (bottom) edge.
        if let Some(open) = data.open_panel {
            if let Some((_, _, cell)) = self.hits[hit_start..].iter().find(|(_, m, _)| *m == open) {
                let extent = (slot * 0.55).round().max(10.0);
                let pill = rect(
                    (cell.pos.x + (cell.size.x - extent) * 0.5).floor(),
                    r.pos.y + r.size.y - PANEL_PILL_INSET - PANEL_PILL_THICKNESS,
                    extent,
                    PANEL_PILL_THICKNESS,
                );
                self.d.solid(cx, pill, fade(accent, 0.9));
            }
        }
    }

    /// The tooltip a module shows after 400ms of hover.
    fn tooltip_for(data: &BarData, module: BarModule) -> String {
        match module {
            BarModule::ControlCenter => "Control Center".into(),
            BarModule::Jit => data.jit.as_ref().map(|b| b.tooltip.clone()).unwrap_or_default(),
            BarModule::Style => "Theme".into(),
            BarModule::Menu => "Applications".into(),
            BarModule::Space(i) => format!("Space {}", i + 1),
            BarModule::ActiveWindow => data.active_window
                .clone()
                .unwrap_or_default(),
            BarModule::Clock => "Calendar".into(),
            BarModule::KeyboardLayout => "Keyboard layout".into(),
            BarModule::Weather => "Weather".into(),
            BarModule::SystemUpdate => "Pending updates".into(),
            BarModule::Tray(i) => data.tray.get(i).map(|t| t.tooltip.clone()).unwrap_or_default(),
            BarModule::Temps => data.temps.as_ref().map(|b| b.tooltip.clone()).unwrap_or_default(),
            BarModule::Printers => data.printing.tooltip(),
            BarModule::Bluetooth => match data.bluetooth {
                Some(true) => "Bluetooth on".into(),
                Some(false) => "Bluetooth off".into(),
                None => "Bluetooth unavailable".into(),
            },
            BarModule::Network => match data.network {
                Some(true) => "Connected".into(),
                Some(false) => "Not connected".into(),
                None => "Network unavailable".into(),
            },
            BarModule::Audio => match (data.volume, data.muted) {
                (_, true) => "Muted".into(),
                (Some(v), _) => format!("Volume {}%", v),
                (None, _) => "Audio unavailable".into(),
            },
            BarModule::Gamepad => "Controllers & device batteries".into(),
            BarModule::DeskLink => {
                let who: Vec<String> = data.desk_link.iter().map(|(name, ip)| format!("{name} ({ip})")).collect();
                format!("Desk Link: viewed by {}", who.join(", "))
            }
            BarModule::Monitor => "Display".into(),
            BarModule::Power => match data.battery {
                Some(b) if b.charging => format!("Battery {}%, charging", b.percent),
                Some(b) => format!("Battery {}%", b.percent),
                None => "Power".into(),
            },
            BarModule::Indicator(i) => data.indicators
                .get(i)
                .map(|ind| ind.tooltip.to_string())
                .unwrap_or_default(),
            BarModule::WindowMin => "Minimize".into(),
            BarModule::WindowMax => {
                if data.maximized { "Restore".into() } else { "Maximize".into() }
            }
            BarModule::WindowClose => "Close".into(),
        }
    }

    /// `Ui/PanelToolTip.qml`: the tooltip card, `bodySmall` inside
    /// `controlPaddingX/Y`, on `[tooltip] background` behind its 1px
    /// border, 6px off the bar edge.
    fn draw_tooltip(&mut self, cx: &mut Cx2d, r: Rect, data: &BarData, seg: usize, module: BarModule) {
        let tok = self.tokens;
        let text = Self::tooltip_for(data, module);
        if text.is_empty() {
            return;
        }
        let Some((_, _, cell)) = self.hits.iter().find(|(s, m, _)| *s == seg && *m == module).copied() else {
            return;
        };
        let px = tok.font.body_small;
        let tw = self.d.measure(cx, false, px, &text);
        let w = tw + tok.spacing.control_padding_x * 2.0;
        let h = px * 1.4 + tok.spacing.control_padding_y * 2.0;
        let x = (cell.pos.x + cell.size.x * 0.5 - w * 0.5)
            .max(r.pos.x + 2.0)
            .min(r.pos.x + r.size.x - w - 2.0)
            .floor();
        let y = (r.pos.y + r.size.y + 6.0).floor();
        let card = rect(x, y, w, h);
        self.d.card(cx, card, &tok.tooltip);
        self.d.label(
            cx,
            card,
            false,
            px,
            tok.tooltip.text,
            super::ui::HAlign::Center,
            &text,
        );
    }

    /// `p` is on the bar as last drawn: inside a painted segment (the
    /// whole strip on one screen), not where a hidden one lets a span's
    /// window show through; in the macOS style, on a corner overlay.
    pub fn covers(&self, p: Vec2d) -> bool {
        let on: fn(Rect, Vec2d) -> bool = if self.style == DesktopStyle::Macos { corner_contains } else { contains };
        self.drawn.iter().any(|r| on(*r, p))
    }

    pub fn module_at(&self, p: Vec2d) -> Option<BarModule> {
        self.hit_at(p).map(|(_, m)| m)
    }

    /// The segment and module under `p`.
    pub fn hit_at(&self, p: Vec2d) -> Option<(usize, BarModule)> {
        hit_at_in(&self.hits, p).filter(|_| self.covers(p))
    }

    /// Translate the last draw's target to the indices the WM consumes now.
    fn resolve_part(&self, part: &BarPart) -> Option<(usize, BarModule)> {
        let seg = match &part.screen {
            ScreenId::Connector(name) => screen_data(&self.data, &self.segments)
                .position(|d| d.screen.as_deref() == Some(name.as_ref()))?,
            // show retires all such parts when the ordered screen names change.
            ScreenId::Unnamed(i) => *i,
        };
        let data = if self.segments.is_empty() {
            &self.data
        } else {
            &self.segments.get(seg).filter(|s| !s.hidden)?.data
        };
        let module = match part.target {
            PartTarget::Space(_) if !self.launcher => return None,
            PartTarget::Module(BarModule::Menu | BarModule::ActiveWindow) if !self.style.has_top_bar() => return None,
            PartTarget::Module(BarModule::WindowMin | BarModule::WindowMax | BarModule::WindowClose) if !self.window_controls => return None,
            PartTarget::Space(target) => BarModule::Space(data.workspaces.iter().position(|cell| cell.target == target)?),
            PartTarget::Tray(id) => BarModule::Tray(data.tray.iter().position(|tray| tray.id == id)?),
            PartTarget::Module(module) => module,
        };
        Some((seg, module))
    }

    /// The rect a module occupies in segment `seg` — the panels anchor to
    /// it, so one opened from a segment opens on that screen. A segment
    /// the bar no longer has falls back to the module's first rect.
    pub fn module_rect(&self, seg: usize, module: BarModule) -> Option<Rect> {
        self.hits
            .iter()
            .find(|(s, m, _)| *s == seg && *m == module)
            .or_else(|| self.hits.iter().find(|(_, m, _)| *m == module))
            .map(|(_, _, r)| *r)
    }
}

impl Widget for ShellBar {
    fn semantics(&self, _cx: &Cx, node: &mut a11y_tree::Node) {
        node.role = a11y_tree::Role::Toolbar;
        node.name = "Desktop bar".into();
    }
    fn semantics_parts(&self, _cx: &Cx, out: &mut Vec<(u64, Option<u64>, a11y_tree::Node)>) {
        if self.inert { return; }
        for part in &self.parts {
            let data = self.segments.get(part.seg).map_or(&self.data, |s| &s.data);
            let name = match (part.module, part.target) {
                (_, PartTarget::Space(CellTarget::Desktop(n))) => format!("Desktop {n}"),
                (BarModule::Space(i), PartTarget::Space(CellTarget::Fullscreen(_))) => {
                    data.workspaces.get(i).and_then(|cell| cell.fullscreen_title.as_deref())
                        .map_or_else(|| "Fullscreen".into(), |title| format!("Fullscreen {title}"))
                }
                (module, _) => {
                    let name = Self::tooltip_for(data, module);
                    if name.is_empty() { format!("{module:?}") } else { name }
                }
            };
            out.push((part.key, None, a11y_tree::Node {
                role: part.role, name,
                bounds: makepad_platform::a11y::semantic_rect(part.rect),
                actions: if part.role == a11y_tree::Role::Button { a11y_tree::Actions::PRESS } else { Default::default() },
                ..Default::default()
            }));
        }
    }
    fn handle_action(&mut self, cx: &mut Cx, action: &a11y_tree::ActionRequest, _scope: &mut Scope) -> a11y_tree::ActionResult {
        use a11y_tree::{ActionResult, Actions};
        if action.node == a11y_tree::NodeId::widget(self.uid.0) { return ActionResult::Unhandled; }
        match action.action {
            Actions::PRESS => {}
            Actions::SELECT | Actions::TOGGLE => return ActionResult::Unsupported,
            _ => return ActionResult::Unhandled,
        }
        if self.inert { return ActionResult::Unsupported; }
        let Some(key) = cx.a11y.action_part_key(action.node) else { return ActionResult::Unsupported };
        let Some(part) = self.parts.iter().find(|p| p.key == key) else { return ActionResult::Unsupported };
        if part.role != a11y_tree::Role::Button { return ActionResult::Unsupported; }
        let Some((seg, module)) = self.resolve_part(part) else { return ActionResult::Unsupported };
        cx.widget_action(self.uid, press_action(seg, module, MouseButton::PRIMARY));
        ActionResult::Handled
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        self.dpi = cx.current_dpi_factor();
        cx.begin_turtle(walk, self.layout);
        let r = cx.turtle().rect();
        self.draw_segments(cx, r);
        cx.end_turtle_with_area(&mut self.area);
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if self.inert {
            return;
        }
        let bar_rect = self.screen;
        if let Some(ne) = self.next_frame.is_event(event) {
            if self.hover.is_some() {
                let dt = if self.last_time <= 0.0 {
                    1.0 / 60.0
                } else {
                    (ne.time - self.last_time).clamp(0.001, 0.2)
                };
                self.last_time = ne.time;
                let before = self.hover_time;
                self.hover_time += dt;
                if before < TOOLTIP_DELAY && self.hover_time >= TOOLTIP_DELAY {
                    self.redraw(cx);
                }
                if self.hover_time < TOOLTIP_DELAY {
                    self.next_frame = cx.new_next_frame();
                }
            }
        }
        match event {
            Event::MouseMove(e) => {
                let over = contains(bar_rect, e.abs) && self.covers(e.abs);
                let module = if over { self.hit_at(e.abs) } else { None };
                let reveal = match module {
                    Some((seg, BarModule::Indicator(_))) => Some(seg),
                    _ => None,
                };
                if module != self.hover || reveal != self.reveal_indicators {
                    self.hover = module;
                    self.hover_time = 0.0;
                    self.hover_pressed = false;
                    self.last_time = 0.0;
                    if module.is_some() {
                        self.next_frame = cx.new_next_frame();
                    }
                    self.reveal_indicators = reveal;
                    // the corner overlay's sloped tip has nothing to press
                    if module.is_some() || over && self.style != DesktopStyle::Macos {
                        cx.set_cursor(MouseCursor::Hand);
                    }
                    self.redraw(cx);
                }
            }
            Event::MouseDown(e) => {
                if let Some((seg, module)) = self.hit_at(e.abs) {
                    // under an open popover the pointer came here without a move the bar saw
                    self.hover = Some((seg, module));
                    self.hover_pressed = true;
                    self.redraw(cx);
                    cx.widget_action(self.uid, press_action(seg, module, e.button));
                }
            }
            Event::Scroll(e) => {
                if contains(bar_rect, e.abs) {
                    if let Some(dir) = self.wheel.feed(e.phase, e.scroll.y, 0.5) {
                        if let Some(module) = self.module_at(e.abs) {
                            cx.widget_action(self.uid, ShellBarAction::Wheel(module, -dir));
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Where two drawn keys part: the text around the first difference, before and after.
fn key_change(before: &str, after: &str) -> String {
    let at = before.char_indices().zip(after.chars()).find(|((_, a), b)| a != b).map_or(before.len().min(after.len()), |((i, _), _)| i);
    let from = before[..at].char_indices().rev().nth(40).map_or(0, |(i, _)| i);
    let part = |s: &str| s.get(from..).unwrap_or("").chars().take(120).collect::<String>();
    format!("{:?} -> {:?}", part(before), part(after))
}

/// The thermometer column's top in the icon's 16 units: the tube's inside runs from 3.2 to the
/// bulb at 11, never emptier than the bulb's stub.
fn column_top(level: f32) -> f64 {
    11.0 - (level.clamp(0.12, 1.0) as f64) * (11.0 - 3.2)
}

/// The thermometer column's height in device pixels for `level` in a `canvas` device px icon:
/// whole pixels, and the `held` one while the reading stays within 0.75 px of it. A temperature
/// on a pixel's edge flipped the column between two heights every second (11-07).
fn hold_column(held: Option<f64>, level: f32, canvas: f64) -> f64 {
    let exact = (11.2 - column_top(level)) * canvas / 16.0;
    match held {
        Some(h) if (exact - h).abs() < 0.75 => h,
        _ => exact.round(),
    }
}

/// `data` as a draw shows it, as text: the thermometer's `column` (device pixels) for its
/// level, and the hover-only tooltips (the thermometer's, a tray's) of the `hovered` module
/// alone.
fn drawn_part(data: &BarData, column: Option<f64>, hovered: Option<BarModule>) -> String {
    let mut d = data.clone();
    if let Some(b) = d.temps.as_mut() {
        b.level = column.unwrap_or(-1.0) as f32;
        if hovered != Some(BarModule::Temps) {
            b.tooltip.clear();
        }
    }
    if let Some(badge) = d.jit.as_mut() {
        if hovered != Some(BarModule::Jit) { badge.tooltip.clear(); }
    }
    for (i, t) in d.tray.iter_mut().enumerate() {
        if hovered != Some(BarModule::Tray(i)) {
            t.tooltip.clear();
        }
    }
    format!("{d:?}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use a11y_tree::{mirror::Tree, ActionArg, ActionRequest, ActionResult, Actions as A, Node, NodeId, Role};

    struct BarHost {
        cx: Cx,
        bar: WidgetRef,
        window: WindowHandle,
        tree: Tree,
    }

    impl BarHost {
        fn new() -> Self {
            let mut cx = Cx::new(Box::new(|cx, event| {
                if let Event::Actions(actions) = event {
                    for action in actions.iter().filter_map(|a| a.as_widget_action()) {
                        if let Some(press) = action.action.downcast_ref::<ShellBarAction>() {
                            cx.global::<Vec<ShellBarAction>>().push(press.clone());
                        }
                    }
                }
                if let Some(bar) = cx.get_global_ref::<WidgetRef>().cloned() {
                    bar.handle_event(cx, event, &mut Scope::empty());
                }
            }));
            let bar = WidgetRef::new_with_inner(Box::new(cx.with_vm(ShellBar::script_new)));
            cx.set_global(bar.clone());
            cx.a11y.set_consumers(a11y_tree::consumer::TEST);
            let window = WindowHandle::new(&mut cx);
            Self { cx, bar, window, tree: Tree::new() }
        }

        fn show(&mut self, screens: &[&BarData]) -> bool {
            let segments = if screens.len() == 1 { Vec::new() } else {
                screens.iter().enumerate().map(|(i, data)| BarSegment {
                    data: (**data).clone(), ..seg(i as f64, (i + 1) as f64, false)
                }).collect()
            };
            self.bar.borrow_mut::<ShellBar>().unwrap().show(&mut self.cx, screens[0].clone(), segments, true, DesktopStyle::Omarchy)
        }

        /// Hand-built draw hits go through the bar's publication and the platform's wire encoder.
        fn publish(&mut self, modules: &[(usize, BarModule)]) -> Vec<Node> {
            let mut bar = self.bar.borrow_mut::<ShellBar>().unwrap();
            let hits: Vec<_> = modules.iter().enumerate().map(|(i, &(seg, module))| {
                (seg, module, rect(i as f64 * 10.0, 0.0, 10.0, 8.0))
            }).collect();
            let datas: Vec<_> = screen_data(&bar.data, &bar.segments).cloned().collect();
            bar.parts = bar_parts(&hits, &datas);
            let mut parts = Vec::new();
            bar.semantics_parts(&self.cx, &mut parts);
            let mut owner = Node::default();
            bar.semantics(&self.cx, &mut owner);
            let id = NodeId::widget(bar.uid.0);
            let builder = &mut self.cx.a11y;
            builder.begin_frame();
            let token = builder.begin_node(id.uid(), None);
            builder.begin_window(self.window.window_id());
            for (key, parent, node) in parts {
                builder.set_part(token, key, parent, node, Area::Empty, || WidgetUid::new().0);
            }
            builder.end_window();
            builder.end_node(token, owner, Area::Empty);
            builder.finish_frame(Area::Empty, |_| None, |_| None, |_| None, |_, bytes| {
                self.tree.apply(a11y_tree::wire::decode_update(&bytes).unwrap());
            });
            let mut nodes: Vec<_> = self.tree.children(id).cloned().collect();
            nodes.sort_by(|a, b| a.bounds.x.total_cmp(&b.bounds.x));
            nodes
        }

        fn action(&mut self, node: NodeId, action: A) -> (ActionResult, Vec<ShellBarAction>) {
            self.cx.dispatch_a11y_action(self.window.window_id(), ActionRequest { req: 1, node, action, arg: ActionArg::None });
            let result = self.cx.take_platform_ops().into_iter().find_map(|op| match op {
                CxOsOp::A11yActionDone { req: 1, result, .. } => Some(ActionResult::from_u8(result)),
                _ => None,
            }).expect("wire action completed");
            (result, std::mem::take(self.cx.global::<Vec<ShellBarAction>>()))
        }

        fn presses(&mut self, id: NodeId, seg: usize, module: BarModule, property: &str) {
            assert_eq!(self.action(id, A::PRESS), (ActionResult::Handled, vec![ShellBarAction::Press(seg, module)]), "{property}");
        }

        fn refuses(&mut self, id: NodeId, result: ActionResult, property: &str) {
            assert_eq!(self.action(id, A::PRESS), (result, vec![]), "{property}");
        }
    }

    #[test]
    fn top_bar_module_rect_opens_flyouts_below_the_bar() {
        use super::super::panels::panel_card_rect;
        let screen = rect(0.0, 0.0, 1280.0, 800.0);
        let host = BarHost::new();
        let mut bar = host.bar.borrow_mut::<ShellBar>().unwrap();
        let module = BarModule::Tray(0);
        for (style, height) in [(DesktopStyle::Macos, 28.0), (DesktopStyle::Omarchy, 26.0)] {
            assert_eq!(bar_placement(style, false, true, 26.0).height, height);
            bar.hits = vec![(0, module, rect(1080.0, 0.0, 28.0, height))];
            let anchor = bar.module_rect(0, module).unwrap();
            let card = panel_card_rect(anchor, screen, 360.0, 470.0, 8.0, height);
            assert_eq!(card.pos.y, height + 8.0);
        }
        assert_eq!(menu_clock("Sunday 12:56"), "Sun 12:56");
        assert_eq!(menu_clock("13 December W50 2026"), "13 December W50 2026");
    }

    #[test]
    fn live_shell_switch_updates_existing_overlay_tokens() {
        use crate::DesktopStyle::*;
        let mut host = BarHost::new();
        let mut overlays = [host.bar.clone()];
        host.cx.with_vm(|vm| {
            let source = makepad_shell_kit::theme::BUNDLED_TOKYO_NIGHT_SPLASH;
            assert!(crate::eval_theme(vm, "wm_theme", source));
            for (style, dark, radius, background, accent) in [
                (Macos, false, 12.0, 0xf5f5f7ff, 0x007affff),
                (Macos, true, 12.0, 0x1e1e22ff, 0x0a84ffff),
                (Windows, true, 8.0, 0x202020ff, 0x60cdffff),
                (Windows2000, false, 0.0, 0xd4d0c8ff, 0x0a246aff),
                (Omarchy, true, 0.0, 0x1a1b26ff, 0x7aa2f7ff),
                (Macos, false, 12.0, 0xf5f5f7ff, 0x007affff),
            ] {
                crate::apply_shell_theme(vm, style, dark, source, &mut overlays);
                let errors = vm.take_errors();
                assert!(errors.is_empty(), "{errors:?}");
                let t = overlays[0].borrow::<ShellBar>().unwrap().tokens;
                assert_eq!(t.corner_radius, radius);
                assert_eq!(t.use_mono > 0.5, style == Omarchy);
                assert_eq!(t.is_dark > 0.5, dark);
                assert_eq!(t.bevel > 0.5, style == Windows2000);
                assert_eq!(t.bar.background.to_u32(), background);
                assert_eq!(t.popups.background.to_u32(), background);
                assert_eq!(t.menu.surface.background.to_u32(), background);
                assert_eq!(t.menu.selected_background.to_u32(), if style == Omarchy { 0xa9b1d6ff } else { accent });
                assert_eq!(t.notifications.countdown.to_u32(), accent);
            }
        });
    }

    /// Only the Waybar draws `draw_bg`: the clock has to repaint the bar in every style.
    #[test]
    fn the_minute_redraws_the_bar_in_every_style() {
        use makepad_widgets::makepad_draw::cx_draw::CxDraw;
        for style in [DesktopStyle::Macos, DesktopStyle::Windows, DesktopStyle::Windows2000, DesktopStyle::Omarchy] {
            let mut host = BarHost::new();
            let size = dvec2(1536.0, 32.0);
            let pass = DrawPass::new(&mut host.cx);
            pass.set_size(&mut host.cx, size);
            let mut list = DrawList2d::new(&mut host.cx);
            let at = |clock: &str| BarData { clock: clock.into(), ..BarData::fixture() };
            let show = |host: &mut BarHost, clock: &str| {
                host.cx.new_draw_event = DrawEvent::default();
                let changed = host.bar.borrow_mut::<ShellBar>().unwrap().show(&mut host.cx, at(clock), Vec::new(), true, style);
                (changed, host.cx.new_draw_event.will_redraw())
            };
            show(&mut host, "Thursday 09:41");
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut host.cx, &event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(&pass, Some(1.0));
            list.begin_always(&mut cx);
            cx.begin_root_turtle(size, Layout::flow_overlay());
            host.bar.draw_walk_all(&mut cx, &mut Scope::empty(), Walk::fill());
            cx.end_pass_sized_turtle();
            list.end(&mut cx);
            cx.end_pass(&pass);
            drop(cx);
            drop(draw);
            assert_eq!(show(&mut host, "Thursday 09:41"), (false, false), "{style:?}: within the minute");
            assert_eq!(show(&mut host, "Thursday 09:42"), (true, true), "{style:?}: at the minute");
        }
    }

    #[test]
    fn saved_bar_controls_follow_their_connector() {
        use BarModule::{Clock, Space};
        let mut host = BarHost::new();
        let a = BarData { screen: Some("A".into()), ..BarData::fixture() };
        let b = BarData { screen: Some("B".into()), ..BarData::fixture() };
        host.show(&[&b]);
        let cell = host.publish(&[(0, Space(1))])[0].id;
        host.show(&[&a, &b]);
        host.presses(cell, 1, Space(1), "the single screen's desktop follows it into segment one before draw");
        let two = host.publish(&[(0, Clock), (1, Space(1))]);
        let clock = two[0].id;
        assert_eq!(two[1].id, cell, "desktop 2 retains its single-screen wire ID");

        host.show(&[&b, &a]);
        host.presses(cell, 0, Space(1), "screen B's saved desktop follows the reorder before draw");
        host.presses(clock, 1, Clock, "screen A's saved Clock follows the reorder before draw");
        let swapped = host.publish(&[(0, Space(1)), (1, Clock)]);
        assert_eq!([swapped[0].id, swapped[1].id], [cell, clock], "both wire IDs stay with their item across redraw");
        host.presses(cell, 0, Space(1), "the redrawn desktop still switches screen B");
        host.presses(clock, 1, Clock, "the redrawn Clock still opens on screen A");

        let mut segments = host.bar.borrow::<ShellBar>().unwrap().segments.clone();
        segments[0].hidden = true;
        host.bar.borrow_mut::<ShellBar>().unwrap().show(&mut host.cx, b.clone(), segments, true, DesktopStyle::Omarchy);
        host.refuses(cell, ActionResult::Unsupported, "a span hides its segment immediately");
        host.show(&[&a]);
        host.refuses(cell, ActionResult::Unsupported, "a removed named screen emits nothing before draw");
        assert_eq!(host.publish(&[(0, Clock)])[0].id, clock, "removing screen B preserves screen A's Clock");
        host.refuses(cell, ActionResult::NoSuchNode, "the removed screen's wire ID is absent after draw");
    }

    #[test]
    fn ambiguous_screen_set_changes_retire_every_published_part() {
        use BarModule::{Clock, Style};
        let mut host = BarHost::new();
        let blank = BarData::default();
        let a = BarData { screen: Some("A".into()), ..Default::default() };
        let b = BarData { screen: Some("B".into()), ..Default::default() };
        host.show(&[&blank]);
        let fallback = host.publish(&[(0, Clock), (0, Style)]);
        host.show(&[&a, &b]);
        for n in &fallback { host.refuses(n.id, ActionResult::NoSuchNode, "leaving the blank fallback retires every wire ID immediately"); }
        let named = host.publish(&[(0, Clock), (1, Clock)]);
        for n in fallback { host.refuses(n.id, ActionResult::NoSuchNode, "publishing named screens cannot revive a fallback wire ID"); }
        host.show(&[&blank, &blank, &a]);
        for n in named { host.refuses(n.id, ActionResult::NoSuchNode, "introducing a blank segment also retires the named screens' IDs"); }
        let blanks = host.publish(&[(0, Clock), (1, Clock), (2, Clock)]);
        assert_eq!(blanks.len(), 3, "two blank segments and one named segment each publish a Clock");
        for (i, n) in blanks.iter().enumerate() { host.presses(n.id, i, Clock, "each segment's Clock acts on its own screen"); }
        host.show(&[&a, &a]);
        for n in blanks { host.refuses(n.id, ActionResult::NoSuchNode, "every old ID dies while the unnamed screen set changes"); }
        let duplicates = host.publish(&[(0, Clock), (1, Clock)]);
        assert_eq!(duplicates.len(), 2, "two equal connector names have separate wire IDs");
        for (i, n) in duplicates.iter().enumerate() { host.presses(n.id, i, Clock, "duplicate names resolve by their own segment"); }
        host.show(&[&b, &b]);
        for n in duplicates { host.refuses(n.id, ActionResult::NoSuchNode, "replacing duplicate names retires even at the same indices"); }
    }

    #[test]
    fn desktop_numbers_and_fullscreen_clients_survive_cell_index_changes() {
        use BarModule::Space;
        let mut host = BarHost::new();
        let mut layout = layout_fixture();
        let data = |layout: &crate::layout::WmLayout| BarData {
            workspaces: workspace_cells(layout, |client| (client == 1).then(|| "Editor".into())).0,
            ..Default::default()
        };
        host.show(&[&data(&layout)]);
        let nodes = host.publish(&[(0, Space(1)), (0, Space(2))]);
        let (full, desktop) = (nodes[0].id, nodes[1].id);
        assert_eq!(nodes[0].name, "Fullscreen Editor", "the fullscreen name belongs to its client");
        assert_eq!(nodes[1].name, "Desktop 2", "the desktop name is its number even after a fullscreen cell");
        let area = crate::layout::LRect::new(0.0, 0.0, 1000.0, 800.0);
        assert!(layout.remove_desktop(3, area, 4.0) && layout.remove_desktop(2, area, 4.0), "the fixture closes desktops 3 and 2");
        host.show(&[&data(&layout)]);
        host.refuses(desktop, ActionResult::Unsupported, "a missing desktop number cannot switch another cell");
        host.publish(&[(0, Space(1))]);
        layout.new_desktop().unwrap();
        assert!(layout.spaces.move_space(1, 2), "desktop 2 now precedes the fullscreen cell");
        let mut recreated = data(&layout);
        recreated.workspaces[2].fullscreen_title = None;
        host.show(&[&recreated]);
        host.presses(full, 0, Space(2), "the saved fullscreen client follows its current cell before draw");
        let new = host.publish(&[(0, Space(1)), (0, Space(2))]);
        assert_eq!([new[0].id, new[1].id], [desktop, full], "desktop number and fullscreen client preserve their IDs");
        assert_eq!(new[1].name, "Fullscreen", "a fullscreen client without a title has a descriptive name");
        host.presses(desktop, 0, Space(1), "the saved desktop number switches the recreated desktop 2");
    }

    #[test]
    fn saved_tray_presses_resolve_the_live_client_and_tray() {
        use BarModule::Tray;
        let mut host = BarHost::new();
        let tray = |client, tray| BarTray { id: TrayId::App { client, tray }, glyph: None, tooltip: "Status".into() };
        let mut data = BarData { screen: Some("A".into()), tray: vec![tray(1, 7), tray(2, 7)], ..Default::default() };
        let other = |data: &BarData| BarData { screen: Some("B".into()), ..data.clone() };
        host.show(&[&data]);
        let nodes = host.publish(&[(0, Tray(0)), (0, Tray(1))]);
        assert_eq!(nodes.len(), 2, "same-tooltip trays with a shared local tray number publish separately");
        assert_eq!(nodes[0].name, nodes[1].name, "the trays are indistinguishable by name");
        let (first, second) = (nodes[0].id, nodes[1].id);
        host.show(&[&data, &other(&data)]);
        let both = host.publish(&[(0, Tray(0)), (0, Tray(1)), (1, Tray(0)), (1, Tray(1))]);
        assert_eq!([both[0].id, both[1].id], [first, second], "showing the trays on a second connector preserves both original IDs");
        let (other_first, other_second) = (both[2].id, both[3].id);
        data.tray.remove(0);
        host.show(&[&other(&data), &data]);
        host.refuses(first, ActionResult::Unsupported, "the first client's press cannot open the surviving tray before draw");
        host.refuses(other_first, ActionResult::Unsupported, "removing a tray invalidates both connectors' saved presses");
        host.presses(second, 1, Tray(0), "the surviving tray on A uses its current segment and tray index before draw");
        host.presses(other_second, 0, Tray(0), "the same tray on B emits B's new segment before draw");
        let surviving = host.publish(&[(0, Tray(0)), (1, Tray(0))]);
        assert_eq!([surviving[0].id, surviving[1].id], [other_second, second], "the surviving tray's wire IDs follow their connectors");
        host.refuses(first, ActionResult::NoSuchNode, "the removed tray has no wire node after draw");
        host.refuses(other_first, ActionResult::NoSuchNode, "the removed tray on B also has no wire node after draw");
        host.presses(second, 1, Tray(0), "the surviving tray still emits its current segment and index after draw");
        host.show(&[&data]);
        assert_eq!(host.publish(&[(0, Tray(0))])[0].id, second, "the surviving tray follows A back to a single screen");
        data.tray[0] = tray(2, 8);
        assert!(host.show(&[&data]), "changing only the tray ID requires a redraw");
        host.refuses(second, ActionResult::Unsupported, "a look-alike replacement cannot take its predecessor's press");
        let replacement = host.publish(&[(0, Tray(0))])[0].id;
        host.refuses(second, ActionResult::NoSuchNode, "the look-alike replacement expires the old ID after draw");
        host.presses(replacement, 0, Tray(0), "the replacement's new ID opens its own tray");
    }

    #[test]
    fn each_segments_label_and_glyph_publish_one_union() {
        use BarModule::{DeskLink, Power};
        let label = rect(4.0, 0.0, 8.0, 8.0);
        let glyph = rect(0.0, 2.0, 4.0, 12.0);
        let hits = [(0, Power, label), (0, Power, glyph), (0, DeskLink, label), (0, DeskLink, glyph), (1, Power, glyph)];
        let parts = bar_parts(&hits, &[BarData::default(), BarData::default()]);
        assert_eq!(parts.len(), 3, "each two-rectangle module coalesces only within its segment");
        for (part, module) in parts.iter().zip([Power, DeskLink]) {
            assert_eq!((part.seg, part.module, part.rect), (0, module, rect(0.0, 0.0, 12.0, 14.0)), "both hit rectangles contribute to {module:?} bounds");
        }
        assert_ne!(parts[0].key, parts[2].key, "Power on the second segment has its own key");
        assert_eq!(parts[2].rect, glyph, "the second segment's bounds exclude the first");
    }

    #[test]
    fn bar_parts_advertise_only_the_verbs_the_wm_handles() {
        use BarModule::*;
        let mut host = BarHost::new();
        let data = BarData::fixture();
        host.show(&[&data]);
        let nodes = host.publish(&[(0, Indicator(0)), (0, KeyboardLayout), (0, Weather), (0, SystemUpdate), (0, Menu), (0, Space(0)), (0, ActiveWindow), (0, WindowClose)]);
        for n in &nodes[..4] {
            assert_eq!((n.role, n.actions), (Role::StaticText, A::default()), "{} is a wire readout with an empty action mask", n.name);
            host.refuses(n.id, ActionResult::Unsupported, "PRESS on a published readout is refused without an action");
        }
        let menu = nodes[4].id;
        assert_eq!((nodes[4].role, nodes[4].actions), (Role::Button, A::PRESS), "the launcher advertises its primary press");
        for verb in [A::SELECT, A::TOGGLE] {
            assert_eq!(host.action(menu, verb), (ActionResult::Unsupported, vec![]), "wire {verb:?} is unsupported on a button part");
        }
        let mut bar = host.bar.borrow_mut::<ShellBar>().unwrap();
        bar.show(&mut host.cx, data, vec![], false, DesktopStyle::Windows);
        for (node, action, expected, property) in [
            (menu, A::FOCUS, ActionResult::Unhandled, "widget-level FOCUS on a part is unhandled"),
            (menu, A::SELECT, ActionResult::Unsupported, "widget-level SELECT on a part is unsupported"),
            (NodeId::widget(bar.uid.0), A::SELECT, ActionResult::Unhandled, "widget-level SELECT on the owner is unhandled"),
        ] {
            let request = ActionRequest { req: 1, node, action, arg: ActionArg::None };
            assert_eq!(bar.handle_action(&mut host.cx, &request, &mut Scope::empty()), expected, "{property}");
        }
        drop(bar);
        for n in &nodes[4..] { host.refuses(n.id, ActionResult::Unsupported, "disabled launcher and window controls cannot emit a saved press"); }
        host.show(&[&BarData::fixture()]);
        host.bar.borrow_mut::<ShellBar>().unwrap().inert = true;
        host.refuses(menu, ActionResult::Unsupported, "an inert bar refuses a previously published button");
    }

    #[test]
    fn without_the_launcher_the_waybar_left_cluster_is_empty() {
        let r = rect(0.0, 0.0, 1920.0, 26.0);
        let (hits, x) = left_cluster(0, r, 0.0, 16.0, 4, false);
        assert!(hits.is_empty());
        assert_eq!(x, EDGE_MARGIN);
        let (with, x_with) = left_cluster(0, r, 0.0, 16.0, 4, true);
        assert_eq!(with.len(), 5);
        assert!(x_with > x);
    }

    #[test]
    fn a_reading_redraws_the_bar_only_where_a_draw_shows_it() {
        use super::super::temps::{Badge, Heat};
        let with = |level: f32, tooltip: &str| BarData {
            temps: Some(Badge { heat: Heat::Normal, level, tooltip: tooltip.into() }),
            tray: vec![BarTray { id: TrayId::Off(1), glyph: None, tooltip: "devhub · 0 Relax apps".into() }],
            ..BarData::default()
        };
        // a 40 px icon (16 px at 2.5x): its column moves one pixel per 1/19.5 of the level
        let column = |held, level| Some(hold_column(held, level, 40.0));
        let key = |d: &BarData, hovered| drawn_part(d, column(None, d.temps.as_ref().unwrap().level), hovered);
        let idle = key(&with(0.400, "CPU 52°C"), None);
        assert_eq!(key(&with(0.401, "CPU 53°C"), None), idle, "a new reading within the pixel, its tooltip not shown");
        assert_ne!(key(&with(0.46, "CPU 53°C"), None), idle, "the column moved a pixel");
        // a reading on a pixel's edge (8.5 px at 0.4385) holds the column where it is
        let mut held = column(None, 0.430);
        for level in [0.4385, 0.441, 0.436, 0.4385, 0.44] {
            assert_eq!(column(held, level), held, "level {level}");
            held = column(held, level);
        }
        assert_ne!(column(held, 0.48), held, "a move of a pixel and more shows");
        assert_ne!(key(&with(0.400, "CPU 53°C"), Some(BarModule::Temps)), key(&with(0.400, "CPU 52°C"), Some(BarModule::Temps)), "hovered, its tooltip shows");
        let mut tray = with(0.400, "CPU 52°C");
        tray.tray[0].tooltip = "devhub · 1 Relax apps".into();
        assert_eq!(key(&tray, None), idle, "a tray's tooltip shows only hovered");
        assert_ne!(key(&tray, Some(BarModule::Tray(0))), key(&with(0.400, "CPU 52°C"), Some(BarModule::Tray(0))));
        let mut clock = with(0.400, "CPU 52°C");
        clock.clock = "Saturday 03:41".into();
        assert_ne!(key(&clock, None), idle, "what the bar draws as text still counts");
    }

    #[test]
    fn the_jit_item_follows_its_setting_and_redraws_once_a_percent() {
        use makepad_wm_api::os_settings::MenuBarVisibility as V;
        let badge = |tone: JitTone, text: &str, percent: Option<u8>, tooltip: &str| JitBadge { tone, text: text.into(), percent, tooltip: tooltip.into() };
        let with = |badge: JitBadge| BarData { jit: Some(badge), ..BarData::default() };
        let busy = || badge(JitTone::Busy, "O3 msh", Some(42), "");
        let idle = || badge(JitTone::Idle, "", None, "");
        for (setting, at_work, at_rest) in [(V::Always, true, true), (V::WhenActive, true, false), (V::ControlCenterOnly, false, false), (V::Hidden, false, false)] {
            for (item, shown) in [(busy(), at_work), (badge(JitTone::Failed, "", None, ""), at_work), (idle(), at_rest)] {
                let tone = item.tone;
                let mut data = with(item);
                data.menu_bar.set_visibility(MenuBarModule::O3Prewarm, setting);
                for style in [DesktopStyle::Macos, DesktopStyle::Omarchy] {
                    assert_eq!(data.shows(BarModule::Jit, style), shown, "{setting:?}, {tone:?}, {style:?}");
                }
            }
        }
        assert!(with(busy()).shows(BarModule::Jit, DesktopStyle::Macos) && with(idle()).shows(BarModule::Jit, DesktopStyle::Macos), "shown at work and at rest unless told otherwise");
        assert!(!BarData::default().shows(BarModule::Jit, DesktopStyle::Macos), "no JIT here, no item");
        assert!(status_icons(&with(busy()), DesktopStyle::Macos).contains(&(BarModule::Jit, Ico::Cpu)));
        assert!(ShellBar::right_modules(&with(idle())).iter().any(|(module, _, _)| *module == BarModule::Jit));
        assert!(with(busy()).jit_pill().is_some() && with(idle()).jit_pill().is_none(), "a pill with words, else the chip's slot");

        let key = |data: &BarData, hovered| drawn_part(data, None, hovered);
        let at = |tone, percent, tooltip| key(&with(badge(tone, "O3 msh", percent, tooltip)), None);
        let shown = at(JitTone::Busy, Some(42), "1,240 compiled");
        assert_eq!(at(JitTone::Busy, Some(42), "1,260 compiled"), shown, "a tooltip not shown changes nothing");
        assert_ne!(at(JitTone::Busy, Some(43), "1,240 compiled"), shown, "the next percent redraws");
        assert_ne!(at(JitTone::Paused, Some(42), "1,240 compiled"), shown, "a pause redraws");
        assert_ne!(key(&with(idle()), None), shown, "the end of the work redraws");
        let hovered = |tooltip| key(&with(badge(JitTone::Busy, "O3 msh", Some(42), tooltip)), Some(BarModule::Jit));
        assert_ne!(hovered("1,260 compiled"), hovered("1,240 compiled"), "hovered, its tooltip shows");
        assert_eq!(ShellBar::tooltip_for(&with(busy()), BarModule::ControlCenter), "Control Center");
    }

    #[test]
    fn the_same_flyout_pressed_on_another_segment_moves() {
        // Open on segment 0, pressed again on segment 1: it moves.
        assert!(flyout_press_moves(true, 0, 1));
        // Pressed again on its own segment: it toggles closed.
        assert!(!flyout_press_moves(true, 1, 1));
        // Another flyout (or none) up: the press opens this one.
        assert!(!flyout_press_moves(false, 0, 1));
        assert!(!flyout_press_moves(false, 0, 0));
    }

    #[test]
    fn the_volume_ladder_matches_the_osd_thresholds() {
        assert_eq!(volume_icon(Some(0), false), Ico::Volume0);
        assert_eq!(volume_icon(Some(33), false), Ico::Volume1);
        assert_eq!(volume_icon(Some(34), false), Ico::Volume2);
        assert_eq!(volume_icon(Some(66), false), Ico::Volume2);
        assert_eq!(volume_icon(Some(67), false), Ico::Volume3);
        // Muted always reads as the silent glyph, whatever the level.
        assert_eq!(volume_icon(Some(90), true), Ico::Volume0);
    }

    #[test]
    fn the_window_controls_take_the_far_right_and_push_the_modules_left() {
        // Without controls the status modules end at the edge margin.
        assert_eq!(right_cluster_layout(1000.0, false), (None, 992.0));
        // With them: three slots at the edge, a gap, then the modules.
        let (controls, modules) = right_cluster_layout(1000.0, true);
        assert_eq!(controls, Some(992.0 - 3.0 * WINDOW_CONTROL_WIDTH));
        assert_eq!(modules, 992.0 - 3.0 * WINDOW_CONTROL_WIDTH - WINDOW_CONTROL_GAP);
        assert!(modules < controls.unwrap());
        // The default follows the platform: macOS keeps its own buttons.
        assert_eq!(window_controls_default(), !cfg!(target_os = "macos"));
    }

    /// The drag query asks the bar which points are BUTTONS: the window
    /// controls must claim theirs, or a press on Close would drag the
    /// window instead. `module_at` is that answer; the hit rects the draw
    /// records are what it reads, so this pins the rects the layout gives.
    #[test]
    fn the_window_controls_claim_their_points_from_the_drag_query() {
        // What draw_bar records for the controls, laid out by the same rule.
        let r = rect(0.0, 0.0, 1000.0, 26.0);
        let (controls_left, _) = right_cluster_layout(r.pos.x + r.size.x, true);
        let left = controls_left.unwrap();
        let mut hits: Vec<(usize, BarModule, Rect)> = Vec::new();
        let mut x = left;
        for module in [BarModule::WindowMin, BarModule::WindowMax, BarModule::WindowClose] {
            hits.push((0, module, rect(x, r.pos.y, WINDOW_CONTROL_WIDTH, r.size.y)));
            x += WINDOW_CONTROL_WIDTH;
        }
        // Inside each control: claimed, by that control. Just left of the
        // first one: nobody's — a drag.
        let mid = r.pos.y + 13.0;
        assert_eq!(hit_at_in(&hits, dvec2(left + 18.0, mid)), Some((0, BarModule::WindowMin)));
        assert_eq!(hit_at_in(&hits, dvec2(left + 54.0, mid)), Some((0, BarModule::WindowMax)));
        assert_eq!(hit_at_in(&hits, dvec2(left + 90.0, mid)), Some((0, BarModule::WindowClose)));
        assert_eq!(hit_at_in(&hits, dvec2(left - 2.0, mid)), None);
    }

    fn layout_fixture() -> crate::layout::WmLayout {
        let mut l = crate::layout::WmLayout::new();
        let area = crate::layout::LRect::new(0.0, 0.0, 1000.0, 800.0);
        l.insert_on(0, 1, area, 4.0);
        l.new_desktop().unwrap();
        l.new_desktop().unwrap();
        l.insert_on(2, 2, area, 4.0);
        l.enter_fullscreen_space(1, area, 4.0);
        l.show_slot(1);
        l
    }

    /// The cluster: every space in order, the shown one a dot; `shown` maps
    /// each cell back to its space.
    #[test]
    fn space_cells_show_every_space_in_order() {
        let (cells, shown) = workspace_cells(&layout_fixture(), |_| None);
        // Desktop 1, its fullscreen space, desktop 2 (shown, empty), desktop 3.
        assert_eq!(shown, vec![0, 1, 2, 3]);
        let labels: Vec<&str> = cells.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, vec!["1", "F", "2", "3"]);
        let occupied: Vec<bool> = cells.iter().map(|c| c.occupied).collect();
        assert_eq!(occupied, vec![false, true, false, true]);
        let focused: Vec<bool> = cells.iter().map(|c| c.focused).collect();
        assert_eq!(focused, vec![false, false, true, false]);
    }

    /// No segments, or one, is today's bar: the whole strip, whatever x
    /// range the one screen has (the AI pane clips the desk, not the bar),
    /// and the left cluster records the same hits it always did.
    #[test]
    fn one_segment_draws_the_same_hits_as_the_bare_bar() {
        let r = rect(0.0, 0.0, 1920.0, 26.0);
        assert_eq!(segment_rects(r, &[]), vec![r]);
        assert_eq!(segment_rects(r, &[(400.0, 1520.0)]), vec![r]);
        let data = BarData::fixture();
        let canvas = 16.0;
        let n = data.workspaces.len();
        let (bare, bare_x) = left_cluster(0, r, 0.0, canvas, n, true);
        let (one, one_x) = left_cluster(0, segment_rects(r, &[(400.0, 1520.0)])[0], 0.0, canvas, n, true);
        assert_eq!(bare, one);
        assert_eq!(bare_x, one_x);
        // Today's arithmetic: the menu off the edge margin, then the pills.
        let menu_w = (canvas + MENU_MARGIN * 2.0).max(12.0);
        assert_eq!(bare[0], (0, BarModule::Menu, rect(EDGE_MARGIN, 0.0, menu_w, 26.0)));
        for i in 0..n {
            let x = EDGE_MARGIN + menu_w + i as f64 * (WS_WIDTH + WS_SPACING);
            assert_eq!(bare[1 + i], (0, BarModule::Space(i), rect(x, 0.0, WS_WIDTH, 26.0)));
        }
        assert_eq!(bare_x, EDGE_MARGIN + menu_w + n as f64 * (WS_WIDTH + WS_SPACING) + WS_TRAILING);
    }

    /// Two screens share the strip: each segment spans its screen's x
    /// range, the first stretched to the strip's left edge (the AI pane may
    /// clip the desk) and the last to its right edge, and a click resolves
    /// to the segment it lands in.
    #[test]
    fn a_click_in_segment_one_returns_segment_ones_module() {
        let r = rect(0.0, 0.0, 3840.0, 26.0);
        let segs = segment_rects(r, &[(400.0, 1920.0), (1920.0, 3800.0)]);
        assert_eq!(segs, vec![rect(0.0, 0.0, 1920.0, 26.0), rect(1920.0, 0.0, 1920.0, 26.0)]);
        let (mut hits, _) = left_cluster(0, segs[0], 0.0, 16.0, 3, true);
        hits.extend(left_cluster(1, segs[1], 0.0, 16.0, 2, true).0);
        let center = |seg: usize, m: BarModule| {
            let r = hits.iter().find(|(s, mm, _)| *s == seg && *mm == m).unwrap().2;
            dvec2(r.pos.x + r.size.x * 0.5, r.pos.y + r.size.y * 0.5)
        };
        // Segment 1's cluster starts off ITS left edge.
        assert_eq!(hits.iter().find(|(s, m, _)| *s == 1 && *m == BarModule::Menu).unwrap().2.pos.x, 1920.0 + EDGE_MARGIN);
        assert_eq!(hit_at_in(&hits, center(1, BarModule::Space(1))), Some((1, BarModule::Space(1))));
        assert_eq!(hit_at_in(&hits, center(0, BarModule::Space(1))), Some((0, BarModule::Space(1))));
        assert_eq!(hit_at_in(&hits, center(1, BarModule::Menu)), Some((1, BarModule::Menu)));
        assert_eq!(hit_at_in(&hits, dvec2(1000.0, 13.0)), None);
    }

    /// `ActiveWindow.qml`: left activates, middle and right both close —
    /// but they are DIFFERENT actions, not middle aliased to right, so a
    /// middle click on any other module (clock, audio, …) stays a no-op
    /// instead of firing that module's right-click behavior.
    #[test]
    fn middle_and_right_press_are_distinct_actions() {
        let m = BarModule::ActiveWindow;
        assert_eq!(press_action(1, m, MouseButton::PRIMARY), ShellBarAction::Press(1, m));
        assert_eq!(
            press_action(1, m, MouseButton::SECONDARY),
            ShellBarAction::RightPress(1, m)
        );
        assert_eq!(
            press_action(1, m, MouseButton::MIDDLE),
            ShellBarAction::MiddlePress(1, m)
        );
        assert_ne!(
            press_action(1, m, MouseButton::MIDDLE),
            press_action(1, m, MouseButton::SECONDARY)
        );
    }

    fn seg(x0: f64, x1: f64, hidden: bool) -> BarSegment {
        BarSegment { x0, x1, data: BarData::fixture(), active: false, hidden }
    }

    /// One screen keeps today's strip: the desk below a spacer of the
    /// bar's height, nothing reserved inside it, the strip's background
    /// painted. Hidden (ToggleBar, one screen's fullscreen), the desk
    /// takes the whole window, as before.
    #[test]
    fn one_screen_keeps_the_strip_above_the_desk() {
        assert_eq!(
            bar_placement(DesktopStyle::Omarchy, false, true, 26.0),
            BarPlacement { strip: Some(26.0), reserved_top: 0.0, height: 26.0 }
        );
        assert_eq!(
            bar_placement(DesktopStyle::Omarchy, false, true, 38.0),
            BarPlacement { strip: Some(38.0), reserved_top: 0.0, height: 38.0 }
        );
        assert_eq!(bar_placement(DesktopStyle::Omarchy, false, false, 26.0).strip, None);
        assert_eq!(bar_placement(DesktopStyle::Omarchy, false, false, 26.0).reserved_top, 0.0);
    }

    /// Per-screen segments float over the scene: no strip, every screen
    /// reserves the bar's height, no background under the segments (a
    /// hidden one shows the span's window). ToggleBar reserves nothing.
    #[test]
    fn segments_float_over_the_scene() {
        assert_eq!(
            bar_placement(DesktopStyle::Omarchy, true, true, 26.0),
            BarPlacement { strip: None, reserved_top: 26.0, height: 26.0 }
        );
        assert_eq!(
            bar_placement(DesktopStyle::Omarchy, true, false, 26.0),
            BarPlacement { strip: None, reserved_top: 0.0, height: 0.0 }
        );
    }

    /// The macOS overlay takes nothing from the desk, on one screen or several, whatever the
    /// height of the OS window's own buttons.
    #[test]
    fn the_corner_overlay_reserves_no_room() {
        for (segmented, chrome) in [(false, 26.0), (true, 26.0), (false, 38.0)] {
            assert_eq!(bar_placement(DesktopStyle::Macos, segmented, true, chrome), BarPlacement { strip: None, reserved_top: 0.0, height: CORNER_HEIGHT });
            assert_eq!(bar_placement(DesktopStyle::Macos, segmented, false, chrome).height, 0.0);
        }
    }

    #[test]
    fn the_corner_overlay_hugs_its_items_and_leaves_the_rest_to_the_windows() {
        let screen = rect(1920.0, 0.0, 1920.0, 1080.0);
        let (r, cells) = corner_layout(screen, &[27.0, 27.0, 90.0], 0);
        let cells: Vec<Rect> = cells.into_iter().flatten().collect();
        assert_eq!(r, rect(3840.0 - 144.0 - CORNER_WING + CORNER_TUCK, 0.0, 144.0 + CORNER_WING - CORNER_TUCK, CORNER_HEIGHT));
        assert_eq!((cells[0].pos.x, cells[1].pos.x, cells[2].pos.x + cells[2].size.x), (3696.0, 3723.0, 3840.0));
        // on it: the screen's corner pixel, and its flat bottom from the slope's foot on
        assert!(corner_contains(r, dvec2(3839.5, 0.0)));
        assert!(corner_contains(r, dvec2(r.pos.x + CORNER_WING + 1.0, 27.5)));
        // the windows': left of it, below it, and under its slope
        for p in [dvec2(r.pos.x - 1.0, 0.0), dvec2(1930.0, 5.0), dvec2(2880.0, 5.0), dvec2(3839.0, 28.0), dvec2(r.pos.x + 4.0, 20.0)] {
            assert!(!corner_contains(r, p), "{p:?}");
        }
        let mut last = 0.0;
        for x in 0..=30 {
            assert!(corner_depth(x as f64) >= last);
            last = corner_depth(x as f64);
        }
        assert_eq!((corner_depth(0.0), last), (0.0, CORNER_HEIGHT));
        // the first icon, 16 points in its slot, is inside the slope with room to its edge
        assert!(corner_contains(r, cells[0].pos + dvec2(5.5, 22.0 + 1.0)));
        // no room for all: the clock stays
        let (narrow, cells) = corner_layout(rect(0.0, 0.0, 150.0, 400.0), &[27.0, 27.0, 90.0], 0);
        assert_eq!(cells.iter().map(Option::is_some).collect::<Vec<_>>(), [false, true, true]);
        assert!(narrow.pos.x >= 0.0);
    }

    /// The live microphone's dot has its room before any other item, however narrow the screen.
    #[test]
    fn the_microphone_dot_survives_every_width() {
        let widths = [MIC_DOT_SLOT, 27.0, 27.0, 90.0];
        let mut most = 0;
        for w in 40..=300 {
            let (overlay, cells) = corner_layout(rect(10.0, 0.0, w as f64, 400.0), &widths, 1);
            let mic = cells[0].expect("the dot");
            assert!(mic.size.x == MIC_DOT_SLOT && mic.pos.x >= overlay.pos.x && overlay.pos.x >= 10.0, "{w}: {mic:?} in {overlay:?}");
            // the items beside it, from the clock leftwards, with no hole between them
            let shown: Vec<Rect> = cells.into_iter().flatten().collect();
            assert!(shown.windows(2).all(|p| p[0].pos.x + p[0].size.x == p[1].pos.x));
            assert_eq!(shown.last().unwrap().pos.x + shown.last().unwrap().size.x, 10.0 + w as f64);
            assert!(shown.len() >= most);
            most = shown.len();
        }
        assert_eq!(most, widths.len());
        // one icon gives way to the dot, not the dot to the icon
        let (_, cells) = corner_layout(rect(0.0, 0.0, 175.0, 400.0), &widths, 1);
        assert_eq!(cells.iter().map(Option::is_some).collect::<Vec<_>>(), [true, false, true, true]);
    }

    /// Drawn: every item is inside the overlay, the old bar's left side is gone, and only the
    /// overlay has the pointer.
    #[test]
    fn the_drawn_corner_overlay_takes_presses_on_its_items_alone() {
        use makepad_widgets::makepad_draw::cx_draw::CxDraw;
        let mut host = BarHost::new();
        let size = dvec2(1920.0, CORNER_HEIGHT);
        let pass = DrawPass::new(&mut host.cx);
        pass.set_size(&mut host.cx, size);
        let mut list = DrawList2d::new(&mut host.cx);
        let data = BarData { mic_live: true, clock: "Thursday 12:22".into(), ..BarData::fixture() };
        host.bar.borrow_mut::<ShellBar>().unwrap().show(&mut host.cx, data, Vec::new(), false, DesktopStyle::Macos);
        {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut host.cx, &event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(&pass, Some(1.0));
            list.begin_always(&mut cx);
            cx.begin_root_turtle(size, Layout::flow_overlay());
            host.bar.draw_walk_all(&mut cx, &mut Scope::empty(), Walk::fill());
            cx.end_pass_sized_turtle();
            list.end(&mut cx);
            cx.end_pass(&pass);
        }
        let mut bar = host.bar.borrow_mut::<ShellBar>().unwrap();
        let [overlay] = bar.drawn[..] else { panic!("one overlay: {:?}", bar.drawn) };
        assert_eq!((overlay.pos.y, overlay.pos.x + overlay.size.x), (0.0, size.x));
        assert!(overlay.size.x < 340.0, "{overlay:?}");
        assert!(bar.hits.iter().all(|(_, _, r)| r.pos.x >= overlay.pos.x && r.size.y == CORNER_HEIGHT));
        let shown: Vec<BarModule> = bar.hits.iter().map(|(_, m, _)| *m).collect();
        for module in [BarModule::Network, BarModule::Monitor, BarModule::ControlCenter, BarModule::Clock] {
            assert!(shown.contains(&module), "{module:?} in {shown:?}");
        }
        assert!(!shown.iter().any(|m| matches!(m, BarModule::Menu | BarModule::Space(_) | BarModule::ActiveWindow)));
        assert_eq!(bar.module_at(dvec2(size.x - 0.5, 0.0)), Some(BarModule::Clock));
        for x in [0.0, 20.0, 960.0, overlay.pos.x - 1.0] {
            assert!(!bar.covers(dvec2(x, 4.0)) && bar.module_at(dvec2(x, 4.0)).is_none());
        }
        assert!(!bar.covers(dvec2(size.x - 5.0, CORNER_HEIGHT)));
        // the empty tip of the slope is on the overlay, and no button
        let mut over = |bar: &mut ShellBar, abs| {
            host.cx.set_cursor(MouseCursor::Default);
            let (window_id, modifiers, time) = (CxWindowPool::id_zero(), KeyModifiers::default(), 0.0);
            let event = Event::MouseMove(MouseMoveEvent { abs, lock_delta: Vec2d::default(), window_id, modifiers, handled: Default::default(), time });
            bar.handle_event(&mut host.cx, &event, &mut Scope::empty());
            host.cx.mouse_cursor()
        };
        let clock = bar.module_rect(0, BarModule::Clock).unwrap().center();
        let tip = overlay.pos + dvec2(CORNER_WING - CORNER_TUCK - 2.0, 0.5);
        assert!(bar.covers(tip) && bar.module_at(tip).is_none());
        assert_eq!(over(&mut bar, clock), MouseCursor::Hand);
        assert_eq!(over(&mut bar, tip), MouseCursor::Default);
        // a press ends the hover's tooltip, which would cover what the press opens; the next item has its own
        let mut pointer = |bar: &mut ShellBar, module, press| {
            let abs = bar.module_rect(0, module).unwrap().center();
            let (window_id, modifiers, time) = (CxWindowPool::id_zero(), KeyModifiers::default(), 0.0);
            let event = if press {
                Event::MouseDown(MouseDownEvent { abs, button: MouseButton::PRIMARY, window_id, modifiers, handled: Default::default(), time })
            } else {
                Event::MouseMove(MouseMoveEvent { abs, lock_delta: Vec2d::default(), window_id, modifiers, handled: Default::default(), time })
            };
            bar.handle_event(&mut host.cx, &event, &mut Scope::empty());
        };
        pointer(&mut bar, BarModule::Clock, false);
        assert!(bar.hover == Some((0, BarModule::Clock)) && !bar.hover_pressed);
        pointer(&mut bar, BarModule::Clock, true);
        pointer(&mut bar, BarModule::Clock, false);
        assert!(bar.hover_pressed);
        pointer(&mut bar, BarModule::ControlCenter, false);
        assert!(!bar.hover_pressed);
        pointer(&mut bar, BarModule::Network, true);
        assert_eq!(bar.hover, Some((0, BarModule::Network)));
    }

    #[test]
    fn drawn_segments_skip_the_spanned_screens() {
        let r = rect(0.0, 0.0, 5760.0, 26.0);
        let all = segment_rects(r, &[(0.0, 1920.0), (1920.0, 3840.0), (3840.0, 5760.0)]);
        // Nothing spanned: every segment.
        let none = [seg(0.0, 1920.0, false), seg(1920.0, 3840.0, false), seg(3840.0, 5760.0, false)];
        assert_eq!(drawn_segments(r, &none), vec![(0, all[0]), (1, all[1]), (2, all[2])]);
        // A span over the first two: only the third, at its own index (a
        // click there still means screen 2).
        let spanned = [seg(0.0, 1920.0, true), seg(1920.0, 3840.0, true), seg(3840.0, 5760.0, false)];
        assert_eq!(drawn_segments(r, &spanned), vec![(2, all[2])]);
        // A span over all of them: nothing.
        let every = [seg(0.0, 1920.0, true), seg(1920.0, 3840.0, true), seg(3840.0, 5760.0, true)];
        assert!(drawn_segments(r, &every).is_empty());
        // No segment, or one, is the whole strip, never hidden.
        assert_eq!(drawn_segments(r, &[]), vec![(0, r)]);
        assert_eq!(drawn_segments(r, &[seg(0.0, 1920.0, true)]), vec![(0, r)]);
    }
}
