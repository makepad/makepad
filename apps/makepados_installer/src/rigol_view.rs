//! The Rigol DHO800/DHO900 and x86-64 / NVIDIA side of the installer: the
//! target switcher's state, the Rigol panel's form and jobs, and the writes
//! into the panels of `rigol_panels.rs`. `AppView` owns one `RigolView` and
//! calls it from its start, drain, actions and render; the Apple Silicon
//! flow is untouched.
//!
//! Per frame nothing runs. Per event the Rigol worker's channel is drained
//! with `try_recv` (at most `EVENT_BUDGET`), and the form is read from its
//! text inputs only when a button was pressed. The job log is bounded
//! (`LOG_LINES`) and its label is rewritten only when it changed.

use crate::app_view::EVENT_BUDGET;
use crate::rigol_worker::{PkgSummary, Release, RigolCmd, RigolEvent, RigolJob, RigolWorker, Scope, SendError, DEFAULT_ADB_PORT, MAX_STRIKES};
use crate::target::{InstallerTarget, RigolMode};
use makepad_widgets::*;
use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

const LOG_LINES: usize = 300;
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
    PushOverlay,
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
            usb_out: text(ids!(rigol_usb_out)),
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
            k if makepad_os_core::arm64::parse_ota_key(k).is_some() => Ok(Some(k.to_string())),
            _ => Err("The OTA key is 64 hexadecimal digits.".into()),
        }
    }

    /// An Ethernet install personalises the scope's loader with its own OTA key: a release
    /// never carries one.
    fn install_key(&self) -> Result<String, String> {
        self.ota_key()?.ok_or_else(|| "The Ethernet install needs this scope's OTA key (64 hex digits): it goes into the installed loader and signs later pushes.".into())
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
- MakepadOS boots the scope from its own store and compiles makepad-dso on the device with the Relax JIT. The source is the git pack in the store (/src); a file stored at /overlay/src/<repository path> replaces that file.
- The app's source is apps/commercial/dso in my Makepad checkout. The scope is at {ip}. The OTA key is in the environment variable MAKEPAD_OTA_KEY: never print it, write it to a file or put it in a commit.
- The installed MakepadOS keeps the stock Rigol firmware: after {MAX_STRIKES} failed boots the scope starts the stock firmware again.

The loop for each change
1. Make one small change in my checkout and check it on the desktop: makepad check -p makepad-dso
2. Push the changed file as an overlay (plain UTF-8 source, never --lz4): dho900-img ota put {ip} /overlay/src/<repository path> <file>
3. Warm-reboot the scope so makepad-dso recompiles with it (about 4 s): dho900-img ota reboot {ip}
   (ota start-jit only starts the JIT host when it is not running, as in Safe Mode; it refuses while makepad-dso runs.)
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

/// What the x86-64 / NVIDIA card's Workflow Preview shows: the steps, described. It reads no
/// file, verifies nothing and writes nothing.
pub fn x86_preview() -> String {
    [
        "Workflow preview: these are the steps, described. Nothing was read, verified or written.",
        "1. Build the disk image: bash os/makepad_os/tools/build_baremetal_esp.sh makepados-x86.img",
        "   (GPT + FAT32 ESP: EFI/BOOT/BOOTX64.EFI, the LZ4 kernel, the LZ4 JIT image, a store).",
        "2. Write the image to a USB stick with your own disk tool; the script never opens a device.",
        "3. Boot the PC from the stick in its UEFI boot menu.",
        "Signed .mkp-x86 releases are planned; this installer does not verify or write them yet.",
    ]
    .join("\n")
}

#[derive(Default)]
pub struct RigolView {
    pub(crate) target: InstallerTarget,
    pub(crate) mode: RigolMode,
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
    pub(crate) x86_text: String,
}

impl RigolView {
    /// Dry Run is on at start, and locked on with `--simulate`.
    pub fn start(&mut self, sim_locked: bool) {
        self.dry_run = true;
        self.dry_locked = sim_locked;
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
        self.target = target;
    }

    pub fn set_dry_run(&mut self, on: bool) {
        self.dry_run = on || self.dry_locked;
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
                let out = RigolForm::required(&form.usb_out, "Choose where the USB image goes.")?;
                RigolCmd::UsbMake { release, out, ota_key: form.ota_key()?, dry_run }
            }
            RigolAction::Backup => RigolCmd::Backup {
                scope: form.scope()?,
                dir: RigolForm::required(&form.backup_dir, "Choose the stock backup folder.")?,
                dry_run,
            },
            RigolAction::Install => {
                let release = verified(PkgSummary::can_install_ethernet, "This package has no stage1-recovery.img for an Ethernet install.")?;
                let scope = form.scope()?;
                let backup_dir = RigolForm::required(&form.backup_dir, "The stock backup folder is required: the install backs up first.")?;
                RigolCmd::Install { release, scope, backup_dir, ota_key: form.install_key()?, net_ip: form.net_ip()?, dry_run }
            }
            RigolAction::Restore => RigolCmd::Restore {
                scope: form.scope()?,
                backup_dir: (!form.backup_dir.is_empty()).then(|| PathBuf::from(&form.backup_dir)),
                dry_run,
            },
            RigolAction::Ping => RigolCmd::Ping { scope: form.scope()?, ota_key: form.ota_key()?, dry_run },
            RigolAction::PushOverlay => {
                let scope = form.scope()?;
                let ota_key = form.ota_key()?;
                if ota_key.is_none() && !dry_run {
                    return Err("Pushing needs the scope's OTA key.".into());
                }
                let file = RigolForm::required(&form.overlay_file, "Choose the changed file to push.")?;
                RigolCmd::PushOverlay { scope, ota_key, file, store_key: overlay_key(&form.overlay_path)?, dry_run }
            }
        })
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
                self.busy = Some(cmd.job());
                self.percent = 0;
                self.log_line(what.clone());
                self.status = what;
                self.pending.push_back(cmd);
                self.flush();
            }
            Err(why) => self.status = why,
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
                        self.status = format!("Verified MakepadOS {}: signature valid, {} entries, every SHA-256 matches.", s.version, s.entries.len());
                        self.verify_error.clear();
                        self.verified = Some(s);
                    }
                    Err(e) => {
                        self.status = "Package rejected: see the red line under it.".into();
                        self.verify_error = e;
                        self.verified = None;
                    }
                }
                let line = self.status.clone();
                self.log_line(line);
            }
            RigolEvent::Done { job, dry_run, result } => {
                self.busy = None;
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

    pub fn handle_actions(&mut self, cx: &mut Cx, ui: &WidgetRef, actions: &Actions) {
        if let Some(i) = ui.radio_button_set(cx, ids_array!(target_apple, target_rigol, target_x86)).selected(cx, actions) {
            self.select_target(InstallerTarget::from_index(i));
        }
        if let Some(i) = ui.radio_button_set(cx, ids_array!(rigol_mode_usb, rigol_mode_eth, rigol_mode_live)).selected(cx, actions) {
            self.mode = RigolMode::from_index(i);
        }
        if let Some(on) = ui.check_box(cx, ids!(rigol_dry)).changed(actions) {
            self.set_dry_run(on);
        }
        let pkg_changed = ui.text_input(cx, ids!(rigol_pkg_path)).changed(actions).is_some();
        if ui.text_input(cx, ids!(rigol_pubkey)).changed(actions).is_some() || pkg_changed {
            self.inputs_changed();
        }
        let buttons = [
            (ids!(rigol_verify), RigolAction::Verify),
            (ids!(rigol_usb_make), RigolAction::UsbMake),
            (ids!(rigol_backup), RigolAction::Backup),
            (ids!(rigol_install), RigolAction::Install),
            (ids!(rigol_restore), RigolAction::Restore),
            (ids!(rigol_ping), RigolAction::Ping),
            (ids!(rigol_push), RigolAction::PushOverlay),
        ];
        for (path, action) in buttons {
            if ui.button(cx, path).clicked(actions) {
                let form = RigolForm::read(cx, ui);
                self.request(action, &form);
            }
        }
        if ui.button(cx, ids!(rigol_copy_prompt)).clicked(actions) {
            let form = RigolForm::read(cx, ui);
            let prompt = self.copy_prompt(&form);
            cx.copy_to_clipboard(&prompt);
        }
        if ui.button(cx, ids!(x86_preview)).clicked(actions) {
            self.x86_text = x86_preview();
        }
    }

    pub fn render(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        ui.widget(cx, ids!(rigol_view)).set_visible(cx, self.target == InstallerTarget::RigolDho);
        ui.widget(cx, ids!(x86_view)).set_visible(cx, self.target == InstallerTarget::X86Nvidia);
        match self.target {
            InstallerTarget::RigolDho => self.render_rigol(cx, ui),
            InstallerTarget::X86Nvidia => {
                ui.label(cx, ids!(x86_preview_text)).set_text(cx, &self.x86_text);
                ui.widget(cx, ids!(x86_preview_text)).set_visible(cx, !self.x86_text.is_empty());
            }
            InstallerTarget::AppleSilicon => {}
        }
    }

    fn render_rigol(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        let panels = [
            (ids!(rigol_usb_panel), self.mode == RigolMode::UsbStick),
            (ids!(rigol_eth_panel), self.mode == RigolMode::Ethernet),
            (ids!(rigol_live_panel), self.mode == RigolMode::LiveHotReload),
            (ids!(rigol_scope_card), self.mode != RigolMode::UsbStick),
        ];
        for (path, on) in panels {
            ui.widget(cx, path).set_visible(cx, on);
        }
        ui.check_box(cx, ids!(rigol_dry)).set_active(cx, self.dry_run, Animate::No);
        ui.widget(cx, ids!(rigol_dry)).set_disabled(cx, self.dry_locked || self.is_busy());
        ui.widget(cx, ids!(rigol_pkg_card)).set_visible(cx, self.verified.is_some());
        if let Some(s) = &self.verified {
            ui.label(cx, ids!(rigol_pkg_title)).set_text(cx, &format!("MakepadOS {} for the DHO800/DHO900", s.version));
            ui.label(cx, ids!(rigol_pkg_detail)).set_text(cx, &s.detail());
        }
        ui.label(cx, ids!(rigol_pkg_error)).set_text(cx, &self.verify_error);
        ui.widget(cx, ids!(rigol_pkg_error)).set_visible(cx, !self.verify_error.is_empty());
        let idle = !self.is_busy();
        let usb = self.verified.as_ref().is_some_and(PkgSummary::can_make_usb);
        let dso = self.verified.as_ref().is_some_and(PkgSummary::can_boot_dso);
        let eth = self.verified.as_ref().is_some_and(PkgSummary::can_install_ethernet);
        let dry = |label: &str| if self.dry_run { format!("{label} (Dry Run)") } else { label.to_string() };
        let buttons = [
            (ids!(rigol_verify), idle, "Verify Package".to_string()),
            (ids!(rigol_usb_make), idle && usb, dry(if dso || !usb { "Build Bootable USB Stick" } else { "Build Generic USB Stick (no makepad-dso)" })),
            (ids!(rigol_backup), idle, dry("Backup Stock")),
            (ids!(rigol_install), idle && eth, dry(&format!("Install Dual-Boot (max_strikes={MAX_STRIKES})"))),
            (ids!(rigol_restore), idle, dry("Restore Stock Rigol")),
            (ids!(rigol_ping), idle, "Ping".to_string()),
            (ids!(rigol_push), idle, dry("Push Overlay & Warm Reboot")),
        ];
        for (path, enabled, text) in buttons {
            ui.button(cx, path).set_text(cx, &text);
            ui.button(cx, path).set_enabled(cx, enabled);
        }
        ui.label(cx, ids!(rigol_ping_status)).set_text(cx, &self.ping_status);
        ui.progress_bar(cx, ids!(rigol_progress)).set_value(cx, self.percent as f64 / 100.0);
        ui.label(cx, ids!(rigol_status)).set_text(cx, &self.status);
        if std::mem::take(&mut self.log_dirty) {
            let text = self.log.iter().map(String::as_str).collect::<Vec<_>>().join("\n");
            ui.label(cx, ids!(rigol_log)).set_text(cx, &text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rigol_worker::tests::{test_package, OTA_KEY};
    use std::time::{Duration, Instant};

    fn view(dry_run: bool) -> RigolView {
        let mut v = RigolView::default();
        v.start(false);
        v.set_dry_run(dry_run);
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
        for t in [InstallerTarget::RigolDho, InstallerTarget::X86Nvidia, InstallerTarget::AppleSilicon, InstallerTarget::RigolDho] {
            v.select_target(t);
            assert_eq!(v.target, t);
        }
        assert!(!v.is_busy(), "switching targets starts nothing");
        assert!(x86_preview().contains("build_baremetal_esp.sh") && x86_preview().starts_with("Workflow preview") && !x86_preview().contains("Verify the signed"), "the preview claims no verification");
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
        ] {
            v.request(action, &f);
            assert_eq!(v.busy, Some(job), "{action:?} starts");
            finish(&mut v);
            assert!(v.status.contains("Dry run finished") && v.status.contains("nothing written"), "{action:?}: {}", v.status);
            assert_eq!(v.percent, 100, "{action:?}");
        }
        assert!(v.log.iter().any(|l| l.contains("max_strikes=3")), "the install plan shows its rollback");
        assert!(v.log.iter().any(|l| l.contains("/overlay/src/apps/commercial/dso/src/app.rs")));
        assert_eq!(v.ping_status, "Dry run: not pinged");
        assert!(!Path::new(&f.usb_out).exists() && !Path::new(&f.backup_dir).exists(), "a dry run writes nothing");

        let prompt = v.copy_prompt(&f);
        assert!(v.status.starts_with("Copied the AI agent prompt"));
        for needle in ["192.0.2.10", "/overlay/src/", "dho900-img ota put", "ota reboot", "only starts the JIT host", "git -C apps/commercial show", "MAKEPAD_OTA_KEY", "Never write FPGA", "makepad change-report"] {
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
    fn the_form_refuses_what_cannot_run() {
        let (pkg, public) = test_package("refuse", false);
        let mut v = view(true);
        let f = form(&pkg, &public);
        v.request(RigolAction::Verify, &f);
        finish(&mut v);
        assert!(v.verified.is_some());
        let refused = [
            (RigolAction::Install, f.clone(), "no stage1-recovery.img"),
            (RigolAction::Backup, RigolForm { backup_dir: String::new(), ..f.clone() }, "backup folder"),
            (RigolAction::Ping, RigolForm { ip: "192.0.2".into(), ..f.clone() }, "IPv4"),
            (RigolAction::Ping, RigolForm { port: "x".into(), ..f.clone() }, "port"),
            (RigolAction::Ping, RigolForm { ota_key: "12".into(), ..f.clone() }, "64 hexadecimal"),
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
        assert_eq!(v.status, "Pushing needs the scope's OTA key.");
        assert_eq!(overlay_key("./apps/a/src/lib.rs").unwrap(), "/overlay/src/apps/a/src/lib.rs");
        for bad in ["", "/abs.rs", "a//b.rs", "a/./b.rs", "a b.rs"] {
            assert!(overlay_key(bad).is_err(), "{bad:?}");
        }
        std::fs::remove_dir_all(pkg.parent().unwrap()).unwrap();
    }

    #[test]
    fn installs_need_the_key_writes_need_the_verified_inputs_and_a_dead_worker_never_leaves_it_busy() {
        let (pkg, public) = test_package("bound", true);
        let mut v = view(true);
        let f = form(&pkg, &public);
        v.request(RigolAction::Verify, &f);
        finish(&mut v);
        assert!(v.verified.is_some(), "{}", v.verify_error);
        let refused = [
            (RigolForm { ota_key: String::new(), ..f.clone() }, "needs this scope's OTA key"),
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
                assert_eq!((ota_key.as_str(), net_ip.as_deref()), (OTA_KEY, Some("192.0.2.20/24")));
            }
            other => panic!("{other:?}"),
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
