//! The USB stick, Pi 5, x86-64 PC and Rigol DHO800/DHO900 side of the installer:
//! the target switcher's state, the forms and jobs of the device tabs, and the
//! writes into `DevicePanel` (`rigol_panels.rs`). `AppView` owns one `RigolView`
//! and calls it from its start, drain, actions and render; the Apple Silicon
//! flow is untouched.
//!
//! Entering a tab runs its read-only look (the removable sticks, this PC's
//! firmware); every write waits for its button. The card shows one calm line
//! per job (`shown_status`); the full text, the previews and the log are in
//! Details.
//!
//! Per frame nothing runs. Per event the Rigol worker's channel is drained
//! with `try_recv` (at most `EVENT_BUDGET`), and the form is read from its
//! text inputs only when a button was pressed. The job log is bounded
//! (`LOG_LINES`) and its label is rewritten only when it changed.

use crate::app_view::EVENT_BUDGET;
use crate::pc_cli::parse_gb;
use crate::pc_dualboot::{self, DualAction, DualPlan, InstallOptions, Level, PcHost, Preflight};
use crate::pc_partitions::{PartKind, PartRequest};
use crate::rigol_worker::{
    boot_preview, PkgSummary, Release, RigolBoot, RigolCmd, RigolEvent, RigolJob, RigolWorker, Scope, SendError, UsbDest, DEFAULT_ADB_PORT,
    MAX_STRIKES,
};
use crate::rpi5_view::PiMode;
use crate::target::{InstallerTarget, UsbKind};
use crate::uefi_boot::{BootAction, FirmwareBoot, PcOs};
use crate::usb_stick::{HostOs, UsbDrive, UsbScan, WriteJob};
use crate::x86_esp_image::{mib, StagedPayload};
use makepad_widgets::makepad_platform::file_dialogs::{FileDialog, FileDialogAction};
use makepad_widgets::*;
use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

const LOG_LINES: usize = 300;
/// Tags the package picker, so its answer is not taken for another dialog's.
const PICK_PACKAGE: LiveId = id!(pick_rigol_package);

/// The folder dialog that is open: its answer carries no id of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderPick {
    ApplePayload,
    X86Payload,
    RigolBackup,
    PiRepo,
    PiKit,
}

/// The first sentence of a status, for the card's one line.
pub fn calm(text: &str) -> String {
    let end = [". ", ": ", "\n"].iter().filter_map(|stop| text.find(stop)).min();
    match end {
        Some(at) => format!("{}.", text[..at].trim_end_matches('.')),
        None => text.to_string(),
    }
}

/// The line a finished job leaves on its card.
fn done_line(job: RigolJob, dry_run: bool, ok: bool) -> String {
    let what = match job {
        RigolJob::X86Usb | RigolJob::UsbMake => "USB stick",
        RigolJob::Install | RigolJob::DualInstall => "Install",
        RigolJob::DualUninstall => "Uninstall",
        RigolJob::Backup => "Backup",
        RigolJob::Restore => "Restore",
        RigolJob::PushOverlay => "Push",
        RigolJob::PutWifiFw => "Wi-Fi firmware",
        RigolJob::BootSelect | RigolJob::PcSwitch => "Switch",
        _ => "Check",
    };
    match (ok, dry_run) {
        (false, _) => format!("{what} did not finish. See Details."),
        (true, true) => format!("{what}: dry run finished, nothing written."),
        (true, false) if what == "USB stick" => "Your USB stick is ready.".into(),
        (true, false) => format!("{what} finished."),
    }
}
pub(crate) const OVERLAY_PREFIX: &str = "/overlay/src/";

/// What a Rigol button asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RigolAction {
    Verify,
    UsbMake,
    Backup,
    Install,
    Restore,
    Ping,
    PutWifiFw,
    PushOverlay,
    BootSelect,
}

/// The Rigol panel's text inputs, read when a button is pressed.
#[derive(Clone, Debug, Default)]
pub struct RigolForm {
    pub pkg_path: String,
    pub pubkey: String,
    pub usb_out: String,
    pub ip: String,
    pub port: String,
    pub ota_key: String,
    pub backup_dir: String,
    /// The address MakepadOS answers at after an Ethernet install (`A.B.C.D/prefix`), or empty.
    pub net_ip: String,
    pub overlay_file: String,
    pub overlay_path: String,
}

impl RigolForm {
    fn read(cx: &mut Cx, ui: &WidgetRef) -> Self {
        let text = |path: &[LiveId]| ui.text_input(cx, path).text().trim().to_string();
        Self {
            pkg_path: text(ids!(rigol_pkg_path)),
            pubkey: text(ids!(rigol_pubkey)),
            usb_out: text(ids!(usb_img_out)),
            ip: text(ids!(rigol_ip)),
            port: text(ids!(rigol_port)),
            ota_key: text(ids!(rigol_ota_key)),
            backup_dir: text(ids!(rigol_backup_dir)),
            net_ip: text(ids!(rigol_net_ip)),
            overlay_file: text(ids!(rigol_overlay_file)),
            overlay_path: text(ids!(rigol_overlay_path)),
        }
    }

    fn scope(&self) -> Result<Scope, String> {
        let ip: Ipv4Addr = self.ip.parse().map_err(|_| "Enter the scope's IPv4 address (Utility › IO › LAN on the scope).".to_string())?;
        let adb_port = if self.port.is_empty() {
            DEFAULT_ADB_PORT
        } else {
            self.port.parse().map_err(|_| "The ADB port is a number (default 55555).".to_string())?
        };
        Ok(Scope { ip, adb_port })
    }

    fn ota_key(&self) -> Result<Option<String>, String> {
        match self.ota_key.as_str() {
            "" => Ok(None),
            // The canonical text of a phrase, however its words were typed.
            k => match makepad_os_core::ota_phrase::canonicalize_ota_key_text(k) {
                Some(key) => Ok(Some(key.as_str().to_string())),
                None => Err("The security phrase is the scope's six words. A key of 64 hexadecimal digits works too.".into()),
            },
        }
    }

    /// `A.B.C.D/prefix`, checked again in full by `dho900-img`.
    fn net_ip(&self) -> Result<Option<String>, String> {
        if self.net_ip.is_empty() {
            return Ok(None);
        }
        let ok = self.net_ip.split_once('/').is_some_and(|(ip, prefix)| {
            ip.parse::<Ipv4Addr>().is_ok() && prefix.parse::<u8>().is_ok_and(|p| (8..=30).contains(&p))
        });
        if ok {
            Ok(Some(self.net_ip.clone()))
        } else {
            Err("The MakepadOS address is IP/prefix, like 192.0.2.20/24 (or leave it empty).".into())
        }
    }

    fn required(value: &str, why: &str) -> Result<PathBuf, String> {
        if value.is_empty() {
            Err(why.into())
        } else {
            Ok(PathBuf::from(value))
        }
    }
}

/// The store key an overlay of `repo_path` (relative to the repository root) is pushed to.
pub fn overlay_key(repo_path: &str) -> Result<String, String> {
    let p = repo_path.trim().trim_start_matches("./");
    let safe = !p.is_empty()
        && !p.starts_with('/')
        && p.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'));
    let key = format!("{OVERLAY_PREFIX}{p}");
    if !safe || key.len() > makepad_os_core::store::STORE_MAX_KEY_LEN {
        return Err("The path in the repository is relative, like apps/commercial/dso/src/app.rs.".into());
    }
    Ok(key)
}

/// A self-contained prompt for a coding agent (Claude, Codex, Antigravity…)
/// that customises makepad-dso on the scope over Ethernet.
pub fn ai_prompt(ip: &str) -> String {
    let ip = if ip.is_empty() { "<scope IP>" } else { ip };
    format!(
        "You are helping me customise makepad-dso, the oscilloscope app MakepadOS runs on my Rigol DHO800/DHO900, live over Ethernet.

How it runs
- MakepadOS boots the scope from its own store and compiles makepad-dso on the device with the Relax Compiler. The source is the git pack in the store (/src); a file stored at /overlay/src/<repository path> replaces that file.
- The app's source is apps/commercial/dso in my Makepad checkout. The scope is at {ip}. The OTA key is in the environment variable MAKEPAD_OTA_KEY: never print it, write it to a file or put it in a commit.
- The installed MakepadOS keeps the stock Rigol firmware: after {MAX_STRIKES} failed boots the scope starts the stock firmware again.

The loop for each change
1. Make one small change in my checkout and check it on the desktop: makepad check -p makepad-dso
2. Push the changed file as an overlay (plain UTF-8 source, never --lz4): dho900-img ota put {ip} /overlay/src/<repository path> <file>
3. Warm-reboot the scope so makepad-dso recompiles with it (about 4 s): dho900-img ota reboot {ip}
   (ota start-jit only starts the Relax host when it is not running, as in Safe Mode; it refuses while makepad-dso runs.)
4. Read the scope's console: dho900-img ota console {ip} — fix and push again if it failed.
5. To undo a file, push its shipped version to the same key. apps/commercial/dso is its own git repository: take the file from the commit the release was built from in that checkout (git -C apps/commercial show <commit>:dso/<path> > file), then step 2. To drop every overlay, write the release's stick image again.

Safety rules
- Change UI, drawing, measurement and analysis code. Never write FPGA, power, clock or calibration registers, or values derived from them, unless you show me the exact register, the value and the source that documents it, and I say yes.
- Never run dho900-img install, install-pkg, uninstall, kexec, stage, commit or reboot-stock yourself; ask me.
- Tell me after each push what changed, how it looks on the scope and how to undo it.

Sharing: when I am happy with a change, write a change report with makepad change-report (docs/agents/change-report.md). I review and send it myself.
"
    )
}

#[derive(Default)]
pub struct RigolView {
    pub(crate) target: InstallerTarget,
    pub(crate) usb_kind: UsbKind,
    pub(crate) pi_mode: PiMode,
    pub(crate) details: bool,
    pub(crate) folder_pick: Option<FolderPick>,
    /// The card's line for the last job; `None` shows the first sentence of `status`.
    pub(crate) headline: Option<String>,
    worker: Option<RigolWorker>,
    pending: VecDeque<RigolCmd>,
    pub(crate) dry_run: bool,
    pub(crate) dry_locked: bool,
    pub(crate) busy: Option<RigolJob>,
    pub(crate) verified: Option<PkgSummary>,
    pub(crate) verify_error: String,
    pub(crate) status: String,
    pub(crate) ping_status: String,
    pub(crate) percent: u8,
    pub(crate) log: VecDeque<String>,
    log_dirty: bool,
    /// The Boot OS card: which firmware starts next, and whether the scope runs MakepadOS now.
    pub(crate) boot_target: RigolBoot,
    pub(crate) boot_from_makepados: bool,
    pub(crate) boot_preview: String,
    /// The x86-64 PC's boot selector: its scanned entries, the choice and the switch in flight.
    pub(crate) pc: Option<FirmwareBoot>,
    pub(crate) pc_os: PcOs,
    pub(crate) pc_next_only: bool,
    pc_pending: Option<(PcOs, BootAction)>,
    pub(crate) pc_status: String,
    /// This installer's own binary: the elevated USB write runs it in helper mode.
    exe: PathBuf,
    /// The x86-64 payload as typed, and the worker's checked, staged copy of it.
    pub(crate) x86_source: String,
    pub(crate) staged: Option<StagedPayload>,
    pub(crate) x86_check_error: String,
    /// The x86-64 stick card: a new image file (`x86_img_out`) or a stick.
    pub(crate) x86_to_stick: bool,
    pub(crate) x86_img_out: String,
    pub(crate) rigol_to_stick: bool,
    /// A new store gets the RTL8822BU adapter's files, downloaded when it is made.
    pub(crate) rigol_wifi_fw: bool,
    /// The removable USB drives shared by the x86-64, Pi 5 and Rigol cards, the one chosen and
    /// whether erasing it was confirmed (asked again for every write).
    pub(crate) usb: Option<UsbScan>,
    pub(crate) usb_pick: usize,
    pub(crate) usb_confirmed: bool,
    pub(crate) usb_status: String,
    /// The dual-boot card: the preflight, Dry Run's simulated PC and the run in flight.
    pub(crate) preflight: Option<Preflight>,
    pub(crate) sim_host: PcHost,
    pub(crate) boot_next_install: bool,
    /// Partitions of MakepadOS's own, with their sizes in GiB as typed; no home without a size.
    pub(crate) pc_partitions: bool,
    pub(crate) pc_store_gb: String,
    pub(crate) pc_home_gb: String,
    pub(crate) pc_shared_home: bool,
    pub(crate) pc_adopt: bool,
    pub(crate) dual_status: String,
    dual_pending: Option<DualPlan>,
}

impl RigolView {
    /// Dry Run is locked on with `--simulate`, as on the Mac tab; otherwise a write runs once
    /// its own confirmation and administrator prompt are given. A stick is the default
    /// destination; an image file is a choice under Details.
    pub fn start(&mut self, sim_locked: bool) {
        self.dry_run = sim_locked;
        self.pc_next_only = true;
        self.dry_locked = sim_locked;
        self.x86_to_stick = true;
        self.rigol_to_stick = true;
        self.exe = std::env::current_exe().unwrap_or_default();
        match RigolWorker::start() {
            Ok(w) => self.worker = Some(w),
            Err(e) => self.status = format!("Could not start the Rigol worker: {e}. Restart the installer."),
        }
    }

    /// The worker is gone: nothing queued will run, so nothing may stay busy (a busy job blocks
    /// closing the window).
    fn worker_stopped(&mut self) {
        self.worker = None;
        self.pending.clear();
        self.busy = None;
        self.status = "The Rigol worker has stopped: nothing more can run. Restart the installer.".into();
        let line = self.status.clone();
        self.log_line(line);
    }

    /// The verified-package card describes the package and key as they were typed; when either
    /// changes it no longer describes anything.
    pub fn inputs_changed(&mut self) {
        if self.verified.take().is_some() || !self.verify_error.is_empty() {
            self.verify_error.clear();
            self.status = "The package or key changed: verify the package again.".into();
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy.is_some()
    }

    pub fn select_target(&mut self, target: InstallerTarget) {
        if target != self.target {
            self.usb_confirmed = false;
        }
        self.target = target;
    }

    pub fn set_dry_run(&mut self, on: bool) {
        let dry_run = on || self.dry_locked;
        if dry_run != self.dry_run {
            // A scan of the simulated PC or stick says nothing about the real ones, and back.
            self.pc = None;
            self.preflight = None;
            self.usb = None;
            self.usb_confirmed = false;
            self.pc_status.clear();
            self.dual_status.clear();
            self.usb_status.clear();
            self.headline = Some(String::new());
        }
        self.dry_run = dry_run;
    }

    fn log_line(&mut self, line: String) {
        if self.log.len() == LOG_LINES {
            self.log.pop_front();
        }
        self.log.push_back(line);
        self.log_dirty = true;
    }

    /// The worker command for an action, or why it cannot run yet.
    pub fn plan(&self, action: RigolAction, form: &RigolForm) -> Result<RigolCmd, String> {
        if self.is_busy() {
            return Err("A Rigol job is running.".into());
        }
        let dry_run = self.dry_run;
        // A write is bound to the release on the card: its signer and manifest SHA-256.
        let verified = |need: fn(&PkgSummary) -> bool, missing: &str| -> Result<Release, String> {
            let s = self
                .verified
                .as_ref()
                .filter(|s| s.path == Path::new(&form.pkg_path) && s.pubkey_input == form.pubkey)
                .ok_or("Verify the package first.")?;
            if !need(s) {
                return Err(missing.into());
            }
            Ok(s.release())
        };
        Ok(match action {
            RigolAction::Verify => RigolCmd::Verify {
                pkg: RigolForm::required(&form.pkg_path, "Choose the signed .mkp-dho900 package.")?,
                pubkey: if form.pubkey.is_empty() { return Err("Enter the release public key (64 hex digits or its .pub file).".into()) } else { form.pubkey.clone() },
            },
            RigolAction::UsbMake => {
                let release = verified(PkgSummary::can_make_usb, "This package has no USB stick payload.")?;
                let (out, stick) = match self.rigol_to_stick {
                    true => (PathBuf::new(), Some(self.confirmed_drive()?)),
                    false => (RigolForm::required(&form.usb_out, "Choose where the USB image goes.")?, None),
                };
                RigolCmd::UsbMake { release, out, ota_key: form.ota_key()?, stick, wifi_fw: self.rigol_wifi_fw, dry_run }
            }
            RigolAction::Backup => RigolCmd::Backup {
                scope: form.scope()?,
                dir: RigolForm::required(&form.backup_dir, "Choose the stock backup folder.")?,
                dry_run,
            },
            RigolAction::Install => {
                let release = verified(PkgSummary::can_install_ethernet, "This package cannot install over Ethernet: it needs stage1-recovery.img, makepad-jit.elf, std-bundle and makepad.pack.")?;
                let scope = form.scope()?;
                let backup_dir = RigolForm::required(&form.backup_dir, "The stock backup folder is required: the install backs up first.")?;
                RigolCmd::Install { release, scope, backup_dir, ota_key: form.ota_key()?, net_ip: form.net_ip()?, wifi_fw: self.rigol_wifi_fw, dry_run }
            }
            RigolAction::Restore => RigolCmd::Restore {
                scope: form.scope()?,
                backup_dir: (!form.backup_dir.is_empty()).then(|| PathBuf::from(&form.backup_dir)),
                dry_run,
            },
            RigolAction::Ping => RigolCmd::Ping { scope: form.scope()?, ota_key: form.ota_key()?, dry_run },
            RigolAction::PutWifiFw => {
                let (scope, ota_key) = (form.scope()?, form.ota_key()?);
                if ota_key.is_none() && !dry_run {
                    return Err("Installing the Wi-Fi firmware needs the scope's security phrase.".into());
                }
                RigolCmd::PutWifiFw { scope, ota_key, dry_run }
            }
            RigolAction::PushOverlay => {
                let scope = form.scope()?;
                let ota_key = form.ota_key()?;
                if ota_key.is_none() && !dry_run {
                    return Err("Pushing needs the scope's security phrase.".into());
                }
                let file = RigolForm::required(&form.overlay_file, "Choose the changed file to push.")?;
                RigolCmd::PushOverlay { scope, ota_key, file, store_key: overlay_key(&form.overlay_path)?, dry_run }
            }
            RigolAction::BootSelect => self.boot_cmd(form)?,
        })
    }

    /// The Boot OS switch as chosen on the card. A running MakepadOS is asked over the signed
    /// OTA link, so only a switch to stock can start there; the stock firmware is reached over
    /// ADB and needs no key.
    pub fn boot_cmd(&self, form: &RigolForm) -> Result<RigolCmd, String> {
        let scope = form.scope()?;
        let from_makepados = self.boot_target == RigolBoot::Stock && self.boot_from_makepados;
        let ota_key = if from_makepados { form.ota_key()? } else { None };
        if from_makepados && ota_key.is_none() && !self.dry_run {
            return Err("A running MakepadOS switches to stock on a signed request: enter this scope's security phrase.".into());
        }
        Ok(RigolCmd::BootSelect { scope, target: self.boot_target, from_makepados, ota_key, dry_run: self.dry_run })
    }

    /// The card's command preview, from the form as typed.
    pub fn update_boot_preview(&mut self, form: &RigolForm) {
        self.boot_preview = match self.boot_cmd(form).and_then(|cmd| boot_preview(&cmd)) {
            Ok(text) => text,
            Err(why) => why,
        };
    }

    /// Queues an action; a refusal becomes the status line.
    pub fn request(&mut self, action: RigolAction, form: &RigolForm) {
        if self.worker.is_none() {
            self.status = "The Rigol worker is not running: restart the installer.".into();
            return;
        }
        match self.plan(action, form) {
            Ok(cmd) => {
                let what = match &cmd {
                    RigolCmd::Verify { pkg, .. } => format!("Verifying {}…", pkg.display()),
                    c if c.dry_run() => format!("Dry run: {:?}…", c.job()),
                    c => format!("{:?}…", c.job()),
                };
                self.percent = 0;
                self.log_line(what.clone());
                self.status = what;
                self.queue(cmd);
            }
            Err(why) => {
                self.headline = None;
                self.status = why;
            }
        }
    }

    fn queue(&mut self, cmd: RigolCmd) {
        self.headline = None;
        self.busy = Some(cmd.job());
        self.pending.push_back(cmd);
        self.flush();
    }

    /// Reads the PC's firmware boot entries (Dry Run: a simulated PC).
    pub fn request_pc_scan(&mut self) {
        if self.is_busy() || self.worker.is_none() {
            self.pc_status = "A job is running, or the worker stopped.".into();
            return;
        }
        self.pc_status = if self.dry_run { "Dry run: reading the simulated PC…".into() } else { "Reading this PC's boot entries…".into() };
        self.queue(RigolCmd::PcScan { dry_run: self.dry_run });
    }

    /// Set Default OS (`reboot` false) or Reboot into…, as the preview shows.
    pub fn request_pc_switch(&mut self, reboot: bool) {
        let action = BootAction::new(reboot, self.pc_next_only);
        let Some(boot) = self.pc.clone() else {
            self.pc_status = "Scan this PC first.".into();
            return;
        };
        if let Err(why) = boot.entry(self.pc_os) {
            self.pc_status = why;
            return;
        }
        if self.is_busy() || self.worker.is_none() {
            self.pc_status = "A job is running, or the worker stopped.".into();
            return;
        }
        self.pc_pending = Some((self.pc_os, action));
        self.pc_status = if self.dry_run { "Dry run: switching the simulated PC…".into() } else { "Waiting for the administrator prompt…".into() };
        self.queue(RigolCmd::PcSwitch { boot, os: self.pc_os, action, dry_run: self.dry_run });
    }

    /// Both buttons' exact command lines, or why they cannot run.
    pub fn pc_preview(&self) -> String {
        let Some(pc) = &self.pc else { return "Scan this PC to read its UEFI boot entries.".into() };
        let reboot = BootAction::new(true, self.pc_next_only);
        match (pc.preview(self.pc_os, reboot), pc.preview(self.pc_os, BootAction::SetDefault)) {
            (Ok(r), Ok(d)) => format!("Reboot:\n{r}\nSet Default OS:\n{d}"),
            (Err(e), _) | (_, Err(e)) => e,
        }
    }

    // ---- x86-64 PC: payload, USB stick, dual boot -------------------------------------------

    /// Queues a job that has no form of its own; a refusal becomes the status line.
    pub(crate) fn start_job(&mut self, cmd: RigolCmd, what: String) -> bool {
        if self.worker.is_none() {
            self.status = "The worker is not running: restart the installer.".into();
            return false;
        }
        if self.is_busy() {
            self.status = "A job is running.".into();
            return false;
        }
        self.percent = 0;
        self.log_line(what.clone());
        self.status = what;
        self.queue(cmd);
        true
    }

    pub fn selected_drive(&self) -> Option<&UsbDrive> {
        self.usb.as_ref()?.drives.get(self.usb_pick)
    }

    /// The chosen stick, once erasing it was confirmed.
    pub(crate) fn confirmed_drive(&self) -> Result<UsbDrive, String> {
        let drive = self.selected_drive().ok_or("Refresh the USB drives and choose a removable USB stick.")?;
        if !self.usb_confirmed {
            return Err(format!("Tick \"Erase this stick\" to confirm: everything on {} is replaced.", drive.model));
        }
        Ok(drive.clone())
    }

    pub fn request_x86_check(&mut self) {
        if self.x86_source.is_empty() {
            self.status = "Choose the MakepadOS payload: a folder or a .img file.".into();
            return;
        }
        let source = PathBuf::from(&self.x86_source);
        self.start_job(RigolCmd::X86Check { source }, format!("Checking {}…", self.x86_source));
    }

    pub fn request_usb_scan(&mut self) {
        let what = if self.dry_run { "Dry run: listing the simulated USB stick…" } else { "Looking for removable USB sticks…" };
        if self.start_job(RigolCmd::UsbScan { dry_run: self.dry_run }, what.into()) {
            self.usb_status = what.into();
        }
    }

    /// The x86-64 stick card's job, or why it cannot run yet.
    pub fn x86_usb_cmd(&self) -> Result<RigolCmd, String> {
        let staged = self.staged.clone().ok_or("Check the payload first.")?;
        let dest = match self.x86_to_stick {
            true => UsbDest::Stick(self.confirmed_drive()?),
            false if staged.image_is_source => return Err("The payload is an image file already: choose Removable USB Stick to write it.".into()),
            false if self.x86_img_out.is_empty() => return Err("Name the new image file.".into()),
            false => UsbDest::File(PathBuf::from(&self.x86_img_out)),
        };
        if let UsbDest::Stick(d) = &dest {
            WriteJob { image: staged.image.path.clone(), bytes: staged.image.bytes, sha256: staged.image.sha256.clone(), drive: d.clone() }.check()?;
        }
        Ok(RigolCmd::X86Usb { staged, dest, dry_run: self.dry_run })
    }

    pub fn request_x86_usb(&mut self) {
        match self.x86_usb_cmd() {
            Ok(cmd) => {
                let what = match &cmd {
                    RigolCmd::X86Usb { dest: UsbDest::Stick(d), .. } => format!("{}Writing the stick image to {}…", if self.dry_run { "Dry run: " } else { "" }, d.label()),
                    _ => format!("{}Writing the stick image to {}…", if self.dry_run { "Dry run: " } else { "" }, self.x86_img_out),
                };
                self.start_job(cmd, what);
            }
            Err(why) => self.status = why,
        }
    }

    /// What the stick card's button does, exactly.
    pub fn usb_preview(&self) -> String {
        let Some(staged) = &self.staged else { return "Check the payload first.".into() };
        let image = &staged.image;
        if !self.x86_to_stick {
            return match self.x86_usb_cmd() {
                Ok(_) if self.dry_run => format!("Dry Run: the stick image was built and read back at the check; nothing is written at {}.", self.x86_img_out),
                Ok(_) => format!("Copy {} ({}) to {} (a new file: nothing is overwritten), then compare SHA-256 {}", image.path.display(), mib(image.bytes), self.x86_img_out, image.sha256),
                Err(why) => why,
            };
        }
        match self.selected_drive() {
            Some(d) => WriteJob { image: image.path.clone(), bytes: image.bytes, sha256: image.sha256.clone(), drive: d.clone() }.preview(HostOs::this(), &self.exe),
            None => "Refresh the USB drives and choose a removable USB stick.".into(),
        }
    }

    pub fn request_preflight(&mut self) {
        let what = if self.dry_run { format!("Dry run: checking the simulated {} PC…", self.sim_host.label()) } else { "Checking this PC (read-only)…".into() };
        if self.start_job(RigolCmd::DualPreflight { dry_run: self.dry_run, sim: self.sim_host }, what.clone()) {
            self.dual_status = what;
        }
    }

    /// What the form asks an install for; sizes that are no numbers are refused.
    fn install_options(&self) -> Result<InstallOptions, String> {
        let partitions = if self.pc_partitions {
            let home = self.pc_home_gb.as_str();
            Some(PartRequest {
                store_gb: parse_gb("Store", &self.pc_store_gb)?,
                home_gb: if home.is_empty() { None } else { Some(parse_gb("AI models", home)?) },
                shared_home: self.pc_shared_home && !home.is_empty(),
                adopt: self.pc_adopt && self.has_makepados_partitions(),
            })
        } else {
            None
        };
        Ok(InstallOptions { partitions, boot_next: self.boot_next_install, ..InstallOptions::default() })
    }

    fn has_makepados_partitions(&self) -> bool {
        self.preflight.as_ref().and_then(|p| p.disk.as_ref().ok()).is_some_and(|d| d.of_kind(PartKind::Store).chain(d.of_kind(PartKind::Home)).next().is_some())
    }

    /// An install (from the staged payload) or uninstall plan for the PC as checked.
    pub fn dual_plan(&self, action: DualAction) -> Result<DualPlan, String> {
        let pre = self.preflight.as_ref().ok_or("Run the preflight check first.")?;
        let report = pc_dualboot::report_path();
        match action {
            DualAction::Install => DualPlan::install(pre, self.staged.as_ref().ok_or("Check the payload first.")?, self.install_options()?, &report),
            DualAction::Uninstall => DualPlan::uninstall(pre, false, &report),
        }
    }

    /// Whether there is an install to remove (on Windows, when the entries cannot be read, the
    /// script looks for one itself).
    pub fn can_uninstall(&self) -> bool {
        self.preflight.as_ref().is_some_and(|p| p.uefi && (!p.installed().is_empty() || (p.host == PcHost::Windows && p.boot.is_err())))
    }

    pub fn request_dual(&mut self, action: DualAction) {
        if action == DualAction::Uninstall && !self.can_uninstall() {
            self.dual_status = "No in-place MakepadOS install found on this PC.".into();
            return;
        }
        let plan = match self.dual_plan(action) {
            Ok(plan) => plan,
            Err(why) => {
                self.dual_status = why;
                return;
            }
        };
        let made_from = self.preflight.clone().expect("a plan needs a preflight");
        let staged = if action == DualAction::Install { self.staged.clone() } else { None };
        let what = format!("{}{}…", if self.dry_run { "Dry run: " } else { "Waiting for the administrator prompt: " }, if action == DualAction::Install { "installing MakepadOS in place" } else { "removing MakepadOS" });
        if self.start_job(RigolCmd::DualRun { plan: plan.clone(), made_from, staged, dry_run: self.dry_run }, what.clone()) {
            self.dual_pending = Some(plan);
            self.dual_status = what;
        }
    }

    /// The preflight's findings, one per line, worst last.
    pub fn dual_checks(&self) -> String {
        let Some(pre) = &self.preflight else { return "Run the preflight check: it reads this PC and changes nothing.".into() };
        let need = self.staged.as_ref().map(|s| pc_dualboot::esp_need(s, self.pc_partitions));
        pre.checks(need)
            .iter()
            .map(|c| {
                let tag = match c.level {
                    Level::Ok => "OK  ",
                    Level::Note => "NOTE",
                    Level::Warn => "WARN",
                    Level::Stop => "STOP",
                };
                format!("{tag} {}", c.text)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The scripts the Install and Uninstall buttons run, exactly.
    pub fn dual_preview(&self) -> String {
        if self.preflight.is_none() {
            return "Run the preflight check to see what Install and Uninstall run on this PC.".into();
        }
        let install = match (&self.staged, self.dual_plan(DualAction::Install)) {
            (None, _) => "Install: check the payload first.".into(),
            (_, Ok(plan)) => format!("Install:\n{}", plan.preview()),
            (_, Err(why)) => format!("Install: {why}"),
        };
        if !self.can_uninstall() {
            return install;
        }
        match self.dual_plan(DualAction::Uninstall) {
            Ok(plan) => format!("{install}\n\nUninstall:\n{}", plan.preview()),
            Err(why) => format!("{install}\n\nUninstall: {why}"),
        }
    }

    /// The prompt for the clipboard, and the status saying so.
    pub fn copy_prompt(&mut self, form: &RigolForm) -> String {
        self.status = "Copied the AI agent prompt: paste it into Claude, Codex or Antigravity in your Makepad checkout.".into();
        ai_prompt(&form.ip)
    }

    fn flush(&mut self) {
        while let Some(w) = &self.worker {
            let Some(cmd) = self.pending.pop_front() else { return };
            match w.send(cmd) {
                Ok(()) => {}
                Err(SendError::Full(cmd)) => {
                    self.pending.push_front(cmd);
                    return;
                }
                Err(SendError::Stopped) => return self.worker_stopped(),
            }
        }
    }

    /// Drains the worker; true when anything arrived.
    pub fn drain(&mut self) -> bool {
        self.flush();
        let mut any = false;
        for _ in 0..EVENT_BUDGET {
            let Some(e) = self.worker.as_ref().and_then(RigolWorker::try_recv) else { break };
            any = true;
            self.apply(e);
        }
        any
    }

    pub fn apply(&mut self, e: RigolEvent) {
        match e {
            RigolEvent::Log(line) => self.log_line(line),
            RigolEvent::Progress { percent, text, .. } => {
                self.percent = percent.min(100);
                self.status = text;
            }
            RigolEvent::Verified(r) => {
                self.busy = None;
                match r {
                    Ok(s) => {
                        self.headline = Some(String::new());
                        self.status = format!("Verified MakepadOS {}: signature valid, {} entries, every SHA-256 matches.", s.version, s.entries.len());
                        self.verify_error.clear();
                        self.verified = Some(s);
                    }
                    Err(e) => {
                        self.headline = Some(String::new());
                        self.status = "Package rejected: see Details.".into();
                        self.verify_error = e;
                        self.verified = None;
                    }
                }
                let line = self.status.clone();
                self.log_line(line);
            }
            RigolEvent::PcScanned(r) => {
                self.busy = None;
                match r {
                    Ok(pc) => {
                        self.pc_status = pc.summary();
                        self.pc_os = if pc.default_os() == Some(PcOs::MakepadOs) { PcOs::Host } else { PcOs::MakepadOs };
                        self.pc = Some(pc);
                    }
                    Err(e) => {
                        self.pc = None;
                        self.pc_status = e;
                    }
                }
            }
            RigolEvent::Done { job: RigolJob::PcSwitch, dry_run, result } => {
                self.busy = None;
                let pending = self.pc_pending.take();
                self.pc_status = match result {
                    Ok(text) => match (dry_run, self.pc.as_mut(), pending) {
                        (true, Some(pc), Some((os, action))) => match pc.apply(os, action) {
                            Ok(()) => format!("{text} Simulated PC: {}.", pc.summary()),
                            Err(e) => format!("Not switched: {e}"),
                        },
                        _ => text,
                    },
                    Err(e) => format!("Not switched: {e}"),
                };
                self.headline = Some(String::new());
                let line = self.pc_status.clone();
                self.log_line(line);
            }
            RigolEvent::Done { job: RigolJob::RaspberryPi5, result, .. } => {
                self.busy = None;
                self.usb_confirmed = false;
                self.status = result.unwrap_or_else(|e| format!("Pi 5 job failed. {e}"));
                self.headline = Some(self.status.clone());
                self.log_line(self.status.clone());
            }
            RigolEvent::X86Checked(r) => {
                self.busy = None;
                match r {
                    // The path was edited while the check ran: the result is for another payload.
                    Ok(s) if s.source != Path::new(&self.x86_source) => {
                        self.staged = None;
                        self.status = "The payload path changed while it was checked: check it again.".into();
                    }
                    Ok(s) => {
                        self.percent = 100;
                        self.headline = Some(String::new());
                        self.status = format!("Payload checked: {} files, {}; stick image {} built and read back.", s.files.len(), mib(s.bytes()), mib(s.image.bytes));
                        self.x86_check_error.clear();
                        self.staged = Some(s);
                    }
                    Err(e) => {
                        self.headline = Some(String::new());
                        self.status = "Payload rejected: see Details.".into();
                        self.x86_check_error = e;
                        self.staged = None;
                    }
                }
                let line = self.status.clone();
                self.log_line(line);
            }
            RigolEvent::UsbScanned(r) => {
                self.busy = None;
                self.usb_confirmed = false;
                match r {
                    Ok(scan) => {
                        // The same stick stays chosen across a refresh; erasing it is asked again.
                        let kept = self.selected_drive().and_then(|d| scan.drives.iter().position(|n| n.addr == d.addr));
                        self.usb_pick = kept.unwrap_or(0);
                        self.usb_status = scan.summary();
                        for why in &scan.refused {
                            self.log_line(format!("Not offered: {why}"));
                        }
                        self.headline = Some(String::new());
                        self.usb = Some(scan);
                    }
                    Err(e) => {
                        self.usb = None;
                        self.usb_status = e;
                    }
                }
                self.status = self.usb_status.clone();
                let line = self.usb_status.clone();
                self.log_line(line);
            }
            RigolEvent::DualChecked(r) => {
                self.busy = None;
                match r {
                    Ok(pre) => {
                        self.dual_status = pre.summary();
                        self.preflight = Some(pre);
                        self.headline = Some(String::new());
                    }
                    Err(e) => {
                        self.preflight = None;
                        self.dual_status = e;
                    }
                }
                self.status = self.dual_status.clone();
                let line = self.dual_status.clone();
                self.log_line(line);
                self.follow_up();
            }
            RigolEvent::Done { job: job @ (RigolJob::DualInstall | RigolJob::DualUninstall), dry_run, result } => {
                self.busy = None;
                self.headline = Some(done_line(job, dry_run, result.is_ok()));
                // The firmware's entries changed with the install.
                self.pc = None;
                let plan = self.dual_pending.take();
                self.dual_status = match result {
                    Ok(text) => {
                        self.percent = 100;
                        match (dry_run, self.preflight.as_mut(), plan) {
                            (true, Some(pre), Some(plan)) => {
                                plan.apply(pre);
                                format!("{text} Simulated PC: {}.", pre.summary())
                            }
                            // The PC changed under the old preflight: it describes nothing now.
                            _ => {
                                self.preflight = None;
                                format!("{text} Run the preflight check again to see this PC as it is now.")
                            }
                        }
                    }
                    Err(e) => format!("{} failed: {e}", if job == RigolJob::DualInstall { "Install" } else { "Uninstall" }),
                };
                self.status = self.dual_status.clone();
                let line = self.dual_status.clone();
                self.log_line(line);
                if self.preflight.is_none() && self.target == InstallerTarget::X86Pc {
                    self.request_preflight();
                    self.headline = Some(done_line(job, dry_run, true));
                }
                self.follow_up();
            }
            RigolEvent::Done { job, dry_run, result } => {
                self.busy = None;
                self.headline = Some(if job == RigolJob::Ping { String::new() } else { done_line(job, dry_run, result.is_ok()) });
                if matches!(job, RigolJob::X86Usb | RigolJob::UsbMake) {
                    self.usb_confirmed = false;
                }
                let text = match result {
                    Ok(t) => {
                        self.percent = 100;
                        if job == RigolJob::Ping {
                            self.ping_status = if dry_run { "Dry run: not pinged".into() } else { format!("Reachable · {t}") };
                        }
                        format!("{job:?} done. {t}")
                    }
                    Err(e) => {
                        if job == RigolJob::Ping {
                            self.ping_status = "Not reachable".into();
                        }
                        format!("{job:?} failed: {e}")
                    }
                };
                self.log_line(text.clone());
                self.status = text;
            }
        }
    }

    // ---- UI ---------------------------------------------------------------

    /// The read-only look a tab starts with: the removable sticks, or this PC's firmware.
    pub fn enter_target(&mut self) {
        if self.is_busy() || self.worker.is_none() {
            return;
        }
        match self.target {
            _ if self.kind() == UsbKind::RaspberryPi5 && self.pi_mode == PiMode::Card => self.request_usb_scan(),
            InstallerTarget::UsbStick if self.usb.is_none() && self.usb_kind != UsbKind::RaspberryPi5 => self.request_usb_scan(),
            InstallerTarget::X86Pc if self.preflight.is_none() => self.request_preflight(),
            InstallerTarget::X86Pc => self.follow_up(),
            _ => {}
        }
    }

    /// Once this PC has MakepadOS, its boot entries are read for the Boot into card. Dry Run
    /// takes them from the simulated PC the check and the install ran on.
    fn follow_up(&mut self) {
        let Some(pre) = self.preflight.as_ref().filter(|p| !p.installed().is_empty()) else { return };
        if self.target != InstallerTarget::X86Pc || self.pc.is_some() || self.is_busy() {
            return;
        }
        if !self.dry_run {
            // The scan is a follow-up: the line of the job before it stays.
            let line = self.headline.take();
            self.request_pc_scan();
            self.headline = line;
        } else if let Ok(pc) = &pre.boot {
            self.pc_status = pc.summary();
            self.pc_os = if pc.default_os() == Some(PcOs::MakepadOs) { PcOs::Host } else { PcOs::MakepadOs };
            self.pc = Some(pc.clone());
        }
    }

    /// Which device's files the tab works with.
    pub fn kind(&self) -> UsbKind {
        match self.target {
            InstallerTarget::RigolDho => UsbKind::RigolDho,
            InstallerTarget::RaspberryPi5 => UsbKind::RaspberryPi5,
            InstallerTarget::UsbStick => self.usb_kind,
            _ => UsbKind::X86Pc,
        }
    }

    /// The removable media card's button, including the file-only export modes.
    pub fn can_create_usb(&self) -> bool {
        if self.is_busy() {
            return false;
        }
        match self.kind() {
            UsbKind::RaspberryPi5 => self.pi_mode != PiMode::Card || self.confirmed_drive().is_ok(),
            UsbKind::X86Pc => self.x86_usb_cmd().is_ok(),
            UsbKind::RigolDho => {
                self.verified.as_ref().is_some_and(PkgSummary::can_make_usb) && (!self.rigol_to_stick || self.confirmed_drive().is_ok())
            }
        }
    }

    /// The card's one line: a finished job's line, else the first sentence of the status.
    pub fn shown_status(&self) -> String {
        self.headline.clone().unwrap_or_else(|| calm(&self.status))
    }

    /// The drop-down's names: model and size, with the device only where two sticks match.
    pub fn drive_names(drives: &[UsbDrive]) -> Vec<String> {
        let plain: Vec<String> = drives.iter().map(|d| format!("{} · {}", d.model, d.size())).collect();
        plain
            .iter()
            .zip(drives)
            .map(|(name, d)| if plain.iter().filter(|n| *n == name).count() > 1 { format!("{name} · {}", d.addr.device()) } else { name.clone() })
            .collect()
    }

    /// A folder dialog answered for this panel.
    pub fn folder_chosen(&mut self, cx: &mut Cx, ui: &WidgetRef, pick: FolderPick, dir: &Path) {
        let text = dir.to_string_lossy().into_owned();
        if matches!(pick, FolderPick::PiRepo | FolderPick::PiKit) { self.headline = Some(String::new()); }
        match pick {
            FolderPick::X86Payload => {
                ui.text_input(cx, ids!(x86_source)).set_text(cx, &text);
                self.x86_source = text;
                self.staged = None;
                self.x86_check_error.clear();
                self.request_x86_check();
            }
            FolderPick::RigolBackup => ui.text_input(cx, ids!(rigol_backup_dir)).set_text(cx, &text),
            FolderPick::PiRepo => ui.text_input(cx, ids!(pi_repo)).set_text(cx, &text),
            FolderPick::PiKit => ui.text_input(cx, ids!(pi_kit)).set_text(cx, &dir.join("makepados-tryboot").to_string_lossy()),
            FolderPick::ApplePayload => {}
        }
    }

    pub fn handle_actions(&mut self, cx: &mut Cx, ui: &WidgetRef, actions: &Actions) {
        if let Some(i) = ui.radio_button_set(cx, ids_array!(target_apple, target_usb, target_x86, target_rigol, target_vm, target_pi5)).selected(cx, actions) {
            self.select_target(InstallerTarget::from_index(i));
            // Another tab's last line says nothing about this one.
            if !self.is_busy() {
                self.headline = Some(String::new());
            }
            self.enter_target();
        }
        if let Some(i) = ui.radio_button_set(cx, ids_array!(usb_kind_pc, usb_kind_rigol, usb_kind_pi5)).selected(cx, actions) {
            self.usb_kind = UsbKind::from_index(i);
            self.usb_confirmed = false;
            self.headline = Some(String::new());
            self.enter_target();
        }
        if ui.button(cx, ids!(dev_details)).clicked(actions) {
            self.details = !self.details;
        }
        if let Some(on) = ui.check_box(cx, ids!(dev_dry)).changed(actions) {
            self.set_dry_run(on);
            self.enter_target();
        }
        let mut boot_changed = false;
        if let Some(i) = ui.radio_button_set(cx, ids_array!(rigol_boot_makepados, rigol_boot_stock)).selected(cx, actions) {
            self.boot_target = RigolBoot::from_index(i);
            boot_changed = true;
        }
        if let Some(on) = ui.check_box(cx, ids!(rigol_wifi_fw)).changed(actions) {
            self.rigol_wifi_fw = on;
        }
        if let Some(on) = ui.check_box(cx, ids!(rigol_boot_from_makepados)).changed(actions) {
            self.boot_from_makepados = on;
            boot_changed = true;
        }
        for path in [ids!(rigol_ip), ids!(rigol_port), ids!(rigol_ota_key)] {
            boot_changed |= ui.text_input(cx, path).changed(actions).is_some();
        }
        if boot_changed || self.boot_preview.is_empty() {
            self.update_boot_preview(&RigolForm::read(cx, ui));
        }
        let pkg_changed = ui.text_input(cx, ids!(rigol_pkg_path)).changed(actions).is_some();
        if ui.text_input(cx, ids!(rigol_pubkey)).changed(actions).is_some() || pkg_changed {
            self.inputs_changed();
        }
        if ui.button(cx, ids!(rigol_change)).clicked(actions) {
            self.verified = None;
        }
        if ui.button(cx, ids!(rigol_pkg_choose)).clicked(actions) {
            let dialog = FileDialog::new()
                .set_id(PICK_PACKAGE)
                .set_title("Choose the MakepadOS package".to_string())
                .add_filter("MakepadOS package".to_string(), vec![dho900_pkg::pkg::EXTENSION.to_string()])
                .add_filter("All Files".to_string(), vec!["*".to_string()]);
            cx.open_select_file_dialog(dialog);
        }
        if ui.button(cx, ids!(rigol_backup_choose)).clicked(actions) {
            self.folder_pick = Some(FolderPick::RigolBackup);
            cx.open_select_folder_dialog(FileDialog::new().set_title("Choose the backup folder".to_string()));
        }
        for action in actions {
            let Some(FileDialogAction::FileSelected { id, paths }) = action.downcast_ref() else { continue };
            if let (true, Some(path)) = (*id == PICK_PACKAGE, paths.first()) {
                ui.text_input(cx, ids!(rigol_pkg_path)).set_text(cx, &path.to_string_lossy());
                self.inputs_changed();
            }
        }
        let buttons = [
            (ids!(rigol_verify), RigolAction::Verify),
            (ids!(rigol_backup), RigolAction::Backup),
            (ids!(rigol_install), RigolAction::Install),
            (ids!(rigol_restore), RigolAction::Restore),
            (ids!(rigol_ping), RigolAction::Ping),
            (ids!(rigol_push), RigolAction::PushOverlay),
            (ids!(rigol_wifi_install), RigolAction::PutWifiFw),
            (ids!(rigol_boot_run), RigolAction::BootSelect),
        ];
        for (path, action) in buttons {
            if ui.button(cx, path).clicked(actions) {
                let form = RigolForm::read(cx, ui);
                self.request(action, &form);
            }
        }
        if self.kind() == UsbKind::RaspberryPi5 {
            self.pi_actions(cx, ui, actions);
        }
        if ui.button(cx, ids!(usb_create)).clicked(actions) {
            match self.kind() {
                UsbKind::RaspberryPi5 => self.request_pi(cx, ui),
                UsbKind::X86Pc => self.request_x86_usb(),
                UsbKind::RigolDho => {
                    let form = RigolForm::read(cx, ui);
                    self.request(RigolAction::UsbMake, &form);
                }
            }
        }
        if ui.button(cx, ids!(rigol_copy_prompt)).clicked(actions) {
            let form = RigolForm::read(cx, ui);
            let prompt = self.copy_prompt(&form);
            cx.copy_to_clipboard(&prompt);
        }
        self.handle_x86_actions(cx, ui, actions);
        if let Some(i) = ui.radio_button_set(cx, ids_array!(x86_boot_makepados, x86_boot_host)).selected(cx, actions) {
            self.pc_os = if i == 0 { PcOs::MakepadOs } else { PcOs::Host };
        }
        if let Some(on) = ui.check_box(cx, ids!(x86_next_only)).changed(actions) {
            self.pc_next_only = on;
        }
        for (path, reboot) in [(ids!(x86_set_default), false), (ids!(x86_reboot), true)] {
            if ui.button(cx, path).clicked(actions) {
                self.request_pc_switch(reboot);
            }
        }
    }

    /// The x86-64 files, the stick rows and this PC's dual boot.
    fn handle_x86_actions(&mut self, cx: &mut Cx, ui: &WidgetRef, actions: &Actions) {
        if let Some(text) = ui.text_input(cx, ids!(x86_source)).changed(actions) {
            self.x86_source = text.trim().to_string();
            if self.staged.take().is_some() || !self.x86_check_error.is_empty() {
                self.x86_check_error.clear();
                self.status = "The payload changed: check it again.".into();
            }
        }
        if let Some(text) = ui.text_input(cx, ids!(usb_img_out)).changed(actions) {
            self.x86_img_out = text.trim().to_string();
        }
        if ui.button(cx, ids!(x86_check)).clicked(actions) {
            self.request_x86_check();
        }
        if ui.button(cx, ids!(x86_change)).clicked(actions) {
            self.staged = None;
        }
        if ui.button(cx, ids!(x86_choose)).clicked(actions) {
            self.folder_pick = Some(FolderPick::X86Payload);
            cx.open_select_folder_dialog(FileDialog::new().set_title("Choose the MakepadOS files".to_string()));
        }
        if let Some(to_file) = ui.check_box(cx, ids!(usb_to_file)).changed(actions) {
            self.x86_to_stick = !to_file;
            self.rigol_to_stick = !to_file;
            self.usb_confirmed = false;
        }
        for path in [ids!(usb_refresh), ids!(usb_rescan)] {
            if ui.button(cx, path).clicked(actions) {
                self.request_usb_scan();
            }
        }
        if let Some(i) = ui.drop_down(cx, ids!(usb_drive)).selected(actions) {
            self.usb_pick = i;
            self.usb_confirmed = false;
        }
        if let Some(on) = ui.check_box(cx, ids!(usb_confirm)).changed(actions) {
            self.usb_confirmed = on;
        }
        if ui.button(cx, ids!(pc_recheck)).clicked(actions) {
            self.pc = None;
            self.request_preflight();
        }
        if let Some(i) = ui.radio_button_set(cx, ids_array!(x86_sim_windows, x86_sim_linux)).selected(cx, actions) {
            self.sim_host = if i == 0 { PcHost::Windows } else { PcHost::Linux };
            self.preflight = None;
            self.dual_status.clear();
            self.enter_target();
        }
        if let Some(on) = ui.check_box(cx, ids!(x86_boot_next)).changed(actions) {
            self.boot_next_install = on;
        }
        if let Some(on) = ui.check_box(cx, ids!(x86_partitions)).changed(actions) {
            self.pc_partitions = on;
        }
        if let Some(on) = ui.check_box(cx, ids!(x86_shared_home)).changed(actions) {
            self.pc_shared_home = on;
        }
        if let Some(on) = ui.check_box(cx, ids!(x86_adopt)).changed(actions) {
            self.pc_adopt = on;
        }
        if let Some(text) = ui.text_input(cx, ids!(x86_store_gb)).changed(actions) {
            self.pc_store_gb = text.trim().to_string();
        }
        if let Some(text) = ui.text_input(cx, ids!(x86_home_gb)).changed(actions) {
            self.pc_home_gb = text.trim().to_string();
        }
        for (path, action) in [(ids!(x86_dual_install), DualAction::Install), (ids!(x86_dual_uninstall), DualAction::Uninstall)] {
            if ui.button(cx, path).clicked(actions) {
                self.request_dual(action);
            }
        }
    }

    pub fn render(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        let target = self.target;
        // Keep the selected drive, the destructive operation and its progress
        // together until the worker has finished the read-back.
        let pi_busy = self.busy == Some(RigolJob::RaspberryPi5);
        for id in [ids!(target_apple), ids!(target_usb), ids!(target_x86), ids!(target_rigol), ids!(target_vm), ids!(target_pi5)] {
            ui.widget(cx, id).set_disabled(cx, pi_busy);
        }
        let device = !matches!(target, InstallerTarget::AppleSilicon | InstallerTarget::VmImage);
        ui.widget(cx, ids!(device_view)).set_visible(cx, device);
        if !device {
            return;
        }
        let (usb, pc, rigol) = (target == InstallerTarget::UsbStick, target == InstallerTarget::X86Pc, target == InstallerTarget::RigolDho);
        let pi = self.kind() == UsbKind::RaspberryPi5;
        let rows = [
            (ids!(usb_kind_row), usb),
            (ids!(usb_rigol_row), usb && self.kind() == UsbKind::RigolDho),
            (ids!(usb_actions), usb || pi),
            (ids!(usb_detail), usb && !pi),
            (ids!(pi_fields), pi),
            (ids!(pc_row), pc),
            (ids!(pc_actions), pc),
            (ids!(pc_detail), pc),
            (ids!(rigol_scope_row), rigol),
            (ids!(rigol_key_row), rigol),
            (ids!(rigol_backup_row), rigol),
            (ids!(rigol_boot_row), rigol),
            (ids!(rigol_wifi_row), self.kind() == UsbKind::RigolDho),
            (ids!(rigol_wifi_now), rigol),
            (ids!(rigol_actions), rigol),
            (ids!(rigol_detail), rigol),
            (ids!(dev_detail), self.details),
        ];
        for (path, on) in rows {
            ui.widget(cx, path).set_visible(cx, on);
        }
        ui.check_box(cx, ids!(rigol_wifi_fw)).set_active(cx, self.rigol_wifi_fw, Animate::No);
        ui.widget(cx, ids!(rigol_wifi_fw)).set_disabled(cx, self.is_busy());
        self.render_files(cx, ui);
        if usb || pi {
            self.render_usb(cx, ui);
        } else {
            ui.widget(cx, ids!(usb_drive_row)).set_visible(cx, false);
            ui.widget(cx, ids!(usb_empty)).set_visible(cx, false);
        }
        ui.widget(cx, ids!(pc_boot_card)).set_visible(cx, false);
        if pc {
            self.render_x86(cx, ui);
            self.render_pc(cx, ui);
        }
        if rigol {
            self.render_rigol(cx, ui);
        }
        let busy = self.is_busy();
        ui.widget(cx, ids!(dev_progress_row)).set_visible(cx, busy);
        ui.progress_bar(cx, ids!(dev_progress)).set_value(cx, self.percent as f64 / 100.0);
        let status = if pi_busy { self.status.clone() } else { self.shown_status() };
        ui.label(cx, ids!(dev_status)).set_text(cx, &status);
        ui.widget(cx, ids!(dev_status)).set_visible(cx, !status.is_empty());
        ui.button(cx, ids!(dev_details)).set_text(cx, if self.details { "Details ▾" } else { "Details ▸" });
        ui.check_box(cx, ids!(dev_dry)).set_active(cx, self.dry_run, Animate::No);
        ui.widget(cx, ids!(dev_dry)).set_text(cx, if pi { "Dry Run using temporary files" } else { "Dry Run: nothing is written" });
        // Locked on by `--simulate`: the header's pill already says so.
        ui.widget(cx, ids!(dev_dry)).set_visible(cx, !self.dry_locked);
        ui.widget(cx, ids!(dev_dry)).set_disabled(cx, busy);
        if std::mem::take(&mut self.log_dirty) {
            let text = self.log.iter().map(String::as_str).collect::<Vec<_>>().join("\n");
            ui.label(cx, ids!(dev_log)).set_text(cx, &text);
        }
    }

    /// The files row of the tab's device: what is needed, or that it is ready.
    fn render_files(&self, cx: &mut Cx, ui: &WidgetRef) {
        if self.kind() == UsbKind::RaspberryPi5 {
            for id in [ids!(x86_files), ids!(x86_files_ok), ids!(rigol_files), ids!(rigol_files_ok), ids!(files_error), ids!(files_detail)] {
                ui.widget(cx, id).set_visible(cx, false);
            }
            return;
        }
        let idle = !self.is_busy();
        let rigol = self.kind() == UsbKind::RigolDho;
        ui.widget(cx, ids!(x86_files)).set_visible(cx, !rigol && self.staged.is_none());
        ui.widget(cx, ids!(x86_files_ok)).set_visible(cx, !rigol && self.staged.is_some());
        ui.widget(cx, ids!(rigol_files)).set_visible(cx, rigol && self.verified.is_none());
        ui.widget(cx, ids!(rigol_files_ok)).set_visible(cx, rigol && self.verified.is_some());
        ui.button(cx, ids!(x86_check)).set_enabled(cx, idle && !self.x86_source.is_empty());
        ui.button(cx, ids!(x86_choose)).set_enabled(cx, idle);
        ui.button(cx, ids!(rigol_verify)).set_enabled(cx, idle);
        let (error, detail) = match rigol {
            true => {
                if let Some(s) = &self.verified {
                    ui.label(cx, ids!(rigol_pkg_title)).set_text(cx, &format!("MakepadOS {}", s.version));
                }
                (&self.verify_error, self.verified.as_ref().map(PkgSummary::detail))
            }
            false => {
                if let Some(s) = &self.staged {
                    ui.label(cx, ids!(x86_files_title)).set_text(cx, &format!("{} files · {}", s.files.len(), mib(s.bytes())));
                }
                (&self.x86_check_error, self.staged.as_ref().map(StagedPayload::detail))
            }
        };
        ui.label(cx, ids!(files_error)).set_text(cx, "These files cannot be used. See Details.");
        ui.widget(cx, ids!(files_error)).set_visible(cx, !error.is_empty());
        let detail = if error.is_empty() { detail.unwrap_or_default() } else { error.clone() };
        ui.label(cx, ids!(files_detail)).set_text(cx, &detail);
        ui.widget(cx, ids!(files_detail)).set_visible(cx, !detail.is_empty());
    }

    /// The stick tab: the drive list (or the calm empty state), the erase confirmation and
    /// the one button.
    fn render_usb(&self, cx: &mut Cx, ui: &WidgetRef) {
        let idle = !self.is_busy();
        let pi = self.kind() == UsbKind::RaspberryPi5;
        for (id, kind) in [(ids!(usb_kind_pc), UsbKind::X86Pc), (ids!(usb_kind_rigol), UsbKind::RigolDho), (ids!(usb_kind_pi5), UsbKind::RaspberryPi5)] {
            ui.radio_button(cx, id).set_active(cx, self.usb_kind == kind, Animate::No);
            ui.widget(cx, id).set_disabled(cx, !idle);
        }
        let to_file = if pi { self.pi_mode != PiMode::Card } else { !self.x86_to_stick };
        ui.label(cx, ids!(usb_drive_key)).set_text(cx, if pi { "SD card" } else { "USB drive" });
        let drives = self.usb.as_ref().map_or(&[][..], |scan| &scan.drives[..]);
        ui.widget(cx, ids!(usb_drive_row)).set_visible(cx, !to_file && !drives.is_empty());
        ui.widget(cx, ids!(usb_empty)).set_visible(cx, !to_file && drives.is_empty());
        if drives.is_empty() {
            let looking = self.busy == Some(RigolJob::UsbScan);
            let hint = if pi { "Insert an SD card in a removable USB reader, then refresh." } else { "Plug in a USB stick to get started." };
            ui.label(cx, ids!(usb_empty_text)).set_text(cx, if looking { "Looking for removable drives…" } else { hint });
            ui.button(cx, ids!(usb_rescan)).set_enabled(cx, idle);
        } else {
            let labels = Self::drive_names(drives);
            let dd = ui.drop_down(cx, ids!(usb_drive));
            if !dd.has_labels(&labels) {
                dd.set_labels(cx, labels);
            }
            dd.set_selected_item(cx, self.usb_pick);
            ui.widget(cx, ids!(usb_drive)).set_disabled(cx, !idle);
            ui.button(cx, ids!(usb_refresh)).set_enabled(cx, idle);
        }
        let drive = self.selected_drive().filter(|_| !to_file);
        ui.widget(cx, ids!(usb_confirm)).set_visible(cx, drive.is_some());
        ui.widget(cx, ids!(usb_spacer)).set_visible(cx, drive.is_none());
        if let Some(d) = drive {
            let confirm = if pi { format!("Erase everything on {}", d.label()) } else { format!("Erase {} ({})", d.model, d.size()) };
            ui.widget(cx, ids!(usb_confirm)).set_text(cx, &confirm);
            ui.check_box(cx, ids!(usb_confirm)).set_active(cx, self.usb_confirmed, Animate::No);
            ui.widget(cx, ids!(usb_confirm)).set_disabled(cx, !idle);
        }
        let action = if pi { self.pi_mode.action() } else if to_file { "Save Image File" } else { "Create USB Stick" };
        ui.button(cx, ids!(usb_create)).set_text(cx, action);
        ui.button(cx, ids!(usb_create)).set_enabled(cx, self.can_create_usb());
        if pi { return; }
        let rigol = self.usb_kind == UsbKind::RigolDho;
        ui.check_box(cx, ids!(usb_to_file)).set_active(cx, to_file, Animate::No);
        ui.widget(cx, ids!(usb_img_out)).set_visible(cx, to_file);
        ui.widget(cx, ids!(usb_preview_well)).set_visible(cx, !rigol);
        if !rigol && self.details {
            ui.label(cx, ids!(usb_preview)).set_text(cx, &self.usb_preview());
        }
    }

    /// The PC tab: what the read-only check found as pills, and Install or Uninstall.
    fn render_x86(&self, cx: &mut Cx, ui: &WidgetRef) {
        let idle = !self.is_busy();
        let pre = self.preflight.as_ref();
        let need = self.staged.as_ref().map(|s| pc_dualboot::esp_need(s, self.pc_partitions));
        let installed = pre.is_some_and(|p| !p.installed().is_empty());
        // One amber pill: what stops or may stop MakepadOS from starting here.
        let warn = pre.and_then(|p| match (p.uefi, p.secure_boot, p.blocking(need)) {
            (false, _, _) => Some("Legacy BIOS: not supported"),
            (_, _, Some(_)) => Some("Cannot install here: see Details"),
            (_, Some(true), None) => Some("Secure Boot is on"),
            _ => None,
        });
        ui.widget(cx, ids!(pc_uefi)).set_visible(cx, pre.is_some_and(|p| p.uefi));
        ui.widget(cx, ids!(pc_host)).set_visible(cx, pre.is_some());
        ui.widget(cx, ids!(pc_installed)).set_visible(cx, installed);
        ui.widget(cx, ids!(pc_warn)).set_visible(cx, warn.is_some());
        if let Some(p) = pre {
            ui.label(cx, ids!(pc_host.text)).set_text(cx, &format!("{} detected", p.host.label()));
        }
        ui.label(cx, ids!(pc_warn.text)).set_text(cx, warn.unwrap_or_default());
        let note = match (pre, self.busy) {
            (Some(_), _) => String::new(),
            (None, Some(RigolJob::DualPreflight)) => "Checking this PC…".into(),
            (None, _) => calm(&self.dual_status),
        };
        ui.label(cx, ids!(pc_note)).set_text(cx, &note);
        ui.button(cx, ids!(pc_recheck)).set_enabled(cx, idle);
        ui.widget(cx, ids!(x86_boot_next)).set_visible(cx, pre.is_some());
        ui.check_box(cx, ids!(x86_boot_next)).set_active(cx, self.boot_next_install, Animate::No);
        ui.widget(cx, ids!(x86_part_row)).set_visible(cx, pre.is_some());
        ui.check_box(cx, ids!(x86_partitions)).set_active(cx, self.pc_partitions, Animate::No);
        ui.widget(cx, ids!(x86_size_row)).set_visible(cx, pre.is_some() && self.pc_partitions);
        ui.check_box(cx, ids!(x86_shared_home)).set_active(cx, self.pc_shared_home, Animate::No);
        ui.widget(cx, ids!(x86_adopt_row)).set_visible(cx, self.pc_partitions && self.has_makepados_partitions());
        ui.check_box(cx, ids!(x86_adopt)).set_active(cx, self.pc_adopt, Animate::No);
        let install_ok = idle && self.staged.is_some() && self.dual_plan(DualAction::Install).is_ok();
        ui.button(cx, ids!(x86_dual_install)).set_text(cx, if installed { "Reinstall" } else { "Install MakepadOS" });
        ui.button(cx, ids!(x86_dual_install)).set_enabled(cx, install_ok);
        ui.widget(cx, ids!(x86_dual_uninstall)).set_visible(cx, self.can_uninstall());
        ui.button(cx, ids!(x86_dual_uninstall)).set_enabled(cx, idle);
        ui.widget(cx, ids!(x86_sim_row)).set_visible(cx, self.dry_run);
        ui.radio_button(cx, ids!(x86_sim_windows)).set_active(cx, self.sim_host == PcHost::Windows, Animate::No);
        ui.radio_button(cx, ids!(x86_sim_linux)).set_active(cx, self.sim_host == PcHost::Linux, Animate::No);
        if self.details {
            ui.label(cx, ids!(x86_dual_checks)).set_text(cx, &self.dual_checks());
            ui.label(cx, ids!(x86_dual_preview)).set_text(cx, &self.dual_preview());
            ui.label(cx, ids!(x86_boot_preview)).set_text(cx, &self.pc_preview());
        }
    }

    /// The Boot into card, once this PC has MakepadOS and its boot entries are read.
    fn render_pc(&self, cx: &mut Cx, ui: &WidgetRef) {
        let installed = self.preflight.as_ref().is_some_and(|p| !p.installed().is_empty());
        let Some(pc) = self.pc.as_ref().filter(|pc| installed && pc.makepados().is_some()) else { return };
        ui.widget(cx, ids!(pc_boot_card)).set_visible(cx, true);
        let host = pc.host().map_or("Host OS", |e| e.label.as_str());
        ui.widget(cx, ids!(x86_boot_host)).set_text(cx, host);
        ui.radio_button(cx, ids!(x86_boot_makepados)).set_active(cx, self.pc_os == PcOs::MakepadOs, Animate::No);
        ui.radio_button(cx, ids!(x86_boot_host)).set_active(cx, self.pc_os == PcOs::Host, Animate::No);
        ui.check_box(cx, ids!(x86_next_only)).set_active(cx, self.pc_next_only, Animate::No);
        ui.label(cx, ids!(x86_boot_status)).set_text(cx, &calm(&self.pc_status));
        let ready = !self.is_busy() && pc.entry(self.pc_os).is_ok();
        let os = match self.pc_os {
            PcOs::MakepadOs => "MakepadOS",
            PcOs::Host => host,
        };
        ui.button(cx, ids!(x86_reboot)).set_text(cx, &format!("Reboot into {os}"));
        ui.button(cx, ids!(x86_reboot)).set_enabled(cx, ready);
        ui.button(cx, ids!(x86_set_default)).set_enabled(cx, ready);
    }

    /// The scope tab: its connection badge, Install and the boot switch.
    fn render_rigol(&self, cx: &mut Cx, ui: &WidgetRef) {
        let idle = !self.is_busy();
        let eth = self.verified.as_ref().is_some_and(PkgSummary::can_install_ethernet);
        let buttons = [
            (ids!(rigol_backup), idle),
            (ids!(rigol_install), idle && eth),
            (ids!(rigol_restore), idle),
            (ids!(rigol_ping), idle),
            (ids!(rigol_push), idle),
            (ids!(rigol_wifi_install), idle),
            (ids!(rigol_boot_run), idle),
        ];
        for (path, enabled) in buttons {
            ui.button(cx, path).set_enabled(cx, enabled);
        }
        ui.widget(cx, ids!(rigol_ok)).set_visible(cx, !self.ping_status.is_empty() && self.ping_status != "Not reachable");
        ui.widget(cx, ids!(rigol_bad)).set_visible(cx, self.ping_status == "Not reachable");
        ui.label(cx, ids!(rigol_ok.text)).set_text(cx, if self.ping_status.starts_with("Dry run") { "Dry run: not contacted" } else { "Connected" });
        ui.radio_button(cx, ids!(rigol_boot_makepados)).set_active(cx, self.boot_target == RigolBoot::MakepadOs, Animate::No);
        ui.radio_button(cx, ids!(rigol_boot_stock)).set_active(cx, self.boot_target == RigolBoot::Stock, Animate::No);
        ui.widget(cx, ids!(rigol_boot_from_makepados)).set_visible(cx, self.boot_target == RigolBoot::Stock);
        ui.check_box(cx, ids!(rigol_boot_from_makepados)).set_active(cx, self.boot_from_makepados, Animate::No);
        ui.label(cx, ids!(rigol_boot_preview)).set_text(cx, &self.boot_preview);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rigol_worker::tests::{test_package, OTA_KEY};
    use std::time::{Duration, Instant};

    /// A started view whose sticks go to an image file until a test chooses a stick.
    fn view(dry_run: bool) -> RigolView {
        let mut v = RigolView::default();
        v.start(false);
        assert!(!v.dry_run && v.x86_to_stick && v.rigol_to_stick, "live and onto a stick unless asked otherwise");
        v.set_dry_run(dry_run);
        v.x86_to_stick = false;
        v.rigol_to_stick = false;
        v
    }

    /// Drives the worker until the running job finishes.
    fn finish(v: &mut RigolView) {
        let end = Instant::now() + Duration::from_secs(20);
        while v.is_busy() {
            assert!(Instant::now() < end, "the Rigol worker stopped answering");
            v.flush();
            if let Some(e) = v.worker.as_ref().and_then(|w| w.recv_timeout(Duration::from_millis(50))) {
                v.apply(e);
            }
        }
        v.drain();
    }

    fn form(pkg: &Path, pubkey: &str) -> RigolForm {
        RigolForm {
            pkg_path: pkg.to_string_lossy().into_owned(),
            pubkey: pubkey.into(),
            usb_out: std::env::temp_dir().join("makepados-rigol-never-written.img").to_string_lossy().into_owned(),
            ip: "192.0.2.10".into(),
            ota_key: OTA_KEY.into(),
            backup_dir: std::env::temp_dir().join("makepados-rigol-never-written").to_string_lossy().into_owned(),
            overlay_path: "apps/commercial/dso/src/app.rs".into(),
            ..RigolForm::default()
        }
    }

    #[test]
    fn target_switching_keeps_the_apple_flow_and_drives_panel_visibility_state() {
        let mut v = RigolView::default();
        assert_eq!(v.target, InstallerTarget::AppleSilicon, "the installer opens on this Mac");
        for t in [InstallerTarget::RigolDho, InstallerTarget::X86Pc, InstallerTarget::AppleSilicon, InstallerTarget::RigolDho] {
            v.select_target(t);
            assert_eq!(v.target, t);
        }
        assert!(!v.is_busy(), "switching targets starts nothing");
        assert!(v.dual_preview().starts_with("Run the preflight check") && v.usb_preview() == "Check the payload first.", "nothing is planned before a check");
        assert_eq!(calm("Tick \"Erase this stick\" to confirm: everything on it is replaced."), "Tick \"Erase this stick\" to confirm.");
        assert_eq!(calm("X86Usb failed: /dev/sdb: busy\nmore"), "X86Usb failed.");
        assert_eq!(calm("Verify the package first."), "Verify the package first.");
        let stick = UsbDrive::simulated();
        let names = RigolView::drive_names(&[stick.clone(), stick]);
        assert!(names.iter().all(|n| n == "Simulated USB stick · 16.0 GiB · sim-usb://MAKEDISK1"), "twins are told apart by device: {names:?}");
        assert_eq!(RigolView::drive_names(&[UsbDrive::simulated()]), ["Simulated USB stick · 16.0 GiB"]);
        let mut locked = RigolView::default();
        locked.start(true);
        locked.set_dry_run(false);
        assert!(locked.dry_run, "--simulate locks Dry Run on");
    }

    #[test]
    fn verify_then_dry_run_every_rigol_flow() {
        let (pkg, public) = test_package("flows", true);
        let mut v = view(true);
        let f = form(&pkg, &public);
        // Nothing that needs a verified package runs before verification.
        v.request(RigolAction::UsbMake, &f);
        assert_eq!(v.status, "Verify the package first.");
        v.request(RigolAction::Verify, &f);
        assert_eq!(v.busy, Some(RigolJob::Verify));
        v.request(RigolAction::Ping, &f);
        assert_eq!(v.status, "A Rigol job is running.", "one job at a time");
        finish(&mut v);
        let s = v.verified.as_ref().expect("the package verifies");
        assert_eq!((s.version.as_str(), s.entries.len()), ("0.9.1", 4));
        assert!(v.status.starts_with("Verified MakepadOS 0.9.1"));

        let overlay = pkg.with_file_name("app.rs");
        std::fs::write(&overlay, b"// overlay").unwrap();
        let f = RigolForm { overlay_file: overlay.to_string_lossy().into_owned(), ..f };
        for (action, job) in [
            (RigolAction::UsbMake, RigolJob::UsbMake),
            (RigolAction::Install, RigolJob::Install),
            (RigolAction::Backup, RigolJob::Backup),
            (RigolAction::Restore, RigolJob::Restore),
            (RigolAction::Ping, RigolJob::Ping),
            (RigolAction::PushOverlay, RigolJob::PushOverlay),
            (RigolAction::PutWifiFw, RigolJob::PutWifiFw),
        ] {
            v.request(action, &f);
            assert_eq!(v.busy, Some(job), "{action:?} starts");
            finish(&mut v);
            assert!(v.status.contains("Dry run finished") && v.status.contains("nothing written"), "{action:?}: {}", v.status);
            assert_eq!(v.percent, 100, "{action:?}");
        }
        // The Rigol image straight onto a stick: only a listed, confirmed removable USB stick.
        v.rigol_to_stick = true;
        v.request(RigolAction::UsbMake, &f);
        assert_eq!(v.status, "Refresh the USB drives and choose a removable USB stick.");
        v.request_usb_scan();
        finish(&mut v);
        v.request(RigolAction::UsbMake, &f);
        assert!(v.status.contains("Erase this stick") && !v.is_busy(), "{}", v.status);
        v.usb_confirmed = true;
        v.request(RigolAction::UsbMake, &f);
        finish(&mut v);
        assert!(v.status.contains("Dry run finished") && !v.usb_confirmed, "{}", v.status);
        assert!(v.log.iter().any(|l| l.contains("read it back and compare SHA-256") && l.contains(crate::usb_stick::SIM_DEVICE)), "the plan names the stick");
        assert!(v.log.iter().any(|l| l.contains("max_strikes=3")), "the install plan shows its rollback");
        assert!(v.log.iter().any(|l| l.contains("recovery, Relax, std and source packs") && l.contains("for the internal store")), "the install checks the whole store");
        assert!(v.log.iter().any(|l| l.contains("/data/makepad_store.img over ADB: no USB stick needed")), "the install uploads the store");
        assert!(v.log.iter().any(|l| l.contains("Remove the MakepadOS internal store")), "Restore removes the store");
        assert!(v.log.iter().any(|l| l.contains("/overlay/src/apps/commercial/dso/src/app.rs")));
        assert_eq!(v.ping_status, "Dry run: not pinged");
        assert!(!Path::new(&f.usb_out).exists() && !Path::new(&f.backup_dir).exists(), "a dry run writes nothing");

        let prompt = v.copy_prompt(&f);
        assert!(v.status.starts_with("Copied the AI agent prompt"));
        for needle in ["192.0.2.10", "/overlay/src/", "dho900-img ota put", "ota reboot", "only starts the Relax host", "git -C apps/commercial show", "MAKEPAD_OTA_KEY", "Never write FPGA", "makepad change-report"] {
            assert!(prompt.contains(needle), "the prompt explains {needle}");
        }
        assert!(ai_prompt("").contains("<scope IP>"));
        assert!(!prompt.contains("--lz4 /overlay") && !prompt.contains("ota put --lz4"), "source overlays are never pushed compressed");

        // A tampered package is rejected and drops the verified state.
        let mut bytes = std::fs::read(&pkg).unwrap();
        let mid = bytes.len() - 10;
        bytes[mid] ^= 4;
        std::fs::write(&pkg, &bytes).unwrap();
        v.request(RigolAction::Verify, &f);
        finish(&mut v);
        assert!(v.verified.is_none() && v.verify_error.contains("SHA-256"), "{}", v.verify_error);
        std::fs::remove_dir_all(pkg.parent().unwrap()).unwrap();
    }

    #[test]
    fn boot_select_switches_both_ways_and_needs_the_key_only_from_a_running_makepados() {
        let mut v = view(true);
        let f = RigolForm { ip: "192.0.2.10".into(), ..RigolForm::default() };
        v.update_boot_preview(&f);
        assert!(v.boot_preview.starts_with("dho900-img boot-select --ip 192.0.2.10 --port 55555 --target makepados\n"), "{}", v.boot_preview);
        v.request(RigolAction::BootSelect, &f);
        assert_eq!(v.busy, Some(RigolJob::BootSelect));
        finish(&mut v);
        assert!(v.status.contains("Dry run finished") && v.status.contains("nothing written"), "{}", v.status);
        assert!(v.log.iter().any(|l| l.contains("KRNL → MKPB")) && v.log.iter().any(|l| l.contains("valid MakepadOS loader")));
        v.boot_target = RigolBoot::Stock;
        v.boot_from_makepados = true;
        v.set_dry_run(false);
        v.request(RigolAction::BootSelect, &f);
        assert!(v.status.contains("security phrase") && !v.is_busy(), "{}", v.status);
        v.update_boot_preview(&RigolForm { ota_key: OTA_KEY.into(), ..f.clone() });
        assert!(v.boot_preview.starts_with("MAKEPAD_OTA_KEY=<OTA key> dho900-img boot-select --ip 192.0.2.10 --target stock --from makepados\n"), "{}", v.boot_preview);
        assert!(!v.boot_preview.contains(OTA_KEY), "the key never shows");
        v.boot_target = RigolBoot::MakepadOs;
        let cmd = v.boot_cmd(&RigolForm { ota_key: OTA_KEY.into(), ..f }).unwrap();
        assert!(matches!(cmd, RigolCmd::BootSelect { from_makepados: false, ota_key: None, dry_run: false, .. }), "{cmd:?}");
    }

    #[test]
    fn x86_boot_selector_scans_previews_and_switches_the_simulated_pc_only() {
        let mut v = view(true);
        assert!(v.pc_next_only, "Next boot only is on by default");
        v.request_pc_switch(true);
        assert_eq!(v.pc_status, "Scan this PC first.");
        v.request_pc_scan();
        assert_eq!(v.busy, Some(RigolJob::PcScan));
        finish(&mut v);
        assert_eq!(v.pc_status, "3 entries · Linux starts by default");
        assert_eq!(v.pc_os, PcOs::MakepadOs, "the choice starts on the OS that is not the default");
        assert!(v.pc_preview().starts_with("Reboot:\npkexec /bin/sh -c 'efibootmgr --bootnext 0003 && systemctl reboot'\nSet Default OS:\n"), "{}", v.pc_preview());
        v.request_pc_switch(true);
        assert_eq!(v.busy, Some(RigolJob::PcSwitch));
        finish(&mut v);
        assert!(v.pc_status.contains("Dry run finished") && v.pc_status.ends_with("Simulated PC: 3 entries · Linux starts by default · MakepadOS on the next boot only."), "{}", v.pc_status);
        assert_eq!(v.pc.as_ref().and_then(|pc| pc.next.as_deref()), Some("0003"), "BootNext on the simulated PC only");
        assert!(v.log.iter().any(|l| l.contains("Run efibootmgr --bootnext 0003")) && v.log.iter().any(|l| l.contains("Run systemctl reboot")));
        v.request_pc_switch(false);
        finish(&mut v);
        assert_eq!(v.pc.as_ref().and_then(FirmwareBoot::default_os), Some(PcOs::MakepadOs));
    }

    #[test]
    fn x86_payload_stick_and_dual_boot_run_on_the_simulated_stick_and_pc_only() {
        let dir = crate::x86_esp_image::tests::test_payload_dir("view-x86");
        let mut v = view(true);
        v.request_x86_check();
        assert!(v.status.starts_with("Choose the MakepadOS payload") && !v.is_busy(), "{}", v.status);
        v.x86_source = dir.to_string_lossy().into_owned();
        v.request_x86_check();
        assert_eq!(v.busy, Some(RigolJob::X86Check));
        finish(&mut v);
        let staged = v.staged.clone().unwrap_or_else(|| panic!("{}", v.x86_check_error));
        assert!(!staged.image_is_source && v.status.starts_with("Payload checked: 5 files"), "{}", v.status);

        // A new image file: Dry Run writes nothing.
        let out = std::env::temp_dir().join("makepados-x86-never-written.img");
        assert_eq!(v.x86_usb_cmd().unwrap_err(), "Name the new image file.");
        v.x86_img_out = out.to_string_lossy().into_owned();
        v.request_x86_usb();
        finish(&mut v);
        assert!(v.status.starts_with("X86Usb done. Dry run: the stick image is built") && !out.exists(), "{}", v.status);

        // A stick: listed by a refresh, written only once erasing it is confirmed, and asked again.
        v.x86_to_stick = true;
        assert_eq!(v.x86_usb_cmd().unwrap_err(), "Refresh the USB drives and choose a removable USB stick.");
        v.request_usb_scan();
        finish(&mut v);
        assert_eq!(v.usb_status, "1 removable USB stick");
        assert!(v.x86_usb_cmd().unwrap_err().contains("Erase this stick"));
        assert!(!v.can_create_usb(), "the one button waits for the erase confirmation");
        assert!(v.usb_preview().starts_with("Dry Run: sim-usb://MAKEDISK1 is a scratch file") && v.usb_preview().contains(&staged.image.sha256), "{}", v.usb_preview());
        v.usb_confirmed = true;
        assert!(v.can_create_usb());
        v.request_x86_usb();
        assert_eq!(v.busy, Some(RigolJob::X86Usb));
        finish(&mut v);
        assert!(v.status.contains("read it back: SHA-256 matches") && v.percent == 100 && !v.usb_confirmed, "{}", v.status);
        assert_eq!(v.shown_status(), "USB stick: dry run finished, nothing written.", "the card shows one calm line, no hashes");

        // Dual boot beside the simulated Windows, then the simulated Linux.
        v.request_dual(DualAction::Install);
        assert_eq!(v.dual_status, "Run the preflight check first.");
        v.request_preflight();
        finish(&mut v);
        assert_eq!(v.dual_status, "Simulated Windows PC · UEFI · MakepadOS not installed");
        let checks = v.dual_checks();
        assert!(checks.starts_with("OK   UEFI boot mode") && checks.contains("NOTE BitLocker") && !checks.contains("STOP"), "{checks}");
        let preview = v.dual_preview();
        assert!(preview.starts_with("Install:\npowershell.exe -NoProfile") && preview.contains("mountvol S: /S") && !preview.contains("Uninstall:"), "{preview}");
        assert!(!v.can_uninstall());
        v.request_dual(DualAction::Uninstall);
        assert_eq!(v.dual_status, "No in-place MakepadOS install found on this PC.");
        v.request_dual(DualAction::Install);
        assert_eq!(v.busy, Some(RigolJob::DualInstall));
        finish(&mut v);
        assert!(v.dual_status.starts_with("Dry run finished") && v.dual_status.ends_with("Simulated PC: Simulated Windows PC · UEFI · MakepadOS installed."), "{}", v.dual_status);
        assert!(v.log.iter().any(|l| l.contains("staged files match their SHA-256")));
        assert!(v.can_uninstall() && v.dual_preview().contains("Uninstall:\n"), "{}", v.dual_preview());
        v.request_dual(DualAction::Uninstall);
        finish(&mut v);
        assert!(v.dual_status.ends_with("MakepadOS not installed."), "{}", v.dual_status);

        v.sim_host = PcHost::Linux;
        v.boot_next_install = true;
        v.request_preflight();
        finish(&mut v);
        assert!(v.dual_preview().contains("efibootmgr") && v.dual_preview().contains("\nstart_once 0"), "{}", v.dual_preview());
        v.request_dual(DualAction::Install);
        finish(&mut v);
        let pc = v.preflight.as_ref().and_then(|p| p.boot.as_ref().ok()).expect("the simulated Linux PC");
        assert_eq!((pc.order.join(","), pc.next.as_deref()), ("0001,0000,0002".to_string(), Some("0002")), "added last, started once");
        // Partitions of its own: planned from the typed sizes, refused while they are no numbers.
        v.pc_partitions = true;
        assert!(v.dual_plan(DualAction::Install).unwrap_err().contains("whole number of GiB"));
        (v.pc_store_gb, v.pc_home_gb) = ("64".into(), "1024".into());
        let plan = v.dual_plan(DualAction::Install).unwrap();
        assert_eq!(plan.partitions.as_ref().unwrap().0.create.len(), 2);
        // Partitions already there are taken only when the form says so.
        plan.apply(v.preflight.as_mut().unwrap());
        assert!(v.dual_plan(DualAction::Install).unwrap_err().contains("already"));
        v.pc_adopt = true;
        assert!(v.dual_plan(DualAction::Install).unwrap().partitions.unwrap().0.create.is_empty());
        // Switching Dry Run off forgets the simulated PC and stick.
        v.set_dry_run(false);
        assert!(v.preflight.is_none() && v.usb.is_none() && v.selected_drive().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_form_refuses_what_cannot_run() {
        let (pkg, public) = test_package("refuse", false);
        let mut v = view(true);
        let f = form(&pkg, &public);
        v.request(RigolAction::Verify, &f);
        finish(&mut v);
        assert!(v.verified.is_some());
        let refused = [
            (RigolAction::Install, f.clone(), "needs stage1-recovery.img"),
            (RigolAction::Backup, RigolForm { backup_dir: String::new(), ..f.clone() }, "backup folder"),
            (RigolAction::Ping, RigolForm { ip: "192.0.2".into(), ..f.clone() }, "IPv4"),
            (RigolAction::Ping, RigolForm { port: "x".into(), ..f.clone() }, "port"),
            (RigolAction::Ping, RigolForm { ota_key: "12".into(), ..f.clone() }, "six words"),
            (RigolAction::Ping, RigolForm { ota_key: "abacus ability above absorb zoology".into(), ..f.clone() }, "six words"),
            (RigolAction::UsbMake, RigolForm { usb_out: String::new(), ..f.clone() }, "USB image"),
            (RigolAction::UsbMake, RigolForm { pkg_path: "other.mkp-dho900".into(), ..f.clone() }, "Verify the package first"),
            (RigolAction::PushOverlay, RigolForm { overlay_path: "../etc/passwd".into(), overlay_file: "x".into(), ..f.clone() }, "relative"),
            (RigolAction::Verify, RigolForm { pubkey: String::new(), ..f.clone() }, "public key"),
        ];
        for (action, form, want) in refused {
            v.request(action, &form);
            assert!(v.status.contains(want), "{action:?}: {}", v.status);
            assert!(!v.is_busy());
        }
        v.set_dry_run(false);
        v.request(RigolAction::PushOverlay, &RigolForm { overlay_file: "x".into(), ota_key: String::new(), ..f.clone() });
        assert_eq!(v.status, "Pushing needs the scope's security phrase.");
        v.request(RigolAction::PutWifiFw, &RigolForm { ota_key: String::new(), ..f.clone() });
        assert_eq!(v.status, "Installing the Wi-Fi firmware needs the scope's security phrase.");
        for on in [false, true] {
            v.rigol_wifi_fw = on;
            let planned = v.plan(RigolAction::UsbMake, &f).unwrap();
            assert!(matches!(planned, RigolCmd::UsbMake { wifi_fw, .. } if wifi_fw == on), "downloaded only when ticked");
        }
        assert_eq!(overlay_key("./apps/a/src/lib.rs").unwrap(), "/overlay/src/apps/a/src/lib.rs");
        for bad in ["", "/abs.rs", "a//b.rs", "a/./b.rs", "a b.rs"] {
            assert!(overlay_key(bad).is_err(), "{bad:?}");
        }
        std::fs::remove_dir_all(pkg.parent().unwrap()).unwrap();
    }

    #[test]
    fn installs_take_a_phrase_or_none_writes_need_the_verified_inputs_and_a_dead_worker_never_leaves_it_busy() {
        let (pkg, public) = test_package("bound", true);
        let mut v = view(true);
        let f = form(&pkg, &public);
        v.request(RigolAction::Verify, &f);
        finish(&mut v);
        assert!(v.verified.is_some(), "{}", v.verify_error);
        let refused = [
            (RigolForm { ota_key: "one two three".into(), ..f.clone() }, "six words"),
            (RigolForm { net_ip: "192.0.2.20".into(), ..f.clone() }, "IP/prefix"),
            (RigolForm { net_ip: "192.0.2.20/31".into(), ..f.clone() }, "IP/prefix"),
            (RigolForm { pubkey: format!("{public} "), ..f.clone() }, "Verify the package first"),
        ];
        for (form, want) in refused {
            v.request(RigolAction::Install, &form);
            assert!(v.status.contains(want) && !v.is_busy(), "{want}: {}", v.status);
        }
        match v.plan(RigolAction::Install, &RigolForm { net_ip: "192.0.2.20/24".into(), ..f.clone() }) {
            Ok(RigolCmd::Install { release, ota_key, net_ip, .. }) => {
                let s = v.verified.as_ref().unwrap();
                assert_eq!((release.signer.as_str(), release.manifest_sha256.as_str()), (public.as_str(), s.manifest_sha256.as_str()), "bound to the card");
                assert_eq!((ota_key.as_deref(), net_ip.as_deref()), (Some(OTA_KEY), Some("192.0.2.20/24")));
            }
            other => panic!("{other:?}"),
        }
        // Six words in any spelling, or none: the scope then makes its own at its first start.
        for (typed, want) in [("Abacus ability  above_absorb zoology ZUCCHINI", Some("abacus-ability-above-absorb-zoology-zucchini")), ("", None)] {
            match v.plan(RigolAction::Install, &RigolForm { ota_key: typed.into(), ..f.clone() }) {
                Ok(RigolCmd::Install { ota_key, .. }) => assert_eq!(ota_key.as_deref(), want),
                other => panic!("{other:?}"),
            }
        }
        // Typing another package or key drops the card: nothing is written from a stale one.
        v.inputs_changed();
        assert!(v.verified.is_none() && v.status.contains("verify the package again"));
        v.request(RigolAction::UsbMake, &f);
        assert_eq!(v.status, "Verify the package first.");

        let mut dead = RigolView { worker: Some(RigolWorker::stopped()), dry_run: true, ..RigolView::default() };
        dead.request(RigolAction::Ping, &f);
        assert!(!dead.is_busy() && dead.pending.is_empty() && dead.worker.is_none(), "a stopped worker clears busy");
        assert!(dead.status.contains("stopped"), "{}", dead.status);
        dead.request(RigolAction::Ping, &f);
        assert!(!dead.is_busy() && dead.status.contains("not running"), "{}", dead.status);
        std::fs::remove_dir_all(pkg.parent().unwrap()).unwrap();
    }
}
