//! Host access to an MPFS volume: a container file, or one partition of a
//! GPT disk or disk image. Read-only unless the caller asks for writes, and
//! never outside the byte window it opened.
use crate::{fs::{key, ORPHAN}, fsck, Block, Error, FileType, Inode, Mpfs, MpfsBlockDevice, Rename,
    Superblock, BLOCK_SIZE, ROOT};
use std::{
    collections::{BTreeSet, VecDeque},
    ffi::OsString,
    fs::{self, File, OpenOptions, TryLockError},
    hash::{BuildHasher, RandomState},
    io::{BufRead, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const BS: u64 = BLOCK_SIZE as u64;
const CHUNK: usize = 1 << 20;
/// "MKPHOMEF", 4D4B5048-4F4D-4546-8D01-4D414B455041, as stored on disk.
pub const HOME_TYPE_GUID: [u8; 16] = *b"HPKMMOFE\x8d\x01MAKEPA";

pub const HELP: &str = "\
mpfs: inspect, edit and recover a MakepadOS MPFS volume

usage: mpfs [--rw] [--part N] [--offset BYTES] [--size BYTES] <image> [command args...]
       mpfs format <image> --size <MiB> [--label <name>]

<image> is an .mpfs container, or a GPT disk or image with a MakepadOS home
partition. Without a command an interactive shell starts. Read-only unless --rw.

read:     ls [-l] [path]   cd [path]   pwd   stat <path>   cat <path>   tree [path]   df
          get <path> <host-path>   (also: cp :<path> <host-path>)
          snap list
write:    put <host-path> <path>   (also: cp <host-path> :<path>)
          cp [--reflink] <src> <dst>   mv <src> <dst>   rm <path>   rmdir <path>
          mkdir [-p] <path>   touch <path>   truncate <path> <bytes>   ln -s <target> <link>
          snap create <name>   snap restore <id|name>   snap delete <id>   sync
recovery: check [--scrub]   repair [--dry-run]   rollback   salvage <empty-host-dir>
shell:    help   exit   quit

In the shell, changes become durable at `sync` and at a clean exit.";

/// A `(byte offset, byte length)` window inside a host file or disk.
pub struct WindowBlockDevice {
    file: File,
    offset: u64,
    blocks: u64,
    read_only: bool,
}

impl WindowBlockDevice {
    /// A trailing partial block is not part of the window.
    pub fn new(file: File, offset: u64, len: u64, read_only: bool) -> crate::Result<Self> {
        offset.checked_add(len).ok_or(Error::Invalid)?;
        if len < BS { return Err(Error::Invalid) }
        Ok(Self { file, offset, blocks: len / BS, read_only })
    }

    pub fn offset(&self) -> u64 { self.offset }

    pub fn read_only(&self) -> bool { self.read_only }

    fn seek(&mut self, block: u64) -> crate::Result<()> {
        if block >= self.blocks { return Err(Error::Invalid) }
        // In range, so neither operation can overflow.
        self.file.seek(SeekFrom::Start(self.offset + block * BS)).map_err(|_| Error::Io)?;
        Ok(())
    }
}

impl MpfsBlockDevice for WindowBlockDevice {
    fn block_count(&self) -> u64 { self.blocks }

    fn read_block(&mut self, block: u64, out: &mut Block) -> crate::Result<()> {
        self.seek(block)?;
        self.file.read_exact(out).map_err(|_| Error::Io)
    }

    fn write_block(&mut self, block: u64, data: &Block) -> crate::Result<()> {
        if self.read_only { return Err(Error::Invalid) }
        self.seek(block)?;
        self.file.write_all(data).map_err(|_| Error::Io)
    }

    fn flush(&mut self) -> crate::Result<()> {
        if self.read_only { return Err(Error::Invalid) }
        self.file.sync_data().map_err(|_| Error::Io)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OpenOpts {
    pub rw: bool,
    pub offset: Option<u64>,
    pub size: Option<u64>,
    /// 1-based GPT entry number, to choose among several home partitions.
    pub part: Option<u32>,
}

pub(crate) fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in bytes {
        c ^= b as u32;
        for _ in 0..8 { c = (c >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(c & 1)) }
    }
    !c
}

fn le32(b: &[u8], at: usize) -> u32 { u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) }
fn le64(b: &[u8], at: usize) -> u64 { u64::from_le_bytes(b[at..at + 8].try_into().unwrap()) }

// Raw disks accept only sector-aligned transfers, so every probe reads whole blocks.
fn read_at(file: &mut File, at: u64, len: usize) -> std::io::Result<Vec<u8>> {
    let mut out = vec![0; len.div_ceil(BLOCK_SIZE) * BLOCK_SIZE];
    file.seek(SeekFrom::Start(at))?;
    let mut n = 0;
    while n < out.len() {
        match file.read(&mut out[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    out.truncate(n.min(len));
    Ok(out)
}

/// The window of the home partition, or `None` when the disk has no GPT.
fn gpt_window(file: &mut File, len: Option<u64>, part: Option<u32>) -> Result<Option<(u64, u64)>, String> {
    let head = read_at(file, 0, 2 * BLOCK_SIZE).map_err(|e| format!("read failed: {e}"))?;
    let Some(sector) = [512usize, 4096].into_iter()
        .find(|&s| head.get(s..s + 8) == Some(&b"EFI PART"[..])) else { return Ok(None) };
    let bad = |what: &str| format!("GPT {what}; refusing to guess (use --offset and --size)");
    let header = head.get(sector..sector * 2).ok_or_else(|| bad("header is truncated"))?;
    let size = le32(header, 12) as usize;
    if !(92..=sector).contains(&size) { return Err(bad("header size is invalid")) }
    let mut zeroed = header[..size].to_vec();
    zeroed[16..20].fill(0);
    if crc32_ieee(&zeroed) != le32(header, 16) { return Err(bad("header CRC does not match")) }
    let (first_usable, last_usable) = (le64(header, 40), le64(header, 48));
    let (count, entry) = (le32(header, 80) as usize, le32(header, 84) as usize);
    // 16384 entries is far past any real table and bounds the allocation.
    if count > 16384 || !(128..=4096).contains(&entry) { return Err(bad("entry table is implausible")) }
    let at = le64(header, 72).checked_mul(sector as u64).ok_or_else(|| bad("entry table is out of range"))?;
    let table = read_at(file, at, count * entry).map_err(|e| format!("read failed: {e}"))?;
    if table.len() != count * entry || crc32_ieee(&table) != le32(header, 88) {
        return Err(bad("entry table CRC does not match"));
    }
    let used: Vec<(u32, [u8; 16], u64, u64)> = table.chunks_exact(entry).enumerate()
        .filter(|(_, e)| e[..16] != [0; 16])
        .map(|(i, e)| (i as u32 + 1, e[..16].try_into().unwrap(), le64(e, 32), le64(e, 40)))
        .collect();
    let homes: Vec<_> = used.iter().filter(|e| e.1 == HOME_TYPE_GUID).collect();
    let numbers = || homes.iter().map(|e| e.0.to_string()).collect::<Vec<_>>().join(", ");
    let &&(number, _, first, last) = match part {
        Some(n) => homes.iter().find(|e| e.0 == n)
            .ok_or_else(|| format!("partition {n} is not a MakepadOS home partition"))?,
        None => match homes.as_slice() {
            [] => return Err("no MakepadOS home partition on this disk".into()),
            [one] => one,
            _ => return Err(format!("several home partitions ({}); choose one with --part", numbers())),
        },
    };
    if first > last || first < first_usable || last > last_usable {
        return Err(bad("home partition lies outside the usable range"));
    }
    if used.iter().any(|e| e.0 != number && e.2 <= last && first <= e.3) {
        return Err(bad("home partition overlaps another partition"));
    }
    let range = (last - first).checked_add(1)
        .and_then(|n| Some((first.checked_mul(sector as u64)?, n.checked_mul(sector as u64)?)))
        .ok_or_else(|| bad("home partition is out of range"))?;
    if len.is_some_and(|len| range.0.checked_add(range.1).is_none_or(|end| end > len)) {
        return Err(bad("home partition reaches past the end of the image"));
    }
    Ok(Some(range))
}

fn lock(file: &File, rw: bool) -> Result<(), String> {
    match if rw { file.try_lock() } else { file.try_lock_shared() } {
        Err(TryLockError::WouldBlock) => Err("the image is in use by another process".into()),
        // Some raw devices cannot be locked at all.
        _ => Ok(()),
    }
}

/// Finds the volume in `path`: an explicit window, a container, or a GPT partition.
pub fn open_target(path: &Path, opts: OpenOpts) -> Result<WindowBlockDevice, String> {
    let mut file = OpenOptions::new().read(true).write(opts.rw).open(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    lock(&file, opts.rw)?;
    // Some disk devices report no length.
    let len = file.seek(SeekFrom::End(0)).ok().filter(|&n| n > 0);
    let (offset, size) = if opts.offset.is_some() || opts.size.is_some() {
        if opts.part.is_some() { return Err("--part cannot be combined with --offset or --size".into()) }
        let offset = opts.offset.unwrap_or(0);
        let size = opts.size.or_else(|| len?.checked_sub(offset))
            .ok_or("cannot tell how long the window is; pass --size")?;
        if len.is_some_and(|len| offset.checked_add(size).is_none_or(|end| end > len)) {
            return Err("the window reaches past the end of the image".into());
        }
        (offset, size)
    } else {
        let head = read_at(&mut file, 0, 4 * BLOCK_SIZE).map_err(|e| format!("read failed: {e}"))?;
        if head.chunks(BLOCK_SIZE).any(|slot| slot.starts_with(b"MPFS0001")) {
            if opts.part.is_some() { return Err("--part given, but this is a container, not a GPT disk".into()) }
            (0, len.ok_or("cannot tell how long the device is; pass --size")?)
        } else {
            gpt_window(&mut file, len, opts.part)?.ok_or(
                "no MPFS superblock and no GPT (to recover a volume with a destroyed superblock ring, \
                 pass --offset and --size)")?
        }
    };
    WindowBlockDevice::new(file, offset, size, !opts.rw).map_err(|_| "the window is smaller than one block".into())
}

fn now_ns() -> i64 { ns(SystemTime::now()) }

fn ns(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// Creates a new container file. An existing path is never overwritten.
pub fn format_container(path: &Path, mib: u64, label: &str) -> Result<(), String> {
    let len = mib.checked_mul(1 << 20).filter(|&n| n > 0).ok_or("--size is out of range")?;
    if label.len() > 64 || label.contains('\0') { return Err("the label is limited to 64 bytes".into()) }
    let file = OpenOptions::new().read(true).write(true).create_new(true).open(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    let result = (|| {
        lock(&file, true)?;
        file.set_len(len).map_err(|e| format!("cannot size the image: {e}"))?;
        let dev = WindowBlockDevice::new(file, 0, len, false).map_err(describe)?;
        let mut uuid = [0; 16];
        // RandomState is seeded by the OS, which is all a volume id needs.
        for half in uuid.chunks_mut(8) {
            half.copy_from_slice(&RandomState::new().hash_one(now_ns()).to_le_bytes());
        }
        Mpfs::format(dev, uuid, label).map(drop).map_err(describe)
    })();
    if result.is_err() { let _ = fs::remove_file(path); }
    result
}

fn describe(e: Error) -> String {
    match e {
        Error::Io => "I/O error",
        Error::Corrupt => "the volume is damaged (try `check`)",
        Error::Invalid => "invalid operation",
        Error::NotFound => "not found",
        Error::Exists => "already exists",
        Error::NoSpace => "no space left on the volume",
        Error::TooLarge => "too large",
        Error::NotDirectory => "not a directory",
        Error::IsDirectory => "is a directory",
        Error::NotEmpty => "directory not empty",
        Error::Busy => "busy",
        Error::NeedsRemount => "a commit was interrupted; reopen the volume",
    }.into()
}

fn output(e: std::io::Error) -> String { format!("output failed: {e}") }

/// Names come from the volume; keep control characters away from the terminal.
fn shown(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { c.escape_default().to_string() } else { c.to_string() })
        .collect()
}

/// UTC, `YYYY-MM-DD HH:MM`.
fn date(ns: i64) -> String {
    let secs = ns.div_euclid(1_000_000_000);
    let days = secs.div_euclid(86400) + 719468;
    let secs = secs.rem_euclid(86400);
    let era = days.div_euclid(146097);
    let doe = days.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}", secs / 3600, secs / 60 % 60)
}

fn mode_string(inode: &Inode) -> String {
    let mut s = String::from(match inode.kind {
        FileType::File => "-",
        FileType::Directory => "d",
        FileType::Symlink => "l",
    });
    for i in (0..9).rev() {
        s.push(if inode.mode & (1 << i) != 0 { ['x', 'w', 'r'][i % 3] } else { '-' });
    }
    s
}

/// A name from the volume as one host path component, or `None` if it could
/// leave the destination directory.
pub(crate) fn host_component(name: &str) -> Option<String> {
    if matches!(name, "" | "." | "..") || name.contains(['/', '\0']) { return None }
    let mut safe = String::new();
    if cfg!(windows) {
        for c in name.chars() {
            if c.is_control() || "<>:\"\\|?*".contains(c) {
                safe.push_str(&format!("%{:02X}", c as u32));
            } else {
                safe.push(c);
            }
        }
        let stem = safe.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        let port = stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.ends_with(|c: char| c.is_ascii_digit());
        if port || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") { safe.insert(0, '_') }
        if safe.ends_with(['.', ' ']) { safe.push('_') }
    } else {
        safe.push_str(name);
    }
    let mut parts = Path::new(&safe).components();
    let one = matches!((parts.next(), parts.next()), (Some(Component::Normal(_)), None));
    one.then_some(safe)
}

/// Writes one salvaged file under `root` without following links or replacing
/// anything; names the host cannot tell apart get a numeric suffix.
pub(crate) fn salvage_file(root: &Path, path: &str, bytes: &[u8]) -> Result<(), String> {
    let parts = path.strip_prefix('/').unwrap_or(path).split('/')
        .map(host_component).collect::<Option<Vec<_>>>()
        .ok_or_else(|| format!("refused unsafe path {}", shown(path)))?;
    let (name, dirs) = parts.split_last().ok_or("refused an empty path")?;
    let failed = |e: std::io::Error| format!("{}: {e}", shown(path));
    let mut at = root.to_path_buf();
    let suffixed = |name: &str, n: u32| if n == 0 { name.into() } else { format!("{name}.~{n}") };
    for dir in dirs {
        let mut n = 0;
        loop {
            let next = at.join(suffixed(dir, n));
            match fs::symlink_metadata(&next) {
                Ok(m) if m.is_dir() => { at = next; break }
                Ok(_) => n += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&next).map_err(failed)?;
                    at = next;
                    break
                }
                Err(e) => return Err(failed(e)),
            }
        }
    }
    let mut n = 0;
    loop {
        match OpenOptions::new().write(true).create_new(true).open(at.join(suffixed(name, n))) {
            Ok(mut file) => return file.write_all(bytes).map_err(failed),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(failed(e)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecOutcome {
    Continue,
    /// The command ran and found problems.
    Issues,
    Exit,
}

enum Volume {
    Mounted(Box<Mpfs<WindowBlockDevice>>),
    /// Mounting failed; recovery still works on the window.
    Raw(WindowBlockDevice, Error),
    Gone,
}

fn mount(mut dev: WindowBlockDevice) -> Volume {
    if let Err(e) = Mpfs::mount(&mut dev) { return Volume::Raw(dev, e) }
    Mpfs::mount(dev).map_or(Volume::Gone, |fs| Volume::Mounted(Box::new(fs)))
}

/// Where a path leads.
struct Walk {
    parent: u64,
    /// Empty when the path ends in `/`, `.` or `..`, which name no entry to change.
    name: String,
    inode: Option<Inode>,
    /// Canonical components from the root.
    path: Vec<String>,
}

pub struct MpfsSession {
    volume: Volume,
    image: PathBuf,
    cwd: Vec<String>,
    /// Changes not yet committed.
    dirty: bool,
}

impl MpfsSession {
    pub fn open(path: &Path, opts: OpenOpts) -> Result<Self, String> {
        let dev = open_target(path, opts)?;
        Ok(Self { volume: mount(dev), image: path.into(), cwd: Vec::new(), dirty: false })
    }

    pub fn cwd(&self) -> String { format!("/{}", self.cwd.join("/")) }

    fn dev(&mut self) -> Result<&mut WindowBlockDevice, String> {
        match &mut self.volume {
            Volume::Mounted(fs) => Ok(&mut fs.dev),
            Volume::Raw(dev, _) => Ok(dev),
            Volume::Gone => Err("the device is no longer readable; reopen the image".into()),
        }
    }

    fn fs(&mut self) -> Result<&mut Mpfs<WindowBlockDevice>, String> {
        match &mut self.volume {
            Volume::Mounted(fs) => Ok(fs),
            Volume::Raw(_, e) => Err(format!("cannot mount: {} (check, rollback and salvage still work)", describe(*e))),
            Volume::Gone => Err("the device is no longer readable; reopen the image".into()),
        }
    }

    fn writable(&mut self) -> Result<(), String> {
        if self.dev()?.read_only() { return Err("read-only: reopen with --rw to change the volume".into()) }
        Ok(())
    }

    fn change(&mut self) -> Result<&mut Mpfs<WindowBlockDevice>, String> {
        self.writable()?;
        self.dirty = true;
        self.fs()
    }

    /// Commits pending changes. Dropping a session without this discards them.
    pub fn finish(&mut self) -> Result<(), String> {
        if !self.dirty { return Ok(()) }
        self.fs()?.commit_txg().map_err(|e| format!("commit failed: {}", describe(e)))?;
        self.dirty = false;
        Ok(())
    }

    fn walk(&mut self, path: &str, follow: bool) -> Result<Walk, String> {
        let cwd = self.cwd.clone();
        let fs = self.fs()?;
        let fail = |e| format!("{}: {}", shown(path), describe(e));
        let mut stack: Vec<(String, u64)> = Vec::new();
        if !path.starts_with('/') {
            for name in cwd {
                let dir = stack.last().map_or(ROOT, |d| d.1);
                let inode = fs.lookup(dir, &name).map_err(|e| format!("current directory: {}", describe(e)))?;
                stack.push((name, inode.ino));
            }
        }
        let split = |p: &str| p.split('/').filter(|c| !c.is_empty()).map(String::from).collect::<VecDeque<_>>();
        let mut todo = split(path);
        let mut links = 0;
        while let Some(name) = todo.pop_front() {
            if name == "." { continue }
            if name == ".." { stack.pop(); continue }
            let dir = stack.last().map_or(ROOT, |d| d.1);
            let last = todo.is_empty();
            let inode = match fs.lookup(dir, &name) {
                Ok(inode) => inode,
                Err(Error::NotFound) if last && !path.ends_with('/') => {
                    let mut full: Vec<_> = stack.into_iter().map(|d| d.0).collect();
                    full.push(name.clone());
                    return Ok(Walk { parent: dir, name, inode: None, path: full })
                }
                Err(e) => return Err(fail(e)),
            };
            if inode.kind == FileType::Symlink && (!last || follow || path.ends_with('/')) {
                links += 1;
                // The usual loop limit.
                if links > 40 { return Err(format!("{}: too many symbolic links", shown(path))) }
                let target = fs.readlink(inode.ino).map_err(fail)?;
                if target.starts_with('/') { stack.clear() }
                let mut next = split(&target);
                next.append(&mut todo);
                todo = next;
                continue
            }
            if last {
                if path.ends_with('/') && inode.kind != FileType::Directory { return Err(fail(Error::NotDirectory)) }
                let mut full: Vec<_> = stack.into_iter().map(|d| d.0).collect();
                full.push(name.clone());
                let name = if path.ends_with('/') { String::new() } else { name };
                return Ok(Walk { parent: dir, name, inode: Some(inode), path: full })
            }
            if inode.kind != FileType::Directory { return Err(fail(Error::NotDirectory)) }
            stack.push((name, inode.ino));
        }
        let ino = stack.last().map_or(ROOT, |d| d.1);
        let parent = stack.len().checked_sub(2).map_or(ROOT, |i| stack[i].1);
        let inode = fs.stat(ino).map_err(fail)?;
        Ok(Walk { parent, name: String::new(), inode: Some(inode), path: stack.into_iter().map(|d| d.0).collect() })
    }

    fn existing(&mut self, path: &str, follow: bool) -> Result<(Walk, Inode), String> {
        let walk = self.walk(path, follow)?;
        let inode = walk.inode.clone().ok_or_else(|| format!("{}: not found", shown(path)))?;
        Ok((walk, inode))
    }

    fn file(&mut self, path: &str) -> Result<Inode, String> {
        let inode = self.existing(path, true)?.1;
        if inode.kind != FileType::File { return Err(format!("{}: not a regular file", shown(path))) }
        Ok(inode)
    }

    /// The entry a path names, for commands that move or remove it.
    fn entry(&mut self, path: &str) -> Result<(Walk, Inode), String> {
        let (walk, inode) = self.existing(path, false)?;
        if walk.name.is_empty() { return Err(format!("{}: not a removable entry", shown(path))) }
        Ok((walk, inode))
    }

    /// Where a copy or move lands: inside `path` if that is a directory.
    fn destination(&mut self, path: &str, source_name: &str, follow: bool) -> Result<(u64, String, Option<Inode>), String> {
        let mut walk = self.walk(path, true)?;
        if let Some(dir) = walk.inode.as_ref().filter(|i| i.kind == FileType::Directory) {
            let dir = dir.ino;
            let found = match self.fs()?.lookup(dir, source_name) {
                Ok(inode) => Some(inode),
                Err(Error::NotFound) => None,
                Err(e) => return Err(format!("{}: {}", shown(source_name), describe(e))),
            };
            return Ok((dir, source_name.into(), found))
        }
        if !follow { walk = self.walk(path, false)? }
        if walk.name.is_empty() { return Err(format!("{}: not a file name", shown(path))) }
        Ok((walk.parent, walk.name, walk.inode))
    }

    /// Builds a file under a spare name and renames it over `name` when
    /// complete, so a failure leaves the old file as it was.
    fn replace(&mut self, dir: u64, name: &str, old: Option<Inode>,
        make: impl FnOnce(&mut Mpfs<WindowBlockDevice>, &str) -> Result<u64, String>) -> Result<(), String> {
        if old.as_ref().is_some_and(|i| i.kind == FileType::Directory) {
            return Err(format!("{}: is a directory", shown(name)));
        }
        let fs = self.change()?;
        let mut n = 0u64;
        let temp = loop {
            let temp = format!(".mpfs-tmp-{n}");
            match fs.lookup(dir, &temp) {
                Err(Error::NotFound) => break temp,
                Err(e) => return Err(describe(e)),
                Ok(_) => n += 1,
            }
        };
        let result = make(fs, &temp).and_then(|ino| {
            if let Some(old) = &old { fs.chmod(ino, old.mode).map_err(describe)?; }
            fs.rename(dir, &temp, dir, name, Rename::Replace).map_err(describe)
        });
        if result.is_err() { let _ = fs.unlink(dir, &temp); }
        result.map_err(|e| format!("{}: {e}", shown(name)))
    }

    fn put(&mut self, host: &str, path: &str) -> Result<(), String> {
        self.writable()?;
        let failed = |e: std::io::Error| format!("{host}: {e}");
        let meta = fs::metadata(host).map_err(failed)?;
        if !meta.is_file() { return Err(format!("{host}: not a regular file")) }
        if self.is_image(Path::new(host)) { return Err("refusing to copy the image into itself".into()) }
        let mut source = File::open(host).map_err(failed)?;
        let host_name = Path::new(host).file_name().and_then(|n| n.to_str()).unwrap_or("");
        let (dir, name, old) = self.destination(path, host_name, true)?;
        let mtime = meta.modified().map_or_else(|_| now_ns(), ns);
        self.replace(dir, &name, old, |fs, temp| {
            let ino = fs.create_file(dir, temp, 0o644).map_err(describe)?;
            copy_into(fs, ino, |_, buf, _| source.read(buf).map_err(failed))?;
            fs.utimens(ino, mtime, mtime).map_err(describe)?;
            Ok(ino)
        })
    }

    fn copy(&mut self, from: &str, to: &str, reflink: bool) -> Result<(), String> {
        self.writable()?;
        let source = self.file(from)?;
        let source_name = self.walk(from, false)?.name;
        let (dir, name, old) = self.destination(to, &source_name, true)?;
        if old.as_ref().is_some_and(|i| i.ino == source.ino) { return Err("source and destination are the same file".into()) }
        self.replace(dir, &name, old, |fs, temp| {
            if reflink { return fs.reflink(source.ino, dir, temp).map_err(describe) }
            let ino = fs.create_file(dir, temp, source.mode).map_err(describe)?;
            copy_into(fs, ino, |fs, buf, at| fs.read(source.ino, at, buf).map_err(describe))?;
            fs.utimens(ino, source.atime_ns, source.mtime_ns).map_err(describe)?;
            Ok(ino)
        })
    }

    fn is_image(&self, path: &Path) -> bool {
        matches!((fs::canonicalize(path), fs::canonicalize(&self.image)), (Ok(a), Ok(b)) if a == b)
    }

    fn stream(&mut self, inode: &Inode, out: &mut dyn Write) -> Result<(), String> {
        let fs = self.fs()?;
        let mut buf = vec![0; inode.size.min(CHUNK as u64) as usize];
        let mut at = 0;
        while at < inode.size {
            let n = fs.read(inode.ino, at, &mut buf).map_err(describe)?;
            if n == 0 { return Err(describe(Error::Corrupt)) }
            out.write_all(&buf[..n]).map_err(output)?;
            at += n as u64;
        }
        Ok(())
    }

    fn get(&mut self, path: &str, host: &str) -> Result<(), String> {
        let inode = self.file(path)?;
        let mut target = PathBuf::from(host);
        if target.is_dir() {
            let name = self.walk(path, false)?.name;
            target.push(host_component(&name).ok_or_else(|| format!("{}: unsafe host name", shown(&name)))?);
        }
        if self.is_image(&target) { return Err("refusing to overwrite the image".into()) }
        let failed = |e: std::io::Error| format!("{}: {e}", target.display());
        // Written beside the target, so a failed read never truncates it.
        let mut part = OsString::from(&target);
        part.push(format!(".mpfs-part-{}", std::process::id()));
        let mut file = OpenOptions::new().write(true).create_new(true).open(&part).map_err(failed)?;
        let result = self.stream(&inode, &mut file).and_then(|()| {
            if inode.mtime_ns > 0 {
                let _ = file.set_modified(UNIX_EPOCH + Duration::from_nanos(inode.mtime_ns as u64));
            }
            drop(file);
            fs::rename(&part, &target).map_err(failed)
        });
        if result.is_err() { let _ = fs::remove_file(&part); }
        result
    }

    fn list(&mut self, path: &str, long: bool, out: &mut dyn Write) -> Result<(), String> {
        // `ls -l link` describes the link; a plain `ls link` lists its target.
        let (walk, inode) = self.existing(path, !long)?;
        let fs = self.fs()?;
        let rows = if inode.kind == FileType::Directory {
            fs.readdir(inode.ino, None, usize::MAX).map_err(describe)?.into_iter()
                .map(|e| (e.name, e.ino)).collect()
        } else {
            vec![(walk.name, inode.ino)]
        };
        for (name, ino) in rows {
            let inode = fs.stat(ino).map_err(describe)?;
            let slash = if inode.kind == FileType::Directory { "/" } else { "" };
            if !long {
                writeln!(out, "{}{slash}", shown(&name)).map_err(output)?;
                continue
            }
            write!(out, "{} {:>3} {:>5} {:>5} {:>12} {}  {}{slash}", mode_string(&inode), inode.nlink,
                inode.uid, inode.gid, inode.size, date(inode.mtime_ns), shown(&name)).map_err(output)?;
            if inode.kind == FileType::Symlink {
                write!(out, " -> {}", shown(&fs.readlink(ino).map_err(describe)?)).map_err(output)?;
            }
            writeln!(out).map_err(output)?;
        }
        Ok(())
    }

    fn tree(&mut self, path: &str, out: &mut dyn Write) -> Result<(), String> {
        let (_, inode) = self.existing(path, true)?;
        if inode.kind != FileType::Directory { return Err(format!("{}: not a directory", shown(path))) }
        let fs = self.fs()?;
        writeln!(out, "{}", shown(path)).map_err(output)?;
        let mut seen = BTreeSet::from([inode.ino]);
        let children = |fs: &mut Mpfs<WindowBlockDevice>, dir, depth| -> Result<_, String> {
            let entries = fs.readdir(dir, None, usize::MAX).map_err(describe)?;
            Ok(entries.into_iter().rev().map(move |e| (e, depth)))
        };
        let mut work: Vec<_> = children(fs, inode.ino, 1)?.collect();
        while let Some((entry, depth)) = work.pop() {
            let dir = entry.kind == FileType::Directory;
            writeln!(out, "{:indent$}{}{}", "", shown(&entry.name), if dir { "/" } else { "" }, indent = depth * 2)
                .map_err(output)?;
            // A damaged volume must not send the listing round a cycle.
            if dir && seen.insert(entry.ino) { work.extend(children(fs, entry.ino, depth + 1)?) }
        }
        Ok(())
    }

    fn stat(&mut self, path: &str, out: &mut dyn Write) -> Result<(), String> {
        let (walk, inode) = self.existing(path, false)?;
        let target = match inode.kind {
            FileType::Symlink => format!(" -> {}", shown(&self.fs()?.readlink(inode.ino).map_err(describe)?)),
            _ => String::new(),
        };
        let kind = match inode.kind {
            FileType::File => "file",
            FileType::Directory => "directory",
            FileType::Symlink => "symlink",
        };
        writeln!(out, "path: /{}{target}\ntype: {kind}\ninode: {}\nmode: {:04o}\nowner: {}:{}\nlinks: {}\n\
            size: {}\nblocks: {}\nborn: {}\nmodified: {}\nchanged: {}\naccessed: {}",
            shown(&walk.path.join("/")), inode.ino, inode.mode, inode.uid, inode.gid, inode.nlink, inode.size,
            inode.blocks, date(inode.btime_ns), date(inode.mtime_ns), date(inode.ctime_ns), date(inode.atime_ns))
            .map_err(output)?;
        if inode.flags & fsck::DATA_LOSS != 0 {
            writeln!(out, "warning: repair replaced unreadable parts of this file with zeros").map_err(output)?;
        }
        Ok(())
    }

    fn mkdir(&mut self, path: &str, parents: bool) -> Result<(), String> {
        self.writable()?;
        let mut ends: Vec<usize> = if parents {
            path.match_indices('/').map(|(i, _)| i).filter(|&i| i > 0).collect()
        } else {
            Vec::new()
        };
        ends.push(path.len());
        for end in ends {
            let prefix = path[..end].trim_end_matches('/');
            if prefix.is_empty() { continue }
            let walk = self.walk(prefix, parents)?;
            match walk.inode {
                None => {
                    let fs = self.change()?;
                    fs.mkdir(walk.parent, &walk.name, 0o755).and_then(|ino| stamp(fs, ino))
                        .map_err(|e| format!("{}: {}", shown(prefix), describe(e)))?;
                }
                Some(inode) if parents && inode.kind == FileType::Directory => {}
                Some(_) => return Err(format!("{}: already exists", shown(prefix))),
            }
        }
        Ok(())
    }

    fn snapshot(&mut self, args: &[&str], out: &mut dyn Write) -> Result<(), String> {
        match args {
            ["list"] => {
                for s in self.fs()?.snapshot_list().map_err(describe)? {
                    writeln!(out, "{:>4}  txg {:<6} {}  {}", s.id, s.txg, date(s.created_ns), shown(&s.name))
                        .map_err(output)?;
                }
            }
            ["create", name] => {
                let id = self.change()?.snapshot_create(name, now_ns()).map_err(describe)?;
                writeln!(out, "snapshot {id} created").map_err(output)?;
            }
            ["restore", which] => {
                self.writable()?;
                let all = self.fs()?.snapshot_list().map_err(describe)?;
                let id = match which.parse::<u64>().ok().filter(|id| all.iter().any(|s| s.id == *id)) {
                    Some(id) => id,
                    None => {
                        let named: Vec<_> = all.iter().filter(|s| s.name == *which).map(|s| s.id).collect();
                        match named[..] {
                            [id] => id,
                            [] => return Err(format!("no snapshot {}", shown(which))),
                            _ => return Err(format!("several snapshots are named {}; use an id: {named:?}", shown(which))),
                        }
                    }
                };
                self.change()?.snapshot_restore(id).map_err(describe)?;
                writeln!(out, "restored snapshot {id}").map_err(output)?;
            }
            ["delete", id] => {
                let id = id.parse().map_err(|_| "snap delete takes a numeric id")?;
                self.change()?.snapshot_delete(id).map_err(describe)?;
            }
            _ => return Err("usage: snap list | create <name> | restore <id|name> | delete <id>".into()),
        }
        Ok(())
    }

    fn check(&mut self, scrub: bool, out: &mut dyn Write) -> Result<ExecOutcome, String> {
        let pending = self.dirty;
        let dev = self.dev()?;
        let report = fsck::check(dev, scrub);
        // A torn slot is what a power cut leaves behind: reported, not an error.
        let mut torn = Vec::new();
        let mut current: Option<Superblock> = None;
        let mut page = [0; BLOCK_SIZE];
        for slot in 0..crate::format::SLOTS {
            match Superblock::slot(dev, slot) {
                Ok(sb) if sb.txg == report.txg => current = Some(sb),
                Ok(_) => {}
                Err(_) if dev.read_block(slot, &mut page).is_err() || page.starts_with(b"MPFS0001") => torn.push(slot),
                Err(_) => {}
            }
        }
        let orphans = current.as_ref().and_then(|sb| {
            let mut fs = Mpfs::from_superblock(&mut *dev, sb.clone());
            let prefix = key(0, ORPHAN, &[]);
            fs.range(crate::format::FS, sb.fs_tree_root, &prefix, false, &prefix, usize::MAX, None).ok()
        });
        let text = (|| -> std::io::Result<()> {
            if pending { writeln!(out, "note: uncommitted changes are not checked (run sync first)")? }
            match &current {
                Some(sb) => writeln!(out, "superblock generation {}: {} of {} blocks in use{}", sb.txg,
                    sb.used_blocks, sb.total_blocks, if scrub { ", file data scrubbed" } else { "" })?,
                None => writeln!(out, "no valid superblock")?,
            }
            for slot in torn { writeln!(out, "note: superblock slot {slot} is damaged and was ignored")? }
            if let Some(rows) = orphans { writeln!(out, "orphans awaiting cleanup: {}", rows.len())? }
            writeln!(out, "structure, refcount and free-tree errors: {}", report.errors)?;
            writeln!(out, "double allocations: {}\nleaked blocks: {}", report.double_allocations, report.leaked_blocks)?;
            for path in &report.corrupt_paths { writeln!(out, "damaged data: {}", shown(path))? }
            writeln!(out, "{}", if report.clean() { "clean" } else { "NOT CLEAN" })
        })();
        text.map_err(output)?;
        Ok(if report.clean() { ExecOutcome::Continue } else { ExecOutcome::Issues })
    }

    /// Runs a writing recovery pass on the window, then mounts the result.
    fn recover<T>(&mut self, pass: impl FnOnce(&mut WindowBlockDevice) -> crate::Result<T>) -> Result<T, String> {
        self.writable()?;
        self.finish()?;
        let mut dev = match std::mem::replace(&mut self.volume, Volume::Gone) {
            Volume::Mounted(fs) => fs.into_device(),
            Volume::Raw(dev, _) => dev,
            Volume::Gone => return Err("the device is no longer readable; reopen the image".into()),
        };
        let result = pass(&mut dev);
        self.volume = mount(dev);
        result.map_err(describe)
    }

    fn repair(&mut self, dry_run: bool, out: &mut dyn Write) -> Result<(), String> {
        let report = if dry_run {
            fsck::repair(self.dev()?, true).map_err(describe)?
        } else {
            self.recover(|dev| fsck::repair(dev, false))?
        };
        let (verb, commit) = if report.dry_run { ("would reconnect", "would commit") } else { ("reconnected", "committed") };
        for ino in &report.recovered { writeln!(out, "{verb} inode {ino} under /lost+found").map_err(output)?; }
        for path in &report.corrupt_paths {
            writeln!(out, "unreadable data replaced by zeros{}: {}", if report.dry_run { " (planned)" } else { "" },
                shown(path)).map_err(output)?;
        }
        writeln!(out, "{commit} a rebuilt transaction, generation {}", report.txg).map_err(output)
    }

    fn salvage(&mut self, host: &str, out: &mut dyn Write) -> Result<ExecOutcome, String> {
        let root = Path::new(host);
        let failed = |e: std::io::Error| format!("{host}: {e}");
        fs::create_dir_all(root).map_err(failed)?;
        // An empty destination holds no link that could redirect a write.
        if fs::read_dir(root).map_err(failed)?.next().is_some() {
            return Err(format!("{host}: the salvage directory must be empty"));
        }
        if self.dirty { writeln!(out, "note: uncommitted changes are not salvaged").map_err(output)?; }
        let (mut files, mut bytes, mut problems) = (0u64, 0u64, Vec::new());
        let report = fsck::salvage(self.dev()?, &mut |path, data| {
            match salvage_file(root, path, data) {
                Ok(()) => { files += 1; bytes += data.len() as u64 }
                Err(e) => problems.push(e),
            }
        });
        for problem in &problems { writeln!(out, "not written: {problem}").map_err(output)?; }
        writeln!(out, "salvaged {files} files, {bytes} bytes; {} records or files unreadable, {} damaged nodes",
            report.skipped, report.damaged_nodes).map_err(output)?;
        let whole = problems.is_empty() && report.skipped == 0 && report.damaged_nodes == 0;
        Ok(if whole { ExecOutcome::Continue } else { ExecOutcome::Issues })
    }

    /// Runs one command given as words, the form both the CLI and the shell use.
    pub fn exec(&mut self, words: &[&str], out: &mut dyn Write) -> Result<ExecOutcome, String> {
        let Some((&command, args)) = words.split_first() else { return Ok(ExecOutcome::Continue) };
        match (command, args) {
            ("exit" | "quit", []) => return Ok(ExecOutcome::Exit),
            ("help", []) => writeln!(out, "{HELP}").map_err(output)?,
            ("pwd", []) => writeln!(out, "{}", shown(&self.cwd())).map_err(output)?,
            ("cd", [] | [_]) => {
                let (walk, inode) = self.existing(args.first().copied().unwrap_or("/"), true)?;
                if inode.kind != FileType::Directory { return Err(format!("{}: not a directory", shown(args[0]))) }
                self.cwd = walk.path;
            }
            ("ls", _) => {
                let long = args.first() == Some(&"-l");
                match &args[long as usize..] {
                    [] => self.list(".", long, out)?,
                    [path] => self.list(path, long, out)?,
                    _ => return Err("usage: ls [-l] [path]".into()),
                }
            }
            ("tree", [] | [_]) => self.tree(args.first().copied().unwrap_or("."), out)?,
            ("stat", [path]) => self.stat(path, out)?,
            ("cat", [path]) => {
                let inode = self.file(path)?;
                self.stream(&inode, out)?;
            }
            ("df", []) => {
                let s = self.fs()?.statfs();
                writeln!(out, "label: {}\ngeneration: {}\ntotal: {} bytes\nused: {} bytes\nfree: {} bytes",
                    shown(&s.label), s.txg, s.total_blocks * BS, (s.total_blocks - s.free_blocks) * BS,
                    s.free_blocks * BS).map_err(output)?;
            }
            ("get", [path, host]) => self.get(path, host)?,
            ("put", [host, path]) => self.put(host, path)?,
            ("cp", _) => {
                let reflink = args.first() == Some(&"--reflink");
                let [from, to] = args[reflink as usize..] else { return Err("usage: cp [--reflink] <src> <dst>".into()) };
                // A `:` prefix on one side only marks the volume side of a host transfer.
                match (from.strip_prefix(':'), to.strip_prefix(':')) {
                    (Some(_), None) | (None, Some(_)) if reflink => return Err("--reflink works within the volume".into()),
                    (Some(from), None) => self.get(from, to)?,
                    (None, Some(to)) => self.put(from, to)?,
                    (a, b) => self.copy(a.unwrap_or(from), b.unwrap_or(to), reflink)?,
                }
            }
            ("mv", [from, to]) => {
                self.writable()?;
                let (source, _) = self.entry(from)?;
                let (dir, name, _) = self.destination(to, &source.name, false)?;
                self.change()?.rename(source.parent, &source.name, dir, &name, Rename::Replace).map_err(describe)?;
            }
            ("rm" | "rmdir", [path]) => {
                self.writable()?;
                let (walk, _) = self.entry(path)?;
                let fs = self.change()?;
                let result = if command == "rm" { fs.unlink(walk.parent, &walk.name) }
                    else { fs.rmdir(walk.parent, &walk.name) };
                result.map_err(|e| format!("{}: {}", shown(path), describe(e)))?;
            }
            ("mkdir", ["-p", path]) => self.mkdir(path, true)?,
            ("mkdir", [path]) => self.mkdir(path, false)?,
            ("touch", [path]) => {
                self.writable()?;
                let walk = self.walk(path, true)?;
                let fs = self.change()?;
                let ino = match walk.inode {
                    Some(inode) => inode.ino,
                    None => fs.create_file(walk.parent, &walk.name, 0o644).map_err(describe)?,
                };
                stamp(fs, ino).map_err(describe)?;
            }
            ("truncate", [path, size]) => {
                self.writable()?;
                let size = size.parse().map_err(|_| "truncate takes a size in bytes")?;
                let ino = self.file(path)?.ino;
                self.change()?.truncate(ino, size).map_err(describe)?;
            }
            ("ln", ["-s", target, link]) => {
                self.writable()?;
                let walk = self.walk(link, false)?;
                if walk.inode.is_some() { return Err(format!("{}: already exists", shown(link))) }
                let fs = self.change()?;
                fs.symlink(walk.parent, &walk.name, target).and_then(|ino| stamp(fs, ino)).map_err(describe)?;
            }
            ("snap", _) => self.snapshot(args, out)?,
            ("sync", []) => {
                self.writable()?;
                self.finish()?;
            }
            ("check", [] | ["--scrub"]) => return self.check(!args.is_empty(), out),
            ("repair", [] | ["--dry-run"]) => self.repair(!args.is_empty(), out)?,
            ("rollback", []) => {
                let r = self.recover(|dev| fsck::rollback_to_last_valid(dev))?;
                if r.txg == r.from_txg {
                    writeln!(out, "generation {} is already intact; nothing changed", r.txg).map_err(output)?;
                } else {
                    let from = r.snapshot.map_or(String::new(), |id| format!(" (snapshot {id})"));
                    writeln!(out, "restored generation {}{from} as new generation {} (was {})",
                        r.source_txg, r.txg, r.from_txg).map_err(output)?;
                }
            }
            ("salvage", [host]) => return self.salvage(host, out),
            _ => return Err(format!("unknown command or wrong arguments: {} (try help)", shown(command))),
        }
        Ok(ExecOutcome::Continue)
    }

    pub fn exec_line(&mut self, line: &str, out: &mut dyn Write) -> Result<ExecOutcome, String> {
        let words = split_line(line)?;
        self.exec(&words.iter().map(String::as_str).collect::<Vec<_>>(), out)
    }
}

/// The filesystem leaves timestamps to its caller.
fn stamp(fs: &mut Mpfs<WindowBlockDevice>, ino: u64) -> crate::Result<()> {
    let now = now_ns();
    fs.utimens(ino, now, now)
}

/// Fills `ino` chunk by chunk, leaving all-zero chunks as holes.
fn copy_into(fs: &mut Mpfs<WindowBlockDevice>, ino: u64,
    mut fill: impl FnMut(&mut Mpfs<WindowBlockDevice>, &mut [u8], u64) -> Result<usize, String>,
) -> Result<(), String> {
    let mut buf = vec![0; CHUNK];
    let mut at = 0;
    loop {
        // Whole chunks keep writes block aligned.
        let mut n = 0;
        while n < CHUNK {
            let k = fill(fs, &mut buf[n..], at + n as u64)?;
            if k == 0 { break }
            n += k;
        }
        if buf[..n].iter().any(|&b| b != 0) { fs.write(ino, at, &buf[..n]).map_err(describe)?; }
        at += n as u64;
        if n < CHUNK { break }
    }
    fs.truncate(ino, at).map_err(describe)
}

fn split_line(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            _ if Some(c) == quote => quote = None,
            '\'' | '"' if quote.is_none() => { quote = Some(c); word.get_or_insert_default(); }
            // Windows paths use backslashes, so there they are always literal.
            '\\' if !cfg!(windows) && quote != Some('\'') && chars.peek().is_some_and(|n| " \\'\"".contains(*n)) => {
                word.get_or_insert_default().extend(chars.next());
            }
            c if c.is_whitespace() && quote.is_none() => words.extend(word.take()),
            c => word.get_or_insert_default().push(c),
        }
    }
    if quote.is_some() { return Err("unterminated quote".into()) }
    words.extend(word);
    Ok(words)
}

/// The interactive shell. Returns the process exit code.
pub fn repl(session: &mut MpfsSession, input: &mut dyn BufRead, out: &mut dyn Write,
    err: &mut dyn Write) -> i32 {
    let mut line = String::new();
    loop {
        let _ = write!(out, "mpfs:{}> ", shown(&session.cwd()));
        let _ = out.flush();
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => { let _ = writeln!(err, "input failed: {e}"); break }
        }
        match session.exec_line(line.trim_end_matches(['\r', '\n']), out) {
            Ok(ExecOutcome::Exit) => break,
            Ok(_) => {}
            Err(e) => { let _ = writeln!(err, "{e}"); }
        }
    }
    match session.finish() {
        Ok(()) => 0,
        Err(e) => { let _ = writeln!(err, "{e}"); 1 }
    }
}

/// The whole command line, without the program name. Returns the exit code:
/// 0 done, 1 failed or problems found, 2 bad usage.
pub fn run(args: &[OsString], input: &mut dyn BufRead, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let code = match command_line(args, input, out, err) {
        Ok(code) => code,
        Err((code, message)) => {
            let _ = writeln!(err, "mpfs: {message}");
            code
        }
    };
    if out.flush().is_err() { return 1 }
    code
}

fn command_line(args: &[OsString], input: &mut dyn BufRead, out: &mut dyn Write,
    err: &mut dyn Write) -> Result<i32, (i32, String)> {
    let usage = |m: &str| (2, format!("{m} (see --help)"));
    let number = |v: Option<&OsString>, flag: &str| v.and_then(|v| v.to_str()?.parse::<u64>().ok())
        .ok_or_else(|| usage(&format!("{flag} takes a number")));
    let mut opts = OpenOpts::default();
    let mut rest = args.iter();
    let image = loop {
        let arg = rest.next().ok_or_else(|| usage("missing <image>"))?;
        match arg.to_str() {
            Some("--help" | "-h" | "help") => {
                writeln!(out, "{HELP}").map_err(|e| (1, output(e)))?;
                return Ok(0)
            }
            Some("--rw") => opts.rw = true,
            Some("--offset") => opts.offset = Some(number(rest.next(), "--offset")?),
            Some("--size") => opts.size = Some(number(rest.next(), "--size")?),
            Some("--part") => opts.part = Some(number(rest.next(), "--part")?.try_into()
                .map_err(|_| usage("--part is out of range"))?),
            Some(flag) if flag.starts_with('-') => return Err(usage(&format!("unknown option {flag}"))),
            _ => break arg,
        }
    };
    if image == "format" {
        let path = rest.next().ok_or_else(|| usage("format needs <image>"))?;
        let (mut mib, mut label) = (None, "");
        while let Some(flag) = rest.next() {
            match flag.to_str() {
                Some("--size") => mib = Some(number(rest.next(), "--size")?),
                Some("--label") => label = rest.next().and_then(|v| v.to_str())
                    .ok_or_else(|| usage("--label takes a name"))?,
                _ => return Err(usage("unknown format argument")),
            }
        }
        let mib = mib.ok_or_else(|| usage("format needs --size <MiB>"))?;
        format_container(Path::new(path), mib, label).map_err(|e| (1, e))?;
        return Ok(0)
    }
    let words = rest.map(|a| a.to_str().ok_or_else(|| usage("command arguments must be UTF-8")))
        .collect::<Result<Vec<_>, _>>()?;
    let mut session = MpfsSession::open(Path::new(image), opts).map_err(|e| (1, e))?;
    if words.is_empty() { return Ok(repl(&mut session, input, out, err)) }
    // A failed command is not committed.
    let outcome = session.exec(&words, out).map_err(|e| (1, e))?;
    session.finish().map_err(|e| (1, e))?;
    Ok((outcome == ExecOutcome::Issues) as i32)
}
