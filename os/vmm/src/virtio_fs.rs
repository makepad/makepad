//! A VirtIO file system device (device ID 26) speaking a FUSE 7.31 subset over an
//! [`FsBackend`]. A guest can have a workspace and an independent writable lease.
//!
//! Served: `INIT`, `DESTROY`, `LOOKUP`, `FORGET`, `BATCH_FORGET`, `GETATTR`, `SETATTR` (size
//! and lease permissions), `OPEN`, `READ`, `WRITE`, `RELEASE`, `FLUSH`, `FSYNC`, `OPENDIR`, `READDIR`,
//! `RELEASEDIR`, `FSYNCDIR`, `STATFS`, `CREATE`, `MKDIR`, `UNLINK`, `RMDIR`, `RENAME`, `RENAME2`,
//! `COPY_FILE_RANGE`, `SYMLINK`, `READLINK`, `LINK` (a lease refuses it) and socket `MKNOD`.
//! Anything else is answered with `ENOSYS`. Names are checked here before a backend sees them (no `/`, no NUL,
//! not `.` or `..`, at most 255 bytes); reads and writes are capped at [`FS_MAX_IO`].

use crate::guest_mem::GuestMemory;
use crate::virtio_mmio::{config_bytes, ChainReader, ChainWriter, QueueError, VirtioDevice, Virtqueue, VIRTIO_ID_FS};
pub use crate::vsock_fs::lease::{LeaseFs, LeaseMount};
use std::time::{SystemTime, UNIX_EPOCH};

pub const FS_TAG: &str = "workspace";
pub const LEASE_TAG: &str = "lease";
pub const FS_ROOT_INO: u64 = 1;
/// The largest READ or WRITE payload (`max_write`, `max_pages` agree).
pub const FS_MAX_IO: u32 = 128 * 1024;
const NAME_MAX: usize = 255;

pub const EPERM: i32 = 1;
pub const ENOENT: i32 = 2;
pub const EIO: i32 = 5;
pub const EBADF: i32 = 9;
pub const EEXIST: i32 = 17;
pub const ENOTDIR: i32 = 20;
pub const EISDIR: i32 = 21;
pub const EINVAL: i32 = 22;
pub const EROFS: i32 = 30;
pub const ENAMETOOLONG: i32 = 36;
pub const ENOSYS: i32 = 38;
pub const ENOTEMPTY: i32 = 39;
pub const EOPNOTSUPP: i32 = 95;

pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFSOCK: u32 = 0o140000;
pub const RENAME_NOREPLACE: u32 = 1;
pub const RENAME_EXCHANGE: u32 = 2;

const FUSE_IN_HEADER: usize = 40;
const FUSE_OUT_HEADER: usize = 16;
const FUSE_ATTR: usize = 88;

mod op {
    pub const LOOKUP: u32 = 1;
    pub const FORGET: u32 = 2;
    pub const GETATTR: u32 = 3;
    pub const SETATTR: u32 = 4;
    pub const READLINK: u32 = 5;
    pub const SYMLINK: u32 = 6;
    pub const MKNOD: u32 = 8;
    pub const MKDIR: u32 = 9;
    pub const UNLINK: u32 = 10;
    pub const RMDIR: u32 = 11;
    pub const RENAME: u32 = 12;
    pub const LINK: u32 = 13;
    pub const OPEN: u32 = 14;
    pub const READ: u32 = 15;
    pub const WRITE: u32 = 16;
    pub const STATFS: u32 = 17;
    pub const RELEASE: u32 = 18;
    pub const FSYNC: u32 = 20;
    pub const FLUSH: u32 = 25;
    pub const INIT: u32 = 26;
    pub const OPENDIR: u32 = 27;
    pub const READDIR: u32 = 28;
    pub const RELEASEDIR: u32 = 29;
    pub const FSYNCDIR: u32 = 30;
    pub const CREATE: u32 = 35;
    pub const DESTROY: u32 = 38;
    pub const BATCH_FORGET: u32 = 42;
    pub const RENAME2: u32 = 45;
    pub const COPY_FILE_RANGE: u32 = 47;
}

/// Linux timespec: signed Unix seconds and a nonnegative fraction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FsTime {
    pub secs: i64,
    pub nanos: u32,
}

impl From<SystemTime> for FsTime {
    fn from(time: SystemTime) -> Self {
        match time.duration_since(UNIX_EPOCH) {
            Ok(d) => Self { secs: d.as_secs() as i64, nanos: d.subsec_nanos() },
            Err(e) => {
                let d = e.duration();
                let nanos = d.subsec_nanos();
                let secs = 0u64.wrapping_sub(d.as_secs()).wrapping_sub(u64::from(nanos != 0));
                Self { secs: secs as i64, nanos: if nanos == 0 { 0 } else { 1_000_000_000 - nanos } }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FsTimes<T = FsTime> {
    pub atime: T,
    pub mtime: T,
    pub ctime: T,
}

impl<T: Copy> FsTimes<T> {
    pub fn all(time: T) -> Self {
        Self { atime: time, mtime: time, ctime: time }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FsSetAttr {
    pub size: Option<u64>,
    pub mode: Option<u32>,
    pub times: FsTimes<Option<FsTime>>,
}

/// What the guest sees of an inode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FsAttr {
    pub ino: u64,
    pub size: u64,
    /// Linux file type and permission bits.
    pub mode: u32,
    pub nlink: u32,
    pub times: FsTimes,
}

/// What `statfs` says of the whole file system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FsStat {
    pub bytes: u64,
    pub free: u64,
    pub files: u64,
    pub files_free: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsDirEntry {
    pub ino: u64,
    pub name: Vec<u8>,
    /// The file type bits of `FsAttr::mode`.
    pub kind: u32,
}

/// The file system behind the device. Errors are positive errno values. Inode 1 is the root.
/// A backend that does not change anything leaves the write operations at their default.
pub trait FsBackend: Send {
    fn lookup(&mut self, parent: u64, name: &[u8]) -> Result<FsAttr, i32>;
    fn getattr(&mut self, ino: u64) -> Result<FsAttr, i32>;
    fn read(&mut self, ino: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32>;
    fn readdir(&mut self, ino: u64) -> Result<Vec<FsDirEntry>, i32>;
    /// One page starting at the given entry index. Indexed sources can seek directly.
    fn readdir_at(&mut self, ino: u64, offset: u64) -> Result<Vec<FsDirEntry>, i32> {
        let entries = self.readdir(ino)?;
        Ok(entries.into_iter().skip(usize::try_from(offset).unwrap_or(usize::MAX)).collect())
    }
    /// Whether to reject write opens and metadata changes on a read-only mount.
    fn read_only(&self) -> bool {
        false
    }
    /// Seconds the guest may use the directory entry and attributes of `ino` without asking
    /// again. An ENOENT reply carries no validity period, so a later lookup reaches the backend.
    fn cache_valid_s(&self, _ino: u64) -> u64 {
        1
    }
    /// A backend that cannot ask its host says: full when read-only, else roomy. Never an empty
    /// file system, which programs take for a full disk.
    fn stat_fs(&mut self) -> FsStat {
        let bytes = 64 << 30;
        let files = 1 << 20;
        if self.read_only() { FsStat { bytes, free: 0, files, files_free: 0 } } else { FsStat { bytes, free: bytes, files, files_free: files } }
    }
    /// Host-appended, guest-read-only files bypass the guest page cache.
    fn host_stream(&self, _ino: u64) -> bool {
        false
    }
    /// OPEN adds one handle. CREATE returns an already open file.
    fn open(&mut self, _ino: u64) -> Result<(), i32> {
        Ok(())
    }
    fn release(&mut self, _ino: u64) -> Result<(), i32> {
        Ok(())
    }
    fn forget(&mut self, _ino: u64, _count: u64) {}
    fn write(&mut self, _ino: u64, _offset: u64, _data: &[u8]) -> Result<u32, i32> {
        Err(EROFS)
    }
    fn create(&mut self, _parent: u64, _name: &[u8], _mode: u32) -> Result<FsAttr, i32> {
        Err(EROFS)
    }
    fn mkdir(&mut self, _parent: u64, _name: &[u8], _mode: u32) -> Result<FsAttr, i32> {
        Err(EROFS)
    }
    /// Only the guest kernel binds and connects sockets.
    fn socket(&mut self, _parent: u64, _name: &[u8], _mode: u32) -> Result<FsAttr, i32> {
        Err(EROFS)
    }
    fn symlink(&mut self, _parent: u64, _name: &[u8], _target: &[u8]) -> Result<FsAttr, i32> {
        Err(EROFS)
    }
    /// Another name for the file `ino`. `EPERM`: this file system has no hard links.
    fn link(&mut self, _ino: u64, _parent: u64, _name: &[u8]) -> Result<FsAttr, i32> {
        Err(EPERM)
    }
    fn readlink(&mut self, _ino: u64) -> Result<Vec<u8>, i32> {
        Err(EINVAL)
    }
    fn unlink(&mut self, _parent: u64, _name: &[u8]) -> Result<(), i32> {
        Err(EROFS)
    }
    fn rmdir(&mut self, _parent: u64, _name: &[u8]) -> Result<(), i32> {
        Err(EROFS)
    }
    /// Move atomically, respecting zero (replace), RENAME_NOREPLACE or RENAME_EXCHANGE.
    fn rename(&mut self, _parent: u64, _name: &[u8], _new_parent: u64, _new_name: &[u8], _flags: u32) -> Result<(), i32> {
        Err(EROFS)
    }
    fn truncate(&mut self, _ino: u64, _size: u64) -> Result<FsAttr, i32> {
        Err(EROFS)
    }
    fn setattr(&mut self, ino: u64, change: FsSetAttr) -> Result<FsAttr, i32> {
        if change.mode.is_some() || change.times != FsTimes::default() {
            return Err(EOPNOTSUPP);
        }
        match change.size {
            Some(size) => self.truncate(ino, size),
            None => self.getattr(ino),
        }
    }
    fn flush(&mut self, _ino: u64) -> Result<(), i32> {
        Ok(())
    }
    /// Copy up to `len` bytes between two files without sending them through the guest, sharing
    /// blocks where the backend can; returns the count copied. `ENOSYS` makes Linux stop asking
    /// for the whole mount, `EOPNOTSUPP` copies only this request with reads and writes.
    fn copy_file_range(&mut self, _ino_in: u64, _off_in: u64, _ino_out: u64, _off_out: u64, _len: u64) -> Result<u32, i32> {
        Err(ENOSYS)
    }
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from(u32_at(b, at)) | (u64::from(u32_at(b, at + 4)) << 32)
}

/// One path component of 1..=255 bytes.
pub(crate) fn check_name(name: &[u8]) -> Result<&[u8], i32> {
    if name.len() > NAME_MAX {
        return Err(ENAMETOOLONG);
    }
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0) {
        return Err(EINVAL);
    }
    if cfg!(windows) && (name.contains(&b'\\') || name.contains(&b':')) {
        return Err(EINVAL);
    }
    Ok(name)
}

/// Exactly one NUL-terminated name ending the request.
fn name_at(b: &[u8], at: usize) -> Result<&[u8], i32> {
    check_name(b.get(at..).and_then(|s| s.strip_suffix(&[0])).ok_or(EINVAL)?)
}

fn rename(backend: &mut dyn FsBackend, parent: u64, body: &[u8], opcode: u32) -> Result<Vec<u8>, i32> {
    let new_parent = u64_at(body, 0);
    let (at, flags) = if opcode == op::RENAME2 { (16, u32_at(body, 8)) } else { (8, 0) };
    if parent == 0 || new_parent == 0 || !matches!(flags, 0 | RENAME_NOREPLACE | RENAME_EXCHANGE) {
        return Err(EINVAL);
    }
    let mut names = body.get(at..).ok_or(EINVAL)?.splitn(2, |&c| c == 0);
    let old = check_name(names.next().ok_or(EINVAL)?)?;
    let new = name_at(names.next().ok_or(EINVAL)?, 0)?;
    backend.rename(parent, old, new_parent, new, flags)?;
    Ok(Vec::new())
}

// fuse_setattr_in, protocol 7.31. Validate the whole request before any
// truncate. FH and LOCKOWNER are context, not changes to file ownership.
fn setattr_in(node: u64, b: &[u8]) -> Result<FsSetAttr, i32> {
    const MODE: u32 = 1;
    const SIZE: u32 = 1 << 3;
    const ATIME: u32 = 1 << 4;
    const MTIME: u32 = 1 << 5;
    const FH: u32 = 1 << 6;
    const ATIME_NOW: u32 = 1 << 7;
    const MTIME_NOW: u32 = 1 << 8;
    const LOCKOWNER: u32 = 1 << 9;
    const CTIME: u32 = 1 << 10;
    if b.len() != 88 { return Err(EINVAL); }
    let valid = u32_at(b, 0);
    if valid & FH != 0 && u64_at(b, 8) != node { return Err(EBADF); }
    if valid & !(MODE | SIZE | ATIME | MTIME | FH | ATIME_NOW | MTIME_NOW | LOCKOWNER | CTIME) != 0 {
        return Err(EOPNOTSUPP);
    }
    let now = (valid & (ATIME_NOW | MTIME_NOW) != 0).then(|| FsTime::from(SystemTime::now()));
    let stamp = |field, current, seconds, nanos| {
        if valid & current != 0 { return Ok(now); }
        if valid & field == 0 { return Ok(None); }
        let nanos = u32_at(b, nanos);
        if nanos >= 1_000_000_000 { return Err(EINVAL); }
        Ok(Some(FsTime { secs: u64_at(b, seconds) as i64, nanos }))
    };
    Ok(FsSetAttr {
        size: (valid & SIZE != 0).then(|| u64_at(b, 16)),
        mode: (valid & MODE != 0).then(|| u32_at(b, 68)),
        times: FsTimes {
            atime: stamp(ATIME, ATIME_NOW, 32, 56)?,
            mtime: stamp(MTIME, MTIME_NOW, 40, 60)?,
            ctime: stamp(CTIME, 0, 48, 64)?,
        },
    })
}

fn attr_bytes(a: &FsAttr) -> [u8; FUSE_ATTR] {
    let mut b = [0u8; FUSE_ATTR];
    b[0..8].copy_from_slice(&a.ino.to_le_bytes());
    b[8..16].copy_from_slice(&a.size.to_le_bytes());
    b[16..24].copy_from_slice(&a.size.div_ceil(512).to_le_bytes());
    for (i, time) in [a.times.atime, a.times.mtime, a.times.ctime].into_iter().enumerate() {
        b[24 + i * 8..32 + i * 8].copy_from_slice(&time.secs.to_le_bytes());
        b[48 + i * 4..52 + i * 4].copy_from_slice(&time.nanos.to_le_bytes());
    }
    b[60..64].copy_from_slice(&a.mode.to_le_bytes());
    b[64..68].copy_from_slice(&a.nlink.to_le_bytes());
    b[80..84].copy_from_slice(&4096u32.to_le_bytes()); // blksize
    b
}

/// `fuse_entry_out`: nodeid, generation, validity, attr.
fn entry_out(a: &FsAttr, validity: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(40 + FUSE_ATTR);
    out.extend_from_slice(&a.ino.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    out.extend_from_slice(&validity.to_le_bytes());
    out.extend_from_slice(&validity.to_le_bytes());
    out.extend_from_slice(&[0; 8]);
    out.extend_from_slice(&attr_bytes(a));
    out
}

/// `fuse_attr_out`.
fn attr_out(a: &FsAttr, validity: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + FUSE_ATTR);
    out.extend_from_slice(&validity.to_le_bytes());
    out.extend_from_slice(&[0; 8]);
    out.extend_from_slice(&attr_bytes(a));
    out
}

/// `fuse_open_out` with the inode as file handle.
fn open_out(fh: u64, direct: bool) -> Vec<u8> {
    let mut out = fh.to_le_bytes().to_vec();
    out.extend_from_slice(&u32::from(direct).to_le_bytes()); // FOPEN_DIRECT_IO
    out.extend_from_slice(&[0; 4]);
    out
}

pub struct VirtioFsDevice {
    tag: [u8; 36],
    backend: Box<dyn FsBackend>,
    /// Requests answered with an error.
    pub errors: u64,
}

// The clone supplies its own workspace, including any backend inode cache.
crate::snapshot::state_fields!(VirtioFsDevice { tag, errors });

impl VirtioFsDevice {
    pub(crate) fn tag(&self) -> [u8; 36] {
        self.tag
    }

    pub fn new(tag: &str, backend: Box<dyn FsBackend>) -> Self {
        let mut bytes = [0u8; 36];
        let len = tag.len().min(36);
        bytes[..len].copy_from_slice(&tag.as_bytes()[..len]);
        Self { tag: bytes, backend, errors: 0 }
    }

    /// Serves one request; `None` for requests that get no reply (FORGET).
    fn handle(&mut self, opcode: u32, node: u64, body: &[u8]) -> Option<Result<Vec<u8>, i32>> {
        let b = &mut self.backend;
        let dir_of = |b: &mut Box<dyn FsBackend>, ino: u64| b.getattr(ino).and_then(|a| if a.mode & S_IFMT == S_IFDIR { Ok(a) } else { Err(ENOTDIR) });
        Some(match opcode {
            op::FORGET => {
                if body.len() == 8 {
                    b.forget(node, u64_at(body, 0));
                }
                return None;
            }
            op::BATCH_FORGET => {
                if body.len() >= 8 && (body.len() - 8) as u64 == u64::from(u32_at(body, 0)) * 16 {
                    for entry in body[8..].chunks_exact(16) {
                        b.forget(u64_at(entry, 0), u64_at(entry, 8));
                    }
                }
                return None;
            }
            op::INIT => {
                if u32_at(body, 0) != 7 {
                    Err(EINVAL)
                } else {
                    let mut out = vec![0u8; 64];
                    out[0..4].copy_from_slice(&7u32.to_le_bytes());
                    out[4..8].copy_from_slice(&31u32.to_le_bytes());
                    out[8..12].copy_from_slice(&FS_MAX_IO.to_le_bytes()); // max_readahead
                    out[16..18].copy_from_slice(&16u16.to_le_bytes()); // max_background
                    out[18..20].copy_from_slice(&12u16.to_le_bytes()); // congestion_threshold
                    out[20..24].copy_from_slice(&FS_MAX_IO.to_le_bytes()); // max_write
                    out[24..28].copy_from_slice(&1u32.to_le_bytes()); // time_gran
                    out[28..30].copy_from_slice(&((FS_MAX_IO / 4096) as u16).to_le_bytes()); // max_pages
                    Ok(out)
                }
            }
            op::DESTROY | op::RELEASEDIR | op::FSYNCDIR => Ok(Vec::new()),
            op::READ | op::WRITE | op::RELEASE | op::FLUSH | op::FSYNC if u64_at(body, 0) != node => Err(EBADF),
            op::RELEASE if body.len() != 24 => Err(EINVAL),
            op::RELEASE => b.release(node).map(|_| Vec::new()),
            op::FLUSH | op::FSYNC => b.flush(node).map(|_| Vec::new()),
            op::LOOKUP => name_at(body, 0).and_then(|name| b.lookup(node, name)).map(|a| entry_out(&a, b.cache_valid_s(a.ino))),
            op::READLINK if !body.is_empty() => Err(EINVAL),
            op::READLINK => b.readlink(node),
            op::MKNOD | op::SYMLINK | op::LINK if b.read_only() => Err(EROFS),
            // fuse_mknod_in has mode, rdev, umask and padding. INIT does
            // not request FUSE_DONT_MASK, so mode already includes the umask.
            op::MKNOD => name_at(body, 16).and_then(|name| {
                let mode = u32_at(body, 0);
                if mode & S_IFMT != S_IFSOCK { return Err(EOPNOTSUPP); }
                if u32_at(body, 4) != 0 { return Err(EINVAL); }
                b.socket(node, name, mode)
            }).map(|a| entry_out(&a, b.cache_valid_s(a.ino))),
            // `fuse_link_in`: the file's node, then the name it gets in `node`.
            op::LINK => name_at(body, 8).and_then(|name| b.link(u64_at(body, 0), node, name)).map(|a| entry_out(&a, b.cache_valid_s(a.ino))),
            op::SYMLINK => {
                let mut fields = body.splitn(2, |&c| c == 0);
                check_name(fields.next().unwrap_or_default()).and_then(|name| {
                    let target = fields.next().and_then(|s| s.strip_suffix(&[0])).ok_or(EINVAL)?;
                    b.symlink(node, name, target)
                }).map(|a| entry_out(&a, b.cache_valid_s(a.ino)))
            }
            op::GETATTR => b.getattr(node).map(|a| attr_out(&a, b.cache_valid_s(a.ino))),
            op::SETATTR if b.read_only() || b.host_stream(node) => Err(EROFS),
            op::SETATTR => setattr_in(node, body).and_then(|change| b.setattr(node, change))
                .map(|a| attr_out(&a, b.cache_valid_s(a.ino))),
            // Linux O_ACCMODE and O_TRUNC. Even a read-only open can ask to truncate.
            op::OPEN if u32_at(body, 0) & (3 | 0o1000) != 0 && (b.read_only() || b.host_stream(node)) => Err(EROFS),
            op::OPEN => b.getattr(node).and_then(|a| {
                if a.mode & S_IFMT == S_IFDIR { return Err(EISDIR); }
                if a.mode & S_IFMT != S_IFREG { return Err(EBADF); }
                b.open(node)?;
                Ok(open_out(node, b.host_stream(node)))
            }),
            op::OPENDIR => dir_of(b, node).map(|_| open_out(node, false)),
            op::READ => b.read(node, u64_at(body, 8), u32_at(body, 16).min(FS_MAX_IO)).map(|mut data| {
                data.truncate(u32_at(body, 16).min(FS_MAX_IO) as usize);
                data
            }),
            op::WRITE => {
                let (offset, size) = (u64_at(body, 8), u32_at(body, 16) as usize);
                match body.get(40..40 + size) {
                    Some(data) if size <= FS_MAX_IO as usize => b.write(node, offset, data).map(|n| {
                        let mut out = n.to_le_bytes().to_vec();
                        out.extend_from_slice(&[0; 4]);
                        out
                    }),
                    _ => Err(EINVAL),
                }
            }
            op::READDIR => dir_of(b, node).and_then(|_| b.readdir_at(node, u64_at(body, 8))).map(|entries| {
                let mut offset = u64_at(body, 8);
                let size = u32_at(body, 16).min(FS_MAX_IO) as usize;
                let mut out = Vec::new();
                for e in &entries {
                    let rec = (24 + e.name.len()).div_ceil(8) * 8;
                    if out.len() + rec > size || offset == u64::MAX {
                        break;
                    }
                    offset += 1;
                    out.extend_from_slice(&e.ino.to_le_bytes());
                    out.extend_from_slice(&offset.to_le_bytes());
                    out.extend_from_slice(&(e.name.len() as u32).to_le_bytes());
                    out.extend_from_slice(&(e.kind >> 12).to_le_bytes()); // Linux DT_* from S_IF*
                    out.extend_from_slice(&e.name);
                    out.resize(out.len().div_ceil(8) * 8, 0);
                }
                out
            }),
            op::STATFS => {
                let s = b.stat_fs();
                let mut out = vec![0u8; 80];
                for (i, n) in [s.bytes / 4096, s.free / 4096, s.free / 4096, s.files, s.files_free].into_iter().enumerate() {
                    out[i * 8..i * 8 + 8].copy_from_slice(&n.to_le_bytes()); // blocks, bfree, bavail, files, ffree
                }
                out[40..44].copy_from_slice(&4096u32.to_le_bytes()); // bsize
                out[44..48].copy_from_slice(&(NAME_MAX as u32).to_le_bytes());
                out[48..52].copy_from_slice(&4096u32.to_le_bytes()); // frsize
                Ok(out)
            }
            op::CREATE => name_at(body, 16).and_then(|name| b.create(node, name, u32_at(body, 4))).map(|a| {
                let mut out = entry_out(&a, b.cache_valid_s(a.ino));
                out.extend_from_slice(&open_out(a.ino, false));
                out
            }),
            op::MKDIR => name_at(body, 8).and_then(|name| b.mkdir(node, name, u32_at(body, 0))).map(|a| entry_out(&a, b.cache_valid_s(a.ino))),
            op::UNLINK => name_at(body, 0).and_then(|name| b.unlink(node, name)).map(|_| Vec::new()),
            op::RMDIR => name_at(body, 0).and_then(|name| b.rmdir(node, name)).map(|_| Vec::new()),
            op::RENAME | op::RENAME2 => rename(b.as_mut(), node, body, opcode),
            op::COPY_FILE_RANGE if b.read_only() => Err(EROFS),
            // `fuse_copy_file_range_in`: fh_in, off_in, nodeid_out, fh_out, off_out, len, flags.
            // A file handle is its inode (see `open_out`), so the node ids name both files.
            op::COPY_FILE_RANGE if body.len() != 56 || u64_at(body, 48) != 0 => Err(EINVAL),
            op::COPY_FILE_RANGE => {
                let len = u64_at(body, 40);
                b.copy_file_range(node, u64_at(body, 8), u64_at(body, 16), u64_at(body, 32), len).map(|n| {
                    // `fuse_write_out`
                    let n = u64::from(n).min(len) as u32;
                    let mut out = n.to_le_bytes().to_vec();
                    out.extend_from_slice(&[0; 4]);
                    out
                })
            }
            _ => Err(ENOSYS),
        })
    }
}

impl VirtioDevice for VirtioFsDevice {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_FS
    }

    fn features(&self) -> u64 {
        0
    }

    /// The high-priority queue and one request queue.
    fn queue_count(&self) -> usize {
        2
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut config = [0u8; 40];
        config[..36].copy_from_slice(&self.tag);
        config[36..40].copy_from_slice(&1u32.to_le_bytes());
        config_bytes(&config, offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut GuestMemory) -> Result<bool, QueueError> {
        let mut used = false;
        for queue in queues.iter_mut() {
            while let Some(chain) = queue.pop(mem)? {
                let mut reader = ChainReader::new(&chain.readable);
                let mut writer = ChainWriter::new(&chain.writable);
                let mut header = [0u8; FUSE_IN_HEADER];
                if reader.read(mem, &mut header)? == FUSE_IN_HEADER {
                    let (len, opcode, unique, node) = (u32_at(&header, 0) as u64, u32_at(&header, 4), u64_at(&header, 8), u64_at(&header, 16));
                    // The body as the header sizes it, bounded by the chain and the largest write.
                    let body_len = len.saturating_sub(FUSE_IN_HEADER as u64).min(reader.remaining()).min(u64::from(FS_MAX_IO) + 4096);
                    let mut body = vec![0u8; body_len as usize];
                    reader.read(mem, &mut body)?;
                    // A truncated request must never turn into a different valid mutation.
                    let reply = if len != FUSE_IN_HEADER as u64 + body_len {
                        (!matches!(opcode, op::FORGET | op::BATCH_FORGET)).then_some(Err(EINVAL))
                    } else {
                        self.handle(opcode, node, &body)
                    };
                    if let Some(result) = reply {
                        let (error, payload) = match result {
                            Ok(payload) => (0, payload),
                            Err(errno) => {
                                self.errors = self.errors.saturating_add(1);
                                (-errno, Vec::new())
                            }
                        };
                        // A reply that does not fit the driver's buffers is cut to an EIO.
                        let (error, payload) = if (FUSE_OUT_HEADER + payload.len()) as u64 > writer.remaining() { (-EIO, Vec::new()) } else { (error, payload) };
                        if writer.remaining() >= FUSE_OUT_HEADER as u64 {
                            let mut out = [0u8; FUSE_OUT_HEADER];
                            out[0..4].copy_from_slice(&((FUSE_OUT_HEADER + payload.len()) as u32).to_le_bytes());
                            out[4..8].copy_from_slice(&error.to_le_bytes());
                            out[8..16].copy_from_slice(&unique.to_le_bytes());
                            writer.write(mem, &out)?;
                            writer.write(mem, &payload)?;
                        }
                    }
                }
                queue.push_used(mem, chain.head, writer.written())?;
                used = true;
            }
        }
        Ok(used)
    }

    fn reset(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::test_driver::{bring_up, notify};
    use crate::virtio_mmio::{MmioDevice, VirtioMmio};
    use fs_mpfs::{Mpfs, MpfsBlockDevice, ROOT};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    /// A root holding one file, `hello.txt` (inode 2).
    struct OneFile;

    impl FsBackend for OneFile {
        fn read_only(&self) -> bool {
            true
        }
        fn lookup(&mut self, parent: u64, name: &[u8]) -> Result<FsAttr, i32> {
            if parent == FS_ROOT_INO && name == b"hello.txt" { self.getattr(2) } else { Err(ENOENT) }
        }
        fn getattr(&mut self, ino: u64) -> Result<FsAttr, i32> {
            match ino {
                1 => Ok(FsAttr { ino, size: 0, mode: S_IFDIR | 0o755, nlink: 2, times: FsTimes::default() }),
                2 => Ok(FsAttr { ino, size: 11, mode: S_IFREG | 0o644, nlink: 1, times: FsTimes::default() }),
                _ => Err(ENOENT),
            }
        }
        fn read(&mut self, _ino: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
            Ok(b"hello world".iter().skip(offset as usize).take(size as usize).copied().collect())
        }
        fn readdir(&mut self, _ino: u64) -> Result<Vec<FsDirEntry>, i32> {
            Ok(vec![FsDirEntry { ino: 2, name: b"hello.txt".to_vec(), kind: S_IFREG }])
        }
    }

    struct MovableFile {
        dir: u64,
        name: Vec<u8>,
        flags: u32,
    }

    #[test]
    fn snapshot_keeps_fs_tag_and_errors_but_uses_fresh_backend() {
        let mut dev = VirtioFsDevice::new("source", Box::new(OneFile));
        dev.errors = 3;
        let file = MovableFile { dir: 1, name: b"fresh".to_vec(), flags: 0 };
        let mut restored = VirtioFsDevice::new(FS_TAG, Box::new(file));
        crate::snapshot::round_trip(&dev, &mut restored);
        assert_eq!(restored.tag, dev.tag);
        assert_eq!(restored.errors, 3);
        assert_eq!(restored.backend.lookup(1, b"fresh").unwrap().ino, 3);
    }

    #[test]
    fn lease_streams_are_uncached_host_owned_and_visible_after_append() {
        use std::fs;
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("vmm-streams-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let mount = LeaseMount::default();
        let mut dev = VirtioFsDevice::new(LEASE_TAG, Box::new(mount.fs()));
        assert!(dev.handle(op::GETATTR, 1, &[]).unwrap().is_ok());
        mount.bind(&root).unwrap();
        for name in ["told", "yield"] {
            let path = root.join(name);
            let lookup = format!("{name}\0");
            assert_eq!(dev.handle(op::LOOKUP, 1, lookup.as_bytes()), Some(Err(ENOENT)));
            fs::write(&path, b"one").unwrap();
            let entry = dev.handle(op::LOOKUP, 1, lookup.as_bytes()).unwrap().unwrap();
            assert_eq!((u64_at(&entry, 16), u64_at(&entry, 24)), (0, 0));
            let ino = u64_at(&entry, 0);
            let open = dev.handle(op::OPEN, ino, &[]).unwrap().unwrap();
            assert_eq!(u32_at(&open, 8), 1);
            for flags in [1u32, 2, 0o1000] {
                assert_eq!(dev.handle(op::OPEN, ino, &flags.to_le_bytes()), Some(Err(EROFS)));
            }
            assert_eq!(dev.handle(op::SETATTR, ino, &[]), Some(Err(EROFS)));
            let mut read = [0; 40];
            read[0..8].copy_from_slice(&ino.to_le_bytes());
            read[16..20].copy_from_slice(&8u32.to_le_bytes());
            assert_eq!(dev.handle(op::READ, ino, &read).unwrap().unwrap(), b"one");
            fs::OpenOptions::new().append(true).open(path).unwrap().write_all(b"two").unwrap();
            read[8..16].copy_from_slice(&3u64.to_le_bytes());
            assert_eq!(dev.handle(op::READ, ino, &read).unwrap().unwrap(), b"two");
            let attr = dev.handle(op::GETATTR, ino, &[]).unwrap().unwrap();
            assert_eq!((u64_at(&attr, 0), u64_at(&attr, 24)), (0, 6));
        }
        fs::remove_dir_all(&root).unwrap();
    }

    fn lease_device(name: &str) -> (std::path::PathBuf, LeaseMount, VirtioFsDevice, u64) {
        let root = std::env::temp_dir().join(format!("vmm-fuse-{name}-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("tmp")).unwrap();
        let mount = LeaseMount::default();
        mount.bind(&root).unwrap();
        let mut dev = VirtioFsDevice::new(LEASE_TAG, Box::new(mount.fs()));
        let tmp = u64_at(&dev.handle(op::LOOKUP, FS_ROOT_INO, b"tmp\0").unwrap().unwrap(), 0);
        (root, mount, dev, tmp)
    }

    fn create_file(dev: &mut VirtioFsDevice, dir: u64, name: &[u8], mode: u32) -> u64 {
        let mut create = vec![0; 16];
        create[..4].copy_from_slice(&2u32.to_le_bytes()); // O_RDWR
        create[4..8].copy_from_slice(&(S_IFREG | mode).to_le_bytes());
        create.extend_from_slice(name);
        let out = dev.handle(op::CREATE, dir, &create).unwrap().unwrap();
        let ino = u64_at(&out, 0);
        assert_eq!(u32_at(&out, 40 + 60), S_IFREG | mode);
        assert_eq!(u64_at(&out, 40 + FUSE_ATTR), ino);
        ino
    }

    fn file_request(ino: u64, len: usize) -> Vec<u8> {
        let mut body = vec![0; len];
        body[..8].copy_from_slice(&ino.to_le_bytes());
        body
    }

    fn write_file(dev: &mut VirtioFsDevice, ino: u64, data: &[u8]) {
        let mut body = file_request(ino, 40);
        body[16..20].copy_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(data);
        assert_eq!(u32_at(&dev.handle(op::WRITE, ino, &body).unwrap().unwrap(), 0) as usize, data.len());
    }

    #[test]
    fn lease_setattr_times_survive_forget_and_follow_content_changes() {
        let (root, _, mut dev, tmp) = lease_device("mtime");
        let ino = create_file(&mut dev, tmp, b"loader\0", 0o644);
        write_file(&mut dev, ino, b"old");
        let path = root.join("tmp/loader");
        let backing = || FsTime::from(std::fs::metadata(&path).unwrap().modified().unwrap());
        let before = backing();
        let mtime = |a: &[u8]| FsTime { secs: u64_at(a, 32) as i64, nanos: u32_at(a, 52) };
        let stamp = FsTime { secs: 1_600_000_000, nanos: 123_456_789 };
        let mut set = [0; 88];
        set[0] = (1 << 5) | (1 << 6); // FATTR_MTIME | FATTR_FH
        set[8..16].copy_from_slice(&ino.to_le_bytes());
        set[40..48].copy_from_slice(&stamp.secs.to_le_bytes());
        set[60..64].copy_from_slice(&stamp.nanos.to_le_bytes());
        let out = dev.handle(op::SETATTR, ino, &set).unwrap().unwrap();
        assert_eq!(mtime(&out[16..]), stamp);
        assert_eq!(backing(), before, "guest metadata does not stamp the host file");
        dev.handle(op::RELEASE, ino, &file_request(ino, 24)).unwrap().unwrap();
        assert_eq!(dev.handle(op::FORGET, ino, &1u64.to_le_bytes()), None);
        let entry = dev.handle(op::LOOKUP, tmp, b"loader\0").unwrap().unwrap();
        assert_eq!((u64_at(&entry, 0), mtime(&entry[40..])), (ino, stamp));
        dev.handle(op::OPEN, ino, &[0; 8]).unwrap().unwrap();
        write_file(&mut dev, ino, b"new");
        dev.handle(op::RELEASE, ino, &file_request(ino, 24)).unwrap().unwrap();
        let out = dev.handle(op::GETATTR, ino, &[]).unwrap().unwrap();
        assert_eq!(mtime(&out[16..]), backing());
        assert_ne!(mtime(&out[16..]), stamp);
        // A combined size + mtime request applies the explicit time last.
        set[0] = (1 << 3) | (1 << 5);
        set[16] = 2;
        let out = dev.handle(op::SETATTR, ino, &set).unwrap().unwrap();
        assert_eq!((u64_at(&out, 24), mtime(&out[16..])), (2, stamp));
        set[0] = 1 << 3;
        set[16] = 1;
        let out = dev.handle(op::SETATTR, ino, &set).unwrap().unwrap();
        assert_eq!((u64_at(&out, 24), mtime(&out[16..])), (1, backing()));
        assert_eq!(dev.handle(op::FORGET, ino, &1u64.to_le_bytes()), None);
        assert_eq!(dev.handle(op::GETATTR, ino, &[]), Some(Err(ENOENT)));
        let dir = dev.backend.mkdir(tmp, b"dir", 0o755).unwrap().ino;
        set[0] = 1 << 5;
        dev.handle(op::SETATTR, dir, &set).unwrap().unwrap();
        assert_eq!(dev.backend.getattr(dir).unwrap().times.mtime, stamp);
        dev.backend.symlink(dir, b"link", b"../loader").unwrap();
        assert_ne!(dev.backend.getattr(dir).unwrap().times.mtime, stamp);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lease_time_updates_validate_the_whole_request() {
        let (root, _, mut dev, tmp) = lease_device("times");
        let ino = create_file(&mut dev, tmp, b"x\0", 0o600);
        write_file(&mut dev, ino, b"intact");
        let mut set = [0; 88];
        set[0] = (1 << 3) | (1 << 5); // FATTR_SIZE | FATTR_MTIME
        set[60..64].copy_from_slice(&1_000_000_000u32.to_le_bytes());
        assert_eq!(dev.handle(op::SETATTR, ino, &set), Some(Err(EINVAL)));
        set[0] = (1 << 3) | (1 << 1); // unsupported ownership change
        assert_eq!(dev.handle(op::SETATTR, ino, &set), Some(Err(EOPNOTSUPP)));
        set[0] = (1 << 3) | (1 << 6); // wrong handle
        assert_eq!(dev.handle(op::SETATTR, ino, &set), Some(Err(EBADF)));
        assert_eq!(std::fs::read(root.join("tmp/x")).unwrap(), b"intact");
        set[..4].copy_from_slice(&((1u32 << 4) | (1 << 5) | (1 << 10)).to_le_bytes());
        set[32..40].copy_from_slice(&(-2i64).to_le_bytes());
        set[40] = 3;
        set[48] = 4;
        set[56] = 5;
        set[60..64].copy_from_slice(&6u32.to_le_bytes());
        set[64] = 7;
        let out = dev.handle(op::SETATTR, ino, &set).unwrap().unwrap();
        let attr = &out[16..];
        assert_eq!((u64_at(attr, 24) as i64, u64_at(attr, 32), u64_at(attr, 40)), (-2, 3, 4));
        assert_eq!((u32_at(attr, 48), u32_at(attr, 52), u32_at(attr, 56)), (5, 6, 7));
        set[..4].copy_from_slice(&((1u32 << 7) | (1 << 8)).to_le_bytes()); // ATIME_NOW | MTIME_NOW
        let out = dev.handle(op::SETATTR, ino, &set).unwrap().unwrap();
        let attr = &out[16..];
        assert_eq!((u64_at(attr, 24), u32_at(attr, 48)), (u64_at(attr, 32), u32_at(attr, 52)));
        assert_ne!((u64_at(attr, 32), u32_at(attr, 52)), (3, 6));
        assert_eq!(dev.handle(op::SETATTR, tmp, &set), Some(Err(EROFS)));
        let mut source = VirtioFsDevice::new(FS_TAG, Box::new(OneFile));
        assert_eq!(source.handle(op::SETATTR, 2, &set), Some(Err(EROFS)));
        dev.handle(op::RELEASE, ino, &file_request(ino, 24)).unwrap().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn statfs_tells_what_the_lease_and_its_host_have_left() {
        let (root, mount, mut dev, tmp) = lease_device("statfs");
        // blocks, bfree, bavail, files, ffree of 4096 bytes each
        let stat = |dev: &mut VirtioFsDevice| {
            let out = dev.handle(op::STATFS, FS_ROOT_INO, &[]).unwrap().unwrap();
            assert_eq!((out.len(), u32_at(&out, 40), u32_at(&out, 44), u32_at(&out, 48)), (80, 4096, 255, 4096));
            [0, 8, 16, 24, 32].map(|at| u64_at(&out, at))
        };
        let [blocks, free, avail, files, ffree] = stat(&mut dev);
        assert_eq!((blocks, free, avail), ((64 << 30) / 4096, blocks, free));
        assert!(0 < ffree && ffree < files);
        let file = create_file(&mut dev, tmp, b"a\0", 0o600);
        write_file(&mut dev, file, &[1; 8192]);
        let after = stat(&mut dev);
        assert_eq!((after[0], after[1], after[4]), (blocks, free - 2, ffree - 1));
        mount.report_host_space(|| Some((5 * 4096, 9 * 4096)));
        assert_eq!(stat(&mut dev)[..3], [9, 5, 5]);
        mount.report_host_space(|| None);
        assert_eq!(stat(&mut dev)[1], free - 2);
        mount.release();
        let [blocks, free, ..] = stat(&mut dev);
        assert!(blocks != 0 && free == 0, "a lease that ended has no room");
        // A read-only source shows its size, never an empty file system.
        let [blocks, free, avail, files, ffree] = stat(&mut VirtioFsDevice::new(FS_TAG, Box::new(OneFile)));
        assert!(blocks != 0 && files != 0);
        assert_eq!((free, avail, ffree), (0, 0, 0));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn link_stays_in_the_lease_and_makes_nothing_on_the_host() {
        let (root, mount, mut dev, tmp) = lease_device("link");
        std::fs::write(root.join("log"), b"private").unwrap();
        std::fs::write(root.join("yield"), b"stop").unwrap();
        let file = create_file(&mut dev, tmp, b"a\0", 0o600);
        let host = u64_at(&dev.handle(op::LOOKUP, FS_ROOT_INO, b"yield\0").unwrap().unwrap(), 0);
        let mut link = |ino: u64, parent: u64, name: &[u8]| dev.handle(op::LINK, parent, &[&ino.to_le_bytes(), name].concat()).unwrap();
        for name in [b"../log\0".as_slice(), b"/log\0", b"..\0", b".\0", b"d/b\0", b"\0", b"b", b""] {
            assert_eq!(link(file, tmp, name), Err(EINVAL), "{name:?}");
        }
        assert_eq!(link(file, FS_ROOT_INO, b"told\0"), Err(EROFS), "a name outside the scratch folders");
        assert_eq!(link(host, tmp, b"b\0"), Err(EROFS), "a file of the host");
        assert_eq!(link(u64::MAX, tmp, b"b\0"), Err(ENOENT));
        assert_eq!(link(file, tmp, b"b\0"), Err(EPERM));
        assert_eq!(std::fs::read_dir(root.join("tmp")).unwrap().count(), 1);
        assert_eq!(std::fs::read(root.join("log")).unwrap(), b"private");
        let mut source = VirtioFsDevice::new(FS_TAG, Box::new(OneFile));
        assert_eq!(source.handle(op::LINK, FS_ROOT_INO, b"\x02\0\0\0\0\0\0\0b\0"), Some(Err(EROFS)));
        // The guest may keep what only it changes, and asks every time for what the host appends to.
        let valid = |dev: &mut VirtioFsDevice, ino| u64_at(&dev.handle(op::GETATTR, ino, &[]).unwrap().unwrap(), 0);
        assert_eq!((valid(&mut dev, file), valid(&mut dev, tmp), valid(&mut dev, host), valid(&mut dev, FS_ROOT_INO)), (1, 1, 0, 0));
        dev.handle(op::UNLINK, tmp, b"a\0").unwrap().unwrap();
        assert_eq!(valid(&mut dev, file), 0);
        mount.release();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn lease_socket_and_symlink_are_guest_inodes() {
        let (root, mount, mut dev, tmp) = lease_device("special");
        let mut bind = vec![0; 16];
        bind[..4].copy_from_slice(&(S_IFSOCK | 0o755).to_le_bytes());
        bind[8..12].copy_from_slice(&0o022u32.to_le_bytes());
        bind.extend_from_slice(b"sock\0");
        let entry = dev.handle(op::MKNOD, tmp, &bind).unwrap().unwrap();
        let sock = u64_at(&entry, 0);
        assert_eq!(u32_at(&entry, 40 + 60), S_IFSOCK | 0o755);
        assert_eq!(dev.handle(op::MKNOD, tmp, &bind), Some(Err(EEXIST)));
        assert_eq!(dev.handle(op::OPENDIR, sock, &[]), Some(Err(ENOTDIR)));
        assert_eq!(dev.handle(op::READLINK, sock, &[]), Some(Err(EINVAL)));
        let mut chmod = [0; 88];
        chmod[0] = 1;
        chmod[68..72].copy_from_slice(&0o600u32.to_le_bytes());
        let attr = dev.handle(op::SETATTR, sock, &chmod).unwrap().unwrap();
        assert_eq!(u32_at(&attr, 16 + 60), S_IFSOCK | 0o600);
        let entry = dev.handle(op::SYMLINK, tmp, b"link\0/lease/tmp/sock\0").unwrap().unwrap();
        let link = u64_at(&entry, 0);
        assert_eq!(u32_at(&entry, 40 + 60), S_IFLNK | 0o777);
        assert_eq!(u64_at(&entry, 40 + 8), b"/lease/tmp/sock".len() as u64);
        assert_eq!(dev.handle(op::READLINK, link, &[]).unwrap().unwrap(), b"/lease/tmp/sock");
        for (ino, name) in [(sock, b"sock\0"), (link, b"link\0")] {
            assert_eq!(dev.handle(op::OPEN, ino, &[0; 8]), Some(Err(EBADF)));
            assert_eq!(dev.handle(op::FORGET, ino, &1u64.to_le_bytes()), None);
            assert_eq!(u64_at(&dev.handle(op::LOOKUP, tmp, name).unwrap().unwrap(), 0), ino);
        }
        let mut list = file_request(tmp, 40);
        list[16] = 64;
        let entries = dev.handle(op::READDIR, tmp, &list).unwrap().unwrap();
        assert_eq!((u64_at(&entries, 0), u32_at(&entries, 20)), (link, 10)); // DT_LNK
        assert_eq!((u64_at(&entries, 32), u32_at(&entries, 52)), (sock, 12)); // DT_SOCK
        assert_eq!(std::fs::read_dir(root.join("tmp")).unwrap().count(), 0);
        dev.handle(op::UNLINK, tmp, b"sock\0").unwrap().unwrap();
        let rebound = u64_at(&dev.handle(op::MKNOD, tmp, &bind).unwrap().unwrap(), 0);
        assert_ne!(sock, rebound);
        assert_eq!(u32_at(&dev.handle(op::GETATTR, sock, &[]).unwrap().unwrap(), 16 + 64), 0);
        assert_eq!(dev.handle(op::FORGET, sock, &1u64.to_le_bytes()), None);
        assert_eq!(dev.handle(op::GETATTR, sock, &[]), Some(Err(ENOENT)));
        mount.release();
        mount.bind(&root).unwrap();
        assert_eq!(dev.handle(op::READLINK, link, &[]), Some(Err(ENOENT)));
        let mut next = mount.fs();
        let fresh = next.lookup(1, b"tmp").unwrap();
        assert!(next.readdir(fresh.ino).unwrap().is_empty());
        mount.release();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lease_special_nodes_reject_devices_and_malformed_requests() {
        let (root, _, mut dev, tmp) = lease_device("bad-special");
        let mut body = vec![0; 16];
        body.extend_from_slice(b"node\0");
        body[..4].copy_from_slice(&0o020600u32.to_le_bytes()); // character device
        assert_eq!(dev.handle(op::MKNOD, tmp, &body), Some(Err(EOPNOTSUPP)));
        body[..4].copy_from_slice(&S_IFSOCK.to_le_bytes());
        body[4] = 1;
        assert_eq!(dev.handle(op::MKNOD, tmp, &body), Some(Err(EINVAL)));
        body[4] = 0;
        assert_eq!(dev.handle(op::MKNOD, tmp, &body[..16]), Some(Err(EINVAL)));
        assert_eq!(dev.handle(op::MKNOD, FS_ROOT_INO, &body), Some(Err(EROFS)));
        for bad in [b"../log\0x\0".as_slice(), b"x\0", b"x\0\0", b"x\0bad", b"x\0y\0z\0"] {
            assert_eq!(dev.handle(op::SYMLINK, tmp, bad), Some(Err(EINVAL)));
        }
        assert_eq!(dev.handle(op::SYMLINK, 1, b"told\0tmp/x\0"), Some(Err(EROFS)));
        let long = [b"x\0".as_slice(), &[b'a'; 4096], &[0]].concat();
        assert_eq!(dev.handle(op::SYMLINK, tmp, &long), Some(Err(ENAMETOOLONG)));
        assert!(dev.backend.readdir(tmp).unwrap().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lease_guest_names_follow_directory_renames_and_replacements() {
        let (root, mount, _, tmp) = lease_device("guest-names");
        let mut fs = mount.fs();
        std::fs::write(root.join("log"), b"private").unwrap();
        let dir = fs.mkdir(tmp, b"old", 0o755).unwrap().ino;
        let link = fs.symlink(dir, b"name", b"../../log").unwrap().ino;
        assert_eq!(fs.readlink(link).unwrap(), b"../../log");
        assert_eq!(fs.open(link), Err(EBADF));
        assert_eq!(fs.truncate(link, 0), Err(EINVAL));
        assert_eq!(fs.lookup(link, b"log"), Err(ENOTDIR));
        assert_eq!(fs.create(dir, b"name", 0o600), Err(EEXIST));
        assert_eq!(fs.mkdir(dir, b"name", 0o755), Err(EEXIST));
        assert_eq!(fs.rmdir(dir, b"name"), Err(ENOTDIR));
        assert_eq!(fs.rmdir(tmp, b"old"), Err(ENOTEMPTY));
        fs.mkdir(tmp, b"empty", 0o755).unwrap();
        assert_eq!(fs.rename(tmp, b"empty", tmp, b"old", 0), Err(ENOTEMPTY));
        fs.rename(tmp, b"old", tmp, b"moved", 0).unwrap();
        assert_eq!(fs.lookup(tmp, b"moved").unwrap().ino, dir);
        assert_eq!(fs.lookup(dir, b"name").unwrap().ino, link);
        assert_eq!(fs.rename(dir, b"name", 1, b"log", 0), Err(EROFS));
        let file = fs.create(tmp, b"file", 0o600).unwrap().ino;
        fs.write(file, 0, b"held").unwrap();
        assert_eq!(fs.symlink(tmp, b"file", b"/src/file"), Err(EEXIST));
        assert_eq!(fs.rename(tmp, b"file", dir, b"name", RENAME_NOREPLACE), Err(EEXIST));
        fs.rename(dir, b"name", tmp, b"file", 0).unwrap();
        assert_eq!(fs.read(file, 0, 4).unwrap(), b"held");
        fs.release(file).unwrap();
        assert!(!root.join("tmp/file").exists());
        assert_eq!(fs.lookup(tmp, b"file").unwrap().ino, link);
        fs.rmdir(tmp, b"moved").unwrap();
        let replacement = fs.create(tmp, b"new", 0o600).unwrap().ino;
        fs.write(replacement, 0, b"guest").unwrap();
        fs.release(replacement).unwrap();
        fs.rename(tmp, b"new", tmp, b"file", 0).unwrap();
        assert_eq!(fs.readlink(link).unwrap(), b"../../log");
        fs.forget(link, 3);
        assert_eq!(fs.getattr(link), Err(ENOENT));
        assert_eq!(std::fs::read(root.join("tmp/file")).unwrap(), b"guest");
        assert_eq!(std::fs::read(root.join("log")).unwrap(), b"private");
        mount.release();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lease_unlink_and_recreate_keep_open_handles_isolated() {
        let (root, _, mut dev, tmp) = lease_device("unlink");
        let old = create_file(&mut dev, tmp, b"scratch\0", 0o600);
        dev.handle(op::OPEN, old, &[0; 8]).unwrap().unwrap();
        dev.handle(op::UNLINK, tmp, b"scratch\0").unwrap().unwrap();
        assert_eq!(dev.handle(op::LOOKUP, tmp, b"scratch\0"), Some(Err(ENOENT)));
        assert_eq!(dev.handle(op::FORGET, old, &1u64.to_le_bytes()), None);
        write_file(&mut dev, old, b"first");
        dev.handle(op::FLUSH, old, &file_request(old, 24)).unwrap().unwrap();
        assert!(!root.join("tmp/scratch").exists());
        let new = create_file(&mut dev, tmp, b"scratch\0", 0o644);
        assert_ne!(old, new);
        write_file(&mut dev, new, b"second");
        assert_eq!(dev.handle(op::RELEASE, old, &file_request(new, 24)), Some(Err(EBADF)));
        dev.handle(op::RELEASE, old, &file_request(old, 24)).unwrap().unwrap();
        let mut set = vec![0; 88];
        set[0] = (1 << 3) | (1 << 6); // FATTR_SIZE | FATTR_FH
        set[8..16].copy_from_slice(&old.to_le_bytes());
        set[16..24].copy_from_slice(&3u64.to_le_bytes());
        let attr = dev.handle(op::SETATTR, old, &set).unwrap().unwrap();
        assert_eq!((u64_at(&attr, 16 + 8), u32_at(&attr, 16 + 64)), (3, 0));
        let mut read = file_request(old, 40);
        read[16] = 8;
        assert_eq!(dev.handle(op::READ, old, &read).unwrap().unwrap(), b"fir");
        dev.handle(op::RELEASE, old, &file_request(old, 24)).unwrap().unwrap();
        assert_eq!(dev.handle(op::GETATTR, old, &[]), Some(Err(ENOENT)));
        dev.handle(op::RELEASE, new, &file_request(new, 24)).unwrap().unwrap();
        assert_eq!(std::fs::read(root.join("tmp/scratch")).unwrap(), b"second");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lease_rename_preserves_guest_modes_and_open_victim() {
        let (root, _, mut dev, tmp) = lease_device("replace");
        std::fs::create_dir(root.join("keep")).unwrap();
        let keep = u64_at(&dev.handle(op::LOOKUP, 1, b"keep\0").unwrap().unwrap(), 0);
        let mut mkdir = vec![0; 8];
        mkdir[..4].copy_from_slice(&0o700u32.to_le_bytes());
        mkdir.extend_from_slice(b"build\0");
        let entry = dev.handle(op::MKDIR, tmp, &mkdir).unwrap().unwrap();
        assert_eq!(u32_at(&entry, 40 + 60), S_IFDIR | 0o700);
        let build = u64_at(&entry, 0);
        let src = create_file(&mut dev, build, b"stage\0", 0o600);
        let dst = create_file(&mut dev, keep, b"run\0", 0o755);
        let mut chmod = vec![0; 88];
        chmod[0] = 1; // FATTR_MODE
        chmod[68..72].copy_from_slice(&0o751u32.to_le_bytes());
        assert_eq!(dev.handle(op::SETATTR, src, &chmod[..68]), Some(Err(EINVAL)));
        let attr = dev.handle(op::SETATTR, src, &chmod).unwrap().unwrap();
        assert_eq!(u32_at(&attr, 16 + 60), S_IFREG | 0o751);
        let rename = rename_body(op::RENAME, keep, 0, b"stage\0run\0");
        dev.handle(op::RENAME, build, &rename).unwrap().unwrap();
        write_file(&mut dev, src, b"script");
        write_file(&mut dev, dst, b"old");
        dev.handle(op::FSYNC, src, &file_request(src, 16)).unwrap().unwrap();
        assert_eq!(std::fs::read(root.join("keep/run")).unwrap(), b"script");
        for ino in [src, dst] {
            dev.handle(op::RELEASE, ino, &file_request(ino, 24)).unwrap().unwrap();
        }
        assert_eq!(dev.handle(op::GETATTR, dst, &[]), Some(Err(ENOENT)));
        assert_eq!(dev.handle(op::FORGET, src, &1u64.to_le_bytes()), None);
        let out = dev.handle(op::LOOKUP, keep, b"run\0").unwrap().unwrap();
        assert_eq!(u32_at(&out, 40 + 60), S_IFREG | 0o751);
        let ino = u64_at(&out, 0);
        dev.handle(op::OPEN, ino, &[0; 8]).unwrap().unwrap();
        let mut read = file_request(ino, 40);
        read[16] = 8;
        assert_eq!(dev.handle(op::READ, ino, &read).unwrap().unwrap(), b"script");
        dev.handle(op::RELEASE, ino, &file_request(ino, 24)).unwrap().unwrap();
        assert_eq!(dev.handle(op::READ, ino, &read), Some(Err(EBADF)));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lease_forget_reclaims_lookup_entries_without_aliasing_rebound_inodes() {
        let (root, mount, mut dev, tmp) = lease_device("forget");
        assert_eq!(u64_at(&dev.handle(op::LOOKUP, 1, b"tmp\0").unwrap().unwrap(), 0), tmp);
        std::fs::write(root.join("tmp/file"), b"guest").unwrap();
        let file = u64_at(&dev.handle(op::LOOKUP, tmp, b"file\0").unwrap().unwrap(), 0);
        let batch: Vec<u8> = [2u64, tmp, 1, file, 1].into_iter().flat_map(u64::to_le_bytes).collect();
        assert_eq!(dev.handle(op::BATCH_FORGET, 0, &batch[..24]), None);
        assert_eq!(dev.handle(op::BATCH_FORGET, 0, &batch), None);
        assert_eq!(dev.handle(op::GETATTR, file, &[]), Some(Err(ENOENT)));
        assert!(dev.handle(op::GETATTR, tmp, &[]).unwrap().is_ok());
        let fresh = u64_at(&dev.handle(op::LOOKUP, tmp, b"file\0").unwrap().unwrap(), 0);
        assert!(fresh > file);
        dev.handle(op::OPEN, fresh, &[0; 8]).unwrap().unwrap();
        assert_eq!(dev.handle(op::FORGET, tmp, &1u64.to_le_bytes()), None);
        assert_eq!(dev.handle(op::GETATTR, tmp, &[]), Some(Err(ENOENT)));
        mount.release();
        mount.bind(&root).unwrap();
        assert_eq!(dev.handle(op::GETATTR, fresh, &[]), Some(Err(ENOENT)));
        let mut next = mount.fs();
        assert!(next.lookup(1, b"tmp").unwrap().ino > fresh);
        assert_eq!(next.getattr(fresh), Err(ENOENT));
        mount.release();
        std::fs::remove_dir_all(root).unwrap();
    }

    impl FsBackend for MovableFile {
        fn lookup(&mut self, parent: u64, name: &[u8]) -> Result<FsAttr, i32> {
            if parent == self.dir && name == self.name.as_slice() { self.getattr(3) } else { Err(ENOENT) }
        }
        fn getattr(&mut self, ino: u64) -> Result<FsAttr, i32> {
            match ino {
                1 | 2 => Ok(FsAttr { ino, mode: S_IFDIR | 0o755, ..FsAttr::default() }),
                3 => Ok(FsAttr { ino, mode: S_IFREG | 0o644, ..FsAttr::default() }),
                _ => Err(ENOENT),
            }
        }
        fn read(&mut self, _ino: u64, _offset: u64, _size: u32) -> Result<Vec<u8>, i32> {
            Ok(Vec::new())
        }
        fn readdir(&mut self, ino: u64) -> Result<Vec<FsDirEntry>, i32> {
            Ok(if ino == self.dir { vec![FsDirEntry { ino: 3, name: self.name.clone(), kind: S_IFREG }] } else { Vec::new() })
        }
        fn rename(&mut self, parent: u64, name: &[u8], new_parent: u64, new_name: &[u8], flags: u32) -> Result<(), i32> {
            assert_eq!(flags, self.flags);
            self.lookup(parent, name)?;
            if flags == RENAME_NOREPLACE && self.lookup(new_parent, new_name).is_ok() {
                return Err(EEXIST);
            }
            if flags == RENAME_EXCHANGE {
                self.lookup(new_parent, new_name)?;
            }
            self.dir = new_parent;
            self.name = new_name.to_vec();
            Ok(())
        }
    }

    fn rename_body(opcode: u32, new_parent: u64, flags: u32, names: &[u8]) -> Vec<u8> {
        let mut body = new_parent.to_le_bytes().to_vec();
        if opcode == op::RENAME2 {
            body.extend_from_slice(&flags.to_le_bytes());
            body.extend_from_slice(&[0; 4]);
        }
        body.extend_from_slice(names);
        body
    }

    #[test]
    fn fuse_rename_within_and_across_directories() {
        for (opcode, flags) in [(op::RENAME, 0), (op::RENAME2, 0), (op::RENAME2, RENAME_NOREPLACE)] {
            let file = MovableFile { dir: 1, name: b"old".to_vec(), flags };
            let mut dev = VirtioFsDevice::new(FS_TAG, Box::new(file));
            let same = rename_body(opcode, 1, flags, b"old\0middle\0");
            assert_eq!(dev.handle(opcode, 1, &same), Some(Ok(Vec::new())));
            assert_eq!(dev.backend.lookup(1, b"old"), Err(ENOENT));
            assert_eq!(dev.backend.lookup(1, b"middle").unwrap().ino, 3);
            let across = rename_body(opcode, 2, flags, b"middle\0new\0");
            assert_eq!(dev.handle(opcode, 1, &across), Some(Ok(Vec::new())));
            assert_eq!(dev.backend.lookup(1, b"middle"), Err(ENOENT));
            assert_eq!(dev.backend.lookup(2, b"new").unwrap().ino, 3);
            assert_eq!(dev.handle(opcode, 1, &across), Some(Err(ENOENT)));
            if flags == RENAME_NOREPLACE {
                let conflict = rename_body(opcode, 2, flags, b"new\0new\0");
                assert_eq!(dev.handle(opcode, 2, &conflict), Some(Err(EEXIST)));
            }
        }
        let file = MovableFile { dir: 1, name: b"old".to_vec(), flags: RENAME_EXCHANGE };
        let mut dev = VirtioFsDevice::new(FS_TAG, Box::new(file));
        let exchange = rename_body(op::RENAME2, 2, RENAME_EXCHANGE, b"old\0missing\0");
        assert_eq!(dev.handle(op::RENAME2, 1, &exchange), Some(Err(ENOENT)));
        assert_eq!(dev.backend.lookup(1, b"old").unwrap().ino, 3);
    }

    #[test]
    fn fuse_rename_checks_both_names_before_dispatch() {
        let mut dev = VirtioFsDevice::new(FS_TAG, Box::new(OneFile));
        for opcode in [op::RENAME, op::RENAME2] {
            let body = |names: &[u8]| rename_body(opcode, 2, 0, names);
            assert_eq!(dev.handle(opcode, 1, &body(b"a\0b\0")), Some(Err(EROFS)));
            for name in [b"".as_slice(), b".", b"..", b"/root", b"a/b", b"a\0b", &[b'x'; 256]] {
                let err = if name.len() > NAME_MAX { ENAMETOOLONG } else { EINVAL };
                for names in [[name, b"\0b\0"].concat(), [b"a\0".as_slice(), name, b"\0"].concat()] {
                    assert_eq!(dev.handle(opcode, 1, &body(&names)), Some(Err(err)));
                }
            }
            for malformed in [b"".as_slice(), b"old", b"old\0", b"old\0new", b"old\0new\0extra"] {
                assert_eq!(dev.handle(opcode, 1, &body(malformed)), Some(Err(EINVAL)));
            }
            assert_eq!(dev.handle(opcode, 1, &[1; 7]), Some(Err(EINVAL)));
            assert_eq!(dev.handle(opcode, 1, &rename_body(opcode, 0, 0, b"a\0b\0")), Some(Err(EINVAL)));
        }
        for flags in [RENAME_NOREPLACE | RENAME_EXCHANGE, u32::MAX] {
            assert_eq!(dev.handle(op::RENAME2, 1, &rename_body(op::RENAME2, 2, flags, b"a\0b\0")), Some(Err(EINVAL)));
        }
        assert_eq!(dev.handle(op::OPEN, 2, &1u32.to_le_bytes()), Some(Err(EROFS)));
        assert_eq!(dev.handle(op::OPEN, 2, &0o1000u32.to_le_bytes()), Some(Err(EROFS)));
        assert_eq!(dev.handle(op::SETATTR, 2, &1u32.to_le_bytes()), Some(Err(EROFS)));
    }

    fn copy_body(off_in: u64, ino_out: u64, off_out: u64, len: u64, flags: u64) -> Vec<u8> {
        [2, off_in, ino_out, ino_out, off_out, len, flags].iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    #[test]
    fn fuse_copy_file_range_checks_the_request_before_the_backend() {
        let body = copy_body(0, 3, 0, 11, 0);
        let file = MovableFile { dir: 1, name: b"old".to_vec(), flags: 0 };
        let mut dev = VirtioFsDevice::new(FS_TAG, Box::new(file));
        assert_eq!(dev.handle(op::COPY_FILE_RANGE, 2, &body), Some(Err(ENOSYS)), "no backend support");
        for short in [&body[..0], &body[..55]] {
            assert_eq!(dev.handle(op::COPY_FILE_RANGE, 2, short), Some(Err(EINVAL)));
        }
        assert_eq!(dev.handle(op::COPY_FILE_RANGE, 2, &copy_body(0, 3, 0, 11, 1)), Some(Err(EINVAL)));
        let mut dev = VirtioFsDevice::new(FS_TAG, Box::new(OneFile));
        assert_eq!(dev.handle(op::COPY_FILE_RANGE, 2, &body), Some(Err(EROFS)));
    }

    /// An in-memory volume that counts block writes.
    struct Disk {
        blocks: Vec<fs_mpfs::Block>,
        writes: Arc<AtomicUsize>,
    }

    impl MpfsBlockDevice for Disk {
        fn block_count(&self) -> u64 {
            self.blocks.len() as u64
        }
        fn read_block(&mut self, b: u64, out: &mut fs_mpfs::Block) -> fs_mpfs::Result<()> {
            *out = *self.blocks.get(b as usize).ok_or(fs_mpfs::Error::Invalid)?;
            Ok(())
        }
        fn write_block(&mut self, b: u64, data: &fs_mpfs::Block) -> fs_mpfs::Result<()> {
            *self.blocks.get_mut(b as usize).ok_or(fs_mpfs::Error::Invalid)? = *data;
            self.writes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn flush(&mut self) -> fs_mpfs::Result<()> {
            Ok(())
        }
    }

    /// The root directory of an mpfs volume, with whole-file copies made as reflinks. A node id
    /// is an index into `files` (plus 2), so the inode behind it can be swapped for a clone.
    struct MpfsVirtioBackend {
        fs: Mpfs<Disk>,
        files: Vec<(u64, String)>,
    }

    impl MpfsVirtioBackend {
        fn file(&self, node: u64) -> Result<&(u64, String), i32> {
            node.checked_sub(2).and_then(|i| self.files.get(i as usize)).ok_or(ENOENT)
        }

        fn inode(&mut self, node: u64) -> Result<fs_mpfs::Inode, i32> {
            let ino = if node == FS_ROOT_INO { ROOT } else { self.file(node)?.0 };
            self.fs.stat(ino).map_err(|_| EIO)
        }
    }

    impl FsBackend for MpfsVirtioBackend {
        fn lookup(&mut self, _parent: u64, name: &[u8]) -> Result<FsAttr, i32> {
            let index = self.files.iter().position(|f| f.1.as_bytes() == name).ok_or(ENOENT)?;
            self.getattr(index as u64 + 2)
        }
        fn getattr(&mut self, node: u64) -> Result<FsAttr, i32> {
            let inode = self.inode(node)?;
            let kind = if node == FS_ROOT_INO { S_IFDIR } else { S_IFREG };
            Ok(FsAttr { ino: node, size: inode.size, mode: kind | inode.mode, nlink: inode.nlink, times: FsTimes::default() })
        }
        fn read(&mut self, node: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
            let ino = self.inode(node)?.ino;
            let mut data = vec![0; size as usize];
            let n = self.fs.read(ino, offset, &mut data).map_err(|_| EIO)?;
            data.truncate(n);
            Ok(data)
        }
        fn readdir(&mut self, _node: u64) -> Result<Vec<FsDirEntry>, i32> {
            Ok(Vec::new())
        }
        fn write(&mut self, node: u64, offset: u64, data: &[u8]) -> Result<u32, i32> {
            let ino = self.inode(node)?.ino;
            self.fs.write(ino, offset, data).map(|n| n as u32).map_err(|_| EIO)
        }
        fn create(&mut self, _parent: u64, name: &[u8], mode: u32) -> Result<FsAttr, i32> {
            let name = std::str::from_utf8(name).map_err(|_| EINVAL)?;
            let ino = self.fs.create_file(ROOT, name, mode & 0o7777).map_err(|_| EEXIST)?;
            self.files.push((ino, name.into()));
            self.getattr(self.files.len() as u64 + 1)
        }
        /// mpfs clones whole files only; any other range is left to the guest.
        fn copy_file_range(&mut self, ino_in: u64, off_in: u64, ino_out: u64, off_out: u64, len: u64) -> Result<u32, i32> {
            let (source, target) = (self.inode(ino_in)?, self.inode(ino_out)?);
            let whole = off_in == 0 && off_out == 0 && len >= source.size && target.size <= source.size;
            let size = u32::try_from(source.size).map_err(|_| EOPNOTSUPP)?;
            if !whole || source.ino == target.ino || target.nlink != 1 {
                return Err(EOPNOTSUPP);
            }
            let name = self.file(ino_out)?.1.clone();
            let clone = self.fs.reflink(source.ino, ROOT, ".clone").map_err(|_| EIO)?;
            self.fs.chmod(clone, target.mode).map_err(|_| EIO)?;
            self.fs.rename(ROOT, ".clone", ROOT, &name, fs_mpfs::Rename::Replace).map_err(|_| EIO)?;
            self.files[ino_out as usize - 2].0 = clone;
            Ok(size)
        }
    }

    #[test]
    fn fuse_copy_file_range_clones_on_an_mpfs_volume_and_isolates_writes() {
        let writes = Arc::new(AtomicUsize::new(0));
        let disk = Disk { blocks: vec![[0; fs_mpfs::BLOCK_SIZE]; 512], writes: writes.clone() };
        let fs = Mpfs::format(disk, [7; 16], "test").unwrap();
        let mut dev = VirtioFsDevice::new(FS_TAG, Box::new(MpfsVirtioBackend { fs, files: Vec::new() }));
        let data: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
        let size = data.len() as u64;
        assert_eq!(dev.backend.create(1, b"a", 0o644).unwrap().ino, 2);
        assert_eq!(dev.backend.create(1, b"b", 0o600).unwrap().ino, 3);
        dev.backend.write(2, 0, &data).unwrap();

        let partial = copy_body(4096, 3, 0, 4096, 0);
        assert_eq!(dev.handle(op::COPY_FILE_RANGE, 2, &partial), Some(Err(EOPNOTSUPP)));
        let before = writes.load(Ordering::Relaxed);
        let mut copied = (size as u32).to_le_bytes().to_vec();
        copied.extend_from_slice(&[0; 4]);
        assert_eq!(dev.handle(op::COPY_FILE_RANGE, 2, &copy_body(0, 3, 0, u64::MAX, 0)), Some(Ok(copied)));
        assert_eq!(writes.load(Ordering::Relaxed), before, "a clone writes no file data");
        let cloned = dev.backend.getattr(3).unwrap();
        assert_eq!((cloned.size, cloned.mode), (size, S_IFREG | 0o600), "the target keeps its mode");
        assert_eq!(dev.backend.read(3, 0, size as u32).unwrap(), data);

        for (changed, kept) in [(3, 2), (2, 3)] {
            let old = dev.backend.read(kept, 8192, 3).unwrap();
            dev.backend.write(changed, 8192, b"new").unwrap();
            assert_eq!(dev.backend.read(changed, 8192, 3).unwrap(), b"new");
            assert_eq!(dev.backend.read(kept, 8192, 3).unwrap(), old);
            dev.backend.write(changed, 8192, &data[8192..8195]).unwrap();
        }
    }

    #[test]
    fn virtio_fs_fuse_init_lookup_read_readdir_and_bad_names() {
        let mut mem = GuestMemory::new();
        mem.add_slot(0, Box::new(vec![0u8; 1 << 20])).unwrap();
        let mut dev = VirtioMmio::new(VirtioFsDevice::new(FS_TAG, Box::new(OneFile)));
        assert_eq!(dev.mmio_read(0x100, 8).to_le_bytes()[..], b"workspac"[..], "tag in config");
        let mut queues = bring_up(&mut dev, &mut mem, 2, 0x10000);
        let mut unique = 0;
        let mut call = |dev: &mut VirtioMmio<VirtioFsDevice>, mem: &mut GuestMemory, opcode: u32, node: u64, body: &[u8]| -> (i32, Vec<u8>) {
            unique += 1;
            let mut req = vec![0u8; FUSE_IN_HEADER];
            req[0..4].copy_from_slice(&((FUSE_IN_HEADER + body.len()) as u32).to_le_bytes());
            req[4..8].copy_from_slice(&opcode.to_le_bytes());
            req[8..16].copy_from_slice(&(unique as u64).to_le_bytes());
            req[16..24].copy_from_slice(&node.to_le_bytes());
            req.extend_from_slice(body);
            mem.write_bytes(0x40000, &req).unwrap();
            queues[1].push(mem, &[(0x40000, req.len() as u32, false), (0x50000, 4096, true)]);
            notify(dev, mem, 1);
            let (_, written) = queues[1].pop_used(mem).expect("reply");
            let out = mem.slice(0x50000, u64::from(written)).unwrap().to_vec();
            assert_eq!((u32_at(&out, 0), u64_at(&out, 8)), (written, unique as u64), "out header len and unique");
            (u32_at(&out, 4) as i32, out[FUSE_OUT_HEADER..].to_vec())
        };

        let (err, init) = call(&mut dev, &mut mem, op::INIT, 0, &[7, 0, 0, 0, 31, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0]);
        assert_eq!((err, u32_at(&init, 0), u32_at(&init, 4), u32_at(&init, 20)), (0, 7, 31, FS_MAX_IO), "INIT 7.31, max_write");
        let (err, entry) = call(&mut dev, &mut mem, op::LOOKUP, FS_ROOT_INO, b"hello.txt\0");
        assert_eq!((err, u64_at(&entry, 0), u64_at(&entry, 40 + 8)), (0, 2, 11), "LOOKUP gives inode and size");
        assert_eq!(call(&mut dev, &mut mem, op::LOOKUP, FS_ROOT_INO, b"nope\0").0, -ENOENT);
        assert_eq!(call(&mut dev, &mut mem, op::LOOKUP, FS_ROOT_INO, b"..\0").0, -EINVAL, "'..' never reaches the backend");
        assert_eq!(call(&mut dev, &mut mem, op::LOOKUP, FS_ROOT_INO, b"a/b\0").0, -EINVAL, "'/' in a name refused");
        assert_eq!(call(&mut dev, &mut mem, op::LOOKUP, FS_ROOT_INO, &[b'x'; 300]).0, -EINVAL, "unterminated name refused");
        let (err, open) = call(&mut dev, &mut mem, op::OPEN, 2, &[0; 8]);
        assert_eq!((err, u64_at(&open, 0)), (0, 2));
        assert_eq!(call(&mut dev, &mut mem, op::OPEN, 1, &[0; 8]).0, -EISDIR);
        let mut read = vec![0u8; 40];
        read[0..8].copy_from_slice(&2u64.to_le_bytes());
        read[8..16].copy_from_slice(&6u64.to_le_bytes());
        read[16..20].copy_from_slice(&100u32.to_le_bytes());
        assert_eq!(call(&mut dev, &mut mem, op::READ, 2, &read), (0, b"world".to_vec()), "READ at an offset");
        read[8..16].copy_from_slice(&0u64.to_le_bytes());
        let (err, dir) = call(&mut dev, &mut mem, op::READDIR, 1, &read);
        assert_eq!((err, u64_at(&dir, 0), u32_at(&dir, 16), &dir[24..33]), (0, 2, 9, &b"hello.txt"[..]), "READDIR dirent");
        assert_eq!(dir.len(), 40, "dirent padded to 8 bytes");
        let mut write = vec![0u8; 40];
        write[0..8].copy_from_slice(&2u64.to_le_bytes());
        write[16..20].copy_from_slice(&3u32.to_le_bytes());
        write.extend_from_slice(b"abc");
        assert_eq!(call(&mut dev, &mut mem, op::WRITE, 2, &write).0, -EROFS, "a read-only backend refuses writes");
        assert_eq!(call(&mut dev, &mut mem, 4242, 1, &[]).0, -ENOSYS, "unknown opcode");
        assert_eq!(dev.device().errors, 7);
    }
}
