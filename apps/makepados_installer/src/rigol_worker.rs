//! The Rigol DHO800/DHO900 worker: one long-lived thread that runs the
//! Rigol panel's jobs one at a time and reports through an event channel
//! plus `SignalToUI`. The UI sends with `try_send` (a full queue hands the
//! command back, a stopped worker says so) and drains with `try_recv`; it
//! never waits.
//!
//! Package verification always runs for real: it streams the file
//! (Ed25519 signature first, then the layout, then every entry's SHA-256),
//! then checks v2 cache contents against the signed inputs. Writes (a USB
//! image, the scope's flash, an OTA push) run the `dho900-img` tool in Live
//! mode, the same code paths as its command line, bound to the release that
//! was verified (its signer and manifest SHA-256). Dry Run reads and checks
//! every input the real run would (the package entries' contents, the backup
//! folder, the overlay file) and simulates the rest: nothing is written and
//! nothing is sent to the scope. OTA keys reach the tool in its environment
//! (`MAKEPAD_OTA_KEY`), never on its command line.
//!
//! The x86-64 PC's jobs run here too: the boot selector (`uefi_boot`), the
//! payload check that stages a checked copy and its stick image
//! (`x86_esp_image`), USB stick scans and writes (`usb_stick`), and the
//! dual-boot preflight, install and uninstall (`pc_dualboot`). Each live
//! change runs after one administrator prompt; Dry Run scans and changes a
//! simulated PC and writes a simulated stick (a scratch file). The staged
//! payload folder is this worker's: it is removed when a newer check replaces
//! it and when the worker stops.

use crate::pc_dualboot::{self, DualAction, DualPlan, PcHost, Preflight};
use crate::rpi5_worker::{self, Destination};
use crate::uefi_boot::{self, BootAction, FirmwareBoot, PcOs};
use crate::usb_stick::{self, Phase, UsbDrive, UsbScan, WriteJob};
use crate::x86_esp_image::{self, mib, scratch_dir, StagedPayload};
use dho900_pkg::pkg::{self, names, VerifiedFile};
use dho900_pkg::{entries, hex, load_key32};
use makepad_widgets::SignalToUI;
use std::io::{BufRead, BufReader, Read};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};

/// The dual-boot install's rollback: this many failed boots return to the stock firmware.
pub const MAX_STRIKES: u8 = 3;
pub const DEFAULT_ADB_PORT: u16 = 55555;
pub const OTA_KEY_ENV: &str = "MAKEPAD_OTA_KEY";
/// Where the installer finds `dho900-img` first.
pub const TOOL_ENV: &str = "MAKEPAD_DHO900_IMG";
const TOOL: &str = "dho900-img";
const FETCH_WIFI_FW: &str = "--fetch-wifi-fw";
const WIFI_FW_STEP: &str = "Download the RTL8822BU Wi-Fi firmware and radio tables from git.kernel.org, check them and add them at /firmware/rtw88/";
const QUEUE: usize = 16;
const BACKUP_MANIFEST: &str = "manifest.sha256";

/// The scope on the network: its IPv4 address and ADB-over-TCP port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scope {
    pub ip: Ipv4Addr,
    pub adb_port: u16,
}

/// The firmware a Boot OS switch starts next.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RigolBoot {
    #[default]
    MakepadOs,
    Stock,
}

impl RigolBoot {
    pub fn from_index(i: usize) -> Self {
        if i == 0 { Self::MakepadOs } else { Self::Stock }
    }
    /// `dho900-img boot-select --target`.
    pub fn arg(self) -> &'static str {
        match self {
            Self::MakepadOs => "makepados",
            Self::Stock => "stock",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::MakepadOs => "MakepadOS",
            Self::Stock => "Stock Rigol",
        }
    }
}

/// The release a write is bound to: the package file, the signer it verified against and the
/// SHA-256 of its signed manifest. The tool refuses any other release at that path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub pkg: PathBuf,
    pub signer: String,
    pub manifest_sha256: String,
}

/// Where the x86-64 stick image goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsbDest {
    /// A new image file.
    File(PathBuf),
    Stick(UsbDrive),
}

#[derive(Clone, Debug)]
pub enum RigolCmd {
    Verify { pkg: PathBuf, pubkey: String },
    /// `stick`: the image goes to a scratch file and then onto this stick (`out` is unused).
    /// `wifi_fw`: the tool downloads the RTL8822BU adapter's files and adds them to the store.
    UsbMake { release: Release, out: PathBuf, ota_key: Option<String>, stick: Option<UsbDrive>, wifi_fw: bool, dry_run: bool },
    Backup { scope: Scope, dir: PathBuf, dry_run: bool },
    /// `net_ip`: the address MakepadOS answers at after the install (`A.B.C.D/prefix`).
    Install { release: Release, scope: Scope, backup_dir: PathBuf, ota_key: Option<String>, net_ip: Option<String>, wifi_fw: bool, dry_run: bool },
    Restore { scope: Scope, backup_dir: Option<PathBuf>, dry_run: bool },
    Ping { scope: Scope, ota_key: Option<String>, dry_run: bool },
    /// Downloads the RTL8822BU adapter's files and puts them on a scope that runs MakepadOS.
    PutWifiFw { scope: Scope, ota_key: Option<String>, dry_run: bool },
    PushOverlay { scope: Scope, ota_key: Option<String>, file: PathBuf, store_key: String, dry_run: bool },
    /// Switches an installed scope's next boot. `from_makepados`: the scope runs MakepadOS and
    /// is asked over the signed OTA link (`target` is then `Stock`); otherwise its stock
    /// firmware is reached over ADB.
    BootSelect { scope: Scope, target: RigolBoot, from_makepados: bool, ota_key: Option<String>, dry_run: bool },
    /// Reads the x86-64 PC's firmware boot entries; Dry Run reads a simulated PC.
    PcScan { dry_run: bool },
    /// Switches the PC's next or default boot entry as scanned, after one administrator prompt.
    PcSwitch { boot: FirmwareBoot, os: PcOs, action: BootAction, dry_run: bool },
    /// Checks an x86-64 payload folder or image and stages a checked copy (read-only on the
    /// source; Dry Run makes no difference).
    X86Check { source: PathBuf },
    /// Publishes the staged stick image as a new file, or writes it to a stick.
    X86Usb { staged: StagedPayload, dest: UsbDest, dry_run: bool },
    /// Builds a Pi 5 card image or SSH kit, or writes and verifies the selected card.
    RaspberryPi5 { build: rpi5_img::Build, dest: Destination, dry_run: bool },
    /// Lists the removable USB sticks; Dry Run lists the simulated one.
    UsbScan { dry_run: bool },
    /// The PC's read-only dual-boot preflight; Dry Run probes the simulated `sim` PC.
    DualPreflight { dry_run: bool, sim: PcHost },
    /// Runs a reviewed install or uninstall plan made from `made_from` (and `staged`).
    DualRun { plan: DualPlan, made_from: Preflight, staged: Option<StagedPayload>, dry_run: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RigolJob {
    Verify,
    UsbMake,
    Backup,
    Install,
    Restore,
    Ping,
    PutWifiFw,
    PushOverlay,
    BootSelect,
    PcScan,
    PcSwitch,
    X86Check,
    X86Usb,
    RaspberryPi5,
    UsbScan,
    DualPreflight,
    DualInstall,
    DualUninstall,
}

impl RigolCmd {
    pub fn job(&self) -> RigolJob {
        match self {
            RigolCmd::Verify { .. } => RigolJob::Verify,
            RigolCmd::UsbMake { .. } => RigolJob::UsbMake,
            RigolCmd::Backup { .. } => RigolJob::Backup,
            RigolCmd::Install { .. } => RigolJob::Install,
            RigolCmd::Restore { .. } => RigolJob::Restore,
            RigolCmd::Ping { .. } => RigolJob::Ping,
            RigolCmd::PutWifiFw { .. } => RigolJob::PutWifiFw,
            RigolCmd::PushOverlay { .. } => RigolJob::PushOverlay,
            RigolCmd::BootSelect { .. } => RigolJob::BootSelect,
            RigolCmd::PcScan { .. } => RigolJob::PcScan,
            RigolCmd::PcSwitch { .. } => RigolJob::PcSwitch,
            RigolCmd::X86Check { .. } => RigolJob::X86Check,
            RigolCmd::X86Usb { .. } => RigolJob::X86Usb,
            RigolCmd::RaspberryPi5 { .. } => RigolJob::RaspberryPi5,
            RigolCmd::UsbScan { .. } => RigolJob::UsbScan,
            RigolCmd::DualPreflight { .. } => RigolJob::DualPreflight,
            RigolCmd::DualRun { plan, .. } => match plan.action {
                DualAction::Install => RigolJob::DualInstall,
                DualAction::Uninstall => RigolJob::DualUninstall,
            },
        }
    }

    pub fn dry_run(&self) -> bool {
        match self {
            RigolCmd::Verify { .. } | RigolCmd::X86Check { .. } => false,
            RigolCmd::UsbMake { dry_run, .. }
            | RigolCmd::Backup { dry_run, .. }
            | RigolCmd::Install { dry_run, .. }
            | RigolCmd::Restore { dry_run, .. }
            | RigolCmd::Ping { dry_run, .. }
            | RigolCmd::PutWifiFw { dry_run, .. }
            | RigolCmd::PushOverlay { dry_run, .. }
            | RigolCmd::BootSelect { dry_run, .. }
            | RigolCmd::PcScan { dry_run }
            | RigolCmd::PcSwitch { dry_run, .. }
            | RigolCmd::X86Usb { dry_run, .. }
            | RigolCmd::RaspberryPi5 { dry_run, .. }
            | RigolCmd::UsbScan { dry_run }
            | RigolCmd::DualPreflight { dry_run, .. }
            | RigolCmd::DualRun { dry_run, .. } => *dry_run,
        }
    }
}

/// What the verified-package card shows, and what a write is bound to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PkgSummary {
    pub path: PathBuf,
    /// The public key as it was typed: the card is stale once the form's differs.
    pub pubkey_input: String,
    pub version: String,
    pub created_unix: u64,
    pub notes: String,
    pub signer: String,
    pub manifest_sha256: String,
    /// Name, length, compression.
    pub entries: Vec<(String, u64, &'static str)>,
    pub total_bytes: u64,
    pub pool: Option<String>,
}

impl PkgSummary {
    pub fn has(&self, name: &str) -> bool {
        self.entries.iter().any(|(n, _, _)| n == name)
    }

    /// A MakepadOS stick: the JIT host, the standard library and the open-source apps.
    pub fn can_make_usb(&self) -> bool {
        [names::JIT_ELF, names::STD_BUNDLE, names::GIT_PACK].iter().all(|n| self.has(n))
    }

    /// A stick that boots into makepad-dso, whose source is the commercial pack.
    pub fn can_boot_dso(&self) -> bool {
        self.can_make_usb() && self.has(names::COMMERCIAL_PACK)
    }

    /// Everything over ADB: the recovery loader and the internal store a stick would carry.
    pub fn can_install_ethernet(&self) -> bool {
        self.has(names::RECOVERY) && self.can_make_usb()
    }

    pub fn release(&self) -> Release {
        Release { pkg: self.path.clone(), signer: self.signer.clone(), manifest_sha256: self.manifest_sha256.clone() }
    }

    pub fn detail(&self) -> String {
        let mut lines = vec![format!(
            "signed by {}…  ·  manifest {}…  ·  {:.1} MiB",
            &self.signer[..16],
            &self.manifest_sha256[..16],
            self.total_bytes as f64 / (1 << 20) as f64
        )];
        for (name, len, compression) in &self.entries {
            lines.push(format!("{name:<20} {:>10.1} KiB  {compression}", *len as f64 / 1024.0));
        }
        lines.push(match (self.can_boot_dso(), self.can_make_usb()) {
            (true, _) => "USB stick: boots makepad-dso (commercial.pack included)".into(),
            (false, true) => "USB stick: generic MakepadOS without makepad-dso (no commercial.pack)".into(),
            (false, false) => "USB stick: not possible (needs makepad-jit.elf, std-bundle, makepad.pack)".into(),
        });
        lines.push(match (self.has(names::RECOVERY), self.can_make_usb()) {
            (true, true) => "Ethernet: recovery and the full internal store over ADB, no USB stick needed".into(),
            (true, false) => "Ethernet: not possible (needs makepad-jit.elf, std-bundle, makepad.pack)".into(),
            (false, _) => "Ethernet: not possible (needs stage1-recovery.img)".into(),
        });
        if let Some(pool) = &self.pool {
            lines.push(format!("Store pool seed · {pool}"));
        } else if self.has(names::JIT_CACHE) {
            lines.push("Store CodeDB · no compiled code".into());
        }
        if self.has(names::WEB_CLIENTS) {
            lines.push("Web clients · built in, a browser opens them without a compile on the scope".into());
        }
        if !self.notes.is_empty() {
            let first = self.notes.lines().next().unwrap_or_default();
            lines.push(format!("notes: {}", first.chars().map(|c| if c.is_control() { '·' } else { c }).collect::<String>()));
        }
        lines.join("\n")
    }
}

/// Streams and verifies a package against a trusted key (hex or key file).
pub fn verify_package(path: &Path, pubkey: &str) -> Result<PkgSummary, String> {
    let public = load_key32(pubkey, "public key")?;
    let v = pkg::verify_file(path, &public)?;
    let m = v.manifest();
    Ok(PkgSummary {
        path: path.to_path_buf(),
        pubkey_input: pubkey.to_string(),
        version: m.version.clone(),
        created_unix: m.created_unix,
        notes: m.release_notes.clone(),
        signer: hex(&public),
        manifest_sha256: hex(&v.manifest_sha256()),
        entries: m.entries.iter().map(|e| (e.name.clone(), e.len, e.compression.as_str())).collect(),
        total_bytes: v.file_len(),
        pool: entries::verified_pool(&v, false)?.map(|pool| pool.summary()),
    })
}

/// Verifies the bound release again and checks the content of every entry a write uses: the
/// same checks `dho900-img install-pkg` makes before it builds or connects.
pub fn check_release(release: &Release, need: &[&str]) -> Result<VerifiedFile, String> {
    let v = pkg::verify_file(&release.pkg, &load_key32(&release.signer, "signer")?)?;
    if hex(&v.manifest_sha256()) != release.manifest_sha256 {
        return Err("the package file is not the release that was verified: verify it again".into());
    }
    for name in need {
        let bytes = v.read_entry(name)?.ok_or_else(|| format!("the package has no {name}"))?;
        entries::check_entry(name, &bytes)?;
    }
    let pool = entries::verified_pool(&v, false)?;
    for name in [names::COMMERCIAL_PACK, names::KERNEL, names::JIT_CACHE, names::WEB_CLIENTS] {
        if pool.is_some() && matches!(name, names::COMMERCIAL_PACK | names::JIT_CACHE) { continue; }
        if let Some(bytes) = v.read_entry(name)? {
            entries::check_entry(name, &bytes)?;
        }
    }
    Ok(v)
}

fn regular(path: &Path) -> Result<std::fs::File, String> {
    let link = std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !link.file_type().is_file() {
        return Err(format!("{}: not a regular file (symbolic links are refused)", path.display()));
    }
    std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = regular(path)?;
    let (mut h, mut buf) = (makepad_os_core::ota::Sha256::new(), vec![0u8; 1 << 20]);
    loop {
        match f.read(&mut buf).map_err(|e| format!("{}: {e}", path.display()))? {
            0 => return Ok(hex(&h.finalize())),
            n => h.update(&buf[..n]),
        }
    }
}

/// Whether Restore flashes the stock recovery, decided from the backup folder: not without
/// backup files; from `dir` when its `manifest.sha256` names `recovery.bin` with the SHA-256 it
/// has and its `boot.bin` was taken before the install (`KRNL`). Any other backup files refuse
/// the restore. `dho900-img uninstall --backup-dir` checks the whole backup again, and the image
/// itself (a valid stock recovery, never a MakepadOS loader), before it touches the scope.
pub fn restore_source(dir: Option<&Path>) -> Result<Option<PathBuf>, String> {
    let Some(dir) = dir else { return Ok(None) };
    let (manifest, rec) = (dir.join(BACKUP_MANIFEST), dir.join("recovery.bin"));
    let exists = |p: &Path| std::fs::symlink_metadata(p).is_ok();
    if !exists(&manifest) {
        if exists(&rec) {
            return Err(format!("{} has recovery.bin but no {BACKUP_MANIFEST}: Restore never flashes an unverified recovery", dir.display()));
        }
        return Ok(None);
    }
    let mut text = String::new();
    regular(&manifest)?.take(64 << 10).read_to_string(&mut text).map_err(|e| format!("{}: {e}", manifest.display()))?;
    let expected = text
        .lines()
        .find_map(|l| l.strip_suffix("  recovery.bin"))
        .ok_or_else(|| format!("{} does not list recovery.bin", manifest.display()))?;
    if sha256_file(&rec)? != expected {
        return Err(format!("{}: does not match {BACKUP_MANIFEST}; Restore refuses it", rec.display()));
    }
    let mut selector = [0u8; 4];
    regular(&dir.join("boot.bin"))?.read_exact(&mut selector).map_err(|e| format!("boot.bin: {e}"))?;
    if &selector != b"KRNL" {
        return Err(format!("{} was backed up after MakepadOS was installed: it holds no stock recovery", dir.display()));
    }
    Ok(Some(dir.to_path_buf()))
}

/// A backup goes into a folder that holds none yet: `dho900-img` never overwrites one.
fn check_backup_folder(dir: &Path) -> Result<(), String> {
    let Ok(list) = std::fs::read_dir(dir) else { return Ok(()) };
    let taken = list.flatten().any(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        name == BACKUP_MANIFEST || name.ends_with(".bin")
    });
    if taken {
        return Err(format!("{} already holds a backup: a backup is never overwritten; choose an empty folder", dir.display()));
    }
    Ok(())
}

/// A source overlay is plain UTF-8 text, stored as it is.
fn check_overlay(file: &Path) -> Result<u64, String> {
    let mut bytes = Vec::new();
    regular(file)?.read_to_end(&mut bytes).map_err(|e| format!("{}: {e}", file.display()))?;
    std::str::from_utf8(&bytes).map_err(|_| format!("{}: a source overlay must be UTF-8 text", file.display()))?;
    Ok(bytes.len() as u64)
}

#[derive(Debug)]
pub enum RigolEvent {
    Log(String),
    Progress { job: RigolJob, percent: u8, text: String },
    Verified(Result<PkgSummary, String>),
    PcScanned(Result<FirmwareBoot, String>),
    X86Checked(Result<StagedPayload, String>),
    UsbScanned(Result<UsbScan, String>),
    DualChecked(Result<Preflight, String>),
    Done { job: RigolJob, dry_run: bool, result: Result<String, String> },
}

/// One run of `dho900-img`: its arguments and the environment it gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invocation {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

fn key_env(ota_key: Option<&str>) -> Vec<(String, String)> {
    ota_key.iter().map(|k| (OTA_KEY_ENV.to_string(), k.to_string())).collect()
}

fn invocation(args: &[&str], ota_key: Option<&str>) -> Invocation {
    Invocation { args: args.iter().map(|a| a.to_string()).collect(), env: key_env(ota_key) }
}

/// The `dho900-img` runs a live command makes, in order.
pub fn invocations(cmd: &RigolCmd) -> Result<Vec<Invocation>, String> {
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let bound = |r: &Release| -> Vec<String> {
        let pkg = s(&r.pkg);
        ["install-pkg", "--pkg", pkg.as_str(), "--pubkey", r.signer.as_str(), "--manifest-sha256", r.manifest_sha256.as_str()].iter().map(|a| a.to_string()).collect()
    };
    Ok(match cmd {
        RigolCmd::Verify { .. }
        | RigolCmd::PcScan { .. }
        | RigolCmd::PcSwitch { .. }
        | RigolCmd::X86Check { .. }
        | RigolCmd::X86Usb { .. }
        | RigolCmd::RaspberryPi5 { .. }
        | RigolCmd::UsbScan { .. }
        | RigolCmd::DualPreflight { .. }
        | RigolCmd::DualRun { .. } => vec![],
        RigolCmd::UsbMake { release, out, ota_key, wifi_fw, .. } => {
            let mut args = bound(release);
            args.extend(["--usb-out".into(), s(out)]);
            args.extend(wifi_fw.then(|| FETCH_WIFI_FW.to_string()));
            vec![Invocation { args, env: key_env(ota_key.as_deref()) }]
        }
        RigolCmd::Backup { scope, dir, .. } => {
            vec![invocation(&["backup", "--ip", &scope.ip.to_string(), "--port", &scope.adb_port.to_string(), "--dir", &s(dir)], None)]
        }
        RigolCmd::Install { release, scope, backup_dir, ota_key, net_ip, wifi_fw, .. } => {
            let mut args = bound(release);
            args.extend([
                "--ip".into(), scope.ip.to_string(), "--port".into(), scope.adb_port.to_string(), "--backup-dir".into(),
                s(backup_dir), "--max-strikes".into(), MAX_STRIKES.to_string(), "--internal-store-mib".into(), "auto".into(),
            ]);
            if let Some(net) = net_ip {
                args.extend(["--net-ip".into(), net.clone()]);
            }
            args.extend(wifi_fw.then(|| FETCH_WIFI_FW.to_string()));
            vec![Invocation { args, env: key_env(ota_key.as_deref()) }]
        }
        RigolCmd::Restore { scope, backup_dir, .. } => {
            let mut args = vec![
                "uninstall".to_string(), "--ip".into(), scope.ip.to_string(), "--port".into(), scope.adb_port.to_string(),
                "--remove-internal-store".into(),
            ];
            if let Some(dir) = restore_source(backup_dir.as_deref())? {
                args.extend(["--backup-dir".into(), s(&dir)]);
            }
            vec![Invocation { args, env: vec![] }]
        }
        RigolCmd::Ping { scope, ota_key, .. } => vec![invocation(&["ota", "ping", &scope.ip.to_string()], ota_key.as_deref())],
        RigolCmd::PutWifiFw { scope, ota_key, .. } => {
            vec![invocation(&["ota", "put-wifi-fw", &scope.ip.to_string(), "--fetch"], ota_key.as_deref())]
        }
        // A warm reboot (about 4 s) brings MakepadOS back with the overlay in the store;
        // `ota start-jit` only starts a JIT host that is not running (Safe Mode).
        RigolCmd::PushOverlay { scope, ota_key, file, store_key, .. } => vec![
            invocation(&["ota", "put", &scope.ip.to_string(), store_key, &s(file)], ota_key.as_deref()),
            invocation(&["ota", "reboot", &scope.ip.to_string()], ota_key.as_deref()),
        ],
        // The stock firmware's ADB port does not apply to a running MakepadOS, and only the
        // signed OTA request needs the key.
        RigolCmd::BootSelect { scope, target, from_makepados: true, ota_key, .. } => vec![invocation(
            &["boot-select", "--ip", &scope.ip.to_string(), "--target", target.arg(), "--from", "makepados"],
            ota_key.as_deref(),
        )],
        RigolCmd::BootSelect { scope, target, from_makepados: false, .. } => vec![invocation(
            &["boot-select", "--ip", &scope.ip.to_string(), "--port", &scope.adb_port.to_string(), "--target", target.arg()],
            None,
        )],
    })
}

fn tool_name() -> String {
    format!("{TOOL}{}", std::env::consts::EXE_SUFFIX)
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else { return false };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    meta.is_file()
}

/// `dho900-img` (`.exe` on Windows) as an absolute path: `MAKEPAD_DHO900_IMG` (resolved here, so
/// a bare name never falls through to a `PATH` search), else beside this executable, else in an
/// absolute `PATH` folder. Only executable files count.
pub fn find_tool() -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os(TOOL_ENV) {
        let path = std::fs::canonicalize(&p).map_err(|e| format!("{TOOL_ENV}={}: {e}", Path::new(&p).display()))?;
        return if is_executable(&path) { Ok(path) } else { Err(format!("{TOOL_ENV}={}: not an executable file", path.display())) };
    }
    let name = tool_name();
    let beside = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(&name)));
    let on_path: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).filter(|d| d.is_absolute()).map(|d| d.join(&name)).collect())
        .unwrap_or_default();
    beside
        .into_iter()
        .chain(on_path)
        .find(|p| is_executable(p))
        .and_then(|p| std::fs::canonicalize(p).ok())
        .ok_or_else(|| format!("{name} not found: build it (cargo build --release in os/tools/dho900_img) and set {TOOL_ENV} to its path"))
}

/// The simulated steps of a Dry Run, with what each would do.
fn dry_steps(cmd: &RigolCmd) -> Vec<String> {
    let mut steps = match cmd {
        RigolCmd::Verify { .. } | RigolCmd::PcScan { .. } | RigolCmd::X86Check { .. } | RigolCmd::X86Usb { .. }
        | RigolCmd::RaspberryPi5 { .. } | RigolCmd::UsbScan { .. } | RigolCmd::DualPreflight { .. } => vec![],
        RigolCmd::DualRun { plan, .. } => plan.steps.clone(),
        RigolCmd::PcSwitch { boot, os, action, .. } => {
            boot.commands(*os, *action).unwrap_or_default().iter().map(|c| format!("Run {}", c.join(" "))).collect()
        }
        RigolCmd::UsbMake { out, ota_key, stick, .. } => vec![
            "Partition the stick: GPT, FAT32 boot files + makepad-store".into(),
            "Store makepad-jit.elf, std-bundle, git packs and any verified cache seed".into(),
            match ota_key {
                Some(_) => "Security phrase on the stick: set (the image file is written readable by you only)".into(),
                None => "Security phrase on the stick: none, so the scope makes its own at its first start".into(),
            },
            match stick {
                Some(d) => format!("Write the image (a scratch file, removed after) to {}, read it back and compare SHA-256", d.label()),
                None => format!("Publish the image at {}", out.display()),
            },
        ],
        RigolCmd::Backup { scope, dir, .. } => vec![
            format!("Connect to ADB at {}:{} and check root", scope.ip, scope.adb_port),
            "Read parameter, idb, uboot, trust, boot, recovery, backup, misc (temporary files in /data/local/tmp, removed after)".into(),
            format!("Write them, then manifest.sha256, into {} (never over an existing backup)", dir.display()),
        ],
        RigolCmd::Install { scope, backup_dir, ota_key, net_ip, .. } => vec![
            match ota_key {
                Some(_) => "Personalise stage1-recovery.img for this scope (its security phrase or key) and check it as the loader would".into(),
                None => "Check stage1-recovery.img as the loader would. The scope makes its own six-word phrase at its first start".into(),
            },
            "Lay out the internal store: makepad-jit.elf, std-bundle, source packs, the warm Relax cache and any given phrase (2048 MiB, or what the package needs)".into(),
            format!("Connect to ADB at {}:{}, check root and the PARM table", scope.ip, scope.adb_port),
            format!("Back up the stock partitions into {} (an existing stock backup there is kept and checked against the scope)", backup_dir.display()),
            "Safety interlock: the backup partition must hold the stock KRNL kernel".into(),
            "Flash recovery and verify its SHA-256 by readback".into(),
            format!("Write the A/B strike records (max_strikes={MAX_STRIKES}) in misc"),
            "Upload the internal store to /data/makepad_store.img over ADB: no USB stick needed".into(),
            "Flip boot KRNL → MKPB (4 bytes, readback verified)".into(),
            "Clean temp files, sync, and trigger a clean Android reboot (unmounts /data cleanly; avoids DirtyJournal)".into(),
            match net_ip {
                Some(ip) => format!("MakepadOS will answer at {ip} after the reboot"),
                None => "MakepadOS will answer at the release's default address after the reboot".into(),
            },
        ],
        RigolCmd::Restore { scope, backup_dir, .. } => vec![
            format!("Connect to ADB at {}:{}", scope.ip, scope.adb_port),
            "Flip boot MKPB → KRNL: the stock Rigol firmware boots again".into(),
            "Reset the strike records in misc".into(),
            match restore_source(backup_dir.as_deref()) {
                Ok(Some(dir)) => format!("Restore the stock recovery from {} (verified against its manifest)", dir.join("recovery.bin").display()),
                _ => "Keep the recovery partition (no stock backup in the folder)".into(),
            },
            "Remove the MakepadOS internal store /data/makepad_store.img".into(),
            "Clean temp files, sync, and trigger a clean Android reboot".into(),
        ],
        RigolCmd::Ping { scope, .. } => vec![format!("Ping MakepadOS at {} over the OTA UDP port", scope.ip)],
        RigolCmd::PutWifiFw { scope, .. } => vec![
            "Download the RTL8822BU firmware and radio tables from git.kernel.org and check them".into(),
            format!("Put both files in /firmware/rtw88/ on {} over the signed OTA link", scope.ip),
            "An adapter that waits for them starts within about 10 seconds; one that already works needs a replug or a reboot".into(),
        ],
        RigolCmd::PushOverlay { scope, file, store_key, .. } => vec![
            format!("Put {} at {store_key} on {}", file.display(), scope.ip),
            "Warm reboot (about 4 s): makepad-dso recompiles with the overlay".into(),
        ],
        RigolCmd::BootSelect { scope, from_makepados: true, .. } => vec![
            format!("Ask MakepadOS at {} over the signed OTA link: reboot-stock", scope.ip),
            "MakepadOS flips boot MKPB → KRNL, resets the strike records and keeps recovery".into(),
            "The scope restarts into the stock Rigol firmware".into(),
        ],
        RigolCmd::BootSelect { scope, target, .. } => {
            let mut steps = vec![
                format!("Connect to ADB at {}:{}, check root and the PARM table", scope.ip, scope.adb_port),
                "Safety interlock: backup holds the stock KRNL kernel and boot differs from it only in its 4-byte selector".into(),
            ];
            let flip = match target {
                RigolBoot::MakepadOs => {
                    steps.push("Check that recovery holds a valid MakepadOS loader (never written)".into());
                    "Reset the strike records in misc, then flip boot KRNL → MKPB (readback verified)"
                }
                RigolBoot::Stock => "Flip boot MKPB → KRNL (readback verified), then reset the strike records in misc",
            };
            steps.push(flip.into());
            steps.push("Recovery and backup are kept as they are".into());
            steps.push(format!("Clean temp files, sync, and trigger a clean Android reboot into {}", target.label()));
            steps
        }
    };
    // The tool gets them before it lays out a store or connects.
    if matches!(cmd, RigolCmd::UsbMake { wifi_fw: true, .. } | RigolCmd::Install { wifi_fw: true, .. }) {
        steps.insert(0, WIFI_FW_STEP.into());
    }
    steps
}

/// The exact `dho900-img` command a Boot OS switch runs, and what it does.
pub fn boot_preview(cmd: &RigolCmd) -> Result<String, String> {
    let mut lines = Vec::new();
    for inv in invocations(cmd)? {
        let key = if inv.env.is_empty() { "" } else { "MAKEPAD_OTA_KEY=<OTA key> " };
        lines.push(format!("{key}{TOOL} {}", inv.args.join(" ")));
    }
    lines.extend(dry_steps(cmd).iter().enumerate().map(|(i, step)| format!("{}. {step}", i + 1)));
    Ok(lines.join("\n"))
}

/// The entries a MakepadOS store is filled from, on a stick or in the scope's `/data`.
const STORE_ENTRIES: [&str; 3] = [names::JIT_ELF, names::STD_BUNDLE, names::GIT_PACK];

/// The warm JIT cache a store is seeded with, already checked by `check_release`.
fn cache_seed(v: &VerifiedFile) -> &'static str {
    match v.read_entry(names::JIT_CACHE) {
        Ok(Some(bytes)) if bytes.starts_with(&dho900_pkg::jit_cache::ARCHIVE_MAGIC) => "MKPPOOL3 LL/SC pool checked",
        Ok(Some(_)) => "CodeDB checked",
        _ => "no cache seed",
    }
}

/// What a Dry Run checks for real before it simulates: every input it can read, as the live
/// run's tool would.
fn dry_check(cmd: &RigolCmd) -> Result<String, String> {
    match cmd {
        RigolCmd::UsbMake { release, .. } => {
            let v = check_release(release, &STORE_ENTRIES)?;
            Ok(format!("package {} verified · {} for the USB store", v.manifest().version, cache_seed(&v)))
        }
        RigolCmd::Install { release, .. } => {
            let v = check_release(release, &[&[names::RECOVERY][..], &STORE_ENTRIES].concat())?;
            Ok(format!("package {} verified · recovery, Relax, std and source packs · {} for the internal store", v.manifest().version, cache_seed(&v)))
        }
        _ => local_check(cmd),
    }
}

/// The checks of local inputs both a Dry Run and a live run make before anything else.
fn local_check(cmd: &RigolCmd) -> Result<String, String> {
    match cmd {
        RigolCmd::Backup { dir, .. } => check_backup_folder(dir).map(|_| String::new()),
        RigolCmd::Restore { backup_dir, .. } => Ok(match restore_source(backup_dir.as_deref())? {
            Some(dir) => format!("stock backup in {} matches its manifest", dir.display()),
            None => String::new(),
        }),
        RigolCmd::PushOverlay { file, .. } => {
            let len = check_overlay(file)?;
            Ok(format!("overlay {} ({len} bytes, UTF-8) readable", file.display()))
        }
        RigolCmd::PcSwitch { boot, os, .. } => boot.entry(*os).map(|e| format!("boot entry {} ({})", e.id, e.label)),
        _ => Ok(String::new()),
    }
}

/// Why a command did not reach the worker.
#[derive(Debug)]
pub enum SendError {
    /// The queue is full: try again on a later frame.
    Full(RigolCmd),
    /// The worker thread has stopped: nothing will run.
    Stopped,
}

pub struct RigolWorker {
    commands: SyncSender<RigolCmd>,
    events: Receiver<RigolEvent>,
}

impl RigolWorker {
    pub fn start() -> std::io::Result<Self> {
        let (commands, jobs) = mpsc::sync_channel::<RigolCmd>(QUEUE);
        let (results, events) = mpsc::channel();
        std::thread::Builder::new().name("makepados-rigol".into()).spawn(move || Runner { results, staged: None }.run(jobs))?;
        Ok(Self { commands, events })
    }

    /// Queues a command without blocking.
    pub fn send(&self, cmd: RigolCmd) -> Result<(), SendError> {
        self.commands.try_send(cmd).map_err(|e| match e {
            TrySendError::Full(c) => SendError::Full(c),
            TrySendError::Disconnected(_) => SendError::Stopped,
        })
    }

    pub fn try_recv(&self) -> Option<RigolEvent> {
        match self.events.try_recv() {
            Ok(e) => Some(e),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn recv_timeout(&self, d: std::time::Duration) -> Option<RigolEvent> {
        self.events.recv_timeout(d).ok()
    }

    /// A worker whose thread has already stopped.
    #[cfg(test)]
    pub(crate) fn stopped() -> Self {
        let (commands, _) = mpsc::sync_channel::<RigolCmd>(1);
        let (_, events) = mpsc::channel();
        Self { commands, events }
    }
}

struct Runner {
    results: mpsc::Sender<RigolEvent>,
    /// The folder of the latest staged x86-64 payload: this worker's to remove.
    staged: Option<PathBuf>,
}

impl Runner {
    fn send(&self, e: RigolEvent) -> bool {
        let ok = self.results.send(e).is_ok();
        SignalToUI::set_ui_signal();
        ok
    }

    fn run(mut self, jobs: Receiver<RigolCmd>) {
        while let Ok(cmd) = jobs.recv() {
            let job = cmd.job();
            let ok = match &cmd {
                RigolCmd::Verify { pkg, pubkey } => self.send(RigolEvent::Verified(verify_package(pkg, pubkey))),
                RigolCmd::PcScan { dry_run } => {
                    self.send(RigolEvent::PcScanned(if *dry_run { Ok(uefi_boot::simulated_pc()) } else { uefi_boot::scan_this_pc() }))
                }
                RigolCmd::X86Check { source } => {
                    let staged = x86_esp_image::stage_payload(source, &mut |done, total| {
                        self.send(RigolEvent::Progress { job, percent: (done * 100 / total.max(1)) as u8, text: format!("Building the stick image: {} of {}", mib(done), mib(total)) });
                    });
                    if let Ok(s) = &staged {
                        self.forget_staged();
                        self.staged = Some(s.dir.clone());
                    }
                    self.send(RigolEvent::X86Checked(staged))
                }
                RigolCmd::UsbScan { dry_run } => self.send(RigolEvent::UsbScanned(usb_stick::scan(*dry_run))),
                RigolCmd::DualPreflight { dry_run, sim } => self.send(RigolEvent::DualChecked(pc_dualboot::probe(*dry_run, *sim))),
                _ => {
                    let dry_run = cmd.dry_run();
                    let result = match &cmd {
                        RigolCmd::X86Usb { staged, dest, dry_run } => self.x86_usb(staged, dest, *dry_run),
                        RigolCmd::RaspberryPi5 { build, dest, dry_run } => rpi5_worker::run(build, dest, *dry_run, |percent, text| {
                            self.send(RigolEvent::Progress { job, percent, text });
                        }),
                        _ if dry_run => self.simulate(&cmd),
                        _ => self.live(&cmd),
                    };
                    self.send(RigolEvent::Done { job, dry_run, result })
                }
            };
            if !ok {
                break;
            }
        }
        self.forget_staged();
    }

    fn forget_staged(&mut self) {
        if let Some(dir) = self.staged.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A progress callback for writes: the phase and how far it is.
    fn usb_progress(&self, job: RigolJob) -> impl FnMut(Phase, u64, u64) + '_ {
        move |phase, done, total| {
            let what = if phase == Phase::Writing { "Writing" } else { "Reading back" };
            self.send(RigolEvent::Progress { job, percent: (done * 100 / total.max(1)) as u8, text: format!("{what}: {} of {}", mib(done), mib(total)) });
        }
    }

    /// The staged image to a new file, or onto a stick (Dry Run: the simulated one).
    fn x86_usb(&self, staged: &StagedPayload, dest: &UsbDest, dry_run: bool) -> Result<String, String> {
        if self.staged.as_deref() != Some(staged.dir.as_path()) {
            return Err("The payload check is out of date: check the payload again.".into());
        }
        let image = &staged.image;
        match dest {
            UsbDest::File(_) if staged.image_is_source => Err("The payload is an image file already: write it to a USB stick, or copy the file itself.".into()),
            UsbDest::File(out) if dry_run => {
                x86_esp_image::refuse_device_path(out)?;
                if std::fs::symlink_metadata(out).is_ok() {
                    return Err(format!("{}: exists already; nothing is overwritten (name a new file)", out.display()));
                }
                Ok(format!("Dry run: the stick image is built and read back ({}, SHA-256 {}); nothing written at {}.", mib(image.bytes), image.sha256, out.display()))
            }
            UsbDest::File(out) => {
                x86_esp_image::publish_image(image, out)?;
                Ok(format!("Wrote {} ({}) and read it back: SHA-256 {}. Write it to a stick with any image writer, or choose Removable USB Stick.", out.display(), mib(image.bytes), image.sha256))
            }
            UsbDest::Stick(drive) => {
                let job = WriteJob { image: image.path.clone(), bytes: image.bytes, sha256: image.sha256.clone(), drive: drive.clone() };
                self.send(RigolEvent::Log(job.preview(usb_stick::HostOs::this(), &std::env::current_exe().unwrap_or_default())));
                let mut progress = self.usb_progress(RigolJob::X86Usb);
                if dry_run { usb_stick::write_simulated(&job, &mut progress) } else { usb_stick::write_live(&job, &mut progress) }
            }
        }
    }

    fn simulate(&self, cmd: &RigolCmd) -> Result<String, String> {
        let job = cmd.job();
        if let RigolCmd::DualRun { staged: Some(staged), .. } = cmd {
            // The very files the live script would copy, by their SHA-256.
            for f in &staged.files {
                if x86_esp_image::sha256_file(&staged.dir.join(f.name), &mut |_, _| {})? != f.sha256 {
                    return Err(format!("the staged {} changed since the check: check the payload again", f.name));
                }
            }
            self.send(RigolEvent::Log(format!("[dry run] {} staged files match their SHA-256; {}", staged.files.len(), pc_dualboot::loader_note())));
        }
        if let RigolCmd::DualRun { plan: DualPlan { partitions: Some((_, seed)), .. }, .. } = cmd {
            self.send(RigolEvent::Log(format!("[dry run] the store gets {}", seed.inspect()?)));
        }
        let checked = dry_check(cmd)?;
        if !checked.is_empty() {
            self.send(RigolEvent::Log(format!("[dry run] {checked}")));
        }
        let steps = dry_steps(cmd);
        for (i, step) in steps.iter().enumerate() {
            let percent = ((i + 1) * 100 / steps.len().max(1)) as u8;
            self.send(RigolEvent::Log(format!("[dry run] {}/{} {step}", i + 1, steps.len())));
            self.send(RigolEvent::Progress { job, percent, text: step.clone() });
        }
        Ok(format!("Dry run finished: {} steps checked, nothing written or sent.", steps.len()))
    }

    fn live(&self, cmd: &RigolCmd) -> Result<String, String> {
        match cmd {
            RigolCmd::PcSwitch { boot, os, action, .. } => return uefi_boot::switch_this_pc(boot, *os, *action),
            RigolCmd::DualRun { plan, made_from, .. } => {
                return pc_dualboot::run_live(plan, made_from, &pc_dualboot::report_path());
            }
            RigolCmd::UsbMake { stick: Some(drive), .. } => return self.rigol_stick(cmd, drive),
            _ => {}
        }
        let checked = local_check(cmd)?;
        if !checked.is_empty() {
            self.send(RigolEvent::Log(checked));
        }
        let tool = find_tool()?;
        let runs = invocations(cmd)?;
        let mut last = String::new();
        for (i, inv) in runs.iter().enumerate() {
            let text = match cmd {
                RigolCmd::UsbMake { .. } => "Verifying the signed release and building the USB store".to_string(),
                RigolCmd::Install { .. } => "Installing over Ethernet: recovery, the internal store and the boot switch".to_string(),
                RigolCmd::PutWifiFw { .. } => "Downloading the Wi-Fi firmware and sending it to the scope".to_string(),
                _ => format!("{TOOL} {}", inv.args.iter().take(2).cloned().collect::<Vec<_>>().join(" ")),
            };
            self.send(RigolEvent::Progress { job: cmd.job(), percent: (i * 100 / runs.len()) as u8, text });
            last = self.run_tool(&tool, inv)?;
        }
        self.send(RigolEvent::Progress { job: cmd.job(), percent: 100, text: last.clone() });
        Ok(last)
    }

    /// The Rigol image into a scratch file through `dho900-img`, then onto the stick.
    fn rigol_stick(&self, cmd: &RigolCmd, drive: &UsbDrive) -> Result<String, String> {
        let RigolCmd::UsbMake { release, ota_key, wifi_fw, dry_run, .. } = cmd else { return Err("not a USB stick job".into()) };
        let dir = scratch_dir("rigol-usb")?;
        let out = dir.join("makepados-dho900-usb.img");
        let build = RigolCmd::UsbMake { release: release.clone(), out: out.clone(), ota_key: ota_key.clone(), stick: None, wifi_fw: *wifi_fw, dry_run: *dry_run };
        let result = self.live(&build).and_then(|_| {
            let bytes = std::fs::metadata(&out).map_err(|e| format!("{}: {e}", out.display()))?.len();
            let sha256 = x86_esp_image::sha256_file(&out, &mut |_, _| {})?;
            let job = WriteJob { image: out.clone(), bytes, sha256, drive: drive.clone() };
            self.send(RigolEvent::Log(job.preview(usb_stick::HostOs::this(), &std::env::current_exe().unwrap_or_default())));
            usb_stick::write_live(&job, &mut self.usb_progress(RigolJob::UsbMake))
        });
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    /// Runs the tool, streaming its stdout into the log while its stderr (the error) is read on
    /// a scoped thread, so neither pipe can fill up and stall the child.
    fn run_tool(&self, tool: &Path, inv: &Invocation) -> Result<String, String> {
        let mut child = Command::new(tool)
            .args(&inv.args)
            .env_remove(OTA_KEY_ENV)
            .envs(inv.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{}: {e}", tool.display()))?;
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let (last, err) = std::thread::scope(|scope| {
            let err = scope.spawn(move || {
                let mut text = String::new();
                if let Some(mut e) = stderr {
                    let _ = e.read_to_string(&mut text);
                }
                text
            });
            let mut last = String::new();
            if let Some(out) = stdout {
                for line in BufReader::new(out).lines().map_while(Result::ok) {
                    self.send(RigolEvent::Log(format!("[{TOOL}] {line}")));
                    last = line;
                }
            }
            (last, err.join().unwrap_or_default())
        });
        let status = child.wait().map_err(|e| e.to_string())?;
        if status.success() {
            Ok(last)
        } else {
            let err = err.trim().trim_start_matches("dho900-img: ").to_string();
            Err(if err.is_empty() { format!("{TOOL} exited with {status}") } else { err })
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use dho900_pkg::ed25519::SigningKey;
    use dho900_pkg::pkg::{Compression, Input, Release as PkgRelease};
    use makepad_os_core::store::{bundle_encode, bundle_len, GitPackExtentHeader};

    pub(crate) const OTA_KEY: &str = "abababababababababababababababababababababababababababababababab";

    /// Entries whose contents pass `entries::check_entry`.
    fn valid_entries(with_recovery: bool, with_commercial: bool) -> Vec<Input> {
        let jit = entries::test_mkplz4(&entries::test_elf(&[1; 64]));
        let files: [(&[u8], &[u8]); 1] = [(b"core/lib.rs", b"pub fn f() {}")];
        let mut std = vec![0; bundle_len(files.iter().map(|(p, d)| (p.len(), d.len())))];
        bundle_encode(&files, &mut std).unwrap();
        let h = GitPackExtentHeader::new([1; 20], [2; 20], 0, 32, 1072, "refs/heads/work").unwrap();
        let mut git = vec![0; h.total_len().unwrap() as usize];
        h.encode(&mut git).unwrap();
        let mut inputs = vec![
            Input { name: names::JIT_ELF.into(), data: jit, compression: Compression::Lz4 },
            Input { name: names::STD_BUNDLE.into(), data: std, compression: Compression::None },
            Input { name: names::GIT_PACK.into(), data: git.clone(), compression: Compression::None },
        ];
        if with_commercial {
            inputs.push(Input { name: names::COMMERCIAL_PACK.into(), data: git, compression: Compression::None });
            let cache = dho900_pkg::jit_cache::CodeDb::encode(&[(format!("/cache/codedb/{}/root", "ab".repeat(32)), vec![7; 192])]).unwrap();
            inputs.push(Input { name: names::JIT_CACHE.into(), data: cache, compression: Compression::None });
        }
        if with_recovery {
            let mut rec = b"ANDROID!".to_vec();
            rec.resize(4096, 0);
            inputs.insert(0, Input { name: names::RECOVERY.into(), data: rec, compression: Compression::None });
        }
        inputs
    }

    /// A signed test package in a scratch folder, and its public key in hex.
    pub(crate) fn test_package(tag: &str, with_recovery: bool) -> (PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("makepados-rigol-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = SigningKey::from_seed(&[0x5c; 32]);
        let release = PkgRelease { version: "0.9.1".into(), created_unix: 1_765_238_400, min_recovery_version: "1".into(), release_notes: "Test build".into() };
        let path = dir.join(format!("{tag}.mkp-dho900"));
        std::fs::write(&path, pkg::pack(&release, &valid_entries(with_recovery, false), &key).unwrap()).unwrap();
        (path, hex(&key.public_key()))
    }

    pub(crate) fn scope() -> Scope {
        Scope { ip: Ipv4Addr::new(192, 0, 2, 10), adb_port: DEFAULT_ADB_PORT }
    }

    #[test]
    fn packages_verify_for_real_and_writes_are_bound_to_the_verified_release() {
        let (path, public) = test_package("verify", true);
        let s = verify_package(&path, &public).unwrap();
        assert_eq!((s.version.as_str(), s.entries.len(), s.pubkey_input.as_str()), ("0.9.1", 4, public.as_str()));
        assert!(s.can_make_usb() && s.can_install_ethernet() && !s.can_boot_dso());
        assert!(s.detail().contains("stage1-recovery.img") && s.detail().contains("notes: Test build"));
        assert!(s.detail().contains("without makepad-dso"), "a generic stick says so: {}", s.detail());
        assert!(s.detail().contains("Ethernet: recovery and the full internal store"), "{}", s.detail());
        let release = s.release();
        check_release(&release, &[names::RECOVERY, names::JIT_ELF, names::STD_BUNDLE, names::GIT_PACK]).unwrap();
        // Another valid release at the same path is not the one that was verified.
        let key = SigningKey::from_seed(&[0x5c; 32]);
        let notes = PkgRelease { version: "0.9.2".into(), created_unix: 1, min_recovery_version: "1".into(), release_notes: String::new() };
        let dso = pkg::pack(&notes, &valid_entries(true, true), &key).unwrap();
        std::fs::write(&path, &dso).unwrap();
        assert!(check_release(&release, &[]).err().expect("a swapped release is refused").contains("not the release that was verified"));
        let dso_summary = verify_package(&path, &public).unwrap();
        assert!(dso_summary.can_boot_dso() && dso_summary.detail().contains("CodeDB"), "{}", dso_summary.detail());
        assert!(!s.detail().contains("CodeDB"));
        check_release(&dso_summary.release(), &[]).unwrap();
        // Signed but with bad content: the Dry Run refuses what the live run would.
        let mut bad = valid_entries(true, true);
        bad[5].data = b"MKPJCP01 a retired table".to_vec();
        std::fs::write(&path, pkg::pack(&notes, &bad, &key).unwrap()).unwrap();
        let s = verify_package(&path, &public).unwrap();
        assert!(check_release(&s.release(), &[]).err().expect("a bad warm cache is refused").contains(names::JIT_CACHE));
        let files = [(&b"selector.bin"[..], &b"selector"[..])];
        bad[5].data = vec![0; bundle_len(files.iter().map(|(p, d)| (p.len(), d.len())))];
        bundle_encode(&files, &mut bad[5].data).unwrap();
        std::fs::write(&path, pkg::pack(&notes, &bad, &key).unwrap()).unwrap();
        let s = verify_package(&path, &public).unwrap();
        assert!(check_release(&s.release(), &[]).err().expect("a bundle of other files is refused").contains(names::JIT_CACHE));
        let client = |file: &[u8]| {
            let files = [(file, &b"{}"[..])];
            let mut bytes = vec![0; bundle_len(files.iter().map(|(p, d)| (p.len(), d.len())))];
            bundle_encode(&files, &mut bytes).unwrap();
            let mut inputs = valid_entries(true, false);
            inputs.push(Input { name: names::WEB_CLIENTS.into(), data: bytes, compression: Compression::None });
            std::fs::write(&path, pkg::pack(&notes, &inputs, &key).unwrap()).unwrap();
            let s = verify_package(&path, &public).unwrap();
            assert!(s.detail().contains("Web clients"));
            check_release(&s.release(), &[]).map(drop)
        };
        client(b"dso/dso.meta.json").unwrap();
        assert!(client(b"dso/dso.mtwb.br").unwrap_err().contains(names::WEB_CLIENTS), "a client without its manifest is refused");
        let mut bad = valid_entries(true, false);
        bad[2].data = b"not a bundle".to_vec();
        std::fs::write(&path, pkg::pack(&notes, &bad, &key).unwrap()).unwrap();
        let s = verify_package(&path, &public).unwrap();
        assert!(check_release(&s.release(), &[names::STD_BUNDLE]).err().expect("bad content is refused").contains("std-bundle"));
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        let tampered = path.with_file_name("bad.mkp-dho900");
        std::fs::write(&tampered, &bytes).unwrap();
        assert!(verify_package(&tampered, &public).unwrap_err().contains("SHA-256"));
        let other = hex(&SigningKey::from_seed(&[1; 32]).public_key());
        assert!(verify_package(&path, &other).unwrap_err().contains("signature"));
        assert!(verify_package(&path, "not-a-key").is_err());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn signed_malformed_pool_is_refused_before_usb_simulation() {
        let (path, public) = test_package("bad-pool", false);
        let mut inputs = valid_entries(false, false);
        inputs.push(Input { name: names::JIT_CACHE.into(), data: b"MKPPOOL3".to_vec(), compression: Compression::None });
        let release = PkgRelease { version: "1".into(), created_unix: 1, min_recovery_version: "1".into(), release_notes: String::new() };
        let bytes = pkg::pack(&release, &inputs, &SigningKey::from_seed(&[0x5c; 32])).unwrap();
        std::fs::write(&path, bytes).unwrap();
        assert!(verify_package(&path, &public).unwrap_err().contains("MKPPOOL3"));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn live_commands_map_to_dho900_img_and_keep_the_ota_key_off_the_command_line() {
        let key = Some(OTA_KEY.to_string());
        let backup = std::env::temp_dir().join(format!("makepados-rigol-backup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&backup);
        std::fs::create_dir_all(&backup).unwrap();
        let release = Release { pkg: "r.mkp-dho900".into(), signer: "5".repeat(64), manifest_sha256: "6".repeat(64) };
        let cmds = [
            RigolCmd::UsbMake { release: release.clone(), out: "stick.img".into(), ota_key: key.clone(), stick: None, wifi_fw: false, dry_run: false },
            RigolCmd::Install { release: release.clone(), scope: scope(), backup_dir: backup.clone(), ota_key: key.clone(), net_ip: Some("192.0.2.20/24".into()), wifi_fw: true, dry_run: false },
            RigolCmd::PushOverlay { scope: scope(), ota_key: key.clone(), file: "app.rs".into(), store_key: "/overlay/src/a.rs".into(), dry_run: false },
            RigolCmd::Ping { scope: scope(), ota_key: key.clone(), dry_run: false },
            RigolCmd::PutWifiFw { scope: scope(), ota_key: key.clone(), dry_run: false },
            RigolCmd::UsbMake { release: release.clone(), out: "stick.img".into(), ota_key: key.clone(), stick: None, wifi_fw: true, dry_run: false },
        ];
        for cmd in &cmds {
            for inv in invocations(cmd).unwrap() {
                assert!(!inv.args.iter().any(|a| a.contains("abab")), "{cmd:?}: the key is never an argument");
                assert_eq!(inv.env, vec![(OTA_KEY_ENV.to_string(), OTA_KEY.to_string())]);
            }
        }
        let bound = format!("install-pkg --pkg r.mkp-dho900 --pubkey {} --manifest-sha256 {}", "5".repeat(64), "6".repeat(64));
        assert_eq!(invocations(&cmds[0]).unwrap()[0].args.join(" "), format!("{bound} --usb-out stick.img"));
        assert_eq!(
            invocations(&cmds[1]).unwrap()[0].args.join(" "),
            format!("{bound} --ip 192.0.2.10 --port 55555 --backup-dir {} --max-strikes 3 --internal-store-mib auto --net-ip 192.0.2.20/24 --fetch-wifi-fw", backup.display())
        );
        assert_eq!(invocations(&cmds[4]).unwrap()[0].args.join(" "), "ota put-wifi-fw 192.0.2.10 --fetch");
        assert_eq!(invocations(&cmds[5]).unwrap()[0].args.join(" "), format!("{bound} --usb-out stick.img --fetch-wifi-fw"));
        let names_wifi = |cmd| dry_steps(cmd).iter().any(|s| s.contains("RTL8822BU"));
        assert!(!names_wifi(&cmds[0]) && [1, 4, 5].iter().all(|&i| names_wifi(&cmds[i])), "the download shows in the plan");
        let push: Vec<String> = invocations(&cmds[2]).unwrap().iter().map(|i| i.args.join(" ")).collect();
        assert_eq!(push, ["ota put 192.0.2.10 /overlay/src/a.rs app.rs", "ota reboot 192.0.2.10"], "a warm reboot, never start-jit");
        // Restore flashes recovery.bin only from a stock backup that matches its manifest.
        let restore = RigolCmd::Restore { scope: scope(), backup_dir: Some(backup.clone()), dry_run: false };
        assert_eq!(invocations(&restore).unwrap()[0].args.join(" "), "uninstall --ip 192.0.2.10 --port 55555 --remove-internal-store");
        let rec = vec![7u8; 4096];
        std::fs::write(backup.join("recovery.bin"), &rec).unwrap();
        assert!(invocations(&restore).unwrap_err().contains("no manifest.sha256"));
        let manifest = format!("{}  boot.bin\n{}  recovery.bin\n", "0".repeat(64), hex(&dho900_pkg::sha256(&rec)));
        std::fs::write(backup.join(BACKUP_MANIFEST), manifest).unwrap();
        std::fs::write(backup.join("boot.bin"), b"KRNL....").unwrap();
        let args = invocations(&restore).unwrap()[0].args.join(" ");
        assert!(args.ends_with(&format!("--backup-dir {}", backup.display())), "{args}");
        std::fs::write(backup.join("boot.bin"), b"MKPB....").unwrap();
        assert!(invocations(&restore).unwrap_err().contains("after MakepadOS was installed"));
        std::fs::write(backup.join("boot.bin"), b"KRNL....").unwrap();
        std::fs::write(backup.join("recovery.bin"), [0u8; 4096]).unwrap();
        assert!(invocations(&restore).unwrap_err().contains("does not match"));
        assert!(check_backup_folder(&backup).unwrap_err().contains("never overwritten"));
        std::fs::remove_dir_all(&backup).unwrap();
        let boot = |target, from_makepados| RigolCmd::BootSelect { scope: scope(), target, from_makepados, ota_key: key.clone(), dry_run: false };
        let to_makepad = invocations(&boot(RigolBoot::MakepadOs, false)).unwrap();
        assert_eq!(to_makepad[0].args.join(" "), "boot-select --ip 192.0.2.10 --port 55555 --target makepados");
        assert!(to_makepad[0].env.is_empty(), "ADB needs no key");
        assert_eq!(invocations(&boot(RigolBoot::Stock, false)).unwrap()[0].args.join(" "), "boot-select --ip 192.0.2.10 --port 55555 --target stock");
        let ota = invocations(&boot(RigolBoot::Stock, true)).unwrap();
        assert_eq!(ota[0].args.join(" "), "boot-select --ip 192.0.2.10 --target stock --from makepados", "no ADB port over OTA");
        assert_eq!(ota[0].env, vec![(OTA_KEY_ENV.to_string(), OTA_KEY.to_string())]);
        let preview = boot_preview(&boot(RigolBoot::MakepadOs, false)).unwrap();
        assert!(preview.starts_with("dho900-img boot-select --ip 192.0.2.10 --port 55555 --target makepados\n1. Connect"), "{preview}");
        assert!(preview.contains("KRNL → MKPB") && preview.contains("Recovery and backup are kept") && !preview.contains("abab"));
        let back = boot_preview(&boot(RigolBoot::Stock, true)).unwrap();
        assert!(back.starts_with("MAKEPAD_OTA_KEY=<OTA key> dho900-img boot-select") && back.contains("MKPB → KRNL") && !back.contains("abab"), "{back}");
        // A stopped worker says so instead of swallowing the command.
        assert!(matches!(RigolWorker::stopped().send(cmds[3].clone()), Err(SendError::Stopped)));
        assert!(tool_name().starts_with(TOOL));
    }
}
