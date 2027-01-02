//! In-place dual boot on an x86-64 PC that runs Windows or Linux. MakepadOS goes into a folder
//! of its own on the PC's EFI System Partition, `\EFI\makepados\` (the loader reads its
//! payloads from its own folder first), and gets one firmware boot entry of its own, last in
//! the boot order. `\EFI\Microsoft\`, `\EFI\BOOT\`, every other loader, every other boot entry
//! and every Linux partition stay as they are; the Windows partition is shrunk only when
//! MakepadOS is given partitions of its own. Secure Boot and the firmware mode are only read.
//!
//! The preflight probe is read-only and needs no administrator: UEFI or Legacy BIOS, Secure
//! Boot, the ESP and its free space, a free drive letter (Windows) and the firmware boot
//! entries. Install and Uninstall each run one reviewed script after one administrator prompt:
//! - Windows (UAC, `-File` on a script written beside the report): `mountvol S: /S`, copy into `S:\EFI\makepados\` and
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
//!
//! The payload is well over 100 MiB, most of a Windows ESP. With `InstallOptions::partitions`
//! only the loader, the kernel and `makepados.net` go onto the ESP (about 1 MiB); the resident
//! and the system store go into a Store partition of MakepadOS's own (`pc_partitions`,
//! `pc_store_seed`), where the kernel looks for them when the loader brings none.

#![forbid(unsafe_code)]

use crate::pc_partitions::{self, BitLocker, DiskPart, OsDisk, PartKind, PartPlan, PartRequest, PartScript, GIB, HOME_TYPE, MIB, NVME, STORE_TYPE};
use crate::pc_store_seed::{self, Seed};
use crate::pc_switch::{self, Grub, Switcher};
use crate::uefi_boot::{self, BootEntry, FirmwareBoot};
use crate::usb_stick::{ps_quote, sh_quote, win_quote};
use crate::x86_esp_image::{mib, PayloadKind, StagedFile, StagedFiles, ESP_DIR, LOADER_NAME, PAYLOAD_NAMES};
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

/// The firmware path of MakepadOS's loader in an in-place install.
pub const LOADER_PATH: &str = r"\EFI\makepados\BOOTX64.EFI";
pub(crate) const LABEL: &str = "MakepadOS";
/// Where the Windows install keeps the `{guid}` of its boot entry.
const MARKER: &str = "bcd-entry.txt";
/// What an ESP keeps free for the OS's own boot updates.
const ESP_SPARE: u64 = 32 * MIB;
/// The slot names the loader opens before a plain kernel.
const SLOT_NAMES: [&str; 5] = ["makepados.cfg", "makepados_a.elf.lz4", "makepados_a.elf", "makepados_b.elf.lz4", "makepados_b.elf"];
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
    /// The disk the OS starts from, or why it could not be read.
    pub disk: Result<OsDisk, String>,
    pub grub: Option<Grub>,
    /// This process is root or an administrator: a script runs without a prompt.
    pub admin: bool,
}

/// What an install does besides copying MakepadOS onto the ESP.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InstallOptions {
    /// Give MakepadOS partitions of its own and keep the ESP almost empty.
    pub partitions: Option<PartRequest>,
    pub switcher: Switcher,
    /// MakepadOS starts once on the next restart.
    pub boot_next: bool,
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
    e.label.contains(LABEL) && starts_our_loader(e)
}

/// The whole path, up to its end: `bcdedit` writes it alone, `efibootmgr` behind a device, as
/// `File(…)` or, from version 18, bare. A name may go on behind a blank, so nothing may follow. The
/// shell's `starts_ours` (`pc_switch`) says the same of a running PC.
fn starts_our_loader(e: &BootEntry) -> bool {
    let (path, loader) = (e.path.to_ascii_lowercase(), LOADER_PATH.to_ascii_lowercase());
    match path.strip_suffix(')') {
        Some(file) => file.strip_suffix(&loader).is_some_and(|device| device.ends_with("/file(")),
        None => path.strip_suffix(&loader).is_some_and(|device| device.is_empty() || device.ends_with('/')),
    }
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
            PcHost::Windows => check(Level::Note, r"BitLocker / device encryption: keep your recovery key at hand, as some firmware asks for it once a boot entry is added. \EFI\Microsoft\ (bootmgfw.efi) and \EFI\BOOT\ are never touched, and the Windows partition changes only when MakepadOS is given partitions of its own: it is then shrunk."),
            PcHost::Linux => check(Level::Note, r"No Linux partition, other loader or \EFI\BOOT\ is ever touched: partitions of MakepadOS's own go into unallocated space."),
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
                Some(free) if free >= need && free - need < ESP_SPARE => check(Level::Warn, format!("MakepadOS takes {} of the {} free on the EFI System Partition and leaves {}: a Windows or firmware update may need more. Give MakepadOS a store partition to keep the EFI System Partition free.", mib(need), mib(free), mib(free - need))),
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
        c.push(match &self.disk {
            Ok(d) => check(Level::Note, d.summary()),
            Err(e) => check(Level::Stop, format!("The OS disk was not read ({e}), so a MakepadOS store on this PC, which an install could overwrite, cannot be ruled out.")),
        });
        if let Some(d) = self.disk.as_ref().ok().filter(|d| !d.unread.is_empty()) {
            c.push(check(Level::Stop, format!("Not every partition of this PC could be read ({}): one of them may be a MakepadOS store, which an install could overwrite. Run the installer as an administrator (root), or take that disk out, then check again.", d.unread.join(", "))));
        }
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

pub(crate) fn dev_name(s: &str) -> bool {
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

/// One `KEY="value"` field of an `lsblk -P` line.
fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let key = format!("{key}=\"");
    let (at, _) = line.match_indices(&key).find(|(i, _)| *i == 0 || line.as_bytes()[i - 1] == b' ')?;
    line[at + key.len()..].split('"').next()
}

/// A partition in sysfs: its name, and `(start, size, number)` in 512-byte units if they read.
type SysfsPart = (String, Option<(u64, u64, u32)>);

/// Every disk in `/sys/block` (`root`) with its partitions, by the names `lsblk` gives them.
fn sysfs_disks(root: &Path) -> Result<Vec<(String, Vec<SysfsPart>)>, String> {
    let list = |dir: &Path| -> Result<Vec<String>, String> {
        let names = std::fs::read_dir(dir).and_then(|d| d.map(|e| Ok(e?.file_name().to_string_lossy().into_owned())).collect::<std::io::Result<Vec<_>>>());
        names.map_err(|e| format!("{}: {e}", dir.display()))
    };
    // The kernel writes `!` for a `/` in a device's name.
    let device = |name: &str| name.replace('!', "/");
    let disks = list(root)?;
    let mut out = vec![];
    for disk in &disks {
        let dir = root.join(disk);
        let mut parts = vec![];
        // A disk's folder holds its partitions by name, among folders of other names. An eMMC's
        // boot areas lie there too, but are disks of their own.
        for part in list(&dir)?.into_iter().filter(|p| p.starts_with(disk.as_str()) && !disks.contains(p)) {
            let read = |f: &str| std::fs::read_to_string(dir.join(&part).join(f)).ok().and_then(|t| t.trim().parse::<u64>().ok());
            parts.push((device(&part), read("start").zip(read("size")).zip(read("partition")).map(|((start, size), number)| (start, size, number as u32))));
        }
        out.push((device(disk), parts));
    }
    Ok(out)
}

/// The partitions of any disk whose place or type is not known, or that `lsblk` does not have, and
/// those of disk `name` that sysfs does not have.
fn unread_partitions(name: &str, disks: &[(String, Vec<SysfsPart>)], lsblk: &str) -> Vec<String> {
    let mut unread = std::collections::BTreeSet::new();
    let mut listed = vec![];
    for line in lsblk.lines().filter(|l| !l.trim().is_empty()) {
        let (Some(part), Some(kind)) = (field(line, "NAME"), field(line, "TYPE")) else {
            unread.insert(line.trim());
            continue;
        };
        if kind != "part" {
            continue;
        }
        listed.push(part);
        let ours = field(line, "PKNAME") == Some(name);
        if field(line, "PARTTYPE").is_none_or(str::is_empty) || ours && !disks.iter().any(|(_, parts)| parts.iter().any(|(p, _)| p == part)) {
            unread.insert(part);
        }
    }
    unread.extend(disks.iter().flat_map(|(_, parts)| parts).filter(|(p, at)| at.is_none() || !listed.contains(&p.as_str())).map(|(p, _)| p.as_str()));
    unread.into_iter().map(String::from).collect()
}

/// The ESP's disk, from sysfs and `lsblk -P -o NAME,PKNAME,TYPE,PARTTYPE,LABEL`.
fn parse_linux_disk(name: &str, bytes: u64, sector: u32, bus: &str, gpt: bool, disks: &[(String, Vec<SysfsPart>)], lsblk: &str, root: Option<&str>) -> OsDisk {
    let sysfs = disks.iter().find(|d| d.0 == name).map_or(&[][..], |d| &d.1);
    let kind = |part: &str| {
        let line = lsblk.lines().find(|l| field(l, "NAME") == Some(part)).unwrap_or_default();
        PartKind::new(field(line, "PARTTYPE").unwrap_or_default(), field(line, "LABEL").unwrap_or_default())
    };
    let mut parts: Vec<DiskPart> = sysfs.iter().filter_map(|(part, at)| at.map(|(start, size, number)| DiskPart { number, offset: start * 512, bytes: size * 512, kind: kind(part) })).collect();
    parts.sort_by_key(|p| p.offset);
    let elsewhere = lsblk
        .lines()
        .filter(|l| field(l, "PKNAME") != Some(name) && [STORE_TYPE, HOME_TYPE].iter().any(|t| field(l, "PARTTYPE").is_some_and(|p| p.eq_ignore_ascii_case(t))))
        .count() as u32;
    OsDisk {
        id: format!("/dev/{name}"),
        bytes,
        sector,
        bus: bus.into(),
        gpt,
        parts,
        os: sysfs.iter().find(|p| Some(p.0.as_str()) == root).and_then(|p| p.1).map(|at| at.0 * 512),
        os_free: None,
        shrinkable: Some(0),
        bitlocker: BitLocker::Off,
        letter: None,
        elsewhere,
        unread: unread_partitions(name, disks, lsblk),
    }
}

/// How a disk is attached, from its sysfs link; `tran` is `lsblk`'s word for it. An NVMe disk
/// behind Intel VMD sits in a PCI domain of its own, which the kernel does not look into.
fn linux_bus(name: &str, link: &str, tran: &str) -> String {
    let own_domain = |s: &str| s.strip_prefix("pci").and_then(|s| s.split_once(':')).is_some_and(|(domain, _)| domain.len() > 4);
    match name.starts_with("nvme") {
        true if link.split('/').any(own_domain) => "NVMe behind VMD".into(),
        true => NVME.into(),
        false if tran.is_empty() => "unknown".into(),
        false => tran.to_ascii_uppercase(),
    }
}

fn probe_linux_disk(disk: &str, mounts: &[(String, String, String)]) -> Result<OsDisk, String> {
    let name = disk.trim_start_matches("/dev/");
    let class = Path::new("/sys/class/block").join(name);
    let num = |p: &Path| std::fs::read_to_string(p).ok().and_then(|t| t.trim().parse::<u64>().ok());
    let need = |p: &str| num(&class.join(p)).ok_or(format!("{name}/{p}"));
    let disks = sysfs_disks(Path::new("/sys/block"))?;
    let run = |args: &[&str]| uefi_boot::run(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
    let lsblk = run(&["lsblk", "-P", "-o", "NAME,PKNAME,TYPE,PARTTYPE,LABEL"])?;
    let gpt = run(&["lsblk", "-dno", "PTTYPE", disk])?.trim() == "gpt";
    let root = mounts.iter().find(|m| m.1 == "/").and_then(|m| m.0.strip_prefix("/dev/"));
    let link = std::fs::read_link(&class).map_err(|e| format!("{name}: {e}"))?;
    let bus = linux_bus(name, &link.to_string_lossy(), run(&["lsblk", "-dno", "TRAN", disk]).unwrap_or_default().trim());
    let mut d = parse_linux_disk(name, need("size")? * 512, need("queue/logical_block_size")? as u32, &bus, gpt, &disks, &lsblk, root);
    d.os_free = run(&["df", "-Pk", "/"]).ok().and_then(|t| parse_df(&t)).map(|t| t.1);
    Ok(d)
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
    let disk = linux_esp.as_ref().ok_or("no EFI System Partition".to_string()).and_then(|e| probe_linux_disk(&e.disk, &mounts));
    let grub = linux_esp.as_ref().and_then(|e| pc_switch::probe_grub(e.mount));
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let admin = status.lines().find_map(|l| l.strip_prefix("Uid:")).and_then(|l| l.split_whitespace().nth(1)) == Some("0");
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
        disk,
        grub,
        admin,
    }
}

/// Reads the firmware mode and Secure Boot from the registry, the ESP by its partition type and
/// the drive letters in use: read-only, no administrator. Every answer about partitions comes from
/// the one listing in `$all`, so one that is not whole is never taken for a PC without a Store.
pub const WINDOWS_PROBE: &str = "$ErrorActionPreference='SilentlyContinue'; \
$fw = $env:firmware_type; if (-not $fw) { $fw = (Get-ItemProperty -Path 'HKLM:\\SYSTEM\\CurrentControlSet\\Control' -Name PEFirmwareType).PEFirmwareType }; \
\"firmware=$fw\"; \
\"secureboot=$((Get-ItemProperty -Path 'HKLM:\\SYSTEM\\CurrentControlSet\\Control\\SecureBoot\\State' -Name UEFISecureBootEnabled).UEFISecureBootEnabled)\"; \
$bad = $null; $all = @(Get-Partition -ErrorVariable bad); \
$p = $all | Where-Object { $_.GptType -eq '{c12a7328-f81f-11d2-ba4b-00a0c93ec93b}' } | Sort-Object -Property IsSystem -Descending | Select-Object -First 1; \
\"esp_bytes=$($p.Size)\"; \"esp_free=$(($p | Get-Volume).SizeRemaining)\"; \
\"letters=$((Get-PSDrive -PSProvider FileSystem).Name -join '')\"; \
\"admin=$(([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator))\"; \
$l = $env:SystemDrive[0]; $c = $all | Where-Object { $_.DriveLetter -eq $l } | Select-Object -First 1; $d = Get-Disk -Number $c.DiskNumber; \
\"disk=$($d.Number)|$($d.Size)|$($d.LogicalSectorSize)|$($d.PartitionStyle)|$($d.BusType)\"; \
\"os=$l|$($c.Offset)|$((Get-Volume -DriveLetter $l).SizeRemaining)|$((Get-PartitionSupportedSize -DriveLetter $l).SizeMin)\"; \
$b = (Get-BitLockerVolume -MountPoint \"${l}:\").VolumeStatus; \
if (-not $b) { $b = (Get-CimInstance -Namespace root/CIMV2/Security/MicrosoftVolumeEncryption -ClassName Win32_EncryptableVolume -Filter \"DriveLetter='${l}:'\").ConversionStatus }; \
\"bitlocker=$b\"; \
$all | Where-Object { $_.DiskNumber -eq $d.Number } | ForEach-Object { \"part=$($_.PartitionNumber)|$($_.Offset)|$($_.Size)|$($_.GptType)|$(($_ | Get-Volume).FileSystemLabel)\" }; \
\"elsewhere=$(@($all | Where-Object { $_.DiskNumber -ne $d.Number -and @('{4d4b5053-544f-5245-8d01-4d414b455041}', '{4d4b5048-4f4d-4546-8d01-4d414b455041}') -contains $_.GptType }).Count)\"; \
\"unread=$(@(@($all | Where-Object { -not $_.GptType -and -not $_.MbrType } | ForEach-Object { 'disk ' + $_.DiskNumber + ' partition ' + $_.PartitionNumber }) + @(if ($bad -or -not $all) { 'Get-Partition failed' })) -join ', ')\"";

/// The disk lines of `WINDOWS_PROBE`.
fn parse_windows_disk(text: &str) -> Result<OsDisk, String> {
    let get = |key: &str| text.lines().find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('=')).map(str::trim).unwrap_or("");
    let bad = |what: &str| format!("unexpected {what} from Get-Partition");
    let n = |s: Option<&&str>| s.and_then(|s| s.parse::<u64>().ok());
    let (disk, os): (Vec<&str>, Vec<&str>) = (get("disk").split('|').collect(), get("os").split('|').collect());
    let mut parts = vec![];
    for line in text.lines().filter_map(|l| l.trim().strip_prefix("part=")) {
        let f: Vec<&str> = line.splitn(5, '|').collect();
        let (Some(number), Some(offset), Some(bytes)) = (n(f.first()), n(f.get(1)), n(f.get(2))) else { return Err(bad("partition")) };
        parts.push(DiskPart { number: number as u32, offset, bytes, kind: PartKind::new(f.get(3).unwrap_or(&""), f.get(4).unwrap_or(&"")) });
    }
    parts.sort_by_key(|p| p.offset);
    let letter = os[0].chars().next().filter(char::is_ascii_alphabetic).ok_or(bad("drive letter"))?;
    let offset = n(os.get(1)).ok_or(bad("OS partition"))?;
    let size = parts.iter().find(|p| p.offset == offset).ok_or(bad("OS partition"))?.bytes;
    Ok(OsDisk {
        id: n(disk.first()).ok_or(bad("disk number"))?.to_string(),
        bytes: n(disk.get(1)).ok_or(bad("disk size"))?,
        sector: n(disk.get(2)).ok_or(bad("sector size"))? as u32,
        bus: disk.get(4).filter(|b| !b.is_empty()).unwrap_or(&"unknown").to_string(),
        gpt: disk.get(3) == Some(&"GPT"),
        parts,
        os: Some(offset),
        os_free: n(os.get(2)),
        shrinkable: n(os.get(3)).filter(|min| *min > 0).map(|min| size.saturating_sub(min)),
        bitlocker: match get("bitlocker") {
            "FullyDecrypted" | "0" => BitLocker::Off,
            "" => BitLocker::Unknown,
            state => BitLocker::Active(state.chars().filter(char::is_ascii_alphanumeric).collect()),
        },
        letter: Some(letter.to_ascii_uppercase()),
        elsewhere: get("elsewhere").parse().map_err(|_| bad("partition count"))?,
        unread: text.lines().find_map(|l| l.trim().strip_prefix("unread=")).ok_or(bad("partition check"))?.split(", ").filter(|p| !p.is_empty()).map(String::from).collect(),
    })
}

/// `key=value` lines of `WINDOWS_PROBE`.
pub fn parse_windows_probe(text: &str) -> Preflight {
    let get = |key: &str| text.lines().find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('=')).map(str::trim).unwrap_or("");
    let num = |key: &str| get(key).parse::<u64>().ok().filter(|n| *n > 0);
    let used: String = get("letters").chars().filter(char::is_ascii_alphabetic).map(|c| c.to_ascii_uppercase()).collect();
    let fw = get("firmware");
    let secure_boot = match get("secureboot") {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    };
    let uefi = if fw.is_empty() {
        secure_boot.is_some()
    } else {
        fw == "2" || fw.eq_ignore_ascii_case("uefi")
    };
    Preflight {
        host: PcHost::Windows,
        simulated: false,
        uefi,
        secure_boot,
        esp_found: num("esp_bytes").is_some(),
        esp_bytes: num("esp_bytes"),
        esp_free: num("esp_free"),
        linux_esp: None,
        letter: LETTERS.chars().find(|l| !used.contains(*l)),
        boot: Err("not read".into()),
        disk: parse_windows_disk(text),
        grub: None,
        admin: get("admin").eq_ignore_ascii_case("true"),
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

/// Dry Run's disks: Windows' own layout, with Recovery behind `C:`, and a Linux disk with free
/// space at its end.
fn simulated_disk(host: PcHost) -> OsDisk {
    let part = |number, offset, bytes, kind| DiskPart { number, offset, bytes, kind };
    let (win, bytes) = (host == PcHost::Windows, 2048 * GIB);
    let recovery = bytes - 1024 * MIB;
    let parts = match host {
        PcHost::Windows => vec![
            part(1, MIB, 200 * MIB, PartKind::Esp),
            part(2, 201 * MIB, 16 * MIB, PartKind::Msr),
            part(3, 217 * MIB, recovery - 217 * MIB, PartKind::Other),
            part(4, recovery, 900 * MIB, PartKind::Recovery),
        ],
        PcHost::Linux => vec![part(1, MIB, 512 * MIB, PartKind::Esp), part(2, 513 * MIB, 500 * GIB, PartKind::Other)],
    };
    OsDisk {
        id: if win { "0".into() } else { "/dev/nvme0n1".into() },
        bytes,
        sector: 512,
        bus: NVME.into(),
        gpt: true,
        os: Some(if win { 217 * MIB } else { 513 * MIB }),
        parts,
        os_free: Some(if win { 1500 * GIB } else { 300 * GIB }),
        shrinkable: Some(if win { 1200 * GIB } else { 0 }),
        bitlocker: BitLocker::Off,
        letter: win.then_some('C'),
        elsewhere: 0,
        unread: vec![],
    }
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
            disk: Ok(simulated_disk(host)),
            grub: Some(Grub { name: "grub", esp_uuid: "1A2B-3C4D".into(), one_shot: true, entry: false }),
            admin: false,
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
            disk: Ok(simulated_disk(host)),
            grub: None,
            admin: false,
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
    pub options: InstallOptions,
    /// Install: the partitions it makes or keeps, and what goes into the Store.
    pub partitions: Option<(PartPlan, Seed)>,
    /// Uninstall: MakepadOS's Store and Home go too.
    pub remove_partitions: bool,
    /// Runs without a prompt: the installer is an administrator already.
    admin: bool,
}

pub(crate) fn efi_num(s: &str) -> Result<&str, String> {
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

/// Every name the loader opens, in its own folder and at the ESP's root.
fn loader_names() -> impl Iterator<Item = &'static str> {
    PAYLOAD_NAMES.iter().map(|(n, _)| *n).chain(SLOT_NAMES)
}

/// The names the loader would read that this install does not put on the ESP: removed, so the
/// loader takes nothing older than this payload.
fn stale_names(files: &[&StagedFile]) -> Vec<&'static str> {
    loader_names().filter(|n| !files.iter().any(|f| f.name == *n)).collect()
}

/// What an install takes on the ESP, in 4 KiB clusters and with a folder entry to spare.
pub fn esp_need(staged: &StagedFiles, store: bool) -> u64 {
    esp_files(staged, store).iter().map(|f| f.len.next_multiple_of(4096)).sum::<u64>() + 64 * 1024
}

/// What goes onto the ESP: everything, or beside a Store partition only what the loader needs
/// to start the kernel.
fn esp_files(staged: &StagedFiles, store: bool) -> Vec<&StagedFile> {
    let kind = |name: &str| PAYLOAD_NAMES.iter().find(|(n, _)| *n == name).map(|(_, k)| *k);
    staged.files.iter().filter(|f| !store || !matches!(kind(f.name), Some(PayloadKind::Jit | PayloadKind::Store))).collect()
}

fn staged_path(staged: &StagedFiles, name: &str) -> Result<String, String> {
    let p = staged.dir.join(name);
    let s = p.to_str().ok_or_else(|| format!("{}: not a UTF-8 path", p.display()))?;
    if s.chars().any(char::is_control) {
        return Err(format!("{s:?}: a path with control characters"));
    }
    Ok(s.into())
}

/// PowerShell: run `body` and report the outcome to `report`; `undo` runs after a failure and
/// may add to `$why`. `Bcd` reads an object that must be there: what does not read is an error, never
/// an entry of somebody else's. `Ours` is true for a boot entry whose path is MakepadOS's loader, and
/// for no other; `OurEntries` finds them among the objects `bcdedit` lists, each named on the line
/// under its dashes, whatever the display language; `Named` is true for any entry that says
/// MakepadOS. `FwList` reads a list of the firmware boot manager by `bcdedit`'s name for it, and
/// refuses output without `displayorder`, as another display language or an empty boot order would
/// give: an unread list is never an empty one. What a native tool writes to a redirected error
/// stream would end a script under `Stop`, so `Bcd` runs `bcdedit` without it. The report is the
/// empty file that `Reports` made and holds: the script opens it, and never makes or replaces it,
/// before it changes anything.
pub(crate) fn windows_script(report: &str, body: &str, ok: &str, undo: &str) -> String {
    WINDOWS_FRAME
        .replace("<FIXED>", &FIXED_GUIDS.map(|g| format!("'{g}'")).join(", "))
        .replace("<REPORT>", &ps_quote(report))
        .replace("<OK>", ok)
        .replace("<UNDO>\n", undo)
        .replace("<BODY>\n", body)
}

const WINDOWS_FRAME: &str = r#"$ErrorActionPreference = 'Stop'
try {
  $report = [IO.File]::Open(<REPORT>, 'Open', 'Write', 'ReadWrite')
  if ($report.Length -or ([IO.File]::GetAttributes(<REPORT>) -band [IO.FileAttributes]::ReparsePoint)) { throw 'it is not the empty file made for this run' }
} catch {
  [Console]::Error.WriteLine("the report cannot be used, and nothing was changed: $($_.Exception.Message)")
  exit 1
}
function Report($line) {
  $bytes = [Text.Encoding]::UTF8.GetBytes($line)
  $report.SetLength(0)
  $report.Write($bytes, 0, $bytes.Length)
  $report.Flush()
}
$guid = '^\{[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\}$'
$fixed = @(<FIXED>)
function Bcd($what) {
  $out = & { $ErrorActionPreference = 'SilentlyContinue'; bcdedit /enum $what 2>$null | Out-String }
  if ($LASTEXITCODE -ne 0 -or -not "$out".Trim()) { throw "bcdedit cannot read the boot entry $what" }
  $out
}
function Ours($id) { ("$id" -match $guid) -and ($fixed -notcontains "$id".ToLower()) -and ((Bcd $id) -match '(?mi)^\s*path\s+\\EFI\\makepados\\BOOTX64\.EFI\s*$') }
function Named($id) { (Bcd $id) -match 'makepados' }
function OurEntries {
  [regex]::Matches((Bcd 'firmware'), '(?m)^-{3,}\s*\r?\n[^\r\n{]*(\{[0-9a-fA-F-]{36}\})') | ForEach-Object { $_.Groups[1].Value } | Select-Object -Unique | Where-Object { Ours $_ }
}
function FwList($key) {
  $all = Bcd '{fwbootmgr}'
  if ($all -notmatch '(?m)^displayorder\s') { throw 'the firmware boot order is empty, or bcdedit names it in another language: nothing is assumed about it' }
  $on = $false
  foreach ($line in $all -split '\r?\n') {
    if ($line -match '^\S') { $on = ($line -split '\s+')[0] -eq $key }
    if ($on -and $line -match '\{[^{}]+\}') { $Matches[0] }
  }
}
$made = @()
$touched = $false
$kept = $false
$left = @()
$new = '.' + [guid]::NewGuid().ToString('N') + '.new'
try {
<BODY>
  Report "ok: <OK>"
} catch {
  $why = $_.Exception.Message
  $ErrorActionPreference = 'SilentlyContinue'
<UNDO>
  Report ("error: $why" -replace '\s+', ' ')
  exit 1
}
"#;

/// PowerShell: mount the ESP at `letter`, run `body`, take unfinished copies away, unmount. Copies
/// not yet in place end in `$new`, which no other run has: those of an earlier run stay, and so do
/// this one's with the new system in the Store (`$kept`), as they are the kernel it needs. The lock
/// is held until PowerShell ends, `undo` included, and goes with it, however it ends. (Its
/// arguments are typed: from strings PowerShell takes another constructor, or none.)
fn windows_esp(letter: char, body: &str) -> String {
    format!(
        "\x20 try {{ $lock = [IO.FileStream]::new(\"$env:SystemRoot\\makepados-installer.lock\", [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None, 1, [IO.FileOptions]::DeleteOnClose) }} catch {{ throw \"another install or uninstall of MakepadOS seems to be running: $($_.Exception.Message)\" }}\n\
         \x20 if (Test-Path -LiteralPath '{letter}:\\') {{ throw '{letter}: is in use: run the preflight check again' }}\n\
         \x20 mountvol {letter}: /S\n\
         \x20 if ($LASTEXITCODE -ne 0) {{ throw 'mountvol could not mount the EFI System Partition at {letter}:' }}\n\
         \x20 try {{\n\
         \x20   $dst = '{letter}:\\EFI\\{ESP_DIR}'\n\
         {body}\
         \x20 }} finally {{\n\
         \x20   $left = @(Get-ChildItem -LiteralPath $dst -Filter \"*$new\" -File -ErrorAction SilentlyContinue)\n\
         \x20   if (-not $kept) {{ $left | Remove-Item -Force -ErrorAction SilentlyContinue }}\n\
         \x20   mountvol {letter}: /D | Out-Null\n\
         \x20 }}\n"
    )
}

/// Shell lines that start an install or uninstall on Linux. The lock is held until the script and
/// all it started have ended, so what lies in our folder is never another run's unfinished work.
fn linux_begin(mount: &str) -> Vec<String> {
    vec![
        "set -eu".into(),
        "exec 9>/run/makepados-installer.lock".into(),
        "flock -n 9 || { echo 'another install or uninstall of MakepadOS is running' >&2; exit 1; }".into(),
        pc_switch::LINUX_BOOT.into(),
        format!("[ \"$(findmnt -rno FSTYPE --mountpoint {mount})\" = vfat ] || {{ echo '{mount} is no longer the EFI System Partition' >&2; exit 1; }}"),
    ]
}

/// The command line that runs `script` as an administrator: directly when this process is one
/// already (over SSH there is nobody to answer a prompt), else after one prompt. The prompt's
/// `ShellExecute` takes 2048 characters, so Windows gets the script as `file`.
fn elevated_script(host: PcHost, script: &str, admin: bool, file: &str) -> Vec<String> {
    let run = ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"];
    match (host, admin) {
        (PcHost::Linux, true) => vec!["/bin/sh".into(), "-c".into(), script.into()],
        (PcHost::Linux, false) => vec!["pkexec".into(), "/bin/sh".into(), "-c".into(), script.into()],
        (PcHost::Windows, true) => ["powershell.exe"].into_iter().chain(run).chain([file]).map(String::from).collect(),
        (PcHost::Windows, false) => vec![
            "powershell.exe".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            format!(
                "$p = Start-Process -Verb RunAs -Wait -PassThru -WindowStyle Hidden -FilePath powershell.exe -ArgumentList {}; exit $p.ExitCode",
                ps_quote(&format!("{} {}", run.join(" "), win_quote(file)))
            ),
        ],
    }
}

/// Where one run's script lies: beside its report, under a name no other run has.
fn script_path(report: &Path) -> std::path::PathBuf {
    static RUNS: AtomicU32 = AtomicU32::new(0);
    report.with_extension(format!("{}-{:x}.ps1", RUNS.fetch_add(1, Ordering::Relaxed), nanos()))
}

fn nanos() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos()
}

/// Everything on the ESP is for a PC without a Store of its own. Beside one, the kernel would mount
/// that Store and import the payload's `store.img` into it, over packs and virtual machine disks,
/// though nobody said `--adopt`.
fn refuse_beside_store(pre: &Preflight) -> Result<(), String> {
    match &pre.disk {
        Ok(d) if d.elsewhere != 0 || d.of_kind(PartKind::Store).next().is_some() => Err("This PC has a MakepadOS store partition already, and an install without partitions could overwrite what is in it. Install into it with --store-gb and --adopt (in the window: its own partitions, and keep the ones already there), or uninstall first.".into()),
        _ => Ok(()),
    }
}

impl DualPlan {
    /// Copies the staged payload into `\EFI\makepados\` and adds (or keeps) MakepadOS's boot
    /// entry, after making the partitions `options` asks for. The boot entry comes last, so no
    /// restart meets a half-made install.
    pub fn install(pre: &Preflight, staged: &StagedFiles, options: InstallOptions, report: &Path) -> Result<Self, String> {
        let files = esp_files(staged, options.partitions.is_some());
        let need = esp_need(staged, options.partitions.is_some());
        if let Some(why) = pre.blocking(Some(need)) {
            return Err(why);
        }
        let boot_next = options.boot_next;
        let grub = if options.switcher == Switcher::Grub { Some(pc_switch::usable_grub(pre)?) } else { None };
        let mut steps = vec![];
        let mut partitions = None;
        let mut writer = vec![];
        if options.partitions.is_none() {
            refuse_beside_store(pre)?;
        }
        if let Some(request) = &options.partitions {
            let plan = PartPlan::new(pre.disk.as_ref().map_err(|e| format!("The OS disk was not read ({e})."))?, request)?;
            let seed = Seed::of(staged)?;
            let exe = std::env::current_exe().map_err(|e| format!("this installer's path: {e}"))?;
            writer = [plain(&exe)?, pc_store_seed::HELPER_ARG.into()].into_iter().chain(plan.seed_target()).chain(seed.args()?).collect();
            steps.extend(plan.steps());
            steps.push(format!("Write {} into MKPSTORE and read it back", [&seed.store, &seed.resident].iter().filter_map(|f| f.as_ref()?.path.file_name()?.to_str()).collect::<Vec<_>>().join(" and ")));
            partitions = Some((plan, seed));
        }
        let script = match pre.host {
            PcHost::Windows => {
                let letter = pre.letter.ok_or("no free drive letter")?;
                let report = plain(report)?;
                let parts = partitions.as_ref().map(|(plan, _)| plan.windows(&writer, &plain(&seed_report(Path::new(&report)))?)).transpose()?;
                let names = loader_names().map(|n| format!("'{n}'")).collect::<Vec<_>>().join(", ");
                let mut body = format!(
                    "\x20   foreach ($name in @({names})) {{ if (Test-Path -LiteralPath \"{letter}:\\$name\") {{ throw \"the EFI System Partition has \\$name at its root, which the loader may start in place of this install: move or delete it first\" }} }}\n\
                     \x20   $have = 0\n\
                     \x20   if (Test-Path -LiteralPath $dst) {{ $have = [int64](Get-ChildItem -LiteralPath $dst -File | Where-Object {{ $_.Name -notlike '*.new' }} | Measure-Object -Property Length -Sum).Sum }}\n\
                     \x20   $free = (New-Object System.IO.DriveInfo '{letter}').AvailableFreeSpace\n\
                     \x20   if ($free{} -lt {need}) {{ throw \"the EFI System Partition has $free bytes free; MakepadOS takes {need}\" }}\n\
                     \x20   New-Item -ItemType Directory -Force -Path $dst | Out-Null\n",
                    // Beside a store the new files are few and lie next to the old ones until all are there.
                    if parts.is_some() { "" } else { " + $have" }
                );
                steps.insert(0, format!("Mount the EFI System Partition at {letter}: (mountvol {letter}: /S), check that no other MakepadOS lies at its root and that {} is free", mib(need)));
                let mut stale = String::new();
                for name in stale_names(&files) {
                    stale += &format!(
                        "\x20   Remove-Item -LiteralPath (Join-Path $dst '{name}') -Force -ErrorAction SilentlyContinue\n\
                         \x20   if (Test-Path -LiteralPath (Join-Path $dst '{name}')) {{ throw 'the old {name} on the EFI System Partition cannot be removed' }}\n"
                    );
                }
                let hash = |file: &str, f: &StagedFile| format!("\x20   if ((Get-FileHash -Algorithm SHA256 -LiteralPath {file}).Hash -ne '{}') {{ throw '{} did not copy intact' }}\n", f.sha256.to_ascii_uppercase(), f.name);
                let suffix = if parts.is_some() { ".<run>.new" } else { "" };
                let (mut copies, mut promote) = (String::new(), String::new());
                for (i, f) in files.iter().enumerate() {
                    let dst = format!("{letter}:\\EFI\\{ESP_DIR}\\{}", f.name);
                    let (place, to) = (format!("'{dst}'"), if parts.is_some() { format!("('{dst}' + $new)") } else { format!("'{dst}'") });
                    copies += &format!("\x20   Copy-Item -LiteralPath {} -Destination {to} -Force\n", ps_quote(&staged_path(staged, f.name)?));
                    copies += &hash(&to, f);
                    promote += &format!("\x20   Move-Item -LiteralPath {to} -Destination {place} -Force\n");
                    promote += &hash(&place, f);
                    steps.insert(1 + i, format!("Copy {} ({}) to {dst}{suffix} and compare SHA-256", f.name, mib(f.len)));
                }
                // What an earlier run left is of no use once this one's files are in place. No other
                // run is at work: this one has the lock.
                promote += "\x20   Get-ChildItem -LiteralPath $dst -Filter '*.new' -File -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue\n";
                // Read before anything is written, and put right before anything is replaced.
                let read_order = "\x20   $null = @(FwList 'displayorder') + @(OurEntries)\n";
                let host_next = ["\x20   $id = $null\n", pc_switch::WINDOWS_HOST_FIRST, pc_switch::WINDOWS_FORGET].concat();
                steps.insert(if parts.is_some() { 1 + files.len() } else { 1 }, "Check that Windows starts by default, or make it so, and take back a pending start of MakepadOS".into());
                let undo = match parts {
                    None => {
                        body = read_order.to_string() + &body + &host_next + &stale;
                        body += &copies;
                        String::new()
                    }
                    Some(PartScript { check, make, undo }) => {
                        // Everything that can fail comes before the Store's one commit, or is taken
                        // back; the ESP's files change last, by name only.
                        body = check + read_order + &body + &copies + &host_next + &make + &stale + &promote;
                        steps.push(format!("Put the copied files in place in \\EFI\\{ESP_DIR}\\ and remove what an older install left there"));
                        undo + &format!(
                            "\x20 if ($kept -and $left.Count) {{ $why += \"; the Store has the new system, but these files are not in place on the EFI System Partition: $($left.Name -join ', '). They were checked and stay in \\EFI\\{ESP_DIR}\\. Windows starts as before; install again with --adopt before starting MakepadOS\" }}\n\
                             \x20 elseif ($kept) {{ $why += '; the Store and the files on the EFI System Partition are in place: install again with --adopt to finish' }}\n"
                        )
                    }
                };
                body += &format!(
                    "\x20   $marker = Join-Path $dst '{MARKER}'\n\
                     \x20   $ours = @(OurEntries)\n\
                     \x20   $id = $null\n\
                     \x20   if (Test-Path -LiteralPath $marker) {{ $id = \"$(Get-Content -LiteralPath $marker -TotalCount 1)\".Trim() }}\n\
                     \x20   if ($ours -notcontains $id) {{ $id = $ours[0] }}\n\
                     \x20   if (-not $id) {{\n\
                     \x20     $out = bcdedit /copy '{{bootmgr}}' /d '{LABEL}' | Out-String\n\
                     \x20     if ($LASTEXITCODE -ne 0 -or $out -notmatch '\\{{[0-9a-fA-F]{{8}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{4}}-[0-9a-fA-F]{{12}}\\}}') {{ throw \"bcdedit /copy failed: $out\" }}\n\
                     \x20     $id = $Matches[0]\n\
                     \x20     bcdedit /set $id path '{LOADER_PATH}' | Out-Null\n\
                     \x20     if ($LASTEXITCODE -ne 0) {{ throw \"bcdedit /set path failed: the new boot entry $id is unfinished\" }}\n\
                     \x20   }}\n"
                );
                body += pc_switch::WINDOWS_HOST_FIRST;
                body += "\x20   Set-Content -LiteralPath $marker -Value $id -Encoding Ascii\n";
                steps.push(format!("Unless there is MakepadOS's entry already: bcdedit /copy {{bootmgr}} /d \"{LABEL}\", read its new {{guid}}, bcdedit /set {{guid}} path {LOADER_PATH}"));
                steps.push(format!("bcdedit /set {{fwbootmgr}} displayorder {{guid}} /addlast, check that Windows is before it; keep {{guid}} in \\EFI\\{ESP_DIR}\\{MARKER}"));
                if boot_next {
                    body += pc_switch::WINDOWS_ONCE;
                    steps.push("bcdedit /set {fwbootmgr} bootsequence {guid}: MakepadOS starts once on the next restart".into());
                }
                steps.push(format!("Unmount {letter}: (mountvol {letter}: /D)"));
                windows_script(&report, &windows_esp(letter, &body), r"MakepadOS is installed in \EFI\makepados\ as boot entry $id", &undo)
            }
            PcHost::Linux => {
                let esp = pre.linux_esp.as_ref().ok_or("no ESP")?;
                let boot = pre.boot.as_ref().map_err(Clone::clone)?;
                let dst = format!("{}/EFI/{ESP_DIR}", esp.mount);
                let mut lines = linux_begin(esp.mount);
                lines.push(format!("[ $(( $(df -Pk {m} | awk 'NR==2 {{print $4}}') * 1024 )) -ge {need} ] || {{ echo 'the EFI System Partition has too little free space' >&2; exit 1; }}", m = esp.mount));
                let parts = partitions.as_ref().map(|(plan, _)| plan.linux(&writer)).transpose()?;
                lines.push(format!(
                    "for f in {}; do [ ! -e {m}/$f ] || {{ echo \"{m}/$f lies at the root of the EFI System Partition, and the loader may start it in place of this install: move or delete it first\" >&2; exit 1; }}; done",
                    loader_names().collect::<Vec<_>>().join(" "), m = esp.mount
                ));
                steps.insert(0, format!("Check that {} is still the FAT EFI System Partition with {} free and no other MakepadOS at its root", esp.mount, mib(need)));
                let stale = format!("rm -f -- {}", stale_names(&files).iter().map(|n| format!("{dst}/{n}")).collect::<Vec<_>>().join(" "));
                let intact = |file: &str, f: &StagedFile| format!("[ \"$(sha256sum {file} | cut -c1-64)\" = {} ] || {{ echo '{} did not copy intact' >&2; exit 1; }}", f.sha256, f.name);
                let suffix = if parts.is_some() { ".<run>.new" } else { "" };
                let (mut copies, mut promote) = (vec![], vec![]);
                for (i, f) in files.iter().enumerate() {
                    let to = format!("{dst}/{}", f.name);
                    let new = if parts.is_some() { format!("{to}\"$new\"") } else { to.clone() };
                    copies.push(format!("cp -- {} {new}", sh_quote(&staged_path(staged, f.name)?)));
                    copies.push(intact(&new, f));
                    promote.push(format!("mv -f -- {new} {to}"));
                    promote.push(intact(&to, f));
                    steps.insert(1 + i, format!("Copy {} ({}) to {to}{suffix} and compare SHA-256", f.name, mib(f.len)));
                }
                // As on Windows: this run has the lock, so these are what an earlier one left.
                promote.push(format!("rm -f -- {dst}/*.new || true"));
                // Before anything is replaced, so that a run cut short never leaves half of MakepadOS as
                // what starts next.
                let host_next = pc_switch::linux_host_next(pre, boot)?;
                steps.insert(if parts.is_some() { 1 + files.len() } else { 1 }, "Check that Linux starts by default, or make it so, and take back a pending start of MakepadOS".into());
                match parts {
                    None => {
                        lines.extend(host_next);
                        lines.extend([format!("mkdir -p {dst}"), stale]);
                        lines.extend(copies);
                    }
                    Some(PartScript { check, make, undo }) => {
                        // Everything that can fail comes before the Store's one commit, or is taken
                        // back; the ESP's files change last, by name only.
                        lines.extend([check, "made=''; kept=''; new=.$(cat /proc/sys/kernel/random/uuid).new".into(), format!(
                            "undo() {{ rc=$?; if [ -z \"$kept\" ]; then rm -f -- {dst}/*\"$new\"; {undo}; elif [ $rc -ne 0 ]; then left=$(cd {dst} && ls -- *\"$new\" 2>/dev/null | tr '\\n' ' '); \
                             if [ -n \"$left\" ]; then echo \"the Store has the new system, but these files are not in place in {dst}/: $left- they were checked and stay there. Linux starts as before; install again with --adopt before starting MakepadOS\" >&2; \
                             else echo 'the Store and the files on the EFI System Partition are in place: install again with --adopt to finish' >&2; fi; fi; }}"
                        ), "trap undo EXIT".into(), format!("mkdir -p {dst}")]);
                        lines.extend(copies);
                        lines.extend(host_next);
                        lines.extend(["sync".into(), make, stale]);
                        lines.extend(promote);
                        steps.push(format!("Put the copied files in place in {dst}/ and remove what an older install left there"));
                    }
                }
                lines.push("sync".into());
                if !dev_name(esp.disk.trim_start_matches("/dev/")) || !(1..=128).contains(&esp.part) {
                    return Err(format!("unexpected ESP disk {} partition {}", esp.disk, esp.part));
                }
                let num = match pre.installed().first() {
                    Some(e) => {
                        steps.push(format!("Keep boot entry {} ({LABEL} → {LOADER_PATH})", e.id));
                        let ours: Vec<&str> = pre.installed().iter().map(|e| e.id.as_str()).collect();
                        let order = pc_switch::host_first(boot, &ours)?;
                        if let Some(line) = pc_switch::bootorder_line(&boot.order, &order)? {
                            lines.push(line);
                            steps.push(format!("Boot order {}: MakepadOS last", order.join(",")));
                        }
                        efi_num(&e.id)?.to_string()
                    }
                    None => {
                        let num = free_bootnum(boot)?;
                        lines.push(format!("efibootmgr -q --create-only --bootnum {num} --disk {} --part {} --label {LABEL} --loader {}", esp.disk, esp.part, sh_quote(LOADER_PATH)));
                        let order = pc_switch::host_first(boot, &[&num])?;
                        lines.extend(pc_switch::bootorder_line(&boot.order, &order)?);
                        steps.push(format!("efibootmgr: new entry Boot{num} \"{LABEL}\" → {LOADER_PATH} on {} partition {}", esp.disk, esp.part));
                        steps.push(format!("Boot order {}: MakepadOS last, every other entry kept", order.join(",")));
                        num
                    }
                };
                if let Some(g) = grub {
                    lines.extend(pc_switch::grub_install(g));
                    steps.push(format!("Write {}: a \"{LABEL}\" menu entry that starts {LOADER_PATH}, behind every other; rebuild /boot/{}/grub.cfg", pc_switch::GRUB_SCRIPT, g.name));
                }
                match grub {
                    _ if !boot_next => {}
                    Some(g) => {
                        lines.push(pc_switch::forget_next(boot));
                        lines.push(pc_switch::grub_once(g));
                        steps.push(format!("{}: MakepadOS starts once on the next restart", pc_switch::grub_once(g)));
                    }
                    None => {
                        lines.extend(pre.grub.as_ref().filter(|g| g.entry).map(pc_switch::grub_forget));
                        lines.push(pc_switch::start_once(&num, boot)?);
                        steps.push(format!("BootNext {num}: MakepadOS starts once on the next restart"));
                    }
                }
                lines.join("\n")
            }
        };
        Ok(Self { host: pre.host, action: DualAction::Install, script, steps, need, options, partitions, remove_partitions: false, admin: pre.admin })
    }

    /// Removes `\EFI\makepados\` and MakepadOS's own boot entry, and with `remove_partitions` its
    /// Store and Home partitions; nothing else.
    pub fn uninstall(pre: &Preflight, remove_partitions: bool, report: &Path) -> Result<Self, String> {
        if !pre.uefi {
            return Err("Legacy BIOS boot mode: there is no in-place MakepadOS to remove.".into());
        }
        let installed: Vec<String> = pre.installed().iter().map(|e| e.id.clone()).collect();
        let mut steps = vec![];
        let disk = match &pre.disk {
            _ if !remove_partitions => None,
            Ok(disk) => Some(disk),
            Err(e) => return Err(format!("The OS disk was not read ({e}): uninstall with --keep-partitions.")),
        };
        let script = match pre.host {
            PcHost::Windows => {
                let letter = pre.letter.ok_or("No free drive letter to mount the EFI System Partition at.")?;
                let report = plain(report)?;
                let scanned = installed.iter().map(|id| braced_guid(id)).collect::<Result<Vec<_>, _>>()?;
                let body = "\x20   $gone = @()\n\
                    \x20   foreach ($id in @(OurEntries)) { bcdedit /delete $id | Out-Null; if ($LASTEXITCODE -ne 0) { throw \"bcdedit /delete $id failed\" }; $gone += $id }\n\
                    \x20   if (Test-Path -LiteralPath $dst) { Remove-Item -LiteralPath $dst -Recurse -Force }\n";
                steps.push(format!("Mount the EFI System Partition at {letter}: (mountvol {letter}: /S)"));
                steps.push(format!("bcdedit /delete each entry whose path is {LOADER_PATH}{} (never {{bootmgr}} or {{fwbootmgr}})", if scanned.is_empty() { String::new() } else { format!(", {} by the scan", scanned.join(", ")) }));
                steps.push(format!("Remove {letter}:\\EFI\\{ESP_DIR}\\ and everything in it"));
                steps.push(format!("Unmount {letter}: (mountvol {letter}: /D)"));
                let mut body = windows_esp(letter, body);
                if let Some(disk) = disk {
                    body += &pc_partitions::windows_remove(disk)?;
                }
                windows_script(&report, &body, r"removed \EFI\makepados\ and boot entries $($gone -join ', ')", "")
            }
            PcHost::Linux => {
                let esp = pre.linux_esp.as_ref().ok_or("No EFI System Partition (FAT) mounted at /boot/efi, /efi or /boot.")?;
                pre.boot.as_ref().map_err(|e| format!("efibootmgr: {e}"))?;
                let mut lines = linux_begin(esp.mount);
                for id in &installed {
                    let num = efi_num(id)?;
                    lines.push(format!("read_boot; starts_ours {num} || {{ echo 'Boot{num} no longer starts MakepadOS: run the preflight check again' >&2; exit 1; }}"));
                    lines.push(format!("efibootmgr -q --bootnum {num} --delete-bootnum"));
                    steps.push(format!("efibootmgr: delete Boot{id} ({LABEL} → {LOADER_PATH}); no other entry"));
                }
                lines.push(format!("rm -rf -- {}/EFI/{ESP_DIR}", esp.mount));
                steps.push(format!("Remove {}/EFI/{ESP_DIR}/ and everything in it", esp.mount));
                if let Some(g) = pre.grub.as_ref().filter(|g| g.entry) {
                    lines.extend(pc_switch::grub_uninstall(g));
                    steps.push(format!("Remove {} and rebuild GRUB's menu", pc_switch::GRUB_SCRIPT));
                }
                if let Some(disk) = disk {
                    lines.extend(pc_partitions::linux_remove(disk)?);
                }
                lines.join("\n")
            }
        };
        if let Some(disk) = disk {
            for p in pc_partitions::removable(disk) {
                steps.push(format!("Delete {} ({}) and everything in it; its space stays unallocated", p.kind.label(), pc_partitions::gib(p.bytes)));
            }
            if disk.of_kind(PartKind::Shared).next().is_some() {
                steps.push("Keep MKPMODELS: it is an ordinary data partition; delete it in the OS's own disk tool if it is no longer wanted".into());
            }
        }
        Ok(Self { host: pre.host, action: DualAction::Uninstall, script, steps, need: 0, options: InstallOptions::default(), partitions: None, remove_partitions, admin: pre.admin })
    }

    /// The command line that runs the script, after one administrator prompt where one is needed.
    pub fn elevated(&self, report: &Path) -> Result<Vec<String>, String> {
        Ok(elevated_script(self.host, &self.script, self.admin, &plain(&script_path(report))?))
    }

    /// What the button runs, exactly: the launcher and the script.
    pub fn preview(&self) -> String {
        match self.host {
            PcHost::Linux => format!("pkexec /bin/sh -c '<the script below>'\n{}", self.script),
            PcHost::Windows => format!("powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File <the script below>, after one administrator prompt\n{}", self.script),
        }
    }

    /// What the plan changes, applied to a simulated PC.
    pub fn apply(&self, pre: &mut Preflight) {
        if let Some((plan, _)) = &self.partitions {
            pre.disk = Ok(plan.result());
        }
        if let (true, Ok(disk)) = (self.remove_partitions, pre.disk.as_mut()) {
            disk.parts.retain(|p| !matches!(p.kind, PartKind::Store | PartKind::Home));
        }
        let grub = self.options.switcher == Switcher::Grub;
        if let Some(g) = pre.grub.as_mut() {
            g.entry = self.action == DualAction::Install && (g.entry || grub);
        }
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
                if let Ok(order) = pc_switch::host_first(boot, &[&id]) {
                    boot.order = order;
                }
                if self.options.boot_next {
                    boot.next = (!grub).then_some(id);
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

/// Refuses `plan` where the PC is no longer as it was when the plan was made. The new boot order comes
/// from the entries, their order and which of them are active, and what is taken back from the
/// one-time choice and GRUB, so all of those must be the same.
fn unchanged(plan: &DualPlan, fresh: &Preflight, made_from: &Preflight) -> Result<(), String> {
    if fresh.host != made_from.host || fresh.linux_esp != made_from.linux_esp || fresh.letter != made_from.letter {
        return Err("This PC changed since the preflight check: run it again.".into());
    }
    if fresh.boot != made_from.boot || fresh.grub != made_from.grub {
        return Err("The firmware's boot entries, their order, its one-time choice or GRUB changed since the preflight check: run it again.".into());
    }
    let same_disk = matches!((&fresh.disk, &made_from.disk), (Ok(a), Ok(b)) if a.same_layout(b));
    if (plan.action == DualAction::Install || plan.remove_partitions) && !same_disk {
        return Err("This PC's disks changed since the preflight check: run it again.".into());
    }
    Ok(())
}

/// Runs a reviewed plan through one administrator prompt, after probing again: the host and
/// what the plan was made from must not have changed.
pub fn run_live(plan: &DualPlan, made_from: &Preflight, report: &Path) -> Result<String, String> {
    let fresh = probe(false, plan.host)?;
    unchanged(plan, &fresh, made_from)?;
    if let Some((_, seed)) = &plan.partitions {
        seed.inspect()?;
    }
    let ok = match plan.action {
        DualAction::Install => format!("MakepadOS is installed in {}/EFI/{ESP_DIR}/", made_from.linux_esp.as_ref().map_or("", |e| e.mount)),
        DualAction::Uninstall => format!("Removed /EFI/{ESP_DIR}/ and MakepadOS's boot entry"),
    };
    run_elevated(plan.host, &plan.script, plan.admin, report, ok)
}

/// Where the store writer of a Windows script reports, in a folder that only its run makes (`Reports`).
fn seed_report(report: &Path) -> std::path::PathBuf {
    let mut folder = report.as_os_str().to_owned();
    folder.push(".d");
    Path::new(&folder).join("store")
}

/// The files a Windows script and its store writer report into, all made by this run before the
/// administrator prompt: a name that is taken is somebody else's, stops the run, and stays. Dropping
/// this removes them.
struct Reports {
    made: Vec<std::path::PathBuf>,
    folder: Option<std::path::PathBuf>,
    /// Held so that on Windows nobody renames, replaces or deletes either report, which are opened as
    /// an administrator, nor the folder around the store writer's.
    held: Vec<File>,
}

impl Reports {
    fn new(report: &Path) -> Result<Self, String> {
        let why = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 3); // FILE_SHARE_READ | FILE_SHARE_WRITE
        let mut own = Self { made: vec![], folder: None, held: vec![] };
        own.held.push(options.open(report).map_err(|e| why(report, e))?);
        own.made.push(report.into());
        let store = seed_report(report);
        let folder = store.parent().ok_or("the report has no folder")?;
        std::fs::create_dir(folder).map_err(|e| why(folder, e))?;
        own.folder = Some(folder.into());
        own.held.push(options.open(&store).map_err(|e| why(&store, e))?);
        own.made.push(store);
        Ok(own)
    }
}

impl Drop for Reports {
    fn drop(&mut self) {
        self.held.clear();
        for file in &self.made {
            let _ = std::fs::remove_file(file);
        }
        if let Some(folder) = &self.folder {
            let _ = std::fs::remove_dir(folder);
        }
    }
}

/// Runs `script` as an administrator; `ok` is what a Linux script that succeeds has done.
pub(crate) fn run_elevated(host: PcHost, script: &str, admin: bool, report: &Path, ok: String) -> Result<String, String> {
    let file = script_path(report);
    let argv = elevated_script(host, script, admin, &plain(&file)?);
    if host == PcHost::Linux {
        return uefi_boot::run(&argv).map(|_| ok);
    }
    let own = Reports::new(report)?;
    let out = write_script(&file, script).map(|held| {
        let out = uefi_boot::run(&argv);
        drop(held);
        let _ = std::fs::remove_file(&file);
        out
    });
    let text = std::fs::read(report).unwrap_or_default();
    drop(own);
    let out = out?;
    let text = String::from_utf8_lossy(&text);
    let line = text.trim_start_matches('\u{FEFF}').lines().last().unwrap_or_default();
    match (out, line.strip_prefix("ok:"), line.strip_prefix("error:")) {
        (_, _, Some(why)) => Err(why.trim().to_string()),
        (Ok(_), Some(ok), _) => Ok(ok.trim().to_string()),
        (Err(e), _, _) => Err(e),
        (Ok(_), None, _) => Err("the script did not report: was the administrator prompt cancelled?".into()),
    }
}

/// Makes `file`, which must not be there yet, and holds it open so that on Windows nobody changes,
/// replaces or deletes it while the administrator prompt waits. Windows PowerShell reads UTF-8 only
/// behind a byte order mark.
fn write_script(file: &Path, script: &str) -> Result<File, String> {
    let text = format!("\u{FEFF}{script}");
    let why = |e: std::io::Error| format!("{}: {e}", file.display());
    let mut new = File::create_new(file).map_err(why)?;
    let written = std::io::Write::write_all(&mut new, text.as_bytes());
    // PowerShell shares the file for reading only, so the handle that wrote it goes first.
    drop(new);
    let held = written.map_err(why).and_then(|()| {
        let mut held = open_shared_read(file).map_err(why)?;
        let mut now = String::new();
        std::io::Read::read_to_string(&mut held, &mut now).map_err(why)?;
        if now == text { Ok(held) } else { Err(format!("{} was changed by another program", file.display())) }
    });
    if held.is_err() {
        let _ = std::fs::remove_file(file);
    }
    held
}

fn open_shared_read(file: &Path) -> std::io::Result<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 1); // FILE_SHARE_READ
    options.open(file)
}

/// Where a Windows script reports its outcome (UAC starts it in a window of its own). No other run
/// of the installer has the name, and it stays the same in this one: the script that was reviewed
/// names it.
pub fn report_path() -> std::path::PathBuf {
    static PATH: OnceLock<std::path::PathBuf> = OnceLock::new();
    PATH.get_or_init(|| std::env::temp_dir().join(format!("makepados-dualboot-{}-{:x}.report", std::process::id(), nanos()))).clone()
}

/// Where the installed loader finds its payload, as a line for the log.
pub fn loader_note() -> String {
    format!("{LOADER_NAME} reads its payloads from \\EFI\\{ESP_DIR}\\ first")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x86_esp_image::{stage_files, tests::test_payload_dir};

    fn once() -> InstallOptions {
        InstallOptions { boot_next: true, ..InstallOptions::default() }
    }

    fn staged(tag: &str) -> (std::path::PathBuf, StagedFiles) {
        let dir = test_payload_dir(tag);
        let s = stage_files(&dir).unwrap();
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
        // Normal Windows 10/11 reports $env:firmware_type ("UEFI" / "Legacy") rather than WinPE's PEFirmwareType.
        assert!(parse_windows_probe("firmware=UEFI\nsecureboot=0\n").uefi);
        assert!(!parse_windows_probe("firmware=Legacy\nsecureboot=\n").uefi);
        assert!(!parse_windows_probe("firmware=Legacy\nsecureboot=1\n").uefi);
        assert!(parse_windows_probe("firmware=\nsecureboot=1\n").uefi);
        assert!(parse_windows_probe("firmware=\nsecureboot=0\n").uefi);
        assert!(!parse_windows_probe("firmware=\nsecureboot=\n").uefi);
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
        let plan = DualPlan::install(&pre, &s, once(), &report).unwrap();
        let script = &plan.script;
        assert!(script.starts_with("set -eu\nexec 9>/run/makepados-installer.lock\nflock -n 9 || {"), "{script}");
        assert!(script.contains("efibootmgr -q --create-only --bootnum 0002 --disk /dev/nvme0n1 --part 1 --label MakepadOS --loader '\\EFI\\makepados\\BOOTX64.EFI'"), "{script}");
        assert!(script.contains("efibootmgr -q --bootorder 0001,0000,0002\nstart_once 0002 none ''"), "MakepadOS last, every entry kept: {script}");
        assert!(script.contains(&format!("cp -- {} /boot/efi/EFI/makepados/BOOTX64.EFI", sh_quote(&staged_path(&s, "BOOTX64.EFI").unwrap()))));
        assert!(script.contains("rm -f -- /boot/efi/EFI/makepados/makepados.elf /boot/efi/EFI/makepados/makepad-jit /boot/efi/EFI/makepados/store.img.lz4"));
        assert!(script.find("flock -n 9").unwrap() < script.find("mkdir -p").unwrap(), "no other run is at work: {script}");
        for forbidden in ["EFI/BOOT", "EFI/ubuntu", "--delete-bootnum", "rm -rf", "/EFI/Microsoft"] {
            assert!(!script.contains(forbidden), "{forbidden}");
        }
        assert_eq!(plan.elevated(&report).unwrap()[..3], ["pkexec", "/bin/sh", "-c"]);
        assert!(script.contains("for f in makepados.elf.lz4 makepados.elf makepad-jit.lz4") && script.contains("makepados_b.elf; do [ ! -e /boot/efi/$f ]"), "nothing at the ESP's root may start instead: {script}");
        assert!(plan.preview().starts_with("pkexec /bin/sh -c '<the script below>'\nset -eu"));
        plan.apply(&mut pre);
        let boot = pre.boot.as_ref().unwrap();
        assert_eq!((boot.order.clone(), boot.next.as_deref()), (vec!["0001".into(), "0000".into(), "0002".into()], Some("0002")));
        assert_eq!(pre.installed().len(), 1);
        // A second install keeps the entry; Uninstall deletes only it and the folder.
        let again = DualPlan::install(&pre, &s, InstallOptions::default(), &report).unwrap();
        assert!(!again.script.contains("--create-only") && again.steps.iter().any(|st| st.starts_with("Keep boot entry 0002")));
        let un = DualPlan::uninstall(&pre, false, &report).unwrap();
        assert_eq!(un.script, format!("{}\nread_boot; starts_ours 0002 || {{ echo 'Boot0002 no longer starts MakepadOS: run the preflight check again' >&2; exit 1; }}\nefibootmgr -q --bootnum 0002 --delete-bootnum\nrm -rf -- /boot/efi/EFI/makepados", linux_begin("/boot/efi").join("\n")));
        un.apply(&mut pre);
        assert!(pre.installed().is_empty() && pre.boot.as_ref().unwrap().order == ["0001", "0000"] && pre.boot.as_ref().unwrap().next.is_none());
        // An entry labelled MakepadOS that starts \EFI\BOOT is not this install's: never deleted.
        let mut usb = simulated(PcHost::Linux);
        usb.boot = uefi_boot::parse_efibootmgr("BootOrder: 0001\nBoot0001* ubuntu\tHD()/File(\\EFI\\ubuntu\\shimx64.efi)\nBoot0003* MakepadOS\tHD()/File(\\EFI\\BOOT\\BOOTX64.EFI)\n");
        assert!(!DualPlan::uninstall(&usb, false, &report).unwrap().script.contains("delete-bootnum"));
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(&s.dir).unwrap();
    }

    #[test]
    fn windows_install_and_uninstall_scripts_use_mountvol_bcdedit_and_verified_copies() {
        let (dir, s) = staged("dual-win");
        let report = Path::new(r"C:\Temp\it's.txt");
        let mut pre = simulated(PcHost::Windows);
        let plan = DualPlan::install(&pre, &s, once(), report).unwrap();
        let script = &plan.script;
        for want in [
            "mountvol S: /S",
            "$dst = 'S:\\EFI\\makepados'",
            "bcdedit /copy '{bootmgr}' /d 'MakepadOS'",
            "bcdedit /set $id path '\\EFI\\makepados\\BOOTX64.EFI'",
            "bcdedit /set '{fwbootmgr}' displayorder $o /addlast",
            "bcdedit /set '{fwbootmgr}' bootsequence $id",
            "mountvol S: /D | Out-Null",
            "$report = [IO.File]::Open('C:\\Temp\\it''s.txt', 'Open', 'Write', 'ReadWrite')",
            "GetAttributes('C:\\Temp\\it''s.txt') -band [IO.FileAttributes]::ReparsePoint",
            "Report \"ok:",
            "if (Test-Path -LiteralPath \"S:\\$name\") { throw",
            "\"$(Get-Content -LiteralPath $marker -TotalCount 1)\".Trim()",
            "bcdedit /enum $what 2>$null",
            "if ($ours -notcontains $id) { $id = $ours[0] }",
        ] {
            assert!(script.contains(want), "{want}\n{script}");
        }
        assert!(script.contains(&format!("-Destination 'S:\\EFI\\makepados\\BOOTX64.EFI' -Force\n    if ((Get-FileHash -Algorithm SHA256 -LiteralPath 'S:\\EFI\\makepados\\BOOTX64.EFI').Hash -ne '{}')", s.files[0].sha256.to_ascii_uppercase())));
        for forbidden in ["\\EFI\\Microsoft", "\\EFI\\BOOT", "/delete ", "bcdedit /set {bootmgr}", "bcdedit /set '{bootmgr}'"] {
            assert!(!script.contains(forbidden), "{forbidden}");
        }
        let find = |t: &str| script.find(t).unwrap_or_else(|| panic!("{t}\n{script}"));
        assert!(find("[IO.File]::Open(") < find("mountvol S: /S") && script.matches("it''s.txt").count() == 2, "the report is opened once, before anything changes: {script}");
        let order = ["$null = @(FwList 'displayorder') + @(OurEntries)", "New-Item -ItemType Directory", "displayorder $o /addlast", "Ours $_ }).Count", "Remove-Item -LiteralPath (Join-Path $dst", "Copy-Item"];
        assert!(order.windows(2).all(|w| find(w[0]) < find(w[1])), "the boot order is read before anything is written, and right before anything is replaced: {script}");
        assert!(script.rfind("displayorder $o /addlast").unwrap() < script.find("Set-Content -LiteralPath $marker").unwrap(), "the marker names a finished entry");
        let launcher = plan.elevated(report).unwrap();
        assert!(launcher[4].starts_with("$p = Start-Process -Verb RunAs -Wait -PassThru") && !launcher[4].contains("mountvol"));
        assert!(launcher[4].contains("-ExecutionPolicy Bypass -File C:\\Temp\\it''s.") && launcher[4].contains(".ps1'") && plan.elevated(report).unwrap() != launcher && launcher[4].len() < 1000, "far below ShellExecute's 2048 characters: {}", launcher[4]);
        assert_eq!(ps_quote("a'b\u{2019}\u{201B}"), "'a''b\u{2019}\u{2019}\u{201B}\u{201B}'", "every quote PowerShell takes as one");
        // A script is written once, readable to Windows PowerShell, and never over another file.
        let file = dir.join("s.ps1");
        let held = write_script(&file, "x \u{e9}").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), "\u{FEFF}x \u{e9}".as_bytes());
        assert!(write_script(&file, "y").is_err() && file.exists(), "a file of somebody else's stays");
        assert_eq!(File::options().write(true).open(&file).is_err(), cfg!(windows), "nobody changes it while it waits");
        drop(held);
        plan.apply(&mut pre);
        assert_eq!(pre.installed()[0].id, "{6d0c8a2e-1f3b-4c5d-9e7f-0a1b2c3d4e5f}");
        let un = DualPlan::uninstall(&pre, false, report).unwrap();
        assert!(un.script.contains("foreach ($id in @(OurEntries)) { bcdedit /delete $id"), "{}", un.script);
        assert!(un.script.contains("$fixed = @('{9dea862c-5cdd-4e70-acc1-f32b344d4795}'"), "Windows Boot Manager can never be Ours");
        // A scanned entry that claims a fixed identifier is refused outright.
        if let Ok(b) = pre.boot.as_mut() {
            b.entries.push(BootEntry { id: "{9dea862c-5cdd-4e70-acc1-f32b344d4795}".into(), label: "MakepadOS".into(), active: true, path: LOADER_PATH.into() });
        }
        assert!(DualPlan::uninstall(&pre, false, report).unwrap_err().contains("not a MakepadOS boot entry"));
        assert!(braced_guid("{x & calc}").is_err() && braced_guid("{bootmgr}").is_err());
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(&s.dir).unwrap();
    }

    fn with_store() -> InstallOptions {
        InstallOptions { partitions: Some(PartRequest { store_gb: 64, home_gb: Some(512), shared_home: false, adopt: false }), ..once() }
    }

    #[test]
    fn a_store_partition_keeps_the_esp_almost_empty_and_the_script_runnable() {
        let (dir, s) = staged("dual-store");
        let report = report_path();
        let mut pre = simulated(PcHost::Windows);
        pre.esp_free = Some(1 << 20);
        assert!(DualPlan::install(&pre, &s, InstallOptions::default(), &report).is_err(), "everything on the ESP does not fit");
        let plan = DualPlan::install(&pre, &s, with_store(), &report).unwrap();
        assert!(plan.need < 512 << 10, "{}", plan.need);
        let at = |t: &str| plan.script.find(t).unwrap_or_else(|| panic!("{t}\n{}", plan.script));
        let order = ["makepados-installer.lock\", [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None, 1, [IO.FileOptions]::DeleteOnClose)", "mountvol S: /S", "changed since the check: $now", "at its root", "BOOTX64.EFI' + $new) -Force", "BOOTX64.EFI' + $new)).Hash", "displayorder $o /addlast", "Ours $_ }).Count", "Resize-Partition", "--makepados-store-seed", "-contains $w.ExitCode) { $kept = $true }", "cannot be removed", "Move-Item", "bcdedit /copy"];
        assert!(order.windows(2).all(|w| at(w[0]) < at(w[1])), "checked copies, Windows first, then the Store, then the names, the boot entry last: {}", plan.script);
        assert!(plan.script.rfind("displayorder $o /addlast").unwrap() > at("bcdedit /copy"), "and again with the new entry");
        for stale in ["makepad-jit.lz4", "store.img"] {
            assert!(plan.script.contains(&format!("(Join-Path $dst '{stale}') -Force")), "an older {stale} on the ESP would win over the Store's");
        }
        assert!(at("$null = @(FwList 'displayorder') + @(OurEntries)") < at("Resize-Partition"), "boot entries that cannot be read stop it before the disk changes");
        assert!(at("if (-not $kept) { $left | Remove-Item") < at("install again with --adopt before starting MakepadOS"), "checked files stay once the Store is written: {}", plan.script);
        // Only this run's own copies go after a failure: an earlier run's may be the kernel its Store needs.
        assert!(at("$new = '.' + [guid]::NewGuid()") < at("} finally {") && at("-Filter \"*$new\"") < at("if (-not $kept) { $left") && plan.script.matches("'*.new' -File").count() == 1, "{}", plan.script);
        assert!(at("Move-Item") < at("-Filter '*.new' -File -ErrorAction SilentlyContinue | Remove-Item") && at("-Filter '*.new' -File -ErrorAction SilentlyContinue | Remove-Item") < at("} finally {"), "those go once the new files are in place: {}", plan.script);
        assert!(at("} catch {") < at("| Remove-Partition"), "only a failed run removes a partition, its own unfinished one");
        pre.admin = true;
        let direct = DualPlan::install(&pre, &s, with_store(), &report).unwrap().elevated(&report).unwrap();
        assert_eq!(direct[5], "-File", "no prompt for an administrator");

        // Uninstall takes the partitions only when it is asked to.
        plan.apply(&mut pre);
        // An install that says nothing about a Store there already is not one into it.
        pre.esp_free = Some(200 << 20);
        let beside = |pre: &Preflight| DualPlan::install(pre, &s, InstallOptions::default(), &report).unwrap_err();
        assert!(beside(&pre).contains("--adopt"));
        let mut other = simulated(PcHost::Windows);
        other.disk.as_mut().unwrap().elsewhere = 1;
        assert!(beside(&other).contains("--adopt"));
        other.disk = Err("busy".into());
        assert!(beside(&other).contains("cannot be ruled out"));
        let no_image = StagedFiles { files: s.files.iter().filter(|f| !f.name.starts_with("store.img")).cloned().collect(), ..s.clone() };
        assert!(DualPlan::install(&other, &no_image, InstallOptions::default(), &report).unwrap_err().contains("cannot be ruled out"), "whatever the payload has");
        assert_eq!(pc_partitions::removable(pre.disk.as_ref().unwrap()).len(), 2);
        assert!(!DualPlan::uninstall(&pre, false, &report).unwrap().script.contains("Remove-Partition"));
        let un = DualPlan::uninstall(&pre, true, &report).unwrap();
        assert_eq!(un.script.matches("Remove-Partition").count(), 2);
        un.apply(&mut pre);
        assert!(pc_partitions::removable(pre.disk.as_ref().unwrap()).is_empty() && pre.installed().is_empty());

        // Linux, with GRUB.
        let mut pre = simulated(PcHost::Linux);
        let plan = DualPlan::install(&pre, &s, InstallOptions { switcher: Switcher::Grub, ..with_store() }, &report).unwrap();
        let at = |t: &str| plan.script.find(t).unwrap_or_else(|| panic!("{t}\n{}", plan.script));
        let order = ["trap undo EXIT", "mkdir -p", "BOOTX64.EFI\"$new\"\n", "sfdisk --no-reread --append", "--makepados-store-seed", "kept=1;; esac; [ $rc -eq 0 ] || exit 1\nrm -f --", "mv -f -- "];
        assert!(order.windows(2).all(|w| at(w[0]) < at(w[1])), "{}", plan.script);
        assert!(plan.script.contains("if [ -z \"$kept\" ]; then rm -f -- /boot/efi/EFI/makepados/*\"$new\"; [ -z \"$made\" ]"), "{}", plan.script);
        assert!(at("new=.$(cat /proc/sys/kernel/random/uuid).new") < at("trap undo EXIT") && at("mv -f -- ") < at("makepados/*.new || true") && plan.script.matches("*.new").count() == 1, "an earlier run's copies go only once the new files are in place: {}", plan.script);
        assert!(at("efibootmgr -q --bootorder 0001,0000,0002") < at("41_makepados") && at("grub-mkconfig") < at("grub-reboot MakepadOS"));
        plan.apply(&mut pre);
        assert!(pre.grub.as_ref().unwrap().entry && pre.boot.as_ref().unwrap().next.is_none());
        assert!(DualPlan::uninstall(&pre, false, &report).unwrap().script.contains("rm -f -- /etc/grub.d/41_makepados"));
        // Whatever starts MakepadOS next is taken back before its Store changes.
        let boot = pre.boot.as_mut().unwrap();
        (boot.order, boot.next) = (vec!["0002".into(), "0001".into()], Some("0002".into()));
        let adopt = |switcher| InstallOptions { partitions: Some(PartRequest { adopt: true, ..with_store().partitions.unwrap() }), switcher, boot_next: true };
        let script = DualPlan::install(&pre, &s, adopt(Switcher::Grub), &report).unwrap().script;
        let at = |t: &str| script.find(t).unwrap_or_else(|| panic!("{t}\n{script}"));
        let order = ["BOOTX64.EFI\"$new\"\n", "efibootmgr -q --bootorder 0001,0002", "\nforget_next\n", "unset next_entry", "--makepados-store-seed", "mv -f -- "];
        assert!(order.windows(2).all(|w| at(w[0]) < at(w[1])), "{script}");
        assert!(at("\nforget_next 0002 ") < at("grub-reboot MakepadOS"), "GRUB is asked only with no other choice pending: {script}");
        assert!(script.rfind("--bootorder 0001,0002").unwrap() > at("mv -f -- "), "set again at the end");
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(&s.dir).unwrap();
    }

    #[test]
    fn a_run_removes_no_report_but_its_own() {
        let dir = crate::x86_esp_image::scratch_dir("dual-report").unwrap();
        let (report, folder) = (dir.join("r.report"), dir.join("r.report.d"));
        let run = || run_elevated(PcHost::Windows, "exit 0", true, &report, String::new()).unwrap_err();
        for taken in [&report, &folder] {
            std::fs::write(taken, b"somebody else's").unwrap();
            run();
            assert_eq!(std::fs::read(taken).unwrap(), b"somebody else's");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "nothing is left beside it");
            std::fs::remove_file(taken).unwrap();
        }
        // A folder of that name is not this run's either, nor is what lies in it.
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(seed_report(&report), b"somebody else's").unwrap();
        run();
        assert_eq!(std::fs::read(seed_report(&report)).unwrap(), b"somebody else's");
        assert!(!report.exists());
        std::fs::remove_dir_all(&folder).unwrap();
        // The store writer's report is there, empty and this run's own, before the prompt.
        let own = Reports::new(&report).unwrap();
        assert_eq!(std::fs::metadata(seed_report(&report)).unwrap().len(), 0);
        assert_eq!(File::create_new(seed_report(&report)).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(pc_store_seed::helper_main(&["installer", pc_store_seed::HELPER_ARG, "--report", seed_report(&report).to_str().unwrap()].map(String::from)), Some(1));
        assert!(std::fs::read_to_string(seed_report(&report)).unwrap().starts_with("error: "), "which the store writer takes while it is held");
        for held in [seed_report(&report), report.clone()] {
            assert_eq!(std::fs::remove_file(&held).is_err(), cfg!(windows), "nobody puts another in its place");
        }
        drop(own);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        run();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "and all of its own go");
        assert_eq!(report_path(), report_path(), "the script that was reviewed is the one that runs");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_entry_is_ours_by_its_whole_path() {
        let ours = |path: &str| is_dualboot_entry(&BootEntry { id: "0002".into(), label: LABEL.into(), active: true, path: path.into() });
        for yes in [LOADER_PATH.to_string(), format!("HD(1,GPT,x)/File({LOADER_PATH})"), format!("HD(1,GPT,x)/{LOADER_PATH}"), LOADER_PATH.to_ascii_lowercase()] {
            assert!(ours(&yes), "{yes}");
        }
        // FAT names may hold blanks and brackets, so only the end of the path ends it.
        for no in [
            format!("{LOADER_PATH}.old"), format!("{LOADER_PATH} backup.efi"), format!("{LOADER_PATH})"), format!(r"\EFI\old{LOADER_PATH}"), r"\EFI\BOOT\BOOTX64.EFI".into(),
            format!("HD(1,GPT,x)/File({LOADER_PATH}.old)"), format!("HD(1,GPT,x)/File({LOADER_PATH} backup.efi)"), format!("HD(1,GPT,x)/File({LOADER_PATH}) backup.efi)"),
            format!("HD(1,GPT,x)/File({LOADER_PATH}"), format!(r"HD(1,GPT,x)/File(\EFI\old{LOADER_PATH})"), format!("HD(1,GPT,x)/{LOADER_PATH} backup.efi"),
        ] {
            assert!(!ours(&no), "{no}");
        }
    }

    #[test]
    fn probes_read_the_disk_layout() {
        let text = "firmware=2\nadmin=True\ndisk=0|2199023255552|512|GPT|NVMe\nos=C|227540992|1610612736000|536870912000\nbitlocker=FullyDecrypted\nunread=\n\
                    part=4|2197949513728|943718400|{de94bba4-06d1-4d40-a16a-bfd50179d6ac}|\npart=1|1048576|209715200|{c12a7328-f81f-11d2-ba4b-00a0c93ec93b}|\n\
                    part=3|227540992|2197721972736|{ebd0a0a2-b9e5-4433-87c0-68b6b72699c7}|Win|dows\nelsewhere=0\n";
        let p = parse_windows_probe(text);
        let d = p.disk.unwrap();
        assert!(p.admin && d.gpt && d.letter == Some('C') && d.bitlocker == BitLocker::Off);
        assert_eq!(d.parts.iter().map(|p| p.number).collect::<Vec<_>>(), [1, 3, 4], "by offset");
        assert_eq!((d.parts[2].kind, d.shrinkable), (PartKind::Recovery, Some(2_197_721_972_736 - 536_870_912_000)));
        let user = parse_windows_probe(&text.replace("|536870912000", "|").replace("FullyDecrypted", "").replace("True", "False"));
        let d = user.disk.unwrap();
        assert_eq!((user.admin, d.shrinkable, d.bitlocker), (false, None, BitLocker::Unknown));
        let busy = parse_windows_probe(&text.replace("FullyDecrypted", "EncryptionInProgress")).disk.unwrap();
        assert_eq!(busy.bitlocker, BitLocker::Active("EncryptionInProgress".into()));
        assert!(parse_windows_probe("firmware=2\n").disk.is_err());
        assert_eq!((d.bus.as_str(), parse_windows_probe(&text.replace("|NVMe", "|RAID")).disk.unwrap().bus.as_str()), (NVME, "RAID"));
        assert_eq!(linux_bus("nvme0n1", "../../devices/pci0000:00/0000:00:1d.0/nvme/nvme0/nvme0n1", "nvme"), NVME);
        assert_eq!(linux_bus("nvme0n1", "../../devices/pci0000:00/0000:00:0e.0/pci10000:e0/10000:e0:06.0/nvme/nvme0/nvme0n1", "nvme"), "NVMe behind VMD");
        assert_eq!((linux_bus("sda", "", "sata"), linux_bus("sda", "", "")), ("SATA".into(), "unknown".into()));

        let bad = parse_windows_probe(&text.replace("unread=", "unread=disk 1 partition 2, Get-Partition failed"));
        assert_eq!(bad.disk.as_ref().unwrap().unread, ["disk 1 partition 2", "Get-Partition failed"]);
        assert!(parse_windows_probe(&text.replace("unread=\n", "")).disk.is_err(), "no answer is not a good one");

        let listing = WINDOWS_PROBE.find("$all = @(Get-Partition -ErrorVariable bad)").unwrap();
        assert!(WINDOWS_PROBE.matches("Get-Partition -").count() == 1 && listing < WINDOWS_PROBE.find("$all |").unwrap() && WINDOWS_PROBE.contains("if ($bad -or -not $all)"), "one listing answers everything, and it is checked");

        let sysfs = vec![("sda2".to_string(), Some((1_050_624, 1_048_576_000, 2))), ("sda1".to_string(), Some((2048, 1_048_576, 1)))];
        let other = ("sdb".to_string(), vec![("sdb1".to_string(), Some((2048, 1_048_576, 1)))]);
        let disks = |sda: &[SysfsPart]| [("sda".to_string(), sda.to_vec()), other.clone()];
        let line = |name: &str, parent: &str, kind: &str, guid: &str| format!("NAME=\"{name}\" PKNAME=\"{parent}\" TYPE=\"{kind}\" PARTTYPE=\"{guid}\" LABEL=\"\"\n");
        let (esp, basic) = ("c12a7328-f81f-11d2-ba4b-00a0c93ec93b", pc_partitions::BASIC_TYPE);
        let lsblk = [line("sda", "", "disk", ""), line("sda1", "sda", "part", esp), line("sda2", "sda", "part", basic), line("root", "sda2", "crypt", ""), line("sdb1", "sdb", "part", STORE_TYPE)].concat();
        let d = parse_linux_disk("sda", 1 << 40, 512, "SATA", true, &disks(&sysfs), &lsblk, Some("sda2"));
        assert_eq!((d.id.as_str(), d.elsewhere, d.os, d.parts[0].kind), ("/dev/sda", 1, Some(1_050_624 * 512), PartKind::Esp));
        assert!(d.unread.is_empty(), "a disk or a mapped volume has no partition type: {d:?}");
        // A partition that one source lacks, or whose place or type does not read, may be a Store:
        // no install goes ahead, whatever it asks for.
        let (dir, s) = staged("dual-unread");
        let refused = |disks: &[(String, Vec<SysfsPart>)], lsblk: &str, want: &[&str]| {
            let mut pre = simulated(PcHost::Linux);
            let disk = pre.disk.as_mut().unwrap();
            disk.unread = parse_linux_disk("sda", 1 << 40, 512, "SATA", true, disks, lsblk, None).unread;
            assert_eq!(disk.unread, want);
            for options in [InstallOptions::default(), with_store()] {
                assert!(DualPlan::install(&pre, &s, options, &report_path()).unwrap_err().contains(&format!("could be read ({})", want.join(", "))));
            }
        };
        refused(&disks(&sysfs[1..]), &lsblk, &["sda2"]);
        refused(&disks(&[("sda2".into(), None), sysfs[1].clone()]), &lsblk, &["sda2"]);
        refused(&disks(&sysfs), &lsblk.replace(&line("sda2", "sda", "part", basic), ""), &["sda2"]);
        refused(&disks(&sysfs), &lsblk.replace(basic, ""), &["sda2"]);
        refused(&disks(&sysfs), &lsblk.replace(STORE_TYPE, ""), &["sdb1"]);
        // Another disk's partition that only sysfs has, or that does not read there.
        refused(&disks(&sysfs), &lsblk.replace(&line("sdb1", "sdb", "part", STORE_TYPE), ""), &["sdb1"]);
        refused(&[disks(&sysfs)[0].clone(), ("sdb".into(), vec![("sdb1".into(), None)])], &lsblk, &["sdb1"]);
        refused(&disks(&sysfs), &lsblk.replace(&format!(" PARTTYPE=\"{STORE_TYPE}\""), ""), &["sdb1"]);
        // Every disk is looked at, and only its partitions count.
        let root = dir.join("block");
        for (part, files) in [("sda/sda1", &["start", "size", "partition"][..]), ("sda/queue", &[]), ("sdb/sdb1", &["start"]), ("mmcblk0/mmcblk0boot0", &["size"]), ("mmcblk0boot0", &["size"]), ("cciss!c0d0/cciss!c0d0p1", &["start", "size", "partition"])] {
            std::fs::create_dir_all(root.join(part)).unwrap();
            files.iter().for_each(|f| std::fs::write(root.join(part).join(f), "7\n").unwrap());
        }
        let mut found = sysfs_disks(&root).unwrap();
        found.sort();
        let at = Some((7, 7, 7));
        assert_eq!(found, [("cciss/c0d0".into(), vec![("cciss/c0d0p1".into(), at)]), ("mmcblk0".into(), vec![]), ("mmcblk0boot0".into(), vec![]), ("sda".into(), vec![("sda1".into(), at)]), ("sdb".into(), vec![("sdb1".into(), None)])]);
        assert!(sysfs_disks(&dir.join("none")).is_err());
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(&s.dir).unwrap();
    }

    #[test]
    fn a_boot_state_that_changed_since_the_check_stops_the_run() {
        let (dir, s) = staged("dual-changed");
        let pre = simulated(PcHost::Linux);
        let plan = DualPlan::install(&pre, &s, with_store(), &report_path()).unwrap();
        assert_eq!(unchanged(&plan, &pre, &pre), Ok(()));
        let stops = |change: &dyn Fn(&mut Preflight), want: &str| {
            let mut fresh = pre.clone();
            change(&mut fresh);
            assert!(unchanged(&plan, &fresh, &pre).unwrap_err().contains(want), "{want}");
        };
        // With the host's entry off and the order the same, MakepadOS would be what starts.
        stops(&|p| p.boot.as_mut().unwrap().entries.iter_mut().find(|e| e.id == "0001").unwrap().active = false, "boot entries");
        stops(&|p| p.boot.as_mut().unwrap().order.reverse(), "boot entries");
        stops(&|p| p.boot.as_mut().unwrap().next = Some("0000".into()), "boot entries");
        stops(&|p| p.boot = Err("busy".into()), "boot entries");
        stops(&|p| p.grub = None, "GRUB");
        stops(&|p| p.grub.as_mut().unwrap().entry = true, "GRUB");
        stops(&|p| p.grub.as_mut().unwrap().one_shot = false, "GRUB");
        stops(&|p| p.disk = Err("busy".into()), "disks changed");
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(&s.dir).unwrap();
    }
}
