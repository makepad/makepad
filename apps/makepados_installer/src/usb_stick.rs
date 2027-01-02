//! Removable USB sticks: finding them, and writing a disk image to one with a read-back check.
//!
//! Only a removable USB disk is ever listed, and every other disk is refused with the reason:
//! - Windows: removable media on `BusType` USB, neither the boot nor the system disk, and no
//!   partition holding the system drive (`C:`);
//! - macOS: `diskutil list external physical`, then `diskutil info` per whole disk: not
//!   internal, on USB, physical, and neither the running macOS's container nor its physical
//!   store;
//! - Linux: `/sys/block/sd*` with `removable` 1 on a USB path, no device-mapper, RAID or swap
//!   on it, and mounted (if at all) only under `/media`, `/run/media` or `/mnt`.
//!
//! A write is one elevated run of this installer's own binary in helper mode
//! (`--makepados-usb-write`), started by `pkexec`, the macOS administrator prompt or UAC. The
//! helper scans again and refuses a drive that changed, unmounts it (Linux, macOS) or clears
//! its partitions (Windows, so no volume holds a lock), writes the image with its first MiB
//! (the partition tables) last, flushes, reads the written span back and compares SHA-256.
//! Dry Run lists one simulated 16 GiB stick, `sim-usb://MAKEDISK1`, and runs the same write
//! and read-back into a scratch file, so the whole flow is testable without a drive.
//!
//! Only validated device names (`sdX`, `diskN`, a drive number) and quoted paths reach a
//! command line.

#![forbid(unsafe_code)]

use crate::x86_esp_image::{mib, scratch_dir, MIB, SECTOR};
use dho900_pkg::hex;
use makepad_os_apple_installer::{parse_plist, Plist};
use makepad_os_core::ota::Sha256;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const SIM_DEVICE: &str = "sim-usb://MAKEDISK1";
pub const SIM_BYTES: u64 = 16 << 30;
/// The installer's helper mode: the elevated write.
pub const HELPER_ARG: &str = "--makepados-usb-write";
const CHUNK: usize = 1 << 20;
/// Mount points a stick may have, which the write unmounts first. Anything else is the
/// system's or the person's own and is refused.
const REMOVABLE_MOUNTS: [&str; 3] = ["/media/", "/run/media/", "/mnt/"];

/// The desktop the installer runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostOs {
    Windows,
    MacOs,
    Linux,
}

impl HostOs {
    pub fn this() -> Option<Self> {
        if cfg!(target_os = "windows") {
            Some(Self::Windows)
        } else if cfg!(target_os = "macos") {
            Some(Self::MacOs)
        } else if cfg!(target_os = "linux") {
            Some(Self::Linux)
        } else {
            None
        }
    }
}

/// Where a stick is, by a name that was checked character by character.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriveAddr {
    /// `sdb`: written as `/dev/sdb`.
    Linux(String),
    /// `disk4`: written as `/dev/rdisk4`.
    Mac(String),
    /// Physical drive 2: written as `\\.\PhysicalDrive2`.
    Windows(u32),
    /// Dry Run's stick, backed by a scratch file.
    Sim,
}

fn linux_disk_name(s: &str) -> bool {
    s.len() >= 3 && s.len() <= 5 && s.starts_with("sd") && s[2..].bytes().all(|b| b.is_ascii_lowercase())
}

fn mac_disk_name(s: &str) -> bool {
    s.strip_prefix("disk").is_some_and(|n| !n.is_empty() && n.len() <= 3 && n.bytes().all(|b| b.is_ascii_digit()))
}

impl DriveAddr {
    /// The device a write opens.
    pub fn device(&self) -> String {
        match self {
            Self::Linux(n) => format!("/dev/{n}"),
            Self::Mac(n) => format!("/dev/r{n}"),
            Self::Windows(n) => format!(r"\\.\PhysicalDrive{n}"),
            Self::Sim => SIM_DEVICE.into(),
        }
    }

    /// The inverse of `device`, for the helper's command line: anything else is refused.
    pub fn parse(device: &str) -> Result<Self, String> {
        let addr = if let Some(n) = device.strip_prefix("/dev/r").filter(|n| mac_disk_name(n)) {
            Self::Mac(n.into())
        } else if let Some(n) = device.strip_prefix("/dev/").filter(|n| linux_disk_name(n)) {
            Self::Linux(n.into())
        } else if let Some(n) = device.strip_prefix(r"\\.\PhysicalDrive").filter(|n| !n.is_empty() && n.len() <= 3 && n.bytes().all(|b| b.is_ascii_digit())) {
            Self::Windows(n.parse().map_err(|_| format!("{device}: not a drive number"))?)
        } else if device == SIM_DEVICE {
            Self::Sim
        } else {
            return Err(format!("{device:?} is not a whole USB disk this installer writes (/dev/sdX, /dev/rdiskN or \\\\.\\PhysicalDriveN)"));
        };
        Ok(addr)
    }
}

/// A removable USB disk that may be written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbDrive {
    pub addr: DriveAddr,
    pub model: String,
    pub bytes: u64,
    /// What a write unmounts first: partitions (`/dev/sdb1`) or drive letters (`E:`).
    pub mounted: Vec<String>,
    /// Media change counter or serial, when the platform exposes one.
    media_id: String,
}

impl UsbDrive {
    pub fn simulated() -> Self {
        Self { addr: DriveAddr::Sim, model: "Simulated USB stick".into(), bytes: SIM_BYTES, mounted: vec![], media_id: String::new() }
    }

    fn identity(&self) -> String {
        let mut sha = Sha256::new();
        sha.update(self.model.as_bytes());
        sha.update(&[0]);
        sha.update(self.media_id.as_bytes());
        hex(&sha.finalize())
    }

    /// `14.9 GiB`
    pub fn size(&self) -> String {
        format!("{:.1} GiB", self.bytes as f64 / (1u64 << 30) as f64)
    }

    /// `SanDisk Ultra · 14.9 GiB · /dev/sdb`
    pub fn label(&self) -> String {
        let mut label = format!("{} · {} · {}", self.model, self.size(), self.addr.device());
        if !self.mounted.is_empty() {
            label += &format!(" (mounted: {})", self.mounted.join(", "));
        }
        label
    }
}

/// What a scan found: the sticks that may be written, and every other disk with why not.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsbScan {
    pub drives: Vec<UsbDrive>,
    pub refused: Vec<String>,
}

impl UsbScan {
    fn judge(&mut self, r: Result<UsbDrive, String>) {
        match r {
            Ok(d) => self.drives.push(d),
            Err(why) => self.refused.push(why),
        }
    }

    pub fn summary(&self) -> String {
        let found = match self.drives.len() {
            0 => "No removable USB stick found".to_string(),
            1 => "1 removable USB stick".to_string(),
            n => format!("{n} removable USB sticks"),
        };
        match self.refused.len() {
            0 => found,
            n => format!("{found} · {n} other disk{} refused (internal, system or not USB)", if n == 1 { "" } else { "s" }),
        }
    }
}

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program).args(args).stdin(Stdio::null()).output().map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { format!("{program} exited with {}", out.status) } else { format!("{program}: {err}") })
    }
}

// ---- Linux ----------------------------------------------------------------------------------

/// One disk under `/sys/block`, as read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinuxDisk {
    pub name: String,
    pub removable: bool,
    /// Where `/sys/block/<name>` points (`../devices/…/usb2/…/block/sdb`).
    pub sys_path: String,
    pub sectors: u64,
    pub model: String,
    pub partitions: Vec<String>,
    /// Something is stacked on it: device-mapper, RAID, encryption.
    pub held: bool,
}

/// `(source, mount point)` of every mount in `/proc/self/mountinfo`.
pub fn parse_mountinfo(text: &str) -> Vec<(String, String)> {
    let unescape = |s: &str| s.replace("\\040", " ").replace("\\011", "\t").replace("\\134", "\\");
    text.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let point = left.split(' ').nth(4)?;
            let source = right.split(' ').nth(1)?;
            Some((unescape(source), unescape(point)))
        })
        .collect()
}

/// Whether `source` is the disk `/dev/<name>` or one of its partitions.
fn on_disk(source: &str, name: &str) -> bool {
    source.strip_prefix("/dev/").and_then(|s| s.strip_prefix(name)).is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_digit()))
}

pub fn judge_linux(disk: &LinuxDisk, mounts: &[(String, String)], swaps: &str) -> Result<UsbDrive, String> {
    let name = &disk.name;
    if !linux_disk_name(name) {
        return Err(format!("{name}: not a SCSI/USB disk name"));
    }
    if !disk.removable {
        return Err(format!("/dev/{name}: not removable (an internal or fixed disk)"));
    }
    if !disk.sys_path.split('/').any(|seg| seg.starts_with("usb")) {
        return Err(format!("/dev/{name}: not on a USB bus"));
    }
    if disk.sectors == 0 {
        return Err(format!("/dev/{name}: no medium"));
    }
    if disk.held {
        return Err(format!("/dev/{name}: in use by device-mapper, RAID or encryption"));
    }
    if swaps.lines().skip(1).filter_map(|l| l.split_whitespace().next()).any(|s| on_disk(s, name)) {
        return Err(format!("/dev/{name}: in use as swap"));
    }
    let mut mounted = Vec::new();
    for (source, point) in mounts.iter().filter(|(s, _)| on_disk(s, name)) {
        if !REMOVABLE_MOUNTS.iter().any(|m| point.starts_with(m)) {
            return Err(format!("/dev/{name}: {source} is mounted at {point} (a system mount; never written)"));
        }
        if !mounted.contains(source) {
            mounted.push(source.clone());
        }
    }
    Ok(UsbDrive { addr: DriveAddr::Linux(name.clone()), model: disk.model.clone(), bytes: disk.sectors * SECTOR, mounted, media_id: String::new() })
}

fn read_trim(path: &Path) -> String {
    std::fs::read_to_string(path).map(|s| s.trim().to_string()).unwrap_or_default()
}

/// Every `sd*` disk under `<sys>/block`.
pub fn linux_disks(sys: &Path) -> Vec<LinuxDisk> {
    let Ok(list) = std::fs::read_dir(sys.join("block")) else { return vec![] };
    let mut disks: Vec<LinuxDisk> = list
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with("sd") {
                return None;
            }
            let dir = e.path();
            let held_in = |d: &Path| std::fs::read_dir(d.join("holders")).is_ok_and(|mut h| h.next().is_some());
            let partitions: Vec<String> = std::fs::read_dir(&dir)
                .map(|l| l.flatten().map(|p| p.file_name().to_string_lossy().into_owned()).filter(|p| dir.join(p).join("partition").exists()).collect())
                .unwrap_or_default();
            let held = held_in(&dir) || partitions.iter().any(|p| held_in(&dir.join(p)));
            let vendor = read_trim(&dir.join("device/vendor"));
            let model = read_trim(&dir.join("device/model"));
            Some(LinuxDisk {
                removable: read_trim(&dir.join("removable")) == "1",
                sys_path: std::fs::read_link(&dir).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
                sectors: read_trim(&dir.join("size")).parse().unwrap_or(0),
                model: [vendor, model].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" "),
                partitions,
                held,
                name,
            })
        })
        .collect();
    disks.sort_by(|a, b| a.name.cmp(&b.name));
    disks
}

fn linux_mounts() -> Result<Vec<(String, String)>, String> {
    let mounts = parse_mountinfo(&std::fs::read_to_string("/proc/self/mountinfo").map_err(|e| format!("mounts: {e}"))?);
    if !mounts.iter().any(|(_, point)| point == "/") { return Err("Cannot identify the root mount".into()); }
    Ok(mounts)
}

fn scan_linux() -> Result<UsbScan, String> {
    let mounts = linux_mounts()?;
    let swaps = std::fs::read_to_string("/proc/swaps").map_err(|e| format!("swap: {e}"))?;
    let mut scan = UsbScan::default();
    for disk in linux_disks(Path::new("/sys")) {
        scan.judge(judge_linux(&disk, &mounts, &swaps).map(|mut drive| {
            drive.media_id = read_trim(&Path::new("/sys/block").join(&disk.name).join("diskseq"));
            drive
        }));
    }
    Ok(scan)
}

// ---- macOS ----------------------------------------------------------------------------------

/// The whole disks under the running macOS: its APFS container and the container's physical
/// stores (`disk0s2` → `disk0`), from `diskutil info -plist /`.
pub fn mac_boot_disks(root: &Plist) -> Vec<String> {
    let whole = |s: &str| {
        let s = s.trim_start_matches("/dev/");
        match s[4.min(s.len())..].find('s') {
            Some(at) => s[..4 + at].to_string(),
            None => s.to_string(),
        }
    };
    let mut disks: Vec<String> = ["ParentWholeDisk", "APFSContainerReference", "DeviceIdentifier"].iter().filter_map(|k| root.str(k)).map(whole).collect();
    disks.extend(root.array("APFSPhysicalStores").iter().filter_map(|p| p.str("APFSPhysicalStore")).map(whole));
    disks
}

/// One whole disk from `diskutil info -plist diskN`.
pub fn judge_mac(info: &Plist, boot_disks: &[String]) -> Result<UsbDrive, String> {
    let flag = |k: &str| match info.get(k) {
        Some(Plist::Bool(b)) => Some(*b),
        _ => None,
    };
    let id = info.str("DeviceIdentifier").unwrap_or_default();
    if !mac_disk_name(id) || flag("WholeDisk") != Some(true) {
        return Err(format!("{id:?}: not a whole disk"));
    }
    if flag("Internal") != Some(false) {
        return Err(format!("{id}: an internal disk"));
    }
    if info.str("BusProtocol") != Some("USB") {
        return Err(format!("{id}: not on USB ({})", info.str("BusProtocol").unwrap_or("unknown bus")));
    }
    if info.str("VirtualOrPhysical") == Some("Virtual") || flag("RemovableMediaOrExternalDevice") != Some(true)
        || flag("Removable").or_else(|| flag("RemovableMedia")) != Some(true) {
        return Err(format!("{id}: not an external physical disk"));
    }
    if boot_disks.is_empty() || boot_disks.iter().any(|b| b == id) {
        return Err(format!("{id}: holds the running macOS"));
    }
    let bytes = info.u64("Size").or_else(|| info.u64("TotalSize")).unwrap_or(0);
    if bytes == 0 {
        return Err(format!("{id}: no medium"));
    }
    let model = info.str("MediaName").or_else(|| info.str("IORegistryEntryName")).unwrap_or("USB disk").trim().to_string();
    Ok(UsbDrive { addr: DriveAddr::Mac(id.into()), model, bytes, mounted: vec![], media_id: String::new() })
}

fn diskutil_plist(args: &[&str]) -> Result<Plist, String> {
    parse_plist(&run("/usr/sbin/diskutil", args)?).map_err(|e| e.to_string())
}

fn scan_mac() -> Result<UsbScan, String> {
    let boot = mac_boot_disks(&diskutil_plist(&["info", "-plist", "/"])?);
    let list = diskutil_plist(&["list", "-plist", "external", "physical"])?;
    let mut scan = UsbScan::default();
    for id in list.array("WholeDisks").iter().filter_map(|d| if let Plist::Str(s) = d { Some(s.as_str()) } else { None }) {
        if !mac_disk_name(id) {
            scan.refused.push(format!("{id:?}: not a disk name"));
            continue;
        }
        scan.judge(diskutil_plist(&["info", "-plist", id]).and_then(|info| judge_mac(&info, &boot)));
    }
    Ok(scan)
}

// ---- Windows --------------------------------------------------------------------------------

/// Lists every disk, one `key=value|…` line each (the name last: it may hold anything), and
/// the system drive's letter. Read-only, and needs no administrator.
pub const WINDOWS_SCAN: &str = "$ErrorActionPreference='Stop'; \
$media = @{}; Get-CimInstance Win32_DiskDrive | ForEach-Object { $media[$_.Index] = $_ }; \
Get-Disk | ForEach-Object { \
$l = ''; if ($_.NumberOfPartitions) { $l = (Get-Partition -DiskNumber $_.Number | Where-Object { $_.DriveLetter } | ForEach-Object { $_.DriveLetter }) -join '' }; \
\"disk=$($_.Number)|bus=$($_.BusType)|bytes=$($_.Size)|boot=$($_.IsBoot)|system=$($_.IsSystem)|letters=$l|removable=$($media[$_.Number].Capabilities -contains 7)|serial=$($_.SerialNumber)|name=$($_.FriendlyName)\" }; \
\"systemdrive=$($env:SystemDrive)\"";

/// One disk of the `WINDOWS_SCAN` listing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowsDisk {
    pub number: u32,
    pub bus: String,
    pub bytes: u64,
    pub boot: bool,
    pub system: bool,
    pub letters: String,
    pub removable: bool,
    pub serial: String,
    pub name: String,
}

/// The disks of a `WINDOWS_SCAN` listing and the system drive's letter.
pub fn parse_windows_disks(text: &str) -> Result<(Vec<WindowsDisk>, char), String> {
    let mut disks = Vec::new();
    let mut system = None;
    for line in text.lines().map(str::trim) {
        if let Some(v) = line.strip_prefix("systemdrive=") {
            system = v.chars().next().filter(char::is_ascii_alphabetic).map(|c| c.to_ascii_uppercase());
            continue;
        }
        if !line.starts_with("disk=") {
            continue;
        }
        let mut d = WindowsDisk::default();
        for (i, field) in line.splitn(9, '|').enumerate() {
            let (key, value) = field.split_once('=').ok_or_else(|| format!("unexpected Get-Disk line {line:?}"))?;
            let flag = || match value.to_ascii_lowercase().as_str() {
                "true" => Ok(true),
                "false" => Ok(false),
                _ => Err(format!("invalid Get-Disk flag {key}")),
            };
            match (i, key) {
                (0, "disk") => d.number = value.parse().map_err(|_| format!("unexpected disk number {value:?}"))?,
                (1, "bus") => d.bus = value.into(),
                (2, "bytes") => d.bytes = value.parse().unwrap_or(0),
                (3, "boot") => d.boot = flag()?,
                (4, "system") => d.system = flag()?,
                (5, "letters") => d.letters = value.chars().filter(char::is_ascii_alphabetic).map(|c| c.to_ascii_uppercase()).collect(),
                (6, "removable") => d.removable = flag()?,
                (7, "serial") => d.serial = value.into(),
                (8, "name") => d.name = value.chars().filter(|c| !c.is_control()).collect::<String>().trim().into(),
                _ => return Err(format!("unexpected Get-Disk line {line:?}")),
            }
        }
        disks.push(d);
    }
    Ok((disks, system.ok_or("Get-Disk listed no system drive")?))
}

pub fn judge_windows(d: &WindowsDisk, system: char) -> Result<UsbDrive, String> {
    let n = d.number;
    if !d.bus.eq_ignore_ascii_case("USB") {
        return Err(format!("disk {n} ({}): not on USB ({})", d.name, d.bus));
    }
    if !d.removable { return Err(format!("disk {n}: fixed or unknown media")); }
    if d.boot || d.system {
        return Err(format!("disk {n} ({}): the boot or system disk", d.name));
    }
    if d.letters.contains(system) {
        return Err(format!("disk {n} ({}): holds the system drive {system}:", d.name));
    }
    if d.bytes == 0 {
        return Err(format!("disk {n} ({}): no medium", d.name));
    }
    let mounted = d.letters.chars().map(|c| format!("{c}:")).collect();
    Ok(UsbDrive { addr: DriveAddr::Windows(n), model: if d.name.is_empty() { "USB disk".into() } else { d.name.clone() }, bytes: d.bytes, mounted, media_id: d.serial.clone() })
}

fn scan_windows() -> Result<UsbScan, String> {
    let (disks, system) = parse_windows_disks(&run("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", WINDOWS_SCAN])?)?;
    let mut scan = UsbScan::default();
    for d in &disks {
        scan.judge(judge_windows(d, system));
    }
    Ok(scan)
}

/// The removable USB sticks of this computer (read-only); Dry Run lists the simulated stick.
pub fn scan(dry_run: bool) -> Result<UsbScan, String> {
    if dry_run {
        return Ok(UsbScan { drives: vec![UsbDrive::simulated()], refused: vec![] });
    }
    match HostOs::this() {
        Some(HostOs::Linux) => scan_linux(),
        Some(HostOs::MacOs) => scan_mac(),
        Some(HostOs::Windows) => scan_windows(),
        None => Err("This installer writes USB sticks on Windows, macOS and Linux only.".into()),
    }
}

// ---- Writing --------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Writing,
    Verifying,
}

/// Writes `image` over `target` from its first byte: everything past the first MiB, then the
/// first MiB (the protective MBR and the primary GPT), so a disk whose tables are read again
/// part-way never shows a half-written layout. Returns the SHA-256 of what it read from `image`.
pub fn write_image(image: &Path, target: &mut File, progress: &mut dyn FnMut(Phase, u64, u64)) -> Result<String, String> {
    let mut src = File::open(image).map_err(|e| format!("{}: {e}", image.display()))?;
    let len = src.metadata().map_err(|e| format!("{}: {e}", image.display()))?.len();
    if len == 0 || len % SECTOR != 0 {
        return Err(format!("{}: {len} bytes is not a whole number of 512-byte sectors", image.display()));
    }
    let head_len = MIB.min(len);
    let mut head = vec![0u8; head_len as usize];
    src.read_exact(&mut head).map_err(|e| format!("{}: {e}", image.display()))?;
    let mut sha = Sha256::new();
    sha.update(&head);
    target.seek(SeekFrom::Start(head_len)).map_err(|e| format!("seek: {e}"))?;
    let (mut buf, mut done) = (vec![0u8; CHUNK], head_len);
    while done < len {
        let n = CHUNK.min((len - done) as usize);
        src.read_exact(&mut buf[..n]).map_err(|e| format!("{}: {e}", image.display()))?;
        sha.update(&buf[..n]);
        target.write_all(&buf[..n]).map_err(|e| format!("write at {done:#x}: {e}"))?;
        done += n as u64;
        progress(Phase::Writing, done - head_len, len);
    }
    target.seek(SeekFrom::Start(0)).and_then(|_| target.write_all(&head)).map_err(|e| format!("write at 0: {e}"))?;
    progress(Phase::Writing, len, len);
    target.sync_all().map_err(|e| format!("flush: {e}"))?;
    Ok(hex(&sha.finalize()))
}

/// SHA-256 of the first `len` bytes of `target`, read back from the device.
pub fn readback_sha256(target: &mut File, len: u64, progress: &mut dyn FnMut(Phase, u64, u64)) -> Result<String, String> {
    target.seek(SeekFrom::Start(0)).map_err(|e| format!("seek: {e}"))?;
    let (mut sha, mut buf, mut done) = (Sha256::new(), vec![0u8; CHUNK], 0u64);
    while done < len {
        let n = CHUNK.min((len - done) as usize);
        target.read_exact(&mut buf[..n]).map_err(|e| format!("read back at {done:#x}: {e}"))?;
        sha.update(&buf[..n]);
        done += n as u64;
        progress(Phase::Verifying, done, len);
    }
    Ok(hex(&sha.finalize()))
}

/// Writes, reads back and compares; `before_readback` drops a device's read cache (Linux).
fn write_and_verify(
    image: &Path,
    target: &mut File,
    expect_sha256: &str,
    before_readback: &mut dyn FnMut() -> Result<(), String>,
    progress: &mut dyn FnMut(Phase, u64, u64),
) -> Result<u64, String> {
    let len = std::fs::metadata(image).map_err(|e| format!("{}: {e}", image.display()))?.len();
    let written = write_image(image, target, progress)?;
    if written != expect_sha256 {
        return Err(format!("{} changed after it was checked (SHA-256 {written}, expected {expect_sha256}): the stick holds it now; check the image and write again", image.display()));
    }
    before_readback()?;
    let back = readback_sha256(target, len, progress)?;
    if back != expect_sha256 {
        return Err(format!("read-back SHA-256 {back} differs from the image's {expect_sha256}: the stick is faulty or was removed; do not boot from it"));
    }
    Ok(len)
}

/// One write of a checked image to one stick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteJob {
    pub image: PathBuf,
    pub bytes: u64,
    pub sha256: String,
    pub drive: UsbDrive,
}

/// POSIX single quotes, for a shell that reads the line.
pub fn sh_quote(arg: &str) -> String {
    if !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./,:=@%+".contains(&b)) {
        return arg.into();
    }
    format!("'{}'", arg.replace('\'', r"'\''"))
}

/// One argument as Windows' command-line parser reads it back (`CommandLineToArgvW`).
pub fn win_quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.into();
    }
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                out.push('"');
                slashes = 0;
            }
            c => {
                out.extend(std::iter::repeat_n('\\', slashes));
                out.push(c);
                slashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

/// A PowerShell single-quoted string. The curly single quotes end one too, so each is doubled.
pub fn ps_quote(arg: &str) -> String {
    let mut out = String::from("'");
    for c in arg.chars() {
        if matches!(c, '\'' | '\u{2018}'..='\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out + "'"
}

/// An AppleScript string.
fn applescript_quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn plain_path(p: &Path) -> Result<String, String> {
    let s = p.to_str().ok_or_else(|| format!("{}: not a UTF-8 path", p.display()))?;
    if s.chars().any(char::is_control) {
        return Err(format!("{s:?}: a path with control characters"));
    }
    Ok(s.into())
}

impl WriteJob {
    /// The helper's own arguments; `report` gets its last line.
    pub fn helper_args(&self, report: &Path) -> Result<Vec<String>, String> {
        Ok(vec![
            HELPER_ARG.into(),
            "--device".into(),
            self.drive.addr.device(),
            "--image".into(),
            plain_path(&self.image)?,
            "--bytes".into(),
            self.bytes.to_string(),
            "--sha256".into(),
            self.sha256.clone(),
            "--disk-bytes".into(),
            self.drive.bytes.to_string(),
            "--media-id".into(),
            self.drive.identity(),
            "--report".into(),
            plain_path(report)?,
        ])
    }

    /// The command line that runs the helper after one administrator prompt.
    pub fn elevated(&self, os: HostOs, exe: &Path, report: &Path) -> Result<Vec<String>, String> {
        let exe = plain_path(exe)?;
        let args = self.helper_args(report)?;
        Ok(match os {
            HostOs::Linux => std::iter::once("pkexec".to_string()).chain(std::iter::once(exe)).chain(args).collect(),
            HostOs::MacOs => {
                let line = std::iter::once(exe).chain(args).map(|a| sh_quote(&a)).collect::<Vec<_>>().join(" ");
                vec!["osascript".into(), "-e".into(), format!("do shell script {} with administrator privileges", applescript_quote(&line))]
            }
            HostOs::Windows => {
                let line = args.iter().map(|a| win_quote(a)).collect::<Vec<_>>().join(" ");
                vec![
                    "powershell.exe".into(),
                    "-NoProfile".into(),
                    "-NonInteractive".into(),
                    "-Command".into(),
                    format!("$p = Start-Process -Verb RunAs -Wait -PassThru -WindowStyle Hidden -FilePath {} -ArgumentList {}; exit $p.ExitCode", ps_quote(&exe), ps_quote(&line)),
                ]
            }
        })
    }

    /// The exact command line the button runs, and what the helper does, in order.
    pub fn preview(&self, os: Option<HostOs>, exe: &Path) -> String {
        let mut lines = vec![];
        if self.drive.addr == DriveAddr::Sim {
            lines.push(format!("Dry Run: {} is a scratch file; nothing is written to a drive.", SIM_DEVICE));
        } else {
            let report = std::env::temp_dir().join("makepados-usb-write.report");
            match os.ok_or("this desktop".to_string()).and_then(|os| self.elevated(os, exe, &report)) {
                Ok(argv) => lines.push(argv.iter().map(|a| sh_quote(a)).collect::<Vec<_>>().join(" ")),
                Err(e) => lines.push(e),
            }
        }
        lines.extend([
            format!("1. Scan again: {} must still be the same removable USB disk ({} bytes)", self.drive.addr.device(), self.drive.bytes),
            match &self.drive.addr {
                DriveAddr::Windows(_) => "2. Clear its partitions (Clear-Disk) so no volume holds a lock".into(),
                _ if self.drive.mounted.is_empty() => "2. Unmount it (nothing is mounted now)".into(),
                _ => format!("2. Unmount {}", self.drive.mounted.join(", ")),
            },
            format!("3. Write {} ({}): the partition tables last, then flush", self.image.display(), mib(self.bytes)),
            format!("4. Read {} back and compare SHA-256 {}", mib(self.bytes), self.sha256),
        ]);
        lines.join("\n")
    }

    /// Checks the job against the drive's size before anything runs.
    pub fn check(&self) -> Result<(), String> {
        if self.bytes > self.drive.bytes {
            return Err(format!("The image ({}) is larger than {} ({}).", mib(self.bytes), self.drive.model, self.drive.size()));
        }
        if self.sha256.len() != 64 || !self.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("The image's SHA-256 is not 64 hex digits.".into());
        }
        Ok(())
    }
}

/// Hash the completed SD image, then use the same guarded write and read-back
/// for the installer and the command-line tool. A dry run can check the size
/// against a scanned drive but only writes to a temporary file.
pub fn write_card(image: &Path, drive: &UsbDrive, dry_run: bool, report: &mut dyn FnMut(rpi5_img::Progress)) -> Result<String, String> {
    use rpi5_img::Progress;
    let bytes = std::fs::metadata(image).map_err(|e| format!("{}: {e}", image.display()))?.len();
    let sha256 = crate::x86_esp_image::sha256_file(image, &mut |done, total| {
        report(Progress { stage: "Check image", done, total, bytes: done });
    })?;
    let job = WriteJob { image: image.into(), bytes, sha256, drive: drive.clone() };
    let mut progress = |phase, done, total| {
        let stage = match phase { Phase::Writing => "Write SD card", Phase::Verifying => "Verify SD card" };
        report(Progress { stage, done, total, bytes: done });
    };
    progress(Phase::Writing, 0, bytes);
    if dry_run {
        write_simulated(&job, &mut progress)
    } else {
        write_live(&job, &mut progress)
    }
}

/// Dry Run: the same write and read-back into a scratch file standing in for the stick, which
/// is removed afterwards.
pub fn write_simulated(job: &WriteJob, progress: &mut dyn FnMut(Phase, u64, u64)) -> Result<String, String> {
    job.check()?;
    let dir = scratch_dir("sim-usb")?;
    let backing = dir.join("MAKEDISK1.img");
    let result = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&backing)
        .map_err(|e| format!("{}: {e}", backing.display()))
        .and_then(|mut f| write_and_verify(&job.image, &mut f, &job.sha256, &mut || Ok(()), progress));
    let _ = std::fs::remove_dir_all(&dir);
    let len = result?;
    Ok(format!("Dry run: wrote {} to {SIM_DEVICE} (a scratch file, removed), read it back: SHA-256 matches.", mib(len)))
}

/// Runs the reviewed write through one administrator prompt, streaming the helper's progress
/// lines where the launcher passes them on.
pub fn write_live(job: &WriteJob, progress: &mut dyn FnMut(Phase, u64, u64)) -> Result<String, String> {
    job.check()?;
    let os = HostOs::this().ok_or("This installer writes USB sticks on Windows, macOS and Linux only.")?;
    let fresh = scan(false)?;
    if !fresh.drives.iter().any(|d| d.addr == job.drive.addr && d.bytes == job.drive.bytes && d.identity() == job.drive.identity()) {
        return Err("The drive changed since the scan, or is gone: refresh the drives.".into());
    }
    let exe = std::env::current_exe().map_err(|e| format!("this installer's path: {e}"))?;
    let dir = scratch_dir("usb-write")?;
    let report = dir.join("report.txt");
    let argv = job.elevated(os, &exe, &report)?;
    let result = (|| {
        let mut child = Command::new(&argv[0]).args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("{}: {e}", argv[0]))?;
        // stderr is read on a scoped thread while stdout streams, so neither pipe stalls the helper.
        let stderr = child.stderr.take();
        let stdout = child.stdout.take();
        let err = std::thread::scope(|scope| {
            let err = scope.spawn(move || {
                let mut text = String::new();
                if let Some(mut e) = stderr {
                    let _ = e.read_to_string(&mut text);
                }
                text
            });
            for line in stdout.into_iter().flat_map(|out| BufReader::new(out).lines().map_while(Result::ok)) {
                if let Some((phase, done, total)) = parse_progress(&line) {
                    progress(phase, done, total);
                }
            }
            err.join().unwrap_or_default()
        });
        let status = child.wait().map_err(|e| e.to_string())?;
        let report = std::fs::read_to_string(&report).unwrap_or_default();
        match (status.success(), report.lines().last()) {
            (true, Some(line)) if line.starts_with("ok:") => Ok(line.trim_start_matches("ok:").trim().to_string()),
            (_, Some(line)) => Err(line.trim_start_matches("error:").trim().to_string()),
            (_, None) => Err(if err.trim().is_empty() { format!("the write did not run ({status}): was the administrator prompt cancelled?") } else { err.trim().to_string() }),
        }
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn parse_progress(line: &str) -> Option<(Phase, u64, u64)> {
    let mut it = line.strip_prefix("progress ")?.split(' ');
    let phase = match it.next()? {
        "write" => Phase::Writing,
        "verify" => Phase::Verifying,
        _ => return None,
    };
    Some((phase, it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

// ---- The elevated helper --------------------------------------------------------------------

/// Unmounts (Linux, macOS) or clears (Windows) the stick, after checking once more, as root, that
/// it is the removable USB disk the person chose.
fn prepare(drive: &UsbDrive) -> Result<(), String> {
    match &drive.addr {
        DriveAddr::Linux(name) => {
            for part in &drive.mounted {
                run("umount", &[part.as_str()])?;
            }
            let mounts = linux_mounts()?;
            if let Some((source, point)) = mounts.iter().find(|(s, _)| on_disk(s, name)) {
                return Err(format!("{source} is still mounted at {point}"));
            }
            Ok(())
        }
        DriveAddr::Mac(name) => run("/usr/sbin/diskutil", &["unmountDisk", &format!("/dev/{name}")]).map(|_| ()),
        DriveAddr::Windows(n) => {
            let script = format!(
                "$ErrorActionPreference='Stop'; $d = Get-Disk -Number {n}; \
                 $m = Get-CimInstance Win32_DiskDrive -Filter 'Index={n}'; \
                 if ($d.BusType -ne 'USB' -or $d.IsBoot -ne $false -or $d.IsSystem -ne $false -or $d.Size -ne {bytes} -or $m.Capabilities -notcontains 7) {{ throw 'disk {n} is not the removable USB disk that was chosen' }}; \
                 if ($d.NumberOfPartitions) {{ $d | Clear-Disk -RemoveData -RemoveOEM -Confirm:$false }}",
                bytes = drive.bytes
            );
            run("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", &script]).map(|_| ())
        }
        DriveAddr::Sim => Ok(()),
    }
}

struct HelperArgs {
    device: String,
    image: PathBuf,
    bytes: u64,
    sha256: String,
    disk_bytes: u64,
    media_id: String,
    report: Option<PathBuf>,
}

fn parse_helper_args(args: &[String]) -> Result<HelperArgs, String> {
    let get = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned().ok_or(format!("{HELPER_ARG}: {flag} is missing"));
    let num = |flag: &str| get(flag)?.parse::<u64>().map_err(|_| format!("{HELPER_ARG}: {flag} is not a number"));
    Ok(HelperArgs {
        device: get("--device")?,
        image: PathBuf::from(get("--image")?),
        bytes: num("--bytes")?,
        sha256: get("--sha256")?,
        disk_bytes: num("--disk-bytes")?,
        media_id: get("--media-id")?,
        report: get("--report").ok().map(PathBuf::from),
    })
}

fn helper_run(a: &HelperArgs) -> Result<String, String> {
    let addr = DriveAddr::parse(&a.device)?;
    if addr == DriveAddr::Sim {
        return Err("the simulated stick is written by Dry Run, never by the helper".into());
    }
    let drive = scan(false)?
        .drives
        .into_iter()
        .find(|d| d.addr == addr && d.bytes == a.disk_bytes && d.identity() == a.media_id)
        .ok_or_else(|| format!("{} is no longer the removable USB disk that was chosen: nothing written", a.device))?;
    let job = WriteJob { image: a.image.clone(), bytes: a.bytes, sha256: a.sha256.to_ascii_lowercase(), drive };
    job.check()?;
    let meta = std::fs::symlink_metadata(&job.image).map_err(|e| format!("{}: {e}", job.image.display()))?;
    let len = meta.len();
    if !meta.is_file() || len == 0 || len % SECTOR != 0 || len != job.bytes {
        return Err(format!("{} is {len} bytes, not the {} that were checked: nothing written", job.image.display(), job.bytes));
    }
    prepare(&job.drive)?;
    let device = job.drive.addr.device();
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_EXCL on a block device rejects mounts by UUID or alias as well.
        options.custom_flags(0x80);
    }
    let mut target = options.open(&device).map_err(|e| format!("{device}: {e}"))?;
    if !scan(false)?.drives.iter().any(|d|
        d.addr == addr && d.bytes == a.disk_bytes && d.identity() == a.media_id && d.mounted.is_empty())
    {
        return Err("The removable drive changed during unmount. Nothing written.".into());
    }
    let mut flush = || match &job.drive.addr {
        DriveAddr::Linux(_) => run("blockdev", &["--flushbufs", &device]).map(|_| ()),
        _ => Ok(()),
    };
    let mut last = 0u64;
    write_and_verify(&job.image, &mut target, &job.sha256, &mut flush, &mut |phase, done, total| {
        // A line per 16 MiB keeps the pipe quiet.
        if done == total || done >= last + 16 * MIB || done < last {
            last = done;
            println!("progress {} {done} {total}", if phase == Phase::Writing { "write" } else { "verify" });
        }
    })?;
    drop(target);
    if let DriveAddr::Windows(n) = job.drive.addr {
        let _ = run("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", &format!("Update-Disk -Number {n}")]);
    }
    Ok(format!("wrote {} to {} ({}), read it back: SHA-256 {} matches", mib(job.bytes), job.drive.model, device, job.sha256))
}

/// The helper mode (`--makepados-usb-write …`), run elevated before any window opens: `None`
/// when the command line does not ask for it.
pub fn helper_main(args: &[String]) -> Option<i32> {
    if !args.iter().any(|a| a == HELPER_ARG) {
        return None;
    }
    let parsed = parse_helper_args(args);
    let result = parsed.as_ref().map_err(Clone::clone).and_then(helper_run);
    let line = match &result {
        Ok(text) => format!("ok: {text}"),
        Err(e) => format!("error: {e}"),
    };
    println!("{line}");
    if let Some(report) = parsed.ok().and_then(|a| a.report) {
        let _ = File::create_new(report).and_then(|mut file| writeln!(file, "{line}"));
    }
    Some(if result.is_ok() { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_names_round_trip_and_nothing_else_parses() {
        for addr in [DriveAddr::Linux("sdb".into()), DriveAddr::Mac("disk4".into()), DriveAddr::Windows(2), DriveAddr::Sim] {
            assert_eq!(DriveAddr::parse(&addr.device()).unwrap(), addr);
        }
        for bad in ["/dev/sda1", "/dev/nvme0n1", "/dev/disk4", "/dev/rdisk4s1", "/dev/sdb;rm", r"\\.\PhysicalDrive", r"\\.\C:", "/dev/../dev/sdb", "sdb", ""] {
            assert!(DriveAddr::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn linux_lists_removable_usb_disks_only() {
        let mountinfo = "22 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n\
                         23 22 259:1 / /boot/efi rw - vfat /dev/nvme0n1p1 rw\n\
                         40 22 8:17 / /media/me/MY\\040STICK rw - vfat /dev/sdb1 rw\n\
                         41 22 8:33 / /data rw - ext4 /dev/sdc1 rw\n";
        let mounts = parse_mountinfo(mountinfo);
        assert_eq!(mounts[2], ("/dev/sdb1".to_string(), "/media/me/MY STICK".to_string()));
        let usb = "../devices/pci0000:00/0000:00:14.0/usb2/2-1/2-1:1.0/host6/target6:0:0/6:0:0:0/block/";
        let disk = |name: &str, removable: bool, path: &str| LinuxDisk { name: name.into(), removable, sys_path: format!("{path}{name}"), sectors: 31_293_440, model: "SanDisk Ultra".into(), ..LinuxDisk::default() };
        let swaps = "Filename Type Size Used Priority\n/dev/sdd1 partition 1 0 -2\n";
        let stick = judge_linux(&disk("sdb", true, usb), &mounts, swaps).unwrap();
        assert_eq!((stick.addr.device(), stick.bytes, stick.mounted.clone()), ("/dev/sdb".into(), 31_293_440 * 512, vec!["/dev/sdb1".to_string()]));
        assert_eq!(stick.label(), "SanDisk Ultra · 14.9 GiB · /dev/sdb (mounted: /dev/sdb1)");
        let refused = [
            (disk("sda", false, "../devices/pci0000:00/0000:00:17.0/ata1/host0/block/"), "not removable"),
            (disk("sde", true, "../devices/pci0000:00/0000:00:17.0/ata1/host0/block/"), "not on a USB bus"),
            (disk("sdc", true, usb), "mounted at /data"),
            (disk("sdd", true, usb), "swap"),
            (LinuxDisk { held: true, ..disk("sdf", true, usb) }, "device-mapper"),
            (LinuxDisk { sectors: 0, ..disk("sdg", true, usb) }, "no medium"),
        ];
        for (d, want) in refused {
            let err = judge_linux(&d, &mounts, swaps).unwrap_err();
            assert!(err.contains(want), "{}: {err}", d.name);
        }
        assert!(!on_disk("/dev/sdba1", "sdb") && on_disk("/dev/sdb", "sdb") && on_disk("/dev/sdb12", "sdb"));
    }

    #[cfg(unix)]
    #[test]
    fn linux_sysfs_tree_reads_removable_size_model_and_holders() {
        let sys = scratch_dir("usb-sysfs").unwrap();
        let dev = sys.join("devices/pci0000:00/usb2/2-1/block/sdb");
        std::fs::create_dir_all(dev.join("sdb1/holders")).unwrap();
        std::fs::create_dir_all(dev.join("device")).unwrap();
        std::fs::create_dir_all(dev.join("holders")).unwrap();
        for (file, text) in [("removable", "1\n"), ("size", "31293440\n"), ("device/vendor", "SanDisk \n"), ("device/model", "Ultra\n"), ("sdb1/partition", "1\n")] {
            std::fs::write(dev.join(file), text).unwrap();
        }
        std::fs::create_dir_all(sys.join("block")).unwrap();
        std::os::unix::fs::symlink("../devices/pci0000:00/usb2/2-1/block/sdb", sys.join("block/sdb")).unwrap();
        let disks = linux_disks(&sys);
        assert_eq!(disks.len(), 1);
        let d = &disks[0];
        assert_eq!((d.removable, d.sectors, d.model.as_str(), d.partitions.clone(), d.held), (true, 31_293_440, "SanDisk Ultra", vec!["sdb1".to_string()], false));
        assert!(judge_linux(d, &[], "").is_ok());
        std::fs::write(dev.join("sdb1/holders/dm-0"), "").unwrap();
        assert!(linux_disks(&sys)[0].held);
        std::fs::remove_dir_all(sys).unwrap();
    }

    fn plist(xml_dict: &str) -> Plist {
        parse_plist(&format!("<?xml version=\"1.0\"?><plist version=\"1.0\"><dict>{xml_dict}</dict></plist>")).unwrap()
    }

    #[test]
    fn macos_lists_external_usb_disks_and_never_the_boot_disk() {
        let root = plist("<key>ParentWholeDisk</key><string>disk3</string><key>APFSPhysicalStores</key><array><dict><key>APFSPhysicalStore</key><string>disk0s2</string></dict></array>");
        let boot = mac_boot_disks(&root);
        assert!(boot.contains(&"disk3".to_string()) && boot.contains(&"disk0".to_string()), "{boot:?}");
        let info = |id: &str, internal: &str, bus: &str| {
            plist(&format!(
                "<key>DeviceIdentifier</key><string>{id}</string><key>WholeDisk</key><true/><key>Internal</key><{internal}/>\
                 <key>BusProtocol</key><string>{bus}</string><key>VirtualOrPhysical</key><string>Physical</string>\
                 <key>RemovableMediaOrExternalDevice</key><true/><key>Removable</key><true/><key>Size</key><integer>16008609792</integer><key>MediaName</key><string>Samsung Flash</string>"
            ))
        };
        let stick = judge_mac(&info("disk4", "false", "USB"), &boot).unwrap();
        assert_eq!((stick.addr.device(), stick.bytes, stick.model.as_str()), ("/dev/rdisk4".into(), 16_008_609_792, "Samsung Flash"));
        for (i, want) in [(info("disk0", "true", "Apple Fabric"), "internal"), (info("disk5", "false", "Thunderbolt"), "not on USB"), (info("disk3", "false", "USB"), "running macOS"), (info("disk4s1", "false", "USB"), "not a whole disk")] {
            let err = judge_mac(&i, &boot).unwrap_err();
            assert!(err.contains(want), "{err}");
        }
    }

    #[test]
    fn windows_lists_usb_disks_that_hold_no_system_drive() {
        let text = "disk=0|bus=NVMe|bytes=512110190592|boot=True|system=True|letters=C|removable=True|serial=|name=Samsung SSD 980\r\n\
                    disk=1|bus=USB|bytes=16008609792|boot=False|system=False|letters=E|removable=True|serial=|name=SanDisk Ultra | USB 3.0\r\n\
                    disk=2|bus=USB|bytes=1000204886016|boot=False|system=False|letters=CD|removable=True|serial=|name=Backup\r\n\
                    disk=3|bus=SATA|bytes=2000398934016|boot=False|system=False|letters=F|removable=True|serial=|name=Data\r\n\
                    systemdrive=C:\r\n";
        let (disks, system) = parse_windows_disks(text).unwrap();
        assert!(parse_windows_disks(&text.replace("boot=False", "boot=Unknown")).is_err());
        assert!(judge_windows(&WindowsDisk { removable: false, ..disks[1].clone() }, system).is_err());
        assert_eq!((disks.len(), system), (4, 'C'));
        assert_eq!(disks[1].name, "SanDisk Ultra | USB 3.0", "the name keeps a bar");
        let mut scan = UsbScan::default();
        for d in &disks {
            scan.judge(judge_windows(d, system));
        }
        assert_eq!(scan.drives.len(), 1);
        assert_eq!((scan.drives[0].addr.device(), scan.drives[0].mounted.clone()), (r"\\.\PhysicalDrive1".to_string(), vec!["E:".to_string()]));
        assert!(scan.refused[0].contains("not on USB") && scan.refused[1].contains("system drive C:") && scan.refused[2].contains("not on USB"), "{:?}", scan.refused);
        assert_eq!(scan.summary(), "1 removable USB stick · 3 other disks refused (internal, system or not USB)");
        assert!(parse_windows_disks("disk=x|bus=USB\nsystemdrive=C:").is_err());
        assert!(parse_windows_disks("").is_err(), "no system drive: refused");
    }

    #[test]
    fn dry_run_writes_and_reads_back_the_simulated_stick_and_previews_the_live_commands() {
        let dir = scratch_dir("usb-write-test").unwrap();
        let image = dir.join("stick.img");
        let bytes: Vec<u8> = (0..3 * MIB + 4096).map(|i| (i * 31 % 253) as u8).collect();
        std::fs::write(&image, &bytes).unwrap();
        let sha = crate::x86_esp_image::sha256_file(&image, &mut |_, _| {}).unwrap();
        let sim = scan(true).unwrap();
        assert_eq!(sim.drives, [UsbDrive::simulated()]);
        let job = WriteJob { image: image.clone(), bytes: bytes.len() as u64, sha256: sha.clone(), drive: UsbDrive::simulated() };
        let mut phases = vec![];
        let text = write_simulated(&job, &mut |p, done, total| phases.push((p, done, total))).unwrap();
        assert!(text.contains("SHA-256 matches") && text.contains(SIM_DEVICE), "{text}");
        assert_eq!(phases.last(), Some(&(Phase::Verifying, bytes.len() as u64, bytes.len() as u64)));
        assert!(phases.contains(&(Phase::Writing, bytes.len() as u64, bytes.len() as u64)));
        // The written target equals the image, head last; a changed image or a bad read-back is caught.
        let target_path = dir.join("target.img");
        let mut target = OpenOptions::new().read(true).write(true).create_new(true).open(&target_path).unwrap();
        assert_eq!(write_image(&image, &mut target, &mut |_, _, _| {}).unwrap(), sha);
        assert_eq!(std::fs::read(&target_path).unwrap(), bytes);
        let wrong = WriteJob { sha256: "0".repeat(64), ..job.clone() };
        assert!(write_simulated(&wrong, &mut |_, _, _| {}).unwrap_err().contains("changed after it was checked"));
        let mut corrupt = || {
            let mut f = OpenOptions::new().write(true).open(&target_path).unwrap();
            f.write_all(b"X").map_err(|e| e.to_string())
        };
        let err = write_and_verify(&image, &mut target, &sha, &mut corrupt, &mut |_, _, _| {}).unwrap_err();
        assert!(err.contains("read-back SHA-256"), "{err}");
        let big = WriteJob { drive: UsbDrive { bytes: MIB, ..UsbDrive::simulated() }, ..job.clone() };
        assert!(write_simulated(&big, &mut |_, _, _| {}).unwrap_err().contains("larger than"));
        std::fs::write(dir.join("odd.img"), [1u8; 1000]).unwrap();
        let odd = WriteJob { image: dir.join("odd.img"), ..job.clone() };
        assert!(write_simulated(&odd, &mut |_, _, _| {}).unwrap_err().contains("512-byte sectors"));

        // The live commands: no shell reads the Linux one; quoted layers elsewhere.
        let stick = UsbDrive { addr: DriveAddr::Linux("sdb".into()), model: "SanDisk".into(), bytes: 16 << 30, mounted: vec!["/dev/sdb1".into()], media_id: "7".into() };
        assert_ne!(stick.identity(), UsbDrive { media_id: "8".into(), ..stick.clone() }.identity());
        let live = WriteJob { image: PathBuf::from("/tmp/it's here.img"), drive: stick, ..job.clone() };
        let report = Path::new("/tmp/r.txt");
        let argv = live.elevated(HostOs::Linux, Path::new("/opt/installer"), report).unwrap();
        assert_eq!(argv[..4], ["pkexec", "/opt/installer", HELPER_ARG, "--device"]);
        assert!(argv.contains(&"/tmp/it's here.img".to_string()));
        let mac = live.elevated(HostOs::MacOs, Path::new("/Applications/MakepadOS Installer.app/Contents/MacOS/installer"), report).unwrap();
        assert!(mac[2].starts_with("do shell script \"'/Applications/MakepadOS Installer.app/") && mac[2].contains(r"'/tmp/it'\\''s here.img'") && mac[2].ends_with("\" with administrator privileges"), "{}", mac[2]);
        let win = WriteJob { image: PathBuf::from(r"C:\Users\me\it's.img"), drive: UsbDrive { addr: DriveAddr::Windows(1), ..live.drive.clone() }, ..live.clone() };
        let ps = win.elevated(HostOs::Windows, Path::new(r"C:\Program Files\MakepadOS\installer.exe"), Path::new(r"C:\Temp\r.txt")).unwrap();
        assert!(ps[4].starts_with("$p = Start-Process -Verb RunAs -Wait -PassThru -WindowStyle Hidden -FilePath 'C:\\Program Files\\MakepadOS\\installer.exe' -ArgumentList '--makepados-usb-write --device \\\\.\\PhysicalDrive1 --image C:\\Users\\me\\it''s.img"), "{}", ps[4]);
        assert!(live.preview(Some(HostOs::Linux), Path::new("/opt/installer")).contains("2. Unmount /dev/sdb1"));
        assert!(job.preview(Some(HostOs::Linux), Path::new("/opt/installer")).starts_with("Dry Run: sim-usb://MAKEDISK1 is a scratch file"));
        assert_eq!(win_quote(r#"a "b" c\"#), r#""a \"b\" c\\""#);
        assert!(WriteJob { image: PathBuf::from("/tmp/a\nb.img"), ..live }.helper_args(report).is_err(), "no control characters");
        // The helper refuses what it cannot prove, before it touches anything.
        assert_eq!(helper_main(&["x".into()]), None);
        assert_eq!(parse_progress("progress write 5 10"), Some((Phase::Writing, 5, 10)));
        let refused = helper_run(&HelperArgs { device: SIM_DEVICE.into(), image, bytes: 1, sha256: sha, disk_bytes: 1, media_id: String::new(), report: None }).unwrap_err();
        assert!(refused.contains("never by the helper"), "{refused}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
