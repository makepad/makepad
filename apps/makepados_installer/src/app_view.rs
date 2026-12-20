//! The installer's state and behaviour behind the `InstallerShell` layout
//! (`panels.rs`): Dry Run or live, the one-screen flow (Setup → Installing
//! → Done), the USB-C Console, Uninstall and Startup OS sub-views
//! (`startup_view.rs`), and the two workers.
//! The other devices (USB sticks, x86-64 PCs, Pi 5, Rigol DHO800/DHO900) are
//! `rigol` (`rigol_view.rs`), called from start, drain, actions and render.
//!
//! Per frame nothing runs. Per event the two workers' channels are drained
//! with `try_recv` (at most `EVENT_BUDGET` each) and the widgets are written
//! only when something arrived or an action changed state. The console and
//! the install log are bounded (`CONSOLE_LINES`, `INSTALL_LOG_LINES`) and
//! their labels are rewritten only when they changed (both follow their end
//! with `auto_tail`); the console label shows its newest `CONSOLE_SHOWN`
//! lines, Copy Log takes all of them.

use crate::apfs_bar::ApfsBarView;
use crate::rigol_view::FolderPick;
use crate::usb_worker::{sim_scratch, UsbCmd, UsbEvent, UsbWorker};
use crate::worker::{
    dedicated_store_gib, short_error_summary, DedicatedInstall, InstallerCmd, InstallerEvent, InstallerWorker,
};
use makepad_os_apple_installer::{
    build_install_plan_with_ipsw_confirmation, check_volume_name, format_1tr_qr_payload,
    ActivationSummary, ApfsContainer, BootOutcome, DiscoveredPayloads, ExistingEmptyStub, ExistingBlessedStub, DedicatedStage1UpdateRequest, HostInfo,
    InstallRequest, InstallerError, LocalPolicyReadiness, ResizeLimits, ResolvedTarget, Stage1PingInfo, StubMode,
    UninstallRequest, UsbPortInfo, VerifiedPayload, DEFAULT_STUB_CONTAINER_GIB, GO_SCRIPT, SHORT_1TR,
};
use makepad_widgets::makepad_platform::file_dialogs::{FileDialog, FileDialogAction};
use makepad_widgets::*;
use std::collections::VecDeque;
use std::path::PathBuf;

pub const EVENT_BUDGET: usize = 128;
const INSTALL_LOG_LINES: usize = 500;
const CONSOLE_LINES: usize = 2000;
pub(crate) const CONSOLE_SHOWN: usize = 400;
pub(crate) const MACOS_HEADROOM_GIB: u64 = 30;
/// The "Space for MakepadOS" choices, in GiB.
pub(crate) const MIN_SPACE_GIB: u64 = 16;
pub(crate) const DEFAULT_SPACE_GIB: u64 = 64;
/// The name a new MakepadOS boot stub gets.
const NEW_VOLUME: &str = makepad_os_apple_installer::DEFAULT_STUB_NAME;
/// Advanced's boot setup choices, in its drop-down's order.
pub(crate) const STUB_CHOICES: [StubMode; 4] =
    [StubMode::DedicatedStubLocal, StubMode::ExistingStub, StubMode::LocalHostClone, StubMode::GuidedRecovery];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Screen {
    #[default]
    Setup,
    Installing,
    Done,
    Console,
    Uninstall,
    Startup,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopyButton {
    Command,
    Diskutil,
    Log,
}

/// Whether the mode is locked to Simulation by `--simulate` or
/// `MAKEPAD_APPLE_INSTALLER_SIMULATE=1`.
pub fn simulation_locked() -> bool {
    std::env::args().any(|a| a == "--simulate") || std::env::var("MAKEPAD_APPLE_INSTALLER_SIMULATE").as_deref() == Ok("1")
}

pub(crate) fn mode_min_gib(mode: StubMode) -> u64 {
    match mode {
        StubMode::ExistingStub => 0,
        StubMode::LocalHostClone | StubMode::IpswRangeFetch => 3,
        StubMode::GuidedRecovery => 20,
        StubMode::DedicatedStubLocal | StubMode::DedicatedStubIpsw => DEFAULT_STUB_CONTAINER_GIB,
    }
}

/// One entry of the Uninstall list: a dedicated stub container (removed
/// with its Store, the space going back to Macintosh HD) or a legacy
/// MakepadOS volume group inside Macintosh HD's container.
#[derive(Clone, Debug)]
pub(crate) struct Removal {
    pub name: String,
    pub device: String,
    pub stub_container: Option<String>,
    pub volume: Option<ResolvedTarget>,
}

pub(crate) fn short_hash(p: &VerifiedPayload) -> String {
    p.sha256[..6].iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn group_id(t: &ResolvedTarget) -> &str {
    if t.group_uuid.is_empty() { &t.system_uuid } else { &t.group_uuid }
}

#[derive(Default)]
pub struct AppView {
    pub(crate) started: bool,
    pub(crate) installer: Option<InstallerWorker>,
    pub(crate) usb: Option<UsbWorker>,
    pub(crate) pending: VecDeque<InstallerCmd>,
    pub(crate) pending_usb: VecDeque<UsbCmd>,
    pub(crate) simulated: bool,
    pub(crate) sim_locked: bool,
    pub(crate) screen: Screen,
    pub(crate) back: Screen,
    pub(crate) host: Option<HostInfo>,
    pub(crate) payloads: DiscoveredPayloads,
    pub(crate) discovered: bool,
    pub(crate) advanced: bool,
    pub(crate) stub_choice: usize,
    pub(crate) limits: Option<ResizeLimits>,
    pub(crate) existing_stub: Option<ExistingEmptyStub>,
    pub(crate) blessed_stub: Option<ExistingBlessedStub>,
    pub(crate) limits_error: String,
    pub(crate) admin_user: String,
    pub(crate) show_details: bool,
    pub(crate) volume_name: String,
    pub(crate) data_store_gib: u64,
    pub(crate) outcome: Option<BootOutcome>,
    pub(crate) activation: Option<ActivationSummary>,
    pub(crate) install_busy: bool,
    pub(crate) cancelling: bool,
    pub(crate) uninstall_busy: bool,
    pub(crate) sync_busy: bool,
    pub(crate) phase: String,
    pub(crate) phase_detail: String,
    pub(crate) percent: u8,
    pub(crate) install_log: VecDeque<String>,
    pub(crate) install_log_dirty: bool,
    pub(crate) status: String,
    pub(crate) ports: Vec<UsbPortInfo>,
    pub(crate) port_index: usize,
    pub(crate) connected: Option<UsbPortInfo>,
    pub(crate) ping: Option<Stage1PingInfo>,
    pub(crate) console: VecDeque<String>,
    pub(crate) console_partial: String,
    pub(crate) console_dirty: bool,
    pub(crate) adt: Option<Vec<u8>>,
    pub(crate) adt_text: String,
    pub(crate) hotload_busy: bool,
    pub(crate) hotload_percent: u8,
    pub(crate) hotload_text: String,
    pub(crate) rollback_index: usize,
    pub(crate) rollback_text: String,
    pub(crate) rb_details: bool,
    pub(crate) copied: Option<(Timer, CopyButton)>,
    pub(crate) disk_poll: Timer,
    pub(crate) disk_refreshing: bool,
    pub(crate) rigol: crate::rigol_view::RigolView,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) vm: crate::vm_view::VmView,
    pub(crate) startup: crate::startup_view::StartupState,
}

impl AppView {
    pub fn started(&self) -> bool {
        self.started
    }

    pub fn start(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        if std::mem::replace(&mut self.started, true) {
            return;
        }
        self.sim_locked = simulation_locked();
        self.simulated = self.sim_locked;
        self.volume_name = NEW_VOLUME.into();
        self.admin_user = std::env::var("USER").unwrap_or_default();
        match InstallerWorker::start() {
            Ok(w) => self.installer = Some(w),
            Err(e) => self.status = format!("Could not start the installer worker: {e}"),
        }
        match UsbWorker::start(self.simulated) {
            Ok(w) => self.usb = Some(w),
            Err(e) => self.status = format!("Could not start the USB-C worker: {e}"),
        }
        self.rigol.start(self.sim_locked);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.vm.start(cx, ui) { self.rigol.select_target(crate::target::InstallerTarget::VmImage); }
        self.scan();
        self.disk_poll = cx.start_interval(2.0);
        self.render(cx, ui);
    }

    /// An install, uninstall or kernel hotload is in flight: closing now
    /// could leave a half-written target.
    pub fn is_busy(&self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.vm.busy() { return true; }
        self.install_busy
            || self.uninstall_busy
            || self.sync_busy
            || self.hotload_busy
            || self.startup.busy
            || self.rigol.is_busy()
    }

    pub fn close_blocked(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.vm.busy() {
            self.vm.close_blocked(cx, ui);
            return;
        }
        let why = "A job is still running: cancel it or wait for it to finish before closing.";
        if self.rigol.busy == Some(crate::rigol_worker::RigolJob::RaspberryPi5) {
            self.rigol.status = "Please wait for the Pi 5 job to finish before closing.".into();
        } else if self.rigol.target != crate::target::InstallerTarget::AppleSilicon {
            self.rigol.status = why.into();
        } else if self.screen == Screen::Console {
            self.console_text(&format!("[companion] {why}\n"));
        } else if self.screen == Screen::Uninstall {
            self.rollback_text = why.into();
        } else if self.screen == Screen::Startup {
            self.startup.status = why.into();
        } else {
            self.status = why.into();
        }
        self.render(cx, ui);
    }

    pub fn shutdown(&mut self) {
        let _ = std::fs::remove_dir_all(sim_scratch(""));
    }

    pub(crate) fn send(&mut self, cmd: InstallerCmd) {
        self.pending.push_back(cmd);
        self.flush_pending();
    }

    fn send_usb(&mut self, cmd: UsbCmd) {
        self.pending_usb.push_back(cmd);
        self.flush_pending();
    }

    fn flush_pending(&mut self) {
        while let (Some(cmd), Some(w)) = (self.pending.pop_front(), &self.installer) {
            if let Err(cmd) = w.send(cmd) {
                self.pending.push_front(cmd);
                break;
            }
        }
        while let (Some(cmd), Some(w)) = (self.pending_usb.pop_front(), &self.usb) {
            if let Err(cmd) = w.send(cmd) {
                self.pending_usb.push_front(cmd);
                break;
            }
        }
    }

    fn scan(&mut self) {
        self.activation = None;
        self.limits = None;
        self.existing_stub = None;
        self.blessed_stub = None;
        self.limits_error.clear();
        self.send(InstallerCmd::Scan { simulated: self.simulated });
        self.discover(vec![]);
    }

    fn discover(&mut self, extra_paths: Vec<PathBuf>) {
        self.discovered = false;
        self.send(InstallerCmd::DiscoverPayloads { extra_paths });
    }

    fn log(&mut self, line: String) {
        if self.install_log.len() == INSTALL_LOG_LINES {
            self.install_log.pop_front();
        }
        self.install_log.push_back(line);
        self.install_log_dirty = true;
    }

    fn console_text(&mut self, chunk: &str) {
        self.console_partial.push_str(chunk);
        while let Some(at) = self.console_partial.find('\n') {
            let line: String = self.console_partial.drain(..=at).collect();
            if self.console.len() == CONSOLE_LINES {
                self.console.pop_front();
            }
            self.console.push_back(line.trim_end_matches(['\r', '\n']).into());
        }
        self.console_dirty = true;
    }

    /// The dedicated 4 GiB boot stub unless Advanced picks another way.
    pub(crate) fn mode(&self) -> StubMode {
        STUB_CHOICES[self.stub_choice.min(STUB_CHOICES.len() - 1)]
    }

    pub(crate) fn is_dedicated(&self) -> bool {
        matches!(self.mode(), StubMode::DedicatedStubLocal | StubMode::DedicatedStubIpsw)
    }

    fn boot_container(&self) -> Option<&ApfsContainer> {
        let h = self.host.as_ref()?;
        h.containers.iter().find(|c| c.reference == h.boot_volume.container)
    }

    pub(crate) fn space_fits(&self, gib: u64) -> bool {
        if self.is_dedicated() {
            if self.existing_empty_stub() || self.updating_stub() {
                return true;
            }
            return match (&self.limits, self.boot_container()) {
                (Some(l), Some(c)) => l.new_boot_size(c, DEFAULT_STUB_CONTAINER_GIB, dedicated_store_gib(gib)).is_ok(),
                _ => false,
            };
        }
        gib <= self.max_store_gib()
    }

    pub(crate) fn planned_bytes(&self) -> u64 {
        if self.is_dedicated() && !self.updating_stub() && !self.existing_empty_stub() && self.name_in_use().is_none() && self.space_fits(self.data_store_gib) {
            self.data_store_gib.max(DEFAULT_STUB_CONTAINER_GIB) << 30
        } else {
            0
        }
    }

    pub(crate) fn name_in_use(&self) -> Option<String> {
        if self.is_dedicated() && (self.existing_empty_stub() || self.updating_stub()) {
            return None;
        }
        let data = format!("{}-Data", self.volume_name);
        let h = self.host.as_ref()?;
        h.containers
            .iter()
            .flat_map(|c| &c.volumes)
            .find(|v| v.name.eq_ignore_ascii_case(&self.volume_name) || v.name.eq_ignore_ascii_case(&data))
            .map(|_| format!("{} is already on this Mac: uninstall it first.", self.volume_name))
    }

    pub(crate) fn outcome(&self) -> BootOutcome {
        self.outcome.unwrap_or(BootOutcome::Raw)
    }

    pub(crate) fn target(&self) -> Option<&ResolvedTarget> {
        self.host.as_ref()?.candidates.iter().find(|t| t.volume_name.eq_ignore_ascii_case(&self.volume_name))
    }

    pub(crate) fn free_gib(&self) -> u64 {
        self.boot_container().map_or(0, |c| c.free >> 30)
    }

    /// The largest space for MakepadOS that still leaves macOS its headroom.
    pub(crate) fn max_store_gib(&self) -> u64 {
        self.free_gib().saturating_sub(MACOS_HEADROOM_GIB + mode_min_gib(self.mode()))
    }

    /// Exact selectable `[min, max]` GiB range for the space slider, respecting
    /// `diskutil`'s live resize limits and macOS's 30 GiB headroom.
    pub(crate) fn space_bounds_gib(&self) -> (u64, u64) {
        let ceiling = self.free_gib().saturating_sub(MACOS_HEADROOM_GIB);
        let floor = mode_min_gib(self.mode()).max(1);
        let max_fit = (floor..=ceiling).rev().find(|&g| self.space_fits(g)).unwrap_or(0);
        if max_fit == 0 {
            return (0, 0);
        }
        let min_fit = MIN_SPACE_GIB.max(floor).min(max_fit);
        (min_fit, max_fit)
    }

    /// Keeps the chosen space inside the disk's live selectable range,
    /// defaulting to 64 GiB (clamped to `[min, max]`) on first scan.
    fn fit_store(&mut self) {
        let (lo, hi) = self.space_bounds_gib();
        if hi == 0 {
            self.data_store_gib = 0;
        } else if self.data_store_gib == 0 || !self.space_fits(self.data_store_gib) {
            self.data_store_gib = DEFAULT_SPACE_GIB.clamp(lo, hi);
        } else {
            self.data_store_gib = self.data_store_gib.clamp(lo, hi);
        }
    }

    /// Why the install button is off, if it is.
    pub(crate) fn blocker(&self) -> Option<String> {
        if self.is_busy() {
            return Some("A job is running.".into());
        }
        if self.host.is_none() {
            return Some("Looking at this Mac…".into());
        }
        if self.payloads.raw.is_none() {
            return Some(if self.discovered { "Installer files needed." } else { "Looking for the installer files…" }.into());
        }
        if let Err(e) = check_volume_name(&self.volume_name) {
            return Some(e.to_string());
        }
        if self.updating_stub() {
            return None;
        }
        if self.is_dedicated() {
            if self.limits.is_none() {
                return Some(if self.limits_error.is_empty() { "Checking free space…" } else { "Could not check free space." }.into());
            }
            if let Some(why) = self.name_in_use() {
                return Some(why);
            }
            if !self.space_fits(self.data_store_gib) {
                return Some(format!("Not enough free space: macOS keeps {MACOS_HEADROOM_GIB} GiB."));
            }
        }
        None
    }

    // ---- worker events ------------------------------------------------

    /// Drains both workers; true when anything arrived.
    pub fn drain(&mut self, cx: &mut Cx, ui: &WidgetRef) -> bool {
        self.flush_pending();
        let mut any = false;
        for _ in 0..EVENT_BUDGET {
            let Some(e) = self.installer.as_ref().and_then(|w| w.try_recv()) else { break };
            any = true;
            self.installer_event(cx, ui, e);
        }
        for _ in 0..EVENT_BUDGET {
            let Some(e) = self.usb.as_ref().and_then(|w| w.try_recv()) else { break };
            any = true;
            self.usb_event(e);
        }
        any |= self.rigol.drain();
        if any {
            self.render(cx, ui);
        }
        any
    }

    fn installer_event(&mut self, cx: &mut Cx, ui: &WidgetRef, e: InstallerEvent) {
        match e {
            InstallerEvent::HostScanned(Ok(host)) => {
                if host.simulated != self.simulated {
                    return; // an answer to the other mode's scan
                }
                if let Some(c) = host.containers.iter().find(|c| c.reference == host.boot_volume.container) {
                    if let Some(mut bar) = ui.widget(cx, ids!(apfs_bar)).borrow_mut::<ApfsBarView>() {
                        bar.set_container(cx, c, &host.boot_volume);
                    }
                }
                self.status.clear();
                self.rollback_index = 0;
                self.host = Some(host);
                if self.mode() == StubMode::ExistingStub {
                    self.pick_existing(cx, ui);
                }
                self.fit_store();
            }
            InstallerEvent::LimitsRead { simulated, limits, existing_stub, blessed_stub } => {
                if simulated != self.simulated {
                    return;
                }
                match limits {
                    Ok(l) => self.limits = Some(l),
                    Err(e) => self.limits_error = e.to_string(),
                }
                self.blessed_stub = blessed_stub;
                self.select_blessed_stub(cx, ui);
                self.existing_stub = existing_stub;
                self.fit_store();
                self.refresh_startup();
            }
            InstallerEvent::DiskRefreshed { host, limits, existing_stub, blessed_stub } => {
                self.disk_refreshing = false;
                if self.simulated || self.is_busy() {
                    return;
                }
                if let Ok(h) = host {
                    if let Some(c) = h.containers.iter().find(|c| c.reference == h.boot_volume.container) {
                        if let Some(mut bar) = ui.widget(cx, ids!(apfs_bar)).borrow_mut::<ApfsBarView>() {
                            bar.set_container(cx, c, &h.boot_volume);
                        }
                    }
                    self.host = Some(h);
                }
                if let Ok(l) = limits {
                    self.limits = Some(l);
                    self.limits_error.clear();
                }
                self.blessed_stub = blessed_stub;
                self.select_blessed_stub(cx, ui);
                self.existing_stub = existing_stub;
                self.fit_store();
                self.refresh_startup();
            }
            InstallerEvent::HostScanned(Err(e)) => {
                self.host = None;
                self.status = format!("Scan failed: {e}");
                self.log(self.status.clone());
            }
            InstallerEvent::PayloadsFound(found) => {
                let n = [&found.raw, &found.macho, &found.kernel].iter().filter(|p| p.is_some()).count();
                self.log(format!("Payload discovery: {n} of 3 found"));
                self.payloads = found;
                self.discovered = true;
            }
            InstallerEvent::PayloadVerified(_, Err(e)) => {
                self.log(format!("Payload rejected: {e}"));
                self.status = "These installer files cannot be used.".into();
            }
            InstallerEvent::PayloadVerified(_, Ok(p)) => self.log(format!("Verified {}", p.path.display())),
            InstallerEvent::Progress(p) => {
                self.phase = p.phase;
                self.phase_detail = if p.detail == self.phase { String::new() } else { p.detail };
                self.percent = p.percent.min(100);
            }
            InstallerEvent::LogLine(line) => self.log(line),
            InstallerEvent::InstallComplete(result) => {
                self.install_busy = false;
                self.cancelling = false;
                match result {
                    Ok(a) => {
                        self.status.clear();
                        self.phase_detail.clear();
                        self.activation = Some(a);
                        if self.screen == Screen::Installing {
                            self.screen = Screen::Done;
                        }
                    }
                    Err(e) => {
                        let full = e.to_string();
                        for line in full.lines() {
                            self.log(line.to_owned());
                        }
                        self.phase = if matches!(e, InstallerError::Cancelled) {
                            "Install cancelled".into()
                        } else {
                            "Install stopped".into()
                        };
                        self.phase_detail.clear();
                        self.status = short_error_summary(&e, &full);
                    }
                }
            }
            InstallerEvent::UninstallComplete(result) => {
                self.uninstall_busy = false;
                self.rollback_text = match result {
                    Ok(s) => {
                        self.scan();
                        s
                    }
                    Err(e) => format!("Removal refused: {e}"),
                };
            }
            InstallerEvent::StartupSet { result, host } => self.startup_done(result, host),
            InstallerEvent::OwnerDeclined => self.owner_declined(),
            InstallerEvent::HostAssetsSynced(result) => {
                self.sync_busy = false;
                self.status = match result {
                    Ok(summary) => summary,
                    Err(e) => short_error_summary(&e, &e.to_string()),
                };
            }
        }
    }

    fn usb_event(&mut self, e: UsbEvent) {
        match e {
            UsbEvent::PortsChanged(ports) => {
                self.port_index = ports.iter().position(|p| p.is_makepad).unwrap_or(0);
                self.ports = ports;
            }
            UsbEvent::Connected(p) => {
                self.console_text(&format!("[companion] connected to {}\n", p.path.display()));
                self.connected = Some(p);
            }
            UsbEvent::Disconnected(why) => {
                self.console_text(&format!("[companion] {why}\n"));
                self.connected = None;
                self.ping = None;
                self.hotload_busy = false;
            }
            UsbEvent::ConsoleChunk(text) => self.console_text(&text),
            UsbEvent::PingResult(Ok(p)) => {
                self.console_text(&crate::panels::format_ping_log(&p));
                self.ping = Some(p);
            }
            UsbEvent::PingResult(Err(e)) => self.console_text(&format!("[companion] ping failed: {e}\n")),
            UsbEvent::AdtPulled(Ok((bytes, s, path))) => {
                self.adt_text = format!(
                    "T{:04x} · board 0x{:x} · {} die(s)\nAIC {}  WDT {}  UART {}  USB-DFU {}  PMGR {}\nsaved {}",
                    s.chip_id,
                    s.board_id,
                    s.die_count,
                    if s.aic.is_some() { "✓" } else { "✗" },
                    s.wdt.iter().flatten().count(),
                    if s.s5l_uart.is_some() || s.dockchannel_uart.is_some() { "✓" } else { "✗" },
                    if s.usb_dfu.is_some() { "✓" } else { "✗" },
                    s.pmgr.iter().flatten().count(),
                    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
                );
                self.console_text(&format!("[companion] ADT {} bytes saved to {}\n", bytes.len(), path.display()));
                self.adt = Some(bytes);
            }
            UsbEvent::AdtPulled(Err(e)) => self.adt_text = format!("ADT pull failed: {e}"),
            UsbEvent::FdtExported(Ok(p)) => self.console_text(&format!("[companion] FDT v17 written to {}\n", p.display())),
            UsbEvent::FdtExported(Err(e)) => self.console_text(&format!("[companion] FDT export failed: {e}\n")),
            UsbEvent::HotloadProgress(p, text) => {
                self.hotload_percent = p;
                self.hotload_text = text;
            }
            UsbEvent::HotloadDone(r) => {
                self.hotload_busy = false;
                self.hotload_text = match r {
                    Ok(n) => format!("Stage-1 acknowledged {n} bytes; the kernel is starting."),
                    Err(e) => format!("Hotload failed: {e}"),
                };
                let line = format!("[companion] {}\n", self.hotload_text);
                self.console_text(&line);
            }
        }
    }

    // ---- UI actions ---------------------------------------------------

    pub fn handle_event(&mut self, cx: &mut Cx, ui: &WidgetRef, event: &Event) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        self.vm.event(cx, ui, event, self.rigol.target == crate::target::InstallerTarget::VmImage);
        if let Some((timer, _)) = &self.copied {
            if timer.is_event(event).is_some() {
                self.copied = None;
                self.render(cx, ui);
            }
        }
        if self.disk_poll.is_event(event).is_some()
            && matches!(self.screen, Screen::Setup | Screen::Startup)
            && !self.is_busy()
            && !self.simulated
            && !self.disk_refreshing
            && self.pending.is_empty()
        {
            self.disk_refreshing = true;
            self.send(InstallerCmd::RefreshDisk);
        }
        if matches!(event, Event::Shutdown) {
            self.shutdown();
        }
        self.drain(cx, ui);
    }

    fn copy(&mut self, cx: &mut Cx, which: CopyButton, text: &str) {
        cx.copy_to_clipboard(text);
        if let Some((t, _)) = self.copied.take() {
            cx.stop_timer(t);
        }
        self.copied = Some((cx.start_timeout(2.0), which));
    }

    pub fn handle_actions(&mut self, cx: &mut Cx, ui: &WidgetRef, actions: &Actions) {
        if ui.button(cx, ids!(console_link)).clicked(actions) || ui.button(cx, ids!(open_console)).clicked(actions) {
            self.back = self.screen;
            self.screen = Screen::Console;
        }
        if ui.button(cx, ids!(uninstall_link)).clicked(actions) || ui.button(cx, ids!(adv_uninstall)).clicked(actions) {
            self.back = self.screen;
            self.screen = Screen::Uninstall;
        }
        // The installed card's Reboot opens Startup OS on MakepadOS: the restart is confirmed there.
        let reboot = ui.button(cx, ids!(reboot_makepados)).clicked(actions) || ui.button(cx, ids!(reboot_quiet)).clicked(actions);
        if reboot && self.startup.disks.as_ref().is_some_and(|d| d.makepados_ready) {
            self.startup.os = makepad_os_apple_installer::StartupOs::MakepadOs;
            self.startup.picked = true;
        }
        if reboot || ui.button(cx, ids!(startup_link)).clicked(actions) {
            self.back = self.screen;
            self.screen = Screen::Startup;
        }
        for action in actions {
            match action.downcast_ref::<FileDialogAction>() {
                Some(FileDialogAction::FolderSelected(dir)) => match self.rigol.folder_pick.take() {
                    Some(FolderPick::ApplePayload) => {
                        ui.text_input(cx, ids!(payload_dir)).set_text(cx, &dir.to_string_lossy());
                        self.status.clear();
                        self.discover(vec![dir.clone()]);
                    }
                    Some(pick) => self.rigol.folder_chosen(cx, ui, pick, dir),
                    None => {}
                },
                Some(FileDialogAction::FolderCancelled) => self.rigol.folder_pick = None,
                _ => {}
            }
        }
        if ui.button(cx, ids!(console_back)).clicked(actions)
            || ui.button(cx, ids!(uninstall_back)).clicked(actions)
            || ui.button(cx, ids!(startup_back)).clicked(actions)
        {
            self.screen = self.back;
        }
        self.setup_actions(cx, ui, actions);
        self.progress_actions(cx, ui, actions);
        self.done_actions(cx, ui, actions);
        self.usb_actions(cx, ui, actions);
        self.rollback_actions(cx, ui, actions);
        self.startup_actions(cx, ui, actions);
        self.rigol.handle_actions(cx, ui, actions);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.rigol.target == crate::target::InstallerTarget::VmImage {
            self.vm.actions(cx, ui, actions);
        }
        self.render(cx, ui);
    }

    fn setup_actions(&mut self, cx: &mut Cx, ui: &WidgetRef, actions: &Actions) {
        if let Some(t) = ui.slider(cx, ids!(size_slider)).slided(actions) {
            let (lo, hi) = self.space_bounds_gib();
            if hi >= lo && hi > 0 {
                let span = hi.saturating_sub(lo) as f64;
                let gib = (lo as f64 + t.clamp(0.0, 1.0) * span).round() as u64;
                self.data_store_gib = gib.clamp(lo, hi);
            }
        }
        if let Some(name) = ui.text_input(cx, ids!(volume_name)).changed(actions) {
            self.volume_name = name.trim().into();
            self.fit_store();
        }
        if ui.button(cx, ids!(change)).clicked(actions) {
            self.advanced = !self.advanced;
        }
        if let Some(i) = ui.drop_down(cx, ids!(stub_mode)).changed(actions) {
            let was_existing = self.mode() == StubMode::ExistingStub;
            self.stub_choice = i.min(STUB_CHOICES.len() - 1);
            if self.mode() == StubMode::ExistingStub {
                self.pick_existing(cx, ui);
            } else if was_existing {
                self.volume_name = NEW_VOLUME.into();
                ui.text_input(cx, ids!(volume_name)).set_text(cx, &self.volume_name);
            }
            self.select_blessed_stub(cx, ui);
            self.fit_store();
        }
        if ui.button(cx, ids!(auto_find)).clicked(actions) {
            let dir = ui.text_input(cx, ids!(payload_dir)).text();
            let extra = if dir.trim().is_empty() { vec![] } else { vec![PathBuf::from(dir.trim())] };
            self.discover(extra);
        }
        if ui.button(cx, ids!(choose_folder)).clicked(actions) && !self.is_busy() {
            self.rigol.folder_pick = Some(FolderPick::ApplePayload);
            cx.open_select_folder_dialog(FileDialog::new().set_title("Choose the MakepadOS installer files".to_string()));
        }
        let update = ui.button(cx, ids!(update)).clicked(actions) || ui.button(cx, ids!(update_primary)).clicked(actions);
        if update || ui.button(cx, ids!(primary)).clicked(actions) {
            self.run_install();
        }
        if ui.button(cx, ids!(sync_keys)).clicked(actions) && !self.is_busy() && self.updating_stub() {
            if let (Some(host), Some(stub)) = (self.host.clone(), self.blessed_stub.clone()) {
                self.sync_busy = true;
                self.status = "Copying Bluetooth firmware, macOS pairings, and DeskLink fleet keys…".into();
                self.send(InstallerCmd::SyncHostAssets { host: Box::new(host), stub });
            }
        }
    }

    /// Advanced chose an existing stub: the one with its Preboot policy.
    fn pick_existing(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        let ready = self.host.as_ref().and_then(|h| {
            h.candidates.iter().find(|t| matches!(t.preboot, LocalPolicyReadiness::Ready { .. }))
        });
        if let Some(t) = ready {
            self.volume_name = t.volume_name.clone();
            ui.text_input(cx, ids!(volume_name)).set_text(cx, &self.volume_name);
        }
    }

    /// The password dialog was cancelled: the job ended before it changed anything.
    fn owner_declined(&mut self) {
        const WHY: &str = "Cancelled: nothing was changed.";
        if std::mem::take(&mut self.install_busy) {
            self.cancelling = false;
            self.phase_detail.clear();
            self.status = WHY.into();
            self.log(WHY.into());
            if self.screen == Screen::Installing {
                self.screen = Screen::Setup;
            }
        }
        if std::mem::take(&mut self.uninstall_busy) {
            self.rollback_text = WHY.into();
        }
        if std::mem::take(&mut self.startup.busy) {
            self.startup.status = WHY.into();
        }
    }

    fn progress_actions(&mut self, cx: &mut Cx, ui: &WidgetRef, actions: &Actions) {
        if ui.button(cx, ids!(details)).clicked(actions) {
            self.show_details = !self.show_details;
        }
        if ui.button(cx, ids!(cancel)).clicked(actions) {
            if self.install_busy {
                if !self.cancelling {
                    self.cancelling = true;
                    self.phase = "Cancelling…".into();
                    self.phase_detail = "Stopping safely…".into();
                    if let Some(w) = &self.installer {
                        w.cancel();
                        self.log("Cancel requested".into());
                    }
                }
            } else {
                self.status.clear();
                self.phase_detail.clear();
                self.screen = Screen::Setup;
                self.scan();
            }
        }
    }

    fn start_progress(&mut self, simulated: bool, what: &str) {
        self.install_busy = true;
        self.cancelling = false;
        self.percent = 0;
        self.phase = "Starting…".into();
        self.phase_detail.clear();
        self.status.clear();
        self.show_details = false;
        self.screen = Screen::Installing;
        self.log(format!("{}Staging MakepadOS on {what}", if simulated { "Dry run: " } else { "" }));
    }

    fn run_install(&mut self) {
        if let Some(why) = self.blocker() {
            self.status = why;
            return;
        }
        if self.is_dedicated() {
            return self.run_dedicated_install();
        }
        let (Some(host), Some(raw)) = (&self.host, self.payloads.raw.clone()) else { return };
        let req = InstallRequest {
            mode: self.mode(),
            volume_name: self.volume_name.clone(),
            min_free_gib: self.data_store_gib,
            raw,
            macho: self.payloads.macho.clone(),
            kernel: self.payloads.kernel.clone(),
            ipsw_url: None,
        };
        match build_install_plan_with_ipsw_confirmation(host, req, None) {
            Ok(plan) => {
                self.start_progress(plan.simulated, &plan.volume_name.clone());
                self.send(InstallerCmd::RunInstall(plan));
            }
            Err(e) => self.status = format!("Not ready: {e}"),
        }
    }

    fn run_dedicated_install(&mut self) {
        if self.updating_stub() {
            let (Some(host), Some(stub), Some(raw)) = (self.host.clone(), self.blessed_stub.clone(), self.payloads.raw.clone()) else { return };
            let req = DedicatedStage1UpdateRequest { stub_name: self.volume_name.clone(), raw,
                macho: self.payloads.macho.clone(), kernel: self.payloads.kernel.clone(), store: self.payloads.store.clone(), refresh_firmware: self.firmware_stale() };
            self.start_progress(host.simulated, &stub.stub_name);
            self.send(InstallerCmd::RunDedicatedStage1Update { host: Box::new(host), stub, req });
            return;
        }
        let (Some(host), Some(limits), Some(raw)) = (&self.host, &self.limits, self.payloads.raw.clone()) else { return };
        let job = DedicatedInstall {
            host: host.clone(), limits: limits.clone(), stub_name: self.volume_name.clone(),
            store_gib: dedicated_store_gib(self.data_store_gib), admin_user: self.admin_user.clone(),
            raw, macho: self.payloads.macho.clone(), kernel: self.payloads.kernel.clone(), store: self.payloads.store.clone(),
        };
        let what = format!("a {DEFAULT_STUB_CONTAINER_GIB} GiB boot stub {} + {} GiB Store", job.stub_name, job.store_gib);
        self.start_progress(job.host.simulated, &what);
        self.send(InstallerCmd::RunDedicatedInstall(Box::new(job)));
    }

    fn done_actions(&mut self, cx: &mut Cx, ui: &WidgetRef, actions: &Actions) {
        if let Some(on) = ui.check_box(cx, ids!(fallback)).changed(actions) {
            self.outcome = Some(if on { BootOutcome::Macho } else { BootOutcome::Raw });
        }
        if ui.button(cx, ids!(copy_cmd)).clicked(actions) {
            let text = self.commands().0;
            self.copy(cx, CopyButton::Command, &text);
        }
        if ui.button(cx, ids!(done_back)).clicked(actions) {
            self.screen = Screen::Setup;
            self.scan();
        }
    }

    pub(crate) fn commands(&self) -> (String, String, String) {
        let macho = self.outcome() == BootOutcome::Macho;
        if let Some(a) = &self.activation {
            let pick = |raw: &String, m: &String| if macho { m.clone() } else { raw.clone() };
            return (pick(&a.short_1tr_cmd_raw, &a.short_1tr_cmd_macho), pick(&a.exact_1tr_cmd_raw, &a.exact_1tr_cmd_macho), pick(&a.qr_payload_raw, &a.qr_payload_macho));
        }
        let suffix = if macho { " macho" } else { "" };
        if self.is_dedicated() {
            let cmd = format!("sh /Volumes/{}/{GO_SCRIPT}{suffix}", self.volume_name);
            let qr = format!("Shut down (not Restart). Wait 5s. Hold Power for Options > Utilities > Terminal.\n{cmd}");
            return (cmd.clone(), cmd, qr);
        }
        let dir = self.target().map_or_else(|| PathBuf::from(format!("/Volumes/{} - Data/MakepadOS", self.volume_name)), |t| t.staging_dir.clone());
        (format!("{SHORT_1TR}{suffix}"), format!("sh \"{}/{GO_SCRIPT}\"{suffix}", dir.display()), format_1tr_qr_payload(&self.volume_name, self.outcome()))
    }

    fn usb_actions(&mut self, cx: &mut Cx, ui: &WidgetRef, actions: &Actions) {
        if let Some(i) = ui.drop_down(cx, ids!(usb_port)).changed(actions) {
            self.port_index = i;
        }
        if ui.button(cx, ids!(usb_connect)).clicked(actions) {
            if self.connected.is_some() {
                self.send_usb(UsbCmd::Disconnect);
            } else if let Some(p) = self.ports.get(self.port_index).cloned() {
                self.send_usb(UsbCmd::Connect(p));
            }
        }
        if ui.button(cx, ids!(usb_ping)).clicked(actions) {
            self.send_usb(UsbCmd::Ping);
        }
        if ui.button(cx, ids!(usb_reboot)).clicked(actions) {
            self.send_usb(UsbCmd::Reboot);
        }
        if ui.button(cx, ids!(copy_log)).clicked(actions) {
            let text = self.console.iter().map(String::as_str).collect::<Vec<_>>().join("\n");
            self.copy(cx, CopyButton::Log, &text);
        }
        if ui.button(cx, ids!(clear_log)).clicked(actions) {
            self.console.clear();
            self.console_dirty = true;
        }
        let simulated = self.simulated;
        let out_dir = move || {
            if simulated {
                sim_scratch("")
            } else {
                std::env::var_os("HOME").map_or_else(std::env::temp_dir, |h| PathBuf::from(h).join("Downloads"))
            }
        };
        if ui.button(cx, ids!(pull_adt)).clicked(actions) {
            let dest = out_dir().join("makepad-live.adt");
            self.adt_text = "Pulling the ADT over USB-C…".into();
            self.send_usb(UsbCmd::PullAdt(dest));
        }
        if ui.button(cx, ids!(export_fdt)).clicked(actions) {
            if let Some(adt) = self.adt.clone() {
                let dest = out_dir().join("makepad-live.dtb");
                self.send_usb(UsbCmd::ExportFdt { adt, dest });
            }
        }
        if ui.button(cx, ids!(hotload)).clicked(actions) && !self.hotload_busy {
            match self.payloads.kernel.as_ref().map(|k| k.path.clone()) {
                Some(image) => {
                    self.hotload_busy = true;
                    self.hotload_percent = 0;
                    self.hotload_text = "Checking EL2 / MMU off…".into();
                    self.send_usb(UsbCmd::Hotload { image, dtb: None });
                }
                None => self.hotload_text = "No kernel image found: pick its folder under Advanced on the first screen.".into(),
            }
        }
    }

    fn rollback_actions(&mut self, cx: &mut Cx, ui: &WidgetRef, actions: &Actions) {
        if let Some(i) = ui.drop_down(cx, ids!(rb_target)).changed(actions) {
            self.rollback_index = i;
        }
        if ui.button(cx, ids!(rb_details)).clicked(actions) {
            self.rb_details = !self.rb_details;
        }
        if ui.button(cx, ids!(copy_diskutil)).clicked(actions) {
            if let Some(cmd) = self.rollback_command() {
                self.copy(cx, CopyButton::Diskutil, &cmd);
            }
        }
        if ui.button(cx, ids!(rb_run)).clicked(actions) && !self.is_busy() {
            let (Some(host), Some(r)) = (&self.host, self.rollback_target()) else { return };
            let confirmed = ui.text_input(cx, ids!(rb_confirm)).text();
            if confirmed != r.name || !ui.check_box(cx, ids!(rb_check)).active(cx) {
                self.rollback_text = format!("Type {} and tick the box to confirm.", r.name);
                return;
            }
            let simulated = host.simulated;
            if let Some(container_ref) = r.stub_container {
                self.uninstall_busy = true;
                self.rollback_text = format!("Removing {} and its Store…", r.name);
                self.send(InstallerCmd::RunUninstallStub { container_ref, name: r.name, simulated });
                return;
            }
            let Some(t) = r.volume else { return };
            let req = UninstallRequest {
                volume_name: t.volume_name.clone(),
                confirmed_name: confirmed,
                target_uuid_or_group: group_id(&t).into(),
                container_fingerprint: host.container_fingerprint,
                simulated,
            };
            self.uninstall_busy = true;
            self.rollback_text = format!("Removing {}…", req.volume_name);
            self.send(InstallerCmd::RunUninstall(req));
        }
    }

    // ---- render -------------------------------------------------------

    pub fn render(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        self.render_header(cx, ui);
        self.render_screens(cx, ui);
        ui.redraw(cx);
    }
}
