//! MakepadOS's own partitions on a PC's OS disk: what the probe read, and where a Store and an
//! AI-models volume go. `PartPlan::new` decides every offset and size here, from the probed
//! layout, and refuses what is unsafe; the scripts only carry those numbers out, after checking
//! that the disk still has the layout they were made from.
//!
//! A Windows disk is laid out ESP, MSR, `C:`, Recovery. Shrinking `C:` leaves unallocated space
//! between `C:` and Recovery, and the new partitions go exactly there: nothing is moved, and a
//! partition is named by its offset, never by a number that may change.

#![forbid(unsafe_code)]

use crate::pc_store_seed::COMMITTED_EXIT;
use crate::usb_stick::{ps_quote, sh_quote, win_quote};

pub const MIB: u64 = 1 << 20;
pub const GIB: u64 = 1 << 30;
/// `gpt::MAKEPADOS_STORE_TYPE_GUID` and `gpt::MAKEPADOS_HOME_TYPE_GUID` as text.
pub const STORE_TYPE: &str = "4d4b5053-544f-5245-8d01-4d414b455041";
pub const HOME_TYPE: &str = "4d4b5048-4f4d-4546-8d01-4d414b455041";
pub const BASIC_TYPE: &str = "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7";
const ESP_TYPE: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
const MSR_TYPE: &str = "e3c9e316-0b5c-4db8-817d-f92df00215ae";
const RECOVERY_TYPE: &str = "de94bba4-06d1-4d40-a16a-bfd50179d6ac";
/// The only `OsDisk::bus` the kernel mounts a Store from.
pub const NVME: &str = "NVMe";
/// What `C:` keeps free after a shrink: room for Windows itself, its updates and its page file.
pub const OS_MARGIN: u64 = 100 * GIB;
/// The system pack, its caches and an update beside them.
const MIN_STORE_GB: u64 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartKind {
    Esp,
    Msr,
    Recovery,
    Store,
    Home,
    /// Basic Data with the label of a shared models volume.
    Shared,
    Other,
}

impl PartKind {
    pub fn new(type_guid: &str, label: &str) -> Self {
        match type_guid.trim_matches(['{', '}']).to_ascii_lowercase().as_str() {
            ESP_TYPE => Self::Esp,
            MSR_TYPE => Self::Msr,
            RECOVERY_TYPE => Self::Recovery,
            STORE_TYPE => Self::Store,
            HOME_TYPE => Self::Home,
            BASIC_TYPE if label == Role::Shared.label() => Self::Shared,
            _ => Self::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Esp => "EFI System Partition",
            Self::Msr => "Microsoft Reserved",
            Self::Recovery => "Windows Recovery",
            Self::Store => "MKPSTORE",
            Self::Home => "MKPHOMEF",
            Self::Shared => "MKPMODELS",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskPart {
    pub number: u32,
    pub offset: u64,
    pub bytes: u64,
    pub kind: PartKind,
}

impl DiskPart {
    pub fn end(&self) -> u64 {
        self.offset + self.bytes
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BitLocker {
    Off,
    /// Encrypted, encrypting or decrypting, as Windows calls it.
    Active(String),
    /// Windows tells only an administrator; the script checks again before a shrink.
    Unknown,
}

/// The disk the OS starts from, by partition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OsDisk {
    /// Windows: the disk number. Linux: `/dev/<name>`.
    pub id: String,
    pub bytes: u64,
    pub sector: u32,
    /// How the disk is attached, as the OS names it: `NVMe`, `SATA`, `RAID`…
    pub bus: String,
    pub gpt: bool,
    /// In offset order.
    pub parts: Vec<DiskPart>,
    /// The offset of the running OS's partition, when it is on this disk.
    pub os: Option<u64>,
    pub os_free: Option<u64>,
    /// How far the OS partition shrinks while it runs; `None` when only an administrator may ask.
    pub shrinkable: Option<u64>,
    pub bitlocker: BitLocker,
    /// Windows: the OS partition's drive letter.
    pub letter: Option<char>,
    /// Store or Home partitions on this PC's other disks.
    pub elsewhere: u32,
    /// Partitions of any disk whose place or type could not be read: each may be a Store.
    pub unread: Vec<String>,
}

/// `64.0 GiB`
pub fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB as f64)
}

fn align_up(x: u64) -> u64 {
    x.next_multiple_of(MIB)
}

fn align_down(x: u64) -> u64 {
    x / MIB * MIB
}

impl OsDisk {
    pub fn of_kind(&self, kind: PartKind) -> impl Iterator<Item = &DiskPart> {
        self.parts.iter().filter(move |p| p.kind == kind)
    }

    pub fn os_part(&self) -> Option<&DiskPart> {
        self.parts.iter().find(|p| Some(p.offset) == self.os)
    }

    /// Unallocated extents, trimmed to whole MiB, short of the backup table at the end.
    pub fn gaps(&self) -> Vec<(u64, u64)> {
        let (mut at, mut gaps) = (MIB, vec![]);
        for (start, end) in self.parts.iter().map(|p| (p.offset, p.end())).chain([(self.bytes.saturating_sub(MIB), self.bytes)]) {
            let (from, to) = (align_up(at), align_down(start));
            if from < to {
                gaps.push((from, to));
            }
            at = at.max(end);
        }
        gaps
    }

    /// The same disk with the same partitions; free space may differ.
    pub fn same_layout(&self, other: &Self) -> bool {
        (&self.id, self.bytes, self.sector, &self.bus, self.gpt, &self.parts, self.os, self.letter, self.elsewhere, &self.unread)
            == (&other.id, other.bytes, other.sector, &other.bus, other.gpt, &other.parts, other.os, other.letter, other.elsewhere, &other.unread)
    }

    /// Linux: a partition's device name short of its number (`/dev/sda`, `/dev/nvme0n1p`).
    fn part_prefix(&self) -> String {
        format!("{}{}", self.id, if self.id.ends_with(|c: char| c.is_ascii_digit()) { "p" } else { "" })
    }

    /// `offset:size` of every partition, as both scripts list the disk again.
    fn fingerprint(&self, unit: u64) -> String {
        self.parts.iter().map(|p| format!("{}:{}", p.offset / unit, p.bytes / unit)).collect::<Vec<_>>().join(" ")
    }

    pub fn summary(&self) -> String {
        let free = self.os_free.map_or("unknown".into(), gib);
        let shrink = self.shrinkable.map_or("unknown until an administrator asks".into(), gib);
        format!("OS disk {} ({}): OS partition {}, {free} free, {shrink} shrinkable online", self.id, gib(self.bytes), self.os_part().map_or("not on it".into(), |p| gib(p.bytes)))
    }
}

/// The partitions an install asks for. Sizes are whole GiB, so every partition is MiB-aligned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartRequest {
    pub store_gb: u64,
    pub home_gb: Option<u64>,
    /// Basic Data, which Windows Explorer shows, in place of MakepadOS's Home type.
    pub shared_home: bool,
    /// Take the MakepadOS partitions already there, of any size, and keep what is in them.
    pub adopt: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Store,
    Home,
    Shared,
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Self::Store => "MKPSTORE",
            Self::Home => "MKPHOMEF",
            Self::Shared => "MKPMODELS",
        }
    }

    pub fn type_guid(self) -> &'static str {
        match self {
            Self::Store => STORE_TYPE,
            Self::Home => HOME_TYPE,
            Self::Shared => BASIC_TYPE,
        }
    }

    fn kind(self) -> PartKind {
        match self {
            Self::Store => PartKind::Store,
            Self::Home => PartKind::Home,
            Self::Shared => PartKind::Shared,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NewPart {
    pub role: Role,
    pub offset: u64,
    pub bytes: u64,
}

/// The OS partition's size before and after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shrink {
    pub from: u64,
    pub to: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartPlan {
    pub disk: OsDisk,
    pub shrink: Option<Shrink>,
    pub create: Vec<NewPart>,
    /// Where the Store is once the plan has run, and whether this plan makes it.
    pub store: NewPart,
    pub fresh_store: bool,
}

fn gb_bytes(what: &str, gb: u64, min: u64) -> Result<u64, String> {
    if gb < min {
        return Err(format!("{what}: {gb} GiB is too small; give {min} GiB or more."));
    }
    gb.checked_mul(GIB).filter(|b| *b <= i64::MAX as u64 / 4).ok_or(format!("{what}: {gb} GiB is no disk size."))
}

impl PartPlan {
    pub fn new(disk: &OsDisk, req: &PartRequest) -> Result<Self, String> {
        if !disk.gpt {
            return Err(format!("Disk {} has no GPT partition table: MakepadOS partitions need one.", disk.id));
        }
        if !matches!(disk.sector, 512 | 4096) {
            return Err(format!("Disk {} has {}-byte sectors; MakepadOS reads 512 or 4096.", disk.id, disk.sector));
        }
        if disk.bus != NVME {
            return Err(format!("Disk {} is attached as {:?}: MakepadOS mounts its store from a directly attached NVMe disk only, so it could not start from partitions here. Install without partitions, or turn RAID/VMD off in the firmware setup if this is an NVMe disk behind it.", disk.id, disk.bus));
        }
        if disk.elsewhere != 0 {
            return Err("Another disk of this PC holds MakepadOS partitions: MakepadOS writes only when there is exactly one Store. Remove those first.".into());
        }
        let mut wanted = vec![(Role::Store, gb_bytes("--store-gb", req.store_gb, MIN_STORE_GB)?)];
        if let Some(gb) = req.home_gb {
            wanted.push((if req.shared_home { Role::Shared } else { Role::Home }, gb_bytes("--home-gb", gb, 1)?));
        } else if req.shared_home {
            return Err("--shared-home needs --home-gb: the size of the shared volume.".into());
        }
        if req.shared_home && disk.of_kind(PartKind::Home).next().is_some() {
            return Err("This disk has an MKPHOMEF partition already: install without --shared-home to keep it, or uninstall first.".into());
        }
        let (mut missing, mut store) = (vec![], None);
        for (role, bytes) in wanted {
            let found: Vec<&DiskPart> = disk.of_kind(role.kind()).collect();
            match found[..] {
                [] => missing.push((role, bytes)),
                [p] if role == Role::Store && !req.adopt => return Err(format!("This disk has an MKPSTORE partition of {} already. Use --adopt to keep it and what is in it, or uninstall first.", gib(p.bytes))),
                [p] if p.bytes == bytes || req.adopt => {
                    if role == Role::Store {
                        store = Some(NewPart { role, offset: p.offset, bytes: p.bytes });
                    }
                }
                [p] => return Err(format!("This disk has a {} partition of {} already, not the {} asked for. Give its size or --adopt to keep it as it is, or uninstall first.", role.label(), gib(p.bytes), gib(bytes))),
                _ => return Err(format!("This disk has {} {} partitions: MakepadOS uses exactly one. Remove the others first.", found.len(), role.label())),
            }
        }
        let need: u64 = missing.iter().map(|(_, b)| b).sum();
        let (mut at, shrink) = match disk.gaps().into_iter().find(|(from, to)| to - from >= need) {
            _ if need == 0 => (0, None),
            Some((from, _)) => (from, None),
            None => Self::shrink(disk, need)?,
        };
        let mut create = vec![];
        for (role, bytes) in missing {
            create.push(NewPart { role, offset: at, bytes });
            at += bytes;
        }
        let fresh_store = store.is_none();
        let store = store.or(create.first().copied()).ok_or("no Store partition planned")?;
        Ok(Self { disk: disk.clone(), shrink, create, store, fresh_store })
    }

    /// Where `need` bytes start once the OS partition has made room for them right behind itself.
    fn shrink(disk: &OsDisk, need: u64) -> Result<(u64, Option<Shrink>), String> {
        let largest = disk.gaps().iter().map(|(a, b)| b - a).max().unwrap_or(0);
        if disk.letter.is_none() {
            return Err(format!("Disk {} has {} unallocated in one piece; {} is needed. A running Linux cannot shrink its own ext4 or XFS root: make room from a live system first (GParted), then run this again.", disk.id, gib(largest), gib(need)));
        }
        let os = disk.os_part().ok_or("The Windows partition is not on this disk: nothing to shrink.")?;
        if let BitLocker::Active(state) = &disk.bitlocker {
            return Err(format!("BitLocker is active on the Windows partition ({state}). Turn it off and wait until it is fully decrypted (manage-bde -status), then run this again."));
        }
        let next = disk.parts.iter().map(|p| p.offset).filter(|o| *o > os.offset).min().unwrap_or(disk.bytes.saturating_sub(MIB));
        let start = align_down(next).checked_sub(need).filter(|s| *s > os.offset).ok_or_else(|| format!("The Windows partition ({}) is smaller than the {} asked for.", gib(os.bytes), gib(need)))?;
        let shrink = Shrink { from: os.bytes, to: (start.min(os.end()) - os.offset) & !4095 };
        let by = shrink.from - shrink.to;
        if let Some(max) = disk.shrinkable.filter(|max| by > *max) {
            return Err(format!("Windows can shrink its partition by {} while it runs; {} is needed. Ask for less, or move files off it first.", gib(max), gib(by)));
        }
        if let Some(free) = disk.os_free.filter(|free| *free < by + OS_MARGIN) {
            return Err(format!("Windows has {} free: after giving up {} less than {} would be left for it. Ask for less.", gib(free), gib(by), gib(OS_MARGIN)));
        }
        Ok((start, Some(shrink)))
    }

    /// The disk once the plan has run.
    pub fn result(&self) -> OsDisk {
        let mut disk = self.disk.clone();
        if let Some(s) = self.shrink {
            let by = s.from - s.to;
            if let Some(p) = disk.parts.iter_mut().find(|p| Some(p.offset) == self.disk.os) {
                p.bytes = s.to;
            }
            disk.os_free = disk.os_free.map(|f| f.saturating_sub(by));
            disk.shrinkable = disk.shrinkable.map(|m| m.saturating_sub(by));
        }
        for n in &self.create {
            let number = disk.parts.iter().map(|p| p.number).max().unwrap_or(0) + 1;
            disk.parts.push(DiskPart { number, offset: n.offset, bytes: n.bytes, kind: n.role.kind() });
        }
        disk.parts.sort_by_key(|p| p.offset);
        disk
    }

    pub fn steps(&self) -> Vec<String> {
        let mut steps = vec![format!("Check that disk {} still has exactly the {} partitions the check found", self.disk.id, self.disk.parts.len())];
        if let Some(s) = self.shrink {
            steps.push(format!("Check BitLocker is off, then shrink the Windows partition online from {} to {} ({} stays free for it, at least)", gib(s.from), gib(s.to), gib(OS_MARGIN)));
        }
        for n in &self.create {
            let what = match n.role {
                Role::Store => "MakepadOS's store",
                Role::Home => "exFAT, MakepadOS's /home, hidden from Windows",
                Role::Shared => "exFAT Basic Data, shown by Windows Explorer; MakepadOS does not mount it yet",
            };
            steps.push(format!("Create {} at {} MiB, {} ({what}); every other partition stays where it is", n.role.label(), n.offset / MIB, gib(n.bytes)));
        }
        if !self.fresh_store {
            steps.push(format!("Keep the existing MKPSTORE ({}) and its user and device state", gib(self.store.bytes)));
        }
        steps
    }

    /// The arguments of the store writer (`pc_store_seed`) for this plan's Store.
    pub fn seed_target(&self) -> Vec<String> {
        let device = if self.disk.letter.is_some() { format!(r"\\.\PhysicalDrive{}", self.disk.id) } else { self.disk.id.clone() };
        let mut args: Vec<String> = [("--disk", device), ("--disk-bytes", self.disk.bytes.to_string()), ("--sector", self.disk.sector.to_string()), ("--offset", self.store.offset.to_string()), ("--bytes", self.store.bytes.to_string())]
            .into_iter()
            .flat_map(|(k, v)| [k.to_string(), v])
            .collect();
        if self.fresh_store {
            args.push("--fresh".into());
        }
        args
    }

    /// The PowerShell of this plan. `$made` holds the GUIDs of the partitions this run made,
    /// which `undo` removes again unless `$kept`: the Store holds the new system by then.
    pub fn windows(&self, seed: &[String], seed_report: &str) -> Result<PartScript, String> {
        let (n, letter) = (self.disk.id.parse::<u32>().map_err(|_| "unexpected disk number")?, self.disk.letter.ok_or("no Windows partition")?);
        let layout = self.disk.fingerprint(1);
        let mut check = WINDOWS_PARTS.replace("<N>", &n.to_string());
        check += &format!(
            "\x20 $d = Get-Disk -Number {n}\n\
             \x20 if ($d.PartitionStyle -ne 'GPT' -or $d.IsReadOnly -or $d.Size -ne {} -or $d.LogicalSectorSize -ne {} -or $d.BusType -ne '{NVME}') {{ throw 'disk {n} changed since the check' }}\n\
             \x20 $now = Layout\n\
             \x20 if ($now -ne '{layout}') {{ throw \"the partitions of disk {n} changed since the check: $now\" }}\n\
             \x20 if (@(Get-Partition | Where-Object {{ $_.DiskNumber -ne {n} -and @('{{{STORE_TYPE}}}', '{{{HOME_TYPE}}}') -contains $_.GptType }}).Count) {{ throw 'another disk holds MakepadOS partitions' }}\n",
            self.disk.bytes, self.disk.sector,
        );
        let mut make = String::from("\x20 $touched = $true\n");
        let mut undo = format!(
            "\x20 if ($touched) {{\n\
             \x20   foreach ($g in @($made | Where-Object {{ $_ -and -not $kept }})) {{\n\
             \x20     Get-Partition -DiskNumber {n} | Where-Object {{ $_.Guid -eq $g }} | Remove-Partition -Confirm:$false\n\
             \x20     if (@(Get-Partition -DiskNumber {n} | Where-Object {{ $_.Guid -eq $g }}).Count) {{ $why += \"; the new partition $g was not removed: delete it in Disk Management\" }}\n\
             \x20   }}\n"
        );
        if let Some(Shrink { from, to }) = self.shrink {
            check += &format!(
                "\x20 $bl = BitLockerState '{letter}:'\n\
                 \x20 if (@('FullyDecrypted', '0') -notcontains $bl) {{ throw \"BitLocker is not known to be off on {letter}: ($bl)\" }}\n\
                 \x20 if ((Get-PartitionSupportedSize -DriveLetter {letter}).SizeMin -gt {to}) {{ throw 'Windows cannot shrink {letter}: that far while it runs' }}\n\
                 \x20 if ((Get-Volume -DriveLetter {letter}).SizeRemaining -lt {}) {{ throw '{letter}: would keep less than {} free' }}\n",
                from - to + OS_MARGIN, gib(OS_MARGIN),
            );
            make += &format!(
                "\x20 Resize-Partition -DriveLetter {letter} -Size {to}\n\
                 \x20 if ((Get-Partition -DriveLetter {letter}).Size -gt {to}) {{ throw '{letter}: did not shrink' }}\n"
            );
            undo += &format!(
                "\x20   $c = (Get-Partition -DriveLetter {letter}).Size\n\
                 \x20   if ($c -lt {from}) {{ $why += \"; {letter}: stays shrunk from {from} to $c bytes: the next install uses the space, or extend {letter}: in Disk Management\" }}\n"
            );
        }
        let mut shrunk = self.disk.clone();
        if let (Some(s), Some(p)) = (self.shrink, shrunk.parts.iter_mut().find(|p| Some(p.offset) == self.disk.os)) {
            p.bytes = s.to;
        }
        undo += &format!(
            "\x20   $now = Layout\n\
             \x20   if (@('{layout}', '{}') -notcontains $now -and -not $kept) {{ $why += \"; disk {n} now has the partitions $now\" }}\n\
             \x20 }}\n",
            shrunk.fingerprint(1)
        );
        // Every one starts as Basic Data, which Windows always makes. The types of our own come
        // together once every volume is finished, and before the Store is written.
        let mut verify = String::new();
        let mut types = vec![];
        for p in &self.create {
            let (offset, bytes, label, guid) = (p.offset, p.bytes, p.role.label(), p.role.type_guid());
            make += &format!(
                "\x20 $p = New-Partition -DiskNumber {n} -Offset {offset} -Size {bytes} -GptType '{{{BASIC_TYPE}}}'\n\
                 \x20 if ($p.Guid) {{ $made += $p.Guid }}\n\
                 \x20 if (-not $p.Guid -or $p.Offset -ne {offset} -or $p.Size -ne {bytes}) {{ throw 'Windows put {label} elsewhere' }}\n"
            );
            if p.role != Role::Shared {
                make += &format!("\x20 NoLetter {offset}\n");
                types.push(format!("'{offset}' = '{{{guid}}}'"));
            }
            if p.role != Role::Store {
                // Looked up again: `NoLetter` changed the partition that `$p` describes.
                make += &format!(
                    "\x20 Part {offset} | Format-Volume -FileSystem exFAT -NewFileSystemLabel '{label}' -Confirm:$false | Out-Null\n\
                     \x20 if ((Part {offset} | Get-Volume).FileSystem -ne 'exFAT') {{ throw '{label} was not formatted' }}\n"
                );
            }
            if p.role == Role::Shared {
                make += &format!("\x20 if (\"$((Part {offset}).DriveLetter)\" -notmatch '[A-Za-z]') {{ Add-PartitionAccessPath -DiskNumber {n} -PartitionNumber (Part {offset}).PartitionNumber -AssignDriveLetter }}\n");
            }
            verify += &format!(
                "\x20 $q = Part {offset}\n\
                 \x20 if (-not $q.Guid -or $made -notcontains $q.Guid -or $q.Size -ne {bytes} -or $q.GptType -ne '{{{guid}}}') {{ throw '{label} is not as it was made' }}\n"
            );
        }
        if !types.is_empty() {
            make += &format!("\x20 SetTypes ([ordered]@{{ {} }})\n", types.join("; "));
        }
        make += &verify;
        make += &self.windows_seed(seed, seed_report)?;
        Ok(PartScript { check, make, undo })
    }

    /// Runs the store writer. `-NoNewWindow` starts it without the shell, whose command lines
    /// end at 2048 characters. Its exit code alone says whether the Store has the new system; the
    /// report only says why not.
    fn windows_seed(&self, seed: &[String], report: &str) -> Result<String, String> {
        let (exe, args) = seed.split_first().ok_or("no store writer")?;
        let line = args.iter().cloned().chain(["--report".into(), report.into()]).map(|a| win_quote(&a)).collect::<Vec<_>>().join(" ");
        Ok(format!(
            "\x20 $w = Start-Process -Wait -PassThru -NoNewWindow -FilePath {} -ArgumentList {}\n\
             \x20 if (@(0, {COMMITTED_EXIT}) -contains $w.ExitCode) {{ $kept = $true }}\n\
             \x20 if ($w.ExitCode -ne 0) {{\n\
             \x20   $said = \"$(Get-Content -LiteralPath {} -Raw -Encoding UTF8 -ErrorAction SilentlyContinue)\"\n\
             \x20   if (-not $said) {{ $said = 'it left no report' }}\n\
             \x20   throw \"the store writer ended with $($w.ExitCode): $said\"\n\
             \x20 }}\n",
            ps_quote(exe), ps_quote(&line), ps_quote(report)
        ))
    }

    /// The POSIX shell of this plan, run as root. `$made` holds the UUIDs of the partitions this
    /// run made, each its own and new, which `undo` removes again; `$kept` says that the Store
    /// holds the new system. The Store is written last, once every volume is finished.
    pub fn linux(&self, seed: &[String]) -> Result<PartScript, String> {
        let disk = &self.disk.id;
        let name = disk.strip_prefix("/dev/").ok_or("unexpected disk")?;
        let (prefix, unit) = (self.disk.part_prefix(), u64::from(self.disk.sector));
        let seed = format!("rc=0; {} || rc=$?; case $rc in 0|{COMMITTED_EXIT}) kept=1;; esac; [ $rc -eq 0 ] || exit 1", seed.iter().map(|a| sh_quote(a)).collect::<Vec<_>>().join(" "));
        let fail = |why: &str| format!("{{ echo '{why}' >&2; exit 1; }}");
        let mut check = vec![
            format!("[ \"$(blockdev --getsize64 {disk})\" = {} ] || {}", self.disk.bytes, fail(&format!("{disk} changed since the check"))),
            format!("now=$(for p in /sys/class/block/{name}/{name}*/; do echo \"$(cat \"$p/start\"):$(cat \"$p/size\")\"; done | sort -n | tr '\\n' ' ')"),
            format!("[ \"$now\" = '{} ' ] || {}", self.disk.fingerprint(512), fail(&format!("the partitions of {disk} changed since the check"))),
        ];
        if !self.create.is_empty() {
            check.push(format!("command -v sfdisk >/dev/null && command -v partx >/dev/null || {}", fail("sfdisk and partx (util-linux) are needed")));
            if self.create.iter().any(|p| p.role != Role::Store) {
                check.push(format!("mkfs.exfat -V 2>&1 | grep -qi exfatprogs || {}", fail("mkfs.exfat is needed: install the exfatprogs package")));
            }
            // By the table on the disk: the kernel may not have taken a new partition yet.
            check.push(format!("part_of() {{ sfdisk --dump {disk} | tr A-F a-f | sed -n \"s|^{prefix}\\([0-9]*\\) : .*uuid=$1.*|\\1|p\"; }}"));
        }
        let mut make = vec![];
        for p in &self.create {
            let (start, label) = (p.offset / unit, p.role.label());
            // Home's type marks a finished volume, so it is set after the format.
            let made_as = if p.role == Role::Store { STORE_TYPE } else { BASIC_TYPE };
            let absent = fail(&format!("{label} was not made"));
            // Counted as ours once the table on the disk has it, by a UUID nothing else has.
            make.push("u=$(tr A-F a-f < /proc/sys/kernel/random/uuid); [ ${#u} = 36 ]; ok=1".into());
            make.push(format!("printf 'start=%s, size=%s, type=%s, uuid=%s, name=\"%s\"\\n' {start} {} {made_as} \"$u\" {label} | sfdisk --no-reread --append --wipe-partitions always {disk} || ok=''", p.bytes / unit));
            make.push(format!("n=$(part_of \"$u\"); [ -z \"$n\" ] || made=\"$made $u\"; [ -n \"$ok\" ] && [ -n \"$n\" ] || {absent}"));
            make.push(format!("partx -u {disk}"));
            make.push("udevadm settle || true".into());
            make.push(format!("[ -b {prefix}\"$n\" ] && [ \"$(cat /sys/class/block/{}\"$n\"/start)\" = {} ] || {}", prefix.trim_start_matches("/dev/"), p.offset / 512, fail(&format!("{label} did not appear"))));
            if p.role != Role::Store {
                // The store writer reads the disk, whose cached blocks are older than the partition's.
                make.extend([format!("mkfs.exfat -L {label} {prefix}\"$n\""), format!("blockdev --flushbufs {disk}")]);
            }
            if p.role == Role::Home {
                make.push(format!("sfdisk --no-reread --part-type {disk} \"$n\" {HOME_TYPE}"));
            }
        }
        make.push(seed);
        let undo = format!("[ -z \"$made\" ] || {{ for u in $made; do n=$(part_of \"$u\"); [ -z \"$n\" ] || sfdisk --no-reread --delete {disk} \"$n\" || echo \"{prefix}$n was not removed\" >&2; done; partx -u {disk} || true; }}");
        Ok(PartScript { check: check.join("\n"), make: make.join("\n"), undo })
    }
}

/// A plan's parts of the install script. `check` only reads; `make` changes the disk; `undo` runs
/// after a failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartScript {
    pub check: String,
    pub make: String,
    pub undo: String,
}

/// What `PartPlan::windows` calls; `<N>` is the disk number. Partitions are found by offset, as
/// their numbers may change. `SetTypes` takes types by offset and falls back to `diskpart`, which
/// sets the types that Windows' own storage service refuses. `diskpart` knows numbers only, so one
/// script reads which offsets they are and changes nothing; one more sets every type. Microsoft
/// asks for 15 seconds between two scripts, so every number, offset and GUID is compared again
/// right before the second.
const WINDOWS_PARTS: &str = r#"  function Layout { (Get-Partition -DiskNumber <N> | Sort-Object Offset | ForEach-Object { "$($_.Offset):$($_.Size)" }) -join ' ' }
  function Part($offset) { Get-Partition -DiskNumber <N> | Where-Object { $_.Offset -eq $offset } }
  function NoLetter($offset) {
    $n = (Part $offset).PartitionNumber
    Set-Partition -DiskNumber <N> -PartitionNumber $n -NoDefaultDriveLetter $true
    foreach ($path in @((Part $offset).AccessPaths | Where-Object { $_ -and -not $_.StartsWith('\\?\') })) { Remove-PartitionAccessPath -DiskNumber <N> -PartitionNumber $n -AccessPath $path }
  }
  function SetTypes($types) {
    foreach ($o in $types.Keys) { try { Set-Partition -DiskNumber <N> -PartitionNumber (Part $o).PartitionNumber -GptType $types[$o] } catch { } }
    $rest = @($types.Keys | Where-Object { (Part $_).GptType -ne $types[$_] })
    if ($rest.Count) {
      $look = $set = @('select disk <N>')
      $was = @()
      foreach ($o in $rest) {
        $p = Part $o
        $n = $p.PartitionNumber
        if (-not $n -or -not $p.Guid -or $made -notcontains $p.Guid) { throw "the partition at $o is not the one just made" }
        $was += "${n}:${o}:$($p.Guid)"
        $look += "select partition $n", 'detail partition'
        $set += "select partition $n", "set id=$($types[$o].Trim('{}')) override"
      }
      $seen = $look | diskpart | Out-String
      if ($seen -notmatch ('(?s)' + (($rest | ForEach-Object { "\b$_\b" }) -join '.*'))) { throw "diskpart did not find the partitions at $($rest -join ', ')" }
      Start-Sleep -Seconds 15
      Update-HostStorageCache
      $now = @(Get-Partition -DiskNumber <N> | ForEach-Object { "$($_.PartitionNumber):$($_.Offset):$($_.Guid)" })
      foreach ($w in $was) { if ($now -notcontains $w) { throw "the partitions of disk <N> changed while their types were set: $w is gone" } }
      $set | diskpart | Out-Null
      Update-HostStorageCache
    }
    foreach ($o in $types.Keys) { if ((Part $o).GptType -ne $types[$o]) { throw "Windows does not set the partition type $($types[$o])" } }
  }
  function BitLockerState($drive) {
    $state = ''
    try { $state = "$((Get-BitLockerVolume -MountPoint $drive).VolumeStatus)" } catch { }
    if (-not $state) { try { $state = "$((Get-CimInstance -Namespace 'root/CIMV2/Security/MicrosoftVolumeEncryption' -ClassName Win32_EncryptableVolume -Filter "DriveLetter='$drive'").ConversionStatus)" } catch { } }
    if (-not $state) { try { $said = manage-bde -status $drive | Out-String; if ($LASTEXITCODE -eq 0 -and $said -match '(?m)^\s*Conversion Status:\s*Fully Decrypted\s*$') { $state = 'FullyDecrypted' } } catch { } }
    $state
  }
"#;

/// The partitions Uninstall deletes: this disk's Store and Home, by type. A shared models volume
/// is Basic Data like any other, so it is the person's to delete.
pub fn removable(disk: &OsDisk) -> Vec<&DiskPart> {
    disk.parts.iter().filter(|p| matches!(p.kind, PartKind::Store | PartKind::Home)).collect()
}

pub fn windows_remove(disk: &OsDisk) -> Result<String, String> {
    let n = disk.id.parse::<u32>().map_err(|_| "unexpected disk number")?;
    Ok(removable(disk)
        .iter()
        .map(|p| {
            let guid = if p.kind == PartKind::Store { STORE_TYPE } else { HOME_TYPE };
            format!("\x20 Get-Partition -DiskNumber {n} | Where-Object {{ $_.Offset -eq {} -and $_.Size -eq {} -and $_.GptType -eq '{{{guid}}}' }} | Remove-Partition -Confirm:$false\n", p.offset, p.bytes)
        })
        .collect())
}

pub fn linux_remove(disk: &OsDisk) -> Result<Vec<String>, String> {
    let mut l = vec![];
    for p in removable(disk) {
        let guid = if p.kind == PartKind::Store { STORE_TYPE } else { HOME_TYPE };
        let (d, n, dev) = (&disk.id, p.number, format!("{}{}", disk.part_prefix(), p.number));
        l.push(format!("[ \"$(sfdisk --part-type {d} {n} | tr A-Z a-z)\" = {guid} ] || {{ echo '{dev} is no longer {}' >&2; exit 1; }}", p.kind.label()));
        l.push(format!("! findmnt -rn -S {dev} >/dev/null || {{ echo '{dev} is mounted: unmount it first' >&2; exit 1; }}"));
        l.push(format!("sfdisk --no-reread --delete {d} {n}"));
    }
    if !l.is_empty() {
        l.push(format!("partx -u {}", disk.id));
    }
    Ok(l)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(host: PcHost) -> OsDisk {
        simulated(host).disk.unwrap()
    }
    use crate::pc_dualboot::{simulated, PcHost};

    fn ask(store_gb: u64, home_gb: Option<u64>) -> PartRequest {
        PartRequest { store_gb, home_gb, shared_home: false, adopt: false }
    }

    fn seed() -> Vec<String> {
        [r"C:\it's here\installer.exe", "--makepados-store-seed", "--store", r"C:\T p\store.img"].map(String::from).to_vec()
    }

    #[test]
    fn windows_partitions_go_between_c_and_recovery_and_move_nothing() {
        let before = disk(PcHost::Windows);
        let plan = PartPlan::new(&before, &ask(64, Some(1024))).unwrap();
        let recovery = before.parts[3].offset;
        assert_eq!(plan.create, [
            NewPart { role: Role::Store, offset: recovery - 1088 * GIB, bytes: 64 * GIB },
            NewPart { role: Role::Home, offset: recovery - 1024 * GIB, bytes: 1024 * GIB },
        ]);
        let shrink = plan.shrink.unwrap();
        assert_eq!((shrink.from - shrink.to, plan.fresh_store), (1088 * GIB, true));
        let after = plan.result();
        let kinds: Vec<_> = after.parts.iter().map(|p| (p.number, p.kind)).collect();
        assert_eq!(kinds, [(1, PartKind::Esp), (2, PartKind::Msr), (3, PartKind::Other), (5, PartKind::Store), (6, PartKind::Home), (4, PartKind::Recovery)]);
        assert!(after.parts.windows(2).all(|w| w[0].end() <= w[1].offset), "{after:?}");
        assert_eq!((&after.parts[0], &after.parts[1], &after.parts[5]), (&before.parts[0], &before.parts[1], &before.parts[3]), "ESP, MSR and Recovery stay");

        let PartScript { check, make, undo } = plan.windows(&seed(), r"C:\T\r.store").unwrap();
        for change in ["Resize-Partition", "New-Partition", "Format-Volume", "Start-Process"] {
            assert!(!check.contains(change), "the check only reads: {change}");
        }
        let s = format!("{check}{make}");
        let at = |text: &str| s.rfind(text).unwrap_or_else(|| panic!("{text}\n{s}"));
        let order = [
            "the partitions of disk 0 changed since the check".to_string(),
            "$bl = BitLockerState 'C:'".into(),
            format!("SizeMin -gt {}", shrink.to),
            format!("SizeRemaining -lt {}", 1188 * GIB),
            format!("Resize-Partition -DriveLetter C -Size {}", shrink.to),
            format!("New-Partition -DiskNumber 0 -Offset {} -Size {} -GptType '{{{BASIC_TYPE}}}'", recovery - 1088 * GIB, 64 * GIB),
            format!("New-Partition -DiskNumber 0 -Offset {} -Size {} -GptType '{{{BASIC_TYPE}}}'", recovery - 1024 * GIB, 1024 * GIB),
            format!("NoLetter {}", recovery - 1024 * GIB),
            format!("Part {} | Format-Volume -FileSystem exFAT -NewFileSystemLabel 'MKPHOMEF'", recovery - 1024 * GIB),
            format!("SetTypes ([ordered]@{{ '{}' = '{{{STORE_TYPE}}}'; '{}' = '{{{HOME_TYPE}}}' }})", recovery - 1088 * GIB, recovery - 1024 * GIB),
            "throw 'MKPHOMEF is not as it was made'".into(),
            r"-FilePath 'C:\it''s here\installer.exe'".into(),
            "if (@(0, 3) -contains $w.ExitCode) { $kept = $true }".into(),
            "Get-Content -LiteralPath 'C:\\T\\r.store'".into(),
        ];
        assert!(order.windows(2).all(|w| at(&w[0]) < at(&w[1])), "{s}");
        assert!(s.contains(r#""C:\T p\store.img""#), "{s}");
        for forbidden in ["Remove-Partition ", "Clear-Disk", "Initialize-Disk", "Microsoft\\Boot"] {
            assert!(!s.contains(forbidden), "{forbidden}");
        }
        // BitLocker: each source stands in for one that is missing or says nothing.
        let sources = ["Get-BitLockerVolume -MountPoint $drive", "Win32_EncryptableVolume", "manage-bde -status $drive"].map(|t| check.find(t).unwrap());
        assert!(sources.is_sorted() && check.contains("@('FullyDecrypted', '0') -notcontains $bl"), "{check}");
        assert!(check.contains(r"$LASTEXITCODE -eq 0 -and $said -match '(?m)^\s*Conversion Status:\s*Fully Decrypted\s*$'"), "a volume may be labelled so: {check}");
        // Types the storage service refuses go through diskpart together, once the offsets behind
        // its numbers were read, and never in two runs back to back.
        let diskpart = ["$look | diskpart", "$seen -notmatch", "Start-Sleep -Seconds 15", "$now = @(Get-Partition -DiskNumber 0 |", "if ($now -notcontains $w) { throw", "$set | diskpart"].map(|t| check.find(t).unwrap());
        assert!(diskpart.is_sorted() && check.matches("| diskpart").count() == 2 && check.contains("$was += \"${n}:${o}:$($p.Guid)\"") && check.contains(".Trim('{}')) override\"") && check.contains("-NoDefaultDriveLetter $true"), "{check}");
        // Taken back by GUID; what stays changed is said.
        assert!(undo.contains("$_.Guid -eq $g } | Remove-Partition") && !undo.contains("$_.Offset -eq") && undo.contains("C: stays shrunk from"), "{undo}");
        assert_eq!(make.matches("if ($p.Guid) { $made += $p.Guid }").count(), 2);
        assert!(undo.contains("in @($made | Where-Object { $_ -and -not $kept })"), "no GUID matches nothing: {undo}");
        // Basic Data keeps its type and gets a drive letter, if Windows gave it none.
        let shared = PartPlan::new(&before, &PartRequest { shared_home: true, ..ask(64, Some(100)) }).unwrap();
        let s = shared.windows(&seed(), "r").unwrap().make;
        assert!(s.contains("'MKPMODELS'") && s.contains(".DriveLetter)\" -notmatch '[A-Za-z]') { Add-PartitionAccessPath") && s.contains("SetTypes") && !s.contains(&format!("= '{{{BASIC_TYPE}}}'")), "{s}");
    }

    #[test]
    fn type_guids_are_the_ones_the_kernel_looks_for() {
        use makepad_os_core::gpt::{MAKEPADOS_HOME_TYPE_GUID, MAKEPADOS_STORE_TYPE_GUID};
        for (text, disk) in [(STORE_TYPE, MAKEPADOS_STORE_TYPE_GUID), (HOME_TYPE, MAKEPADOS_HOME_TYPE_GUID)] {
            let mut b: Vec<u8> = text.replace('-', "").as_bytes().chunks(2).map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap()).collect();
            b[..4].reverse();
            b[4..6].reverse();
            b[6..8].reverse();
            assert_eq!(b, disk);
        }
    }

    #[test]
    fn unsafe_requests_are_refused_with_what_to_do() {
        let refuse = |change: &dyn Fn(&mut OsDisk), req: PartRequest, want: &str| {
            let mut d = disk(PcHost::Windows);
            change(&mut d);
            let err = PartPlan::new(&d, &req).unwrap_err();
            assert!(err.contains(want), "{want}: {err}");
        };
        let keep = |_: &mut OsDisk| {};
        refuse(&keep, ask(0, None), "too small");
        refuse(&keep, ask(64, Some(0)), "too small");
        refuse(&keep, ask(u64::MAX, None), "no disk size");
        refuse(&keep, ask(64, Some(1200)), "Windows can shrink its partition by 1200.0 GiB");
        refuse(&keep, ask(64, Some(9000)), "smaller than");
        refuse(&|d| d.os_free = Some(263 * GIB), ask(64, Some(100)), "less than 100.0 GiB would be left");
        refuse(&|d| d.bitlocker = BitLocker::Active("EncryptionInProgress".into()), ask(64, None), "BitLocker is active on the Windows partition (EncryptionInProgress)");
        refuse(&|d| d.gpt = false, ask(64, None), "no GPT");
        refuse(&|d| d.elsewhere = 1, ask(64, None), "Another disk");
        refuse(&|d| d.bus = "SATA".into(), ask(64, None), "directly attached NVMe disk only");
        refuse(&|d| d.bus = "RAID".into(), ask(64, None), "turn RAID/VMD off");
        refuse(&keep, PartRequest { shared_home: true, ..ask(64, None) }, "--shared-home needs");
        let mut exact = disk(PcHost::Windows);
        exact.os_free = Some(264 * GIB);
        (exact.shrinkable, exact.bitlocker) = (None, BitLocker::Unknown);
        assert!(PartPlan::new(&exact, &ask(64, Some(100))).is_ok(), "exactly the margin left; the script asks what an administrator may");
        // `C:` keeps whole 4 KiB blocks wherever it ends.
        let mut odd = disk(PcHost::Windows);
        odd.parts[2].offset += 512;
        odd.parts[2].bytes -= 512;
        odd.os = Some(odd.parts[2].offset);
        assert_eq!(PartPlan::new(&odd, &ask(64, None)).unwrap().shrink.unwrap().to % 4096, 0);
    }

    #[test]
    fn a_second_run_keeps_a_store_only_when_told_and_uses_the_gap() {
        let request = PartRequest { adopt: true, ..ask(64, Some(1024)) };
        let first = PartPlan::new(&disk(PcHost::Windows), &request).unwrap();
        let done = first.result();
        assert!(PartPlan::new(&done, &ask(64, Some(1024))).unwrap_err().contains("--adopt"), "not even one of the same size");
        let again = PartPlan::new(&done, &request).unwrap();
        assert!(again.shrink.is_none() && again.create.is_empty() && !again.fresh_store);
        assert_eq!((again.store, again.result()), (first.store, done.clone()));
        let s = again.windows(&seed(), "r").unwrap().make;
        assert!(!s.contains("Resize-Partition") && !s.contains("New-Partition") && s.contains("Start-Process"), "{s}");
        assert!(again.seed_target().iter().all(|a| a != "--fresh") && first.seed_target().contains(&"--fresh".to_string()));
        // Stopped after the Store: the space C: gave up already is used, not taken twice.
        let mut half = done.clone();
        half.parts.retain(|p| p.kind != PartKind::Home);
        let rest = PartPlan::new(&half, &request).unwrap();
        assert_eq!((rest.shrink, &rest.create[..]), (None, &first.create[1..]));
        // Another size, or two Stores, is a collision.
        assert!(PartPlan::new(&done, &ask(128, None)).unwrap_err().contains("--adopt"));
        assert!(!PartPlan::new(&done, &PartRequest { adopt: true, ..ask(128, None) }).unwrap().fresh_store);
        assert!(PartPlan::new(&done, &PartRequest { shared_home: true, ..request }).unwrap_err().contains("MKPHOMEF"));
        let mut two = done;
        two.parts[0].kind = PartKind::Store;
        assert!(PartPlan::new(&two, &request).unwrap_err().contains("exactly one"));
    }

    #[test]
    fn linux_uses_unallocated_space_only() {
        let d = disk(PcHost::Linux);
        let plan = PartPlan::new(&d, &ask(64, Some(100))).unwrap();
        assert!(plan.shrink.is_none() && plan.create[0].offset == d.parts[1].end());
        let s = plan.linux(&["/opt/it's/installer".into(), "--makepados-store-seed".into()]).unwrap();
        let (undo, s) = (s.undo, format!("{}\n{}", s.check, s.make));
        for want in [
            "blockdev --getsize64 /dev/nvme0n1",
            "[ \"$now\" = '2048:1048576 1050624:1048576000 ' ]",
            "sfdisk --no-reread --append --wipe-partitions always /dev/nvme0n1",
            "type=%s, uuid=%s, name=",
            "rc=0; '/opt/it'\\''s/installer' --makepados-store-seed || rc=$?; case $rc in 0|3) kept=1;; esac; [ $rc -eq 0 ] || exit 1",
            "mkfs.exfat -L MKPHOMEF /dev/nvme0n1p\"$n\"\nblockdev --flushbufs /dev/nvme0n1\nsfdisk --no-reread --part-type /dev/nvme0n1 \"$n\" 4d4b5048-4f4d-4546-8d01-4d414b455041",
        ] {
            assert!(s.contains(want), "{want}\n{s}");
        }
        assert!(undo.starts_with("[ -z \"$made\" ] || {") && undo.contains("sfdisk --no-reread --delete /dev/nvme0n1 \"$n\"") && undo.ends_with("partx -u /dev/nvme0n1 || true; }"), "{undo}");
        // Taken back by a UUID of this run's own, once the table has it: never by the place asked for.
        assert_eq!(s.matches("[ -z \"$n\" ] || made=\"$made $u\"").count(), 2, "both are taken back after a failure: {s}");
        assert!(s.find("--append").unwrap() < s.find("made=\"$made").unwrap() && undo.contains("n=$(part_of \"$u\")") && !undo.contains("start"), "{undo}");
        assert!(s.find("--part-type /dev/nvme0n1 \"$n\"").unwrap() < s.find("--makepados-store-seed").unwrap(), "nothing on the disk can fail once the Store is written: {s}");
        assert!(s.find("mkfs.exfat -V").unwrap() < s.find("--append").unwrap(), "tools are checked first");
        let mut full = d;
        full.parts[1].bytes = full.bytes - full.parts[1].offset - MIB;
        assert!(PartPlan::new(&full, &ask(64, None)).unwrap_err().contains("cannot shrink its own"));
    }

    #[test]
    fn uninstall_deletes_our_types_only() {
        let mut after = PartPlan::new(&disk(PcHost::Windows), &ask(64, Some(100))).unwrap().result();
        after.parts.push(DiskPart { number: 9, offset: 5 * MIB, bytes: MIB, kind: PartKind::new(BASIC_TYPE, "MKPMODELS") });
        let s = windows_remove(&after).unwrap();
        assert_eq!((s.lines().count(), s.matches("Remove-Partition").count()), (2, 2), "{s}");
        assert!(s.lines().all(|l| l.contains(STORE_TYPE) || l.contains(HOME_TYPE)), "{s}");
        let mut linux = PartPlan::new(&disk(PcHost::Linux), &ask(64, None)).unwrap().result();
        let l = linux_remove(&linux).unwrap();
        assert!(l[0].contains("sfdisk --part-type /dev/nvme0n1 3") && l[2] == "sfdisk --no-reread --delete /dev/nvme0n1 3", "{l:?}");
        linux.parts.retain(|p| p.kind != PartKind::Store);
        assert!(linux_remove(&linux).unwrap().is_empty());
    }
}
