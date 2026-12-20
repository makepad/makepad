//! In-place dual boot on an x86-64 PC that runs Windows or Linux. MakepadOS goes into a folder
//! of its own on the PC's EFI System Partition, `\EFI\makepados\` (the loader reads its
//! payloads from its own folder first), and gets one firmware boot entry of its own, last in
//! the boot order. `\EFI\Microsoft\`, `\EFI\BOOT\`, every other loader, every other boot entry
//! and every OS partition stay as they are; Secure Boot and the firmware mode are only read.
//!
//! The preflight probe is read-only and needs no administrator: UEFI or Legacy BIOS, Secure
//! Boot, the ESP and its free space, a free drive letter (Windows) and the firmware boot
//! entries. Install and Uninstall each run one reviewed script after one administrator prompt:
//! - Windows (UAC, `-EncodedCommand`): `mountvol S: /S`, copy into `S:\EFI\makepados\` and
//!   compare SHA-256, `mountvol S: /D`; `bcdedit /copy {bootmgr} /d "MakepadOS"` (the copy
//!   keeps the ESP as its device), its new `{guid}` read back, `path \EFI\makepados\BOOTX64.EFI`,
//!   `displayorder … /addlast`, optionally `bootsequence` for the next boot. The `{guid}` is
//!   kept in `\EFI\makepados\bcd-entry.txt`; Uninstall deletes only an entry whose path is
//!   MakepadOS's loader, never `{bootmgr}` or `{fwbootmgr}`.
//! - Linux (`pkexec`): copy into `<ESP>/EFI/makepados/` and compare SHA-256, then
//!   `efibootmgr --create-only --bootnum <free>` and the boot order with it appended; Uninstall
//!   deletes only the entries that start `\EFI\makepados\BOOTX64.EFI`.
//!
//! Only validated values reach a script: four-hex-digit entry numbers, braced GUIDs (checked
//! again by the script), a drive letter, `/dev/<name>` devices, fixed mount points and quoted
//! paths. Dry Run probes and changes a simulated PC.

#![forbid(unsafe_code)]

use crate::uefi_boot::{self, BootEntry, FirmwareBoot};
use crate::usb_stick::{ps_quote, sh_quote};
use crate::x86_esp_image::{mib, StagedPayload, ESP_DIR, LOADER_NAME, PAYLOAD_NAMES};
use std::path::Path;

/// The firmware path of MakepadOS's loader in an in-place install.
pub const LOADER_PATH: &str = r"\EFI\makepados\BOOTX64.EFI";
const LABEL: &str = "MakepadOS";
/// Where the Windows install keeps the `{guid}` of its boot entry.
const MARKER: &str = "bcd-entry.txt";
/// The ESP mount points a Linux install accepts.
const ESP_MOUNTS: [&str; 3] = ["/boot/efi", "/efi", "/boot"];
const SECURE_BOOT_VAR: &str = "/sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c";
/// Drive letters for `mountvol`, in the order they are tried.
const LETTERS: &str = "STUVWXYZRQPONMLKJIHG";
/// The fixed BCD identifiers of Windows Boot Manager and the firmware boot manager.
const FIXED_GUIDS: [&str; 2] = ["{9dea862c-5cdd-4e70-acc1-f32b344d4795}", "{a5a30fa2-3d06-4e9f-b5f4-a01df9d1fcba}"];

/// The OS the PC runs now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PcHost {
    #[default]
    Windows,
    Linux,
}

impl PcHost {
    pub fn label(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::Linux => "Linux",
        }
    }
}

/// A Linux PC's ESP: where it is mounted and which disk and partition it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinuxEsp {
    pub mount: &'static str,
    /// `/dev/nvme0n1p1`
    pub device: String,
    /// `/dev/nvme0n1`
    pub disk: String,
    pub part: u32,
}

/// What the read-only probe found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preflight {
    pub host: PcHost,
    pub simulated: bool,
    pub uefi: bool,
    pub secure_boot: Option<bool>,
    /// Whether an ESP was found (Windows: by its partition type).
    pub esp_found: bool,
    pub esp_bytes: Option<u64>,
    pub esp_free: Option<u64>,
    pub linux_esp: Option<LinuxEsp>,
    /// Windows: the free drive letter the install mounts the ESP at.
    pub letter: Option<char>,
    /// The firmware boot entries, or why they could not be read.
    pub boot: Result<FirmwareBoot, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    Note,
    Warn,
    Stop,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub level: Level,
    pub text: String,
}

fn check(level: Level, text: impl Into<String>) -> Check {
    Check { level, text: text.into() }
}

/// An entry that starts MakepadOS's loader in `\EFI\makepados\`.
pub fn is_dualboot_entry(e: &BootEntry) -> bool {
    e.label.contains(LABEL) && e.path.to_ascii_lowercase().contains(&LOADER_PATH.to_ascii_lowercase())
}

impl Preflight {
    /// The MakepadOS entries an install made.
    pub fn installed(&self) -> Vec<&BootEntry> {
        self.boot.as_ref().map(|b| b.entries.iter().filter(|e| is_dualboot_entry(e)).collect()).unwrap_or_default()
    }

    /// Every finding, worst last; `need` is what the payload takes on the ESP.
    pub fn checks(&self, need: Option<u64>) -> Vec<Check> {
        let mut c = vec![if self.uefi {
            check(Level::Ok, "UEFI boot mode")
        } else {
            check(Level::Stop, "Legacy BIOS boot mode: MakepadOS starts from UEFI only, so nothing is installed in place. The installer never changes the firmware mode.")
        }];
        c.push(match self.secure_boot {
            Some(false) => check(Level::Ok, "Secure Boot is off"),
            Some(true) => check(Level::Warn, "Secure Boot is on: the firmware refuses BOOTX64.EFI, which is not signed for Secure Boot. Turn Secure Boot off in the firmware setup to start MakepadOS; the installer never changes it."),
            None => check(Level::Note, "Secure Boot state unknown: if MakepadOS does not start, turn Secure Boot off in the firmware setup."),
        });
        c.push(match self.host {
            PcHost::Windows => check(Level::Note, r"BitLocker / device encryption: keep your recovery key at hand, as some firmware asks for it once a boot entry is added. Only \EFI\makepados\ and one boot entry are written: no Windows partition, \EFI\Microsoft\ (bootmgfw.efi) or \EFI\BOOT\ is touched."),
            PcHost::Linux => check(Level::Note, r"Only \EFI\makepados\ and one boot entry are written: no Linux partition, other loader or \EFI\BOOT\ is touched."),
        });
        let sizes = match (self.esp_bytes, self.esp_free) {
            (Some(size), Some(free)) => format!("{}, {} free", mib(size), mib(free)),
            (Some(size), None) => mib(size),
            _ => "size unknown".into(),
        };
        c.push(match (&self.linux_esp, self.host) {
            (Some(esp), PcHost::Linux) => check(Level::Ok, format!("EFI System Partition at {} ({}, {sizes})", esp.mount, esp.device)),
            (None, PcHost::Linux) => check(Level::Stop, "No EFI System Partition (FAT) mounted at /boot/efi, /efi or /boot."),
            (_, PcHost::Windows) if !self.esp_found => check(Level::Stop, "No EFI System Partition found on this PC's disks."),
            (_, PcHost::Windows) => match self.letter {
                Some(l) => check(Level::Ok, format!("EFI System Partition ({sizes}); the install mounts it at {l}: and unmounts it after")),
                None => check(Level::Stop, "No free drive letter to mount the EFI System Partition at."),
            },
        });
        if let Some(need) = need {
            c.push(match self.esp_free {
                Some(free) if free >= need => check(Level::Ok, format!("MakepadOS takes {} of the {} free", mib(need), mib(free))),
                Some(free) => check(Level::Stop, format!("MakepadOS takes {} but the EFI System Partition has {} free: free some space (or uninstall an older MakepadOS) first.", mib(need), mib(free))),
                None => check(Level::Note, format!("MakepadOS takes {}: the free space is checked once the ESP is mounted, before anything is copied.", mib(need))),
            });
        }
        let installed = self.installed();
        c.push(match (&self.boot, installed.first()) {
            (Ok(_), Some(e)) => check(Level::Note, format!("MakepadOS is installed ({} → {LOADER_PATH}): Install replaces its files and keeps its entry.", e.id)),
            (Ok(b), None) => check(Level::Ok, format!("{} firmware boot entries; MakepadOS gets a new one, last in the boot order", b.entries.len())),
            (Err(e), _) if self.host == PcHost::Windows => check(Level::Note, format!("Boot entries not read ({e}): the install script finds its own entry or makes a new one.")),
            (Err(e), _) => check(Level::Stop, format!("efibootmgr: {e}")),
        });
        c.sort_by_key(|c| c.level);
        c
    }

    /// The first finding that stops an install.
    pub fn blocking(&self, need: Option<u64>) -> Option<String> {
        self.checks(need).into_iter().find(|c| c.level == Level::Stop).map(|c| c.text)
    }

    pub fn summary(&self) -> String {
        let installed = if self.installed().is_empty() { "MakepadOS not installed" } else { "MakepadOS installed" };
        let sim = if self.simulated { "Simulated " } else { "" };
        format!("{sim}{} PC · {} · {installed}", self.host.label(), if self.uefi { "UEFI" } else { "Legacy BIOS" })
    }
}

// ---- Probing --------------------------------------------------------------------------------

/// `(source, mount point, file system type)` of every mount in `/proc/self/mountinfo`.
pub fn parse_mounts(text: &str) -> Vec<(String, String, String)> {
    let unescape = |s: &str| s.replace("\\040", " ").replace("\\011", "\t").replace("\\134", "\\");
    text.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let point = left.split(' ').nth(4)?;
            let mut r = right.split(' ');
            let fstype = r.next()?;
            Some((unescape(r.next()?), unescape(point), fstype.to_string()))
        })
        .collect()
}

fn dev_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// The ESP's mount point and partition name (`nvme0n1p1`), the first FAT mount of
/// `ESP_MOUNTS`.
pub fn esp_mount(mounts: &[(String, String, String)]) -> Option<(&'static str, String)> {
    ESP_MOUNTS.iter().find_map(|m| {
        let (source, _, _) = mounts.iter().find(|(_, point, fs)| point == m && fs == "vfat")?;
        let name = source.strip_prefix("/dev/").filter(|n| dev_name(n))?;
        Some((*m, name.to_string()))
    })
}

/// The disk a partition's `/sys/class/block/<part>` link names as its parent
/// (`…/block/nvme0n1/nvme0n1p1` → `nvme0n1`).
pub fn parent_disk(link: &str, part: &str) -> Option<String> {
    let mut segs = link.rsplit('/');
    (segs.next()? == part).then_some(())?;
    segs.next().filter(|d| dev_name(d) && part.starts_with(*d)).map(String::from)
}

/// `df -Pk <mount>`: `(size, available)` in bytes.
pub fn parse_df(text: &str) -> Option<(u64, u64)> {
    let f: Vec<&str> = text.lines().nth(1)?.split_whitespace().collect();
    Some((f.get(1)?.parse::<u64>().ok()? * 1024, f.get(3)?.parse::<u64>().ok()? * 1024))
}

fn probe_linux() -> Preflight {
    let uefi = Path::new("/sys/firmware/efi").is_dir();
    let secure_boot = std::fs::read(SECURE_BOOT_VAR).ok().and_then(|b| b.get(4).map(|v| *v == 1));
    let mounts = parse_mounts(&std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default());
    let linux_esp = esp_mount(&mounts).and_then(|(mount, name)| {
        let class = Path::new("/sys/class/block").join(&name);
        let part = std::fs::read_to_string(class.join("partition")).ok()?.trim().parse().ok()?;
        let disk = parent_disk(&std::fs::read_link(&class).ok()?.to_string_lossy(), &name)?;
        Some(LinuxEsp { mount, device: format!("/dev/{name}"), disk: format!("/dev/{disk}"), part })
    });
    let df = linux_esp.as_ref().and_then(|e| uefi_boot::run(&["df".into(), "-Pk".into(), e.mount.into()]).ok()).and_then(|t| parse_df(&t));
    let boot = uefi_boot::run(&["efibootmgr".into(), "-v".into()]).and_then(|t| uefi_boot::parse_efibootmgr(&t));
    Preflight {
        host: PcHost::Linux,
        simulated: false,
        uefi,
        secure_boot,
        esp_found: linux_esp.is_some(),
        esp_bytes: df.map(|d| d.0),
        esp_free: df.map(|d| d.1),
        linux_esp,
        letter: None,
        boot,
    }
}

/// Reads the firmware mode and Secure Boot from the registry, the ESP by its partition type and
/// the drive letters in use: read-only, no administrator.
pub const WINDOWS_PROBE: &str = "$ErrorActionPreference='SilentlyContinue'; \
\"firmware=$((Get-ItemProperty -Path 'HKLM:\\SYSTEM\\CurrentControlSet\\Control' -Name PEFirmwareType).PEFirmwareType)\"; \
\"secureboot=$((Get-ItemProperty -Path 'HKLM:\\SYSTEM\\CurrentControlSet\\Control\\SecureBoot\\State' -Name UEFISecureBootEnabled).UEFISecureBootEnabled)\"; \
$p = Get-Partition | Where-Object { $_.GptType -eq '{c12a7328-f81f-11d2-ba4b-00a0c93ec93b}' } | Sort-Object -Property IsSystem -Descending | Select-Object -First 1; \
\"esp_bytes=$($p.Size)\"; \"esp_free=$(($p | Get-Volume).SizeRemaining)\"; \
\"letters=$((Get-PSDrive -PSProvider FileSystem).Name -join '')\"";

/// `key=value` lines of `WINDOWS_PROBE`.
pub fn parse_windows_probe(text: &str) -> Preflight {
    let get = |key: &str| text.lines().find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('=')).map(str::trim).unwrap_or("");
    let num = |key: &str| get(key).parse::<u64>().ok().filter(|n| *n > 0);
    let used: String = get("letters").chars().filter(char::is_ascii_alphabetic).map(|c| c.to_ascii_uppercase()).collect();
    Preflight {
        host: PcHost::Windows,
        simulated: false,
        uefi: get("firmware") == "2",
        secure_boot: match get("secureboot") {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        },
        esp_found: num("esp_bytes").is_some(),
        esp_bytes: num("esp_bytes"),
        esp_free: num("esp_free"),
        linux_esp: None,
        letter: LETTERS.chars().find(|l| !used.contains(*l)),
        boot: Err("not read".into()),
    }
}

fn probe_windows() -> Result<Preflight, String> {
    let text = uefi_boot::run(&["powershell.exe".into(), "-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), WINDOWS_PROBE.into()])?;
    let mut p = parse_windows_probe(&text);
    // bcdedit reads the firmware entries only for an administrator.
    p.boot = uefi_boot::run(&["bcdedit".into(), "/enum".into(), "firmware".into()])
        .and_then(|t| uefi_boot::parse_bcdedit_firmware(&t))
        .map_err(|_| "bcdedit needs an administrator".to_string());
    Ok(p)
}

/// A PC as Dry Run sees it.
pub fn simulated(host: PcHost) -> Preflight {
    match host {
        PcHost::Linux => Preflight {
            host,
            simulated: true,
            uefi: true,
            secure_boot: Some(false),
            esp_found: true,
            esp_bytes: Some(512 << 20),
            esp_free: Some(470 << 20),
            linux_esp: Some(LinuxEsp { mount: "/boot/efi", device: "/dev/nvme0n1p1".into(), disk: "/dev/nvme0n1".into(), part: 1 }),
            letter: None,
            boot: uefi_boot::parse_efibootmgr(
                "BootCurrent: 0001\nTimeout: 1 seconds\nBootOrder: 0001,0000\n\
                 Boot0000* UEFI: Built-in EFI Shell\tFvVol(…)/FvFile(…)\n\
                 Boot0001* ubuntu\tHD(1,GPT,…,0x800,0x100000)/File(\\EFI\\ubuntu\\shimx64.efi)\n",
            ),
        },
        PcHost::Windows => Preflight {
            host,
            simulated: true,
            uefi: true,
            secure_boot: Some(false),
            esp_found: true,
            esp_bytes: Some(260 << 20),
            esp_free: Some(212 << 20),
            linux_esp: None,
            letter: Some('S'),
            boot: uefi_boot::parse_bcdedit_firmware(
                "Firmware Boot Manager\n---------------------\nidentifier              {fwbootmgr}\ndisplayorder            {bootmgr}\ntimeout                 0\n\n\
                 Windows Boot Manager\n--------------------\nidentifier              {bootmgr}\npath                    \\EFI\\Microsoft\\Boot\\bootmgfw.efi\ndescription             Windows Boot Manager\n",
            ),
        },
    }
}

/// The read-only probe; Dry Run probes the simulated `sim` PC.
pub fn probe(dry_run: bool, sim: PcHost) -> Result<Preflight, String> {
    if dry_run {
        Ok(simulated(sim))
    } else if cfg!(target_os = "linux") {
        Ok(probe_linux())
    } else if cfg!(target_os = "windows") {
        probe_windows()
    } else {
        Err("Run the installer on the PC itself (Windows or Linux) for an in-place dual boot, or turn Dry Run on.".into())
    }
}

// ---- Plans ----------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DualAction {
    Install,
    Uninstall,
}

/// One reviewed script and how it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DualPlan {
    pub host: PcHost,
    pub action: DualAction,
    pub script: String,
    /// What the script does, in order, for Dry Run's log.
    pub steps: Vec<String>,
    /// Install: what it takes on the ESP.
    pub need: u64,
    pub boot_next: bool,
}

fn efi_num(s: &str) -> Result<&str, String> {
    if s.len() == 4 && s.bytes().all(|b| b.is_ascii_hexdigit()) { Ok(s) } else { Err(format!("unexpected boot entry number {s:?}")) }
}

fn braced_guid(s: &str) -> Result<String, String> {
    let inner = s.strip_prefix('{').and_then(|r| r.strip_suffix('}')).unwrap_or_default();
    let ok = inner.len() == 36 && inner.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() });
    let guid = s.to_ascii_lowercase();
    if !ok || FIXED_GUIDS.contains(&guid.as_str()) {
        return Err(format!("{s:?} is not a MakepadOS boot entry identifier"));
    }
    Ok(guid)
}

/// The lowest boot entry number no entry has.
fn free_bootnum(boot: &FirmwareBoot) -> Result<String, String> {
    (0..=0xFFFFu32).map(|n| format!("{n:04X}")).find(|n| !boot.entries.iter().any(|e| e.id.eq_ignore_ascii_case(n))).ok_or("no free boot entry number".into())
}

/// The payload names the loader would read that this payload lacks: removed, so the folder
/// holds this payload only.
fn stale_names(staged: &StagedPayload) -> Vec<&'static str> {
    PAYLOAD_NAMES.iter().map(|(n, _)| *n).filter(|n| !staged.files.iter().any(|f| f.name == *n)).collect()
}

fn staged_path(staged: &StagedPayload, name: &str) -> Result<String, String> {
    let p = staged.dir.join(name);
    let s = p.to_str().ok_or_else(|| format!("{}: not a UTF-8 path", p.display()))?;
    if s.chars().any(char::is_control) {
        return Err(format!("{s:?}: a path with control characters"));
    }
    Ok(s.into())
}

/// PowerShell: report the outcome to `report`, mount the ESP at `letter`, run `body`, unmount.
fn windows_script(letter: char, report: &str, body: &str, ok: &str) -> String {
    format!(
        "$ErrorActionPreference = 'Stop'\n\
         $guid = '^\\{{[0-9a-fA-F]{{8}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{12}}\\}}$'\n\
         $fixed = @('{}', '{}')\n\
         function Ours($id) {{ ($id -match $guid) -and ($fixed -notcontains $id.ToLower()) -and ((bcdedit /enum $id | Out-String) -match '\\\\EFI\\\\makepados\\\\BOOTX64\\.EFI') }}\n\
         try {{\n\
         \x20 if (Test-Path -LiteralPath '{letter}:\\') {{ throw '{letter}: is in use: run the preflight check again' }}\n\
         \x20 mountvol {letter}: /S\n\
         \x20 if ($LASTEXITCODE -ne 0) {{ throw 'mountvol could not mount the EFI System Partition at {letter}:' }}\n\
         \x20 try {{\n\
         \x20   $dst = '{letter}:\\EFI\\{ESP_DIR}'\n\
         {body}\
         \x20 }} finally {{ mountvol {letter}: /D | Out-Null }}\n\
         \x20 Set-Content -LiteralPath {report} -Value \"ok: {ok}\"\n\
         }} catch {{ Set-Content -LiteralPath {report} -Value \"error: $($_.Exception.Message)\"; exit 1 }}\n",
        FIXED_GUIDS[0], FIXED_GUIDS[1],
    )
}

impl DualPlan {
    /// Copies the staged payload into `\EFI\makepados\` and adds (or keeps) MakepadOS's boot
    /// entry; `boot_next`: MakepadOS starts once on the next restart.
    pub fn install(pre: &Preflight, staged: &StagedPayload, boot_next: bool, report: &Path) -> Result<Self, String> {
        let need = staged.esp_bytes();
        if let Some(why) = pre.blocking(Some(need)) {
            return Err(why);
        }
        let mut steps = vec![];
        let script = match pre.host {
            PcHost::Windows => {
                let letter = pre.letter.ok_or("no free drive letter")?;
                let report = ps_quote(&plain(report)?);
                let mut body = format!(
                    "\x20   $have = 0\n\
                     \x20   if (Test-Path -LiteralPath $dst) {{ $have = [int64](Get-ChildItem -LiteralPath $dst -File | Measure-Object -Property Length -Sum).Sum }}\n\
                     \x20   $free = (New-Object System.IO.DriveInfo '{letter}').AvailableFreeSpace\n\
                     \x20   if ($free + $have -lt {need}) {{ throw \"the EFI System Partition has $free bytes free; MakepadOS takes {need}\" }}\n\
                     \x20   New-Item -ItemType Directory -Force -Path $dst | Out-Null\n"
                );
                steps.push(format!("Mount the EFI System Partition at {letter}: (mountvol {letter}: /S) and check {} free", mib(need)));
                for name in stale_names(staged) {
                    body += &format!("\x20   Remove-Item -LiteralPath (Join-Path $dst '{name}') -Force -ErrorAction SilentlyContinue\n");
                }
                for f in &staged.files {
                    let dst = format!("{letter}:\\EFI\\{ESP_DIR}\\{}", f.name);
                    body += &format!(
                        "\x20   Copy-Item -LiteralPath {} -Destination '{dst}' -Force\n\
                         \x20   if ((Get-FileHash -Algorithm SHA256 -LiteralPath '{dst}').Hash -ne '{}') {{ throw '{} did not copy intact' }}\n",
                        ps_quote(&staged_path(staged, f.name)?),
                        f.sha256.to_ascii_uppercase(),
                        f.name
                    );
                    steps.push(format!("Copy {} ({}) to {dst} and compare SHA-256", f.name, mib(f.len)));
                }
                body += &format!(
                    "\x20   $marker = Join-Path $dst '{MARKER}'\n\
                     \x20   $id = $null\n\
                     \x20   if (Test-Path -LiteralPath $marker) {{ $id = (Get-Content -LiteralPath $marker -TotalCount 1).Trim() }}\n\
                     \x20   if (-not ($id -and (Ours $id))) {{\n\
                     \x20     $out = bcdedit /copy '{{bootmgr}}' /d '{LABEL}' | Out-String\n\
                     \x20     if ($LASTEXITCODE -ne 0 -or $out -notmatch '\\{{[0-9a-fA-F]{{8}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{12}}\\}}') {{ throw \"bcdedit /copy failed: $out\" }}\n\
                     \x20     $id = $Matches[0]\n\
                     \x20     bcdedit /set $id path '{LOADER_PATH}' | Out-Null\n\
                     \x20     if ($LASTEXITCODE -ne 0) {{ throw 'bcdedit /set path failed' }}\n\
                     \x20     Set-Content -LiteralPath $marker -Value $id -Encoding Ascii\n\
                     \x20     bcdedit /set '{{fwbootmgr}}' displayorder $id /addlast | Out-Null\n\
                     \x20     if ($LASTEXITCODE -ne 0) {{ throw 'bcdedit /set displayorder failed' }}\n\
                     \x20   }}\n"
                );
                steps.push(format!("Unless {MARKER} names MakepadOS's entry already: bcdedit /copy {{bootmgr}} /d \"{LABEL}\", read its new {{guid}}"));
                steps.push(format!("bcdedit /set {{guid}} path {LOADER_PATH}; keep {{guid}} in \\EFI\\{ESP_DIR}\\{MARKER}"));
                steps.push("bcdedit /set {fwbootmgr} displayorder {guid} /addlast".into());
                if boot_next {
                    body += "\x20   bcdedit /set '{fwbootmgr}' bootsequence $id | Out-Null\n\
                             \x20   if ($LASTEXITCODE -ne 0) { throw 'bcdedit /set bootsequence failed' }\n";
                    steps.push("bcdedit /set {fwbootmgr} bootsequence {guid}: MakepadOS starts once on the next restart".into());
                }
                steps.push(format!("Unmount {letter}: (mountvol {letter}: /D)"));
                windows_script(letter, &report, &body, r"MakepadOS is installed in \EFI\makepados\ as boot entry $id")
            }
            PcHost::Linux => {
                let esp = pre.linux_esp.as_ref().ok_or("no ESP")?;
                let boot = pre.boot.as_ref().map_err(Clone::clone)?;
                let dst = format!("{}/EFI/{ESP_DIR}", esp.mount);
                let mut lines = vec![
                    "set -eu".to_string(),
                    format!("[ \"$(findmnt -rno FSTYPE --mountpoint {m})\" = vfat ] || {{ echo '{m} is no longer the EFI System Partition' >&2; exit 1; }}", m = esp.mount),
                    format!("[ $(( $(df -Pk {m} | awk 'NR==2 {{print $4}}') * 1024 )) -ge {need} ] || {{ echo 'the EFI System Partition has too little free space' >&2; exit 1; }}", m = esp.mount),
                    format!("mkdir -p {dst}"),
                ];
                steps.push(format!("Check that {} is still the FAT EFI System Partition with {} free", esp.mount, mib(need)));
                let stale = stale_names(staged);
                if !stale.is_empty() {
                    lines.push(format!("rm -f -- {}", stale.iter().map(|n| format!("{dst}/{n}")).collect::<Vec<_>>().join(" ")));
                }
                for f in &staged.files {
                    lines.push(format!("cp -- {} {dst}/{}", sh_quote(&staged_path(staged, f.name)?), f.name));
                    lines.push(format!("[ \"$(sha256sum {dst}/{n} | cut -c1-64)\" = {} ] || {{ echo '{n} did not copy intact' >&2; exit 1; }}", f.sha256, n = f.name));
                    steps.push(format!("Copy {} ({}) to {dst}/ and compare SHA-256", f.name, mib(f.len)));
                }
                lines.push("sync".into());
                if !dev_name(esp.disk.trim_start_matches("/dev/")) || !(1..=128).contains(&esp.part) {
                    return Err(format!("unexpected ESP disk {} partition {}", esp.disk, esp.part));
                }
                let num = match pre.installed().first() {
                    Some(e) => {
                        steps.push(format!("Keep boot entry {} ({LABEL} → {LOADER_PATH})", e.id));
                        efi_num(&e.id)?.to_string()
                    }
                    None => {
                        let num = free_bootnum(boot)?;
                        lines.push(format!("efibootmgr -q --create-only --bootnum {num} --disk {} --part {} --label {LABEL} --loader {}", esp.disk, esp.part, sh_quote(LOADER_PATH)));
                        let order: Vec<&str> = boot.order.iter().map(String::as_str).chain([num.as_str()]).collect();
                        for id in &order {
                            efi_num(id)?;
                        }
                        lines.push(format!("efibootmgr -q --bootorder {}", order.join(",")));
                        steps.push(format!("efibootmgr: new entry Boot{num} \"{LABEL}\" → {LOADER_PATH} on {} partition {}", esp.disk, esp.part));
                        steps.push(format!("Boot order {}: MakepadOS last, every other entry kept", order.join(",")));
                        num
                    }
                };
                if boot_next {
                    lines.push(format!("efibootmgr -q --bootnext {num}"));
                    steps.push(format!("BootNext {num}: MakepadOS starts once on the next restart"));
                }
                lines.join("\n")
            }
        };
        Ok(Self { host: pre.host, action: DualAction::Install, script, steps, need, boot_next })
    }

    /// Removes `\EFI\makepados\` and MakepadOS's own boot entry, nothing else.
    pub fn uninstall(pre: &Preflight, report: &Path) -> Result<Self, String> {
        if !pre.uefi {
            return Err("Legacy BIOS boot mode: there is no in-place MakepadOS to remove.".into());
        }
        let installed: Vec<String> = pre.installed().iter().map(|e| e.id.clone()).collect();
        let mut steps = vec![];
        let script = match pre.host {
            PcHost::Windows => {
                let letter = pre.letter.ok_or("No free drive letter to mount the EFI System Partition at.")?;
                let report = ps_quote(&plain(report)?);
                let scanned = installed.iter().map(|id| braced_guid(id).map(|g| format!("'{g}'"))).collect::<Result<Vec<_>, _>>()?;
                let body = format!(
                    "\x20   $ids = @({})\n\
                     \x20   $marker = Join-Path $dst '{MARKER}'\n\
                     \x20   if (Test-Path -LiteralPath $marker) {{ $ids += (Get-Content -LiteralPath $marker -TotalCount 1).Trim() }}\n\
                     \x20   $gone = @()\n\
                     \x20   foreach ($id in ($ids | Select-Object -Unique)) {{\n\
                     \x20     if (Ours $id) {{ bcdedit /delete $id | Out-Null; if ($LASTEXITCODE -ne 0) {{ throw \"bcdedit /delete $id failed\" }}; $gone += $id }}\n\
                     \x20   }}\n\
                     \x20   if (Test-Path -LiteralPath $dst) {{ Remove-Item -LiteralPath $dst -Recurse -Force }}\n",
                    scanned.join(", ")
                );
                steps.push(format!("Mount the EFI System Partition at {letter}: (mountvol {letter}: /S)"));
                steps.push(format!("bcdedit /delete each entry named in {MARKER}{} whose path is {LOADER_PATH} (never {{bootmgr}} or {{fwbootmgr}})", if scanned.is_empty() { String::new() } else { format!(" or found by the scan ({})", installed.join(", ")) }));
                steps.push(format!("Remove {letter}:\\EFI\\{ESP_DIR}\\ and everything in it"));
                steps.push(format!("Unmount {letter}: (mountvol {letter}: /D)"));
                windows_script(letter, &report, &body, r"removed \EFI\makepados\ and boot entries $($gone -join ', ')")
            }
            PcHost::Linux => {
                let esp = pre.linux_esp.as_ref().ok_or("No EFI System Partition (FAT) mounted at /boot/efi, /efi or /boot.")?;
                pre.boot.as_ref().map_err(|e| format!("efibootmgr: {e}"))?;
                let mut lines = vec![
                    "set -eu".to_string(),
                    format!("[ \"$(findmnt -rno FSTYPE --mountpoint {m})\" = vfat ] || {{ echo '{m} is no longer the EFI System Partition' >&2; exit 1; }}", m = esp.mount),
                ];
                for id in &installed {
                    lines.push(format!("efibootmgr -q --bootnum {} --delete-bootnum", efi_num(id)?));
                    steps.push(format!("efibootmgr: delete Boot{id} ({LABEL} → {LOADER_PATH}); no other entry"));
                }
                lines.push(format!("rm -rf -- {}/EFI/{ESP_DIR}", esp.mount));
                steps.push(format!("Remove {}/EFI/{ESP_DIR}/ and everything in it", esp.mount));
                lines.join("\n")
            }
        };
        Ok(Self { host: pre.host, action: DualAction::Uninstall, script, steps, need: 0, boot_next: false })
    }

    /// The command line that runs the script after one administrator prompt.
    pub fn elevated(&self) -> Vec<String> {
        match self.host {
            PcHost::Linux => vec!["pkexec".into(), "/bin/sh".into(), "-c".into(), self.script.clone()],
            PcHost::Windows => vec![
                "powershell.exe".into(),
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                format!(
                    "$p = Start-Process -Verb RunAs -Wait -PassThru -WindowStyle Hidden -FilePath powershell.exe -ArgumentList '-NoProfile -NonInteractive -EncodedCommand {}'; exit $p.ExitCode",
                    encoded_command(&self.script)
                ),
            ],
        }
    }

    /// What the button runs, exactly: the launcher and the script.
    pub fn preview(&self) -> String {
        match self.host {
            PcHost::Linux => format!("pkexec /bin/sh -c '<the script below>'\n{}", self.script),
            PcHost::Windows => format!(
                "powershell.exe -NoProfile -NonInteractive -Command \"$p = Start-Process -Verb RunAs -Wait -PassThru -WindowStyle Hidden -FilePath powershell.exe -ArgumentList '-NoProfile -NonInteractive -EncodedCommand <the script below, UTF-16LE Base64>'; exit $p.ExitCode\"\n{}",
                self.script
            ),
        }
    }

    /// What the plan changes, applied to a simulated PC.
    pub fn apply(&self, pre: &mut Preflight) {
        let Ok(boot) = pre.boot.as_mut() else { return };
        match self.action {
            DualAction::Install => {
                let id = match boot.entries.iter().find(|e| is_dualboot_entry(e)) {
                    Some(e) => e.id.clone(),
                    None => {
                        let id = match self.host {
                            PcHost::Linux => free_bootnum(boot).unwrap_or_default(),
                            PcHost::Windows => "{6d0c8a2e-1f3b-4c5d-9e7f-0a1b2c3d4e5f}".into(),
                        };
                        let path = match self.host {
                            PcHost::Linux => format!("HD(1,GPT,…)/File({LOADER_PATH})"),
                            PcHost::Windows => LOADER_PATH.into(),
                        };
                        boot.entries.push(BootEntry { id: id.clone(), label: LABEL.into(), active: true, path });
                        boot.order.push(id.clone());
                        pre.esp_free = pre.esp_free.map(|f| f.saturating_sub(self.need));
                        id
                    }
                };
                if self.boot_next {
                    boot.next = Some(id);
                }
            }
            DualAction::Uninstall => {
                let gone: Vec<String> = boot.entries.iter().filter(|e| is_dualboot_entry(e)).map(|e| e.id.clone()).collect();
                boot.entries.retain(|e| !gone.contains(&e.id));
                boot.order.retain(|o| !gone.contains(o));
                if boot.next.as_ref().is_some_and(|n| gone.contains(n)) {
                    boot.next = None;
                }
            }
        }
    }
}

fn plain(p: &Path) -> Result<String, String> {
    let s = p.to_str().ok_or_else(|| format!("{}: not a UTF-8 path", p.display()))?;
    if s.chars().any(char::is_control) {
        return Err(format!("{s:?}: a path with control characters"));
    }
    Ok(s.into())
}

/// PowerShell's `-EncodedCommand`: the script as UTF-16LE, in Base64.
pub fn encoded_command(script: &str) -> String {
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() { B64[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// Runs a reviewed plan through one administrator prompt, after probing again: the host and
/// what the plan was made from must not have changed.
pub fn run_live(plan: &DualPlan, made_from: &Preflight, report: &Path) -> Result<String, String> {
    let fresh = probe(false, plan.host)?;
    if fresh.host != made_from.host || fresh.linux_esp != made_from.linux_esp || fresh.letter != made_from.letter || fresh.installed() != made_from.installed() {
        return Err("This PC changed since the preflight check: run it again.".into());
    }
    let argv = plan.elevated();
    let out = uefi_boot::run(&argv);
    match plan.host {
        PcHost::Linux => out.map(|_| match plan.action {
            DualAction::Install => format!("MakepadOS is installed in {}/EFI/{ESP_DIR}/", made_from.linux_esp.as_ref().map_or("", |e| e.mount)),
            DualAction::Uninstall => format!("Removed /EFI/{ESP_DIR}/ and MakepadOS's boot entry"),
        }),
        PcHost::Windows => {
            let line = std::fs::read_to_string(report).unwrap_or_default().lines().last().unwrap_or_default().to_string();
            match (out, line.strip_prefix("ok:")) {
                (Ok(_), Some(ok)) => Ok(ok.trim().to_string()),
                (_, _) if line.starts_with("error:") => Err(line.trim_start_matches("error:").trim().to_string()),
                (Err(e), _) => Err(e),
                (Ok(_), None) => Err("the script did not report: was the administrator prompt cancelled?".into()),
            }
        }
    }
}

/// Where a Windows script reports its outcome (UAC starts it in a window of its own).
pub fn report_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("makepados-dualboot-{}.report", std::process::id()))
}

/// Where the installed loader finds its payload, as a line for the log.
pub fn loader_note() -> String {
    format!("{LOADER_NAME} reads its payloads from \\EFI\\{ESP_DIR}\\ first")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x86_esp_image::{stage_payload, tests::test_payload_dir};

    fn staged(tag: &str) -> (std::path::PathBuf, StagedPayload) {
        let dir = test_payload_dir(tag);
        let s = stage_payload(&dir, &mut |_, _| {}).unwrap();
        (dir, s)
    }

    #[test]
    fn preflight_checks_stop_on_bios_and_full_esps_and_warn_on_secure_boot() {
        let mut pre = simulated(PcHost::Windows);
        assert_eq!(pre.blocking(Some(10 << 20)), None);
        let texts: Vec<String> = pre.checks(Some(10 << 20)).into_iter().map(|c| c.text).collect();
        assert!(texts.iter().any(|t| t.contains("BitLocker") && t.contains("bootmgfw.efi")), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("mounts it at S:")));
        assert!(pre.blocking(Some(300 << 20)).unwrap().contains("free some space"));
        pre.secure_boot = Some(true);
        let warn = pre.checks(None).into_iter().find(|c| c.level == Level::Warn).unwrap();
        assert!(warn.text.contains("never changes it"));
        pre.uefi = false;
        assert!(pre.blocking(None).unwrap().starts_with("Legacy BIOS"));
        let mut linux = simulated(PcHost::Linux);
        assert_eq!(linux.summary(), "Simulated Linux PC · UEFI · MakepadOS not installed");
        linux.linux_esp = None;
        assert!(linux.blocking(None).unwrap().contains("/boot/efi"));
        let mut win = parse_windows_probe("firmware=2\r\nsecureboot=1\r\nesp_bytes=104857600\r\nesp_free=\r\nletters=CDS\r\n");
        assert_eq!((win.uefi, win.secure_boot, win.esp_bytes, win.esp_free, win.letter), (true, Some(true), Some(100 << 20), None, Some('T')));
        assert!(win.checks(Some(1 << 20)).iter().any(|c| c.level == Level::Note && c.text.contains("checked once the ESP is mounted")));
        win = parse_windows_probe("firmware=1\nsecureboot=\nesp_bytes=\n");
        assert!(!win.uefi && win.secure_boot.is_none() && !win.esp_found);
    }

    #[test]
    fn linux_probe_parsers_find_the_esp_disk_partition_and_free_space() {
        let mounts = parse_mounts("29 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n30 29 259:1 / /boot/efi rw,relatime - vfat /dev/nvme0n1p1 rw\n");
        assert_eq!(esp_mount(&mounts), Some(("/boot/efi", "nvme0n1p1".to_string())));
        assert_eq!(esp_mount(&parse_mounts("30 29 8:1 / /boot/efi rw - ext4 /dev/sda1 rw\n")), None, "only a FAT ESP");
        assert_eq!(parent_disk("../../devices/pci0000:00/0000:00:1d.0/nvme/nvme0/nvme0n1/nvme0n1p1", "nvme0n1p1").as_deref(), Some("nvme0n1"));
        assert_eq!(parent_disk("../../devices/x/block/sda/sda1", "sda1").as_deref(), Some("sda"));
        assert_eq!(parent_disk("../../devices/x/block/sda/sdb1", "sdb1"), None);
        assert_eq!(parse_df("Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/nvme0n1p1 523248 6220 517028 2% /boot/efi\n"), Some((523_248 * 1024, 517_028 * 1024)));
    }

    #[test]
    fn linux_install_and_uninstall_touch_only_makepados_folder_and_entry() {
        let (dir, s) = staged("dual-linux");
        let report = std::env::temp_dir().join("r.txt");
        let mut pre = simulated(PcHost::Linux);
        let plan = DualPlan::install(&pre, &s, true, &report).unwrap();
        let script = &plan.script;
        assert!(script.starts_with("set -eu\n[ \"$(findmnt -rno FSTYPE --mountpoint /boot/efi)\" = vfat ]"), "{script}");
        assert!(script.contains("efibootmgr -q --create-only --bootnum 0002 --disk /dev/nvme0n1 --part 1 --label MakepadOS --loader '\\EFI\\makepados\\BOOTX64.EFI'"), "{script}");
        assert!(script.contains("efibootmgr -q --bootorder 0001,0000,0002\nefibootmgr -q --bootnext 0002"), "MakepadOS last, every entry kept: {script}");
        assert!(script.contains(&format!("cp -- {}/BOOTX64.EFI /boot/efi/EFI/makepados/BOOTX64.EFI", s.dir.display())));
        assert!(script.contains("rm -f -- /boot/efi/EFI/makepados/makepados.elf /boot/efi/EFI/makepados/makepad-jit /boot/efi/EFI/makepados/store.img.lz4"));
        for forbidden in ["EFI/BOOT", "EFI/ubuntu", "--delete-bootnum", "rm -rf", "/EFI/Microsoft"] {
            assert!(!script.contains(forbidden), "{forbidden}");
        }
        assert_eq!(plan.elevated()[..3], ["pkexec", "/bin/sh", "-c"]);
        assert!(plan.preview().starts_with("pkexec /bin/sh -c '<the script below>'\nset -eu"));
        plan.apply(&mut pre);
        let boot = pre.boot.as_ref().unwrap();
        assert_eq!((boot.order.clone(), boot.next.as_deref()), (vec!["0001".into(), "0000".into(), "0002".into()], Some("0002")));
        assert_eq!(pre.installed().len(), 1);
        // A second install keeps the entry; Uninstall deletes only it and the folder.
        let again = DualPlan::install(&pre, &s, false, &report).unwrap();
        assert!(!again.script.contains("--create-only") && again.steps.iter().any(|st| st.starts_with("Keep boot entry 0002")));
        let un = DualPlan::uninstall(&pre, &report).unwrap();
        assert_eq!(un.script, "set -eu\n[ \"$(findmnt -rno FSTYPE --mountpoint /boot/efi)\" = vfat ] || { echo '/boot/efi is no longer the EFI System Partition' >&2; exit 1; }\nefibootmgr -q --bootnum 0002 --delete-bootnum\nrm -rf -- /boot/efi/EFI/makepados");
        un.apply(&mut pre);
        assert!(pre.installed().is_empty() && pre.boot.as_ref().unwrap().order == ["0001", "0000"] && pre.boot.as_ref().unwrap().next.is_none());
        // An entry labelled MakepadOS that starts \EFI\BOOT is not this install's: never deleted.
        let mut usb = simulated(PcHost::Linux);
        usb.boot = uefi_boot::parse_efibootmgr("BootOrder: 0001\nBoot0001* ubuntu\tHD()/File(\\EFI\\ubuntu\\shimx64.efi)\nBoot0003* MakepadOS\tHD()/File(\\EFI\\BOOT\\BOOTX64.EFI)\n");
        assert!(!DualPlan::uninstall(&usb, &report).unwrap().script.contains("delete-bootnum"));
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(&s.dir).unwrap();
    }

    #[test]
    fn windows_install_and_uninstall_scripts_use_mountvol_bcdedit_and_verified_copies() {
        let (dir, s) = staged("dual-win");
        let report = Path::new(r"C:\Temp\it's.txt");
        let mut pre = simulated(PcHost::Windows);
        let plan = DualPlan::install(&pre, &s, true, report).unwrap();
        let script = &plan.script;
        for want in [
            "mountvol S: /S",
            "$dst = 'S:\\EFI\\makepados'",
            "bcdedit /copy '{bootmgr}' /d 'MakepadOS'",
            "bcdedit /set $id path '\\EFI\\makepados\\BOOTX64.EFI'",
            "bcdedit /set '{fwbootmgr}' displayorder $id /addlast",
            "bcdedit /set '{fwbootmgr}' bootsequence $id",
            "} finally { mountvol S: /D | Out-Null }",
            "Set-Content -LiteralPath 'C:\\Temp\\it''s.txt' -Value \"ok:",
        ] {
            assert!(script.contains(want), "{want}\n{script}");
        }
        assert!(script.contains(&format!("-Destination 'S:\\EFI\\makepados\\BOOTX64.EFI' -Force\n    if ((Get-FileHash -Algorithm SHA256 -LiteralPath 'S:\\EFI\\makepados\\BOOTX64.EFI').Hash -ne '{}')", s.files[0].sha256.to_ascii_uppercase())));
        for forbidden in ["\\EFI\\Microsoft", "\\EFI\\BOOT", "/delete", "bcdedit /set {bootmgr}", "bcdedit /set '{bootmgr}'"] {
            assert!(!script.contains(forbidden), "{forbidden}");
        }
        let launcher = plan.elevated();
        assert!(launcher[4].starts_with("$p = Start-Process -Verb RunAs -Wait -PassThru") && launcher[4].contains("-EncodedCommand ") && !launcher[4].contains("mountvol"));
        assert_eq!(encoded_command("ab"), "YQBiAA==", "UTF-16LE then Base64");
        assert_eq!(encoded_command("abc"), "YQBiAGMA");
        plan.apply(&mut pre);
        assert_eq!(pre.installed()[0].id, "{6d0c8a2e-1f3b-4c5d-9e7f-0a1b2c3d4e5f}");
        let un = DualPlan::uninstall(&pre, report).unwrap();
        assert!(un.script.contains("$ids = @('{6d0c8a2e-1f3b-4c5d-9e7f-0a1b2c3d4e5f}')") && un.script.contains("if (Ours $id) { bcdedit /delete $id"), "{}", un.script);
        assert!(un.script.contains("$fixed = @('{9dea862c-5cdd-4e70-acc1-f32b344d4795}'"), "Windows Boot Manager can never be Ours");
        // A scanned entry that claims a fixed identifier is refused outright.
        if let Ok(b) = pre.boot.as_mut() {
            b.entries.push(BootEntry { id: "{9dea862c-5cdd-4e70-acc1-f32b344d4795}".into(), label: "MakepadOS".into(), active: true, path: LOADER_PATH.into() });
        }
        assert!(DualPlan::uninstall(&pre, report).unwrap_err().contains("not a MakepadOS boot entry"));
        assert!(braced_guid("{x & calc}").is_err() && braced_guid("{bootmgr}").is_err());
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(&s.dir).unwrap();
    }
}
