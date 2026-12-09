//! FUSE 7.31 wire format for the `virtio-fs` server: opcodes, `INIT` flags,
//! little-endian field access that never panics on a short body, name checks,
//! and the reply structures (`fuse_attr`, `fuse_entry_out`, dirents, ...).
use super::cow_fs::{errno::*, FsAttr, OverlayLimits, Ts, NAME_MAX, SYMLINK_MAX};
use alloc::vec::Vec;
use makepad_os_arm64_softvm_accel::VfsKind;

pub mod op {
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
    pub const SETXATTR: u32 = 21;
    pub const GETXATTR: u32 = 22;
    pub const LISTXATTR: u32 = 23;
    pub const REMOVEXATTR: u32 = 24;
    pub const FLUSH: u32 = 25;
    pub const INIT: u32 = 26;
    pub const OPENDIR: u32 = 27;
    pub const READDIR: u32 = 28;
    pub const RELEASEDIR: u32 = 29;
    pub const FSYNCDIR: u32 = 30;
    pub const ACCESS: u32 = 34;
    pub const CREATE: u32 = 35;
    pub const INTERRUPT: u32 = 36;
    pub const DESTROY: u32 = 38;
    pub const IOCTL: u32 = 39;
    pub const BATCH_FORGET: u32 = 42;
    pub const FALLOCATE: u32 = 43;
    pub const READDIRPLUS: u32 = 44;
    pub const RENAME2: u32 = 45;
    pub const LSEEK: u32 = 46;
    pub const COPY_FILE_RANGE: u32 = 47;
    pub const TMPFILE: u32 = 51;
    pub const STATX: u32 = 52;
}

/// `fuse_init_in/out.flags` bits.
pub mod init_flags {
    pub const ASYNC_READ: u32 = 1 << 0;
    pub const ATOMIC_O_TRUNC: u32 = 1 << 3;
    pub const DO_READDIRPLUS: u32 = 1 << 13;
    pub const WRITEBACK_CACHE: u32 = 1 << 16;
    pub const NO_OPEN_SUPPORT: u32 = 1 << 17;
    pub const MAX_PAGES: u32 = 1 << 22;
}

/// What the server offers. `WRITEBACK_CACHE` stays off so host-side readers
/// (`softvm.accel`) always see what the guest wrote.
pub const SUPPORTED_INIT_FLAGS: u32 =
    init_flags::DO_READDIRPLUS | init_flags::NO_OPEN_SUPPORT | init_flags::ATOMIC_O_TRUNC | init_flags::MAX_PAGES;

pub const FUSE_KERNEL_VERSION: u32 = 7;
pub const FUSE_KERNEL_MINOR: u32 = 31;
pub const FUSE_IN_HEADER: usize = 40;
pub const FUSE_OUT_HEADER: usize = 16;
pub const FUSE_ATTR: usize = 88;
pub const ENTRY_OUT: usize = 40 + FUSE_ATTR;
pub const ATTR_OUT: usize = 16 + FUSE_ATTR;
pub const OPEN_OUT: usize = 16;
pub const WRITE_OUT: usize = 8;
pub const INIT_OUT: usize = 64;
pub const STATFS_OUT: usize = 80;
pub const DIRENT_HEADER: usize = 24;
pub const SETATTR_IN: usize = 88;
/// The largest READ or WRITE payload (`max_write`; `max_pages` agrees).
pub const FS_MAX_IO: u32 = 128 * 1024;
pub const FS_MAX_PAGES: u16 = (FS_MAX_IO / 4096) as u16;
/// Entry, attribute and negative-entry validity, in seconds.
pub const VALID_SECS: u64 = 60;
pub const BLOCK_SIZE: u32 = 4096;

const DT_DIR: u32 = 4;
const DT_REG: u32 = 8;
const DT_LNK: u32 = 10;

pub fn u32_at(b: &[u8], at: usize) -> u32 {
    let mut raw = [0u8; 4];
    if let Some(s) = at.checked_add(4).and_then(|end| b.get(at..end)) {
        raw.copy_from_slice(s);
    }
    u32::from_le_bytes(raw)
}

pub fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from(u32_at(b, at)) | (u64::from(u32_at(b, at.saturating_add(4))) << 32)
}

/// The NUL-terminated string at `at` and the offset after its NUL.
fn cstr_at(b: &[u8], at: usize) -> Result<(&[u8], usize), i32> {
    let rest = b.get(at..).ok_or(EINVAL)?;
    let len = rest.iter().position(|&c| c == 0).ok_or(EINVAL)?;
    Ok((&rest[..len], at + len + 1))
}

/// A path component: NUL-terminated UTF-8 of 1..=255 bytes, not `.` or `..`,
/// with no `/` and no control byte. Returns it and the offset after its NUL.
pub fn name_at(b: &[u8], at: usize) -> Result<(&str, usize), i32> {
    let (raw, next) = cstr_at(b, at)?;
    if raw.len() > NAME_MAX {
        return Err(ENAMETOOLONG);
    }
    if raw.is_empty() || raw == b"." || raw == b".." || raw.iter().any(|&c| c == b'/' || c < 0x20 || c == 0x7f) {
        return Err(EINVAL);
    }
    let name = core::str::from_utf8(raw).map_err(|_| EINVAL)?;
    Ok((name, next))
}

/// The last argument of a request: a name as [`name_at`] takes it, with
/// nothing after its NUL (`EINVAL` for trailing bytes).
pub fn last_name_at(b: &[u8], at: usize) -> Result<&str, i32> {
    let (name, next) = name_at(b, at)?;
    if next != b.len() {
        return Err(EINVAL);
    }
    Ok(name)
}

/// A symlink target ending the request: NUL-terminated UTF-8 of
/// 1..=4095 bytes with nothing after it, stored opaquely.
pub fn target_at(b: &[u8], at: usize) -> Result<&str, i32> {
    let (raw, next) = cstr_at(b, at)?;
    if raw.len() > SYMLINK_MAX {
        return Err(ENAMETOOLONG);
    }
    if raw.is_empty() || next != b.len() {
        return Err(EINVAL);
    }
    core::str::from_utf8(raw).map_err(|_| EINVAL)
}

/// The fixed argument bytes a request needs before any name (FUSE 7.31
/// `*_in` structures); a shorter body is `EINVAL` before anything runs.
pub fn min_body(opcode: u32) -> usize {
    match opcode {
        op::INIT | op::FORGET | op::OPEN | op::OPENDIR | op::ACCESS | op::MKDIR | op::RENAME | op::LINK | op::INTERRUPT => 8,
        op::GETATTR | op::FSYNC | op::FSYNCDIR | op::CREATE | op::RENAME2 | op::MKNOD => 16,
        op::RELEASE | op::RELEASEDIR | op::FLUSH => 24,
        op::READ | op::WRITE | op::READDIR | op::READDIRPLUS => 40,
        op::SETATTR => SETATTR_IN,
        _ => 0,
    }
}

/// The payload a successful reply to `opcode` carries when its size is
/// fixed: the driver's buffer must hold it before the request runs.
pub fn fixed_reply(opcode: u32) -> usize {
    match opcode {
        op::INIT => INIT_OUT,
        op::LOOKUP | op::MKDIR | op::SYMLINK => ENTRY_OUT,
        op::CREATE => ENTRY_OUT + OPEN_OUT,
        op::GETATTR | op::SETATTR => ATTR_OUT,
        op::OPEN | op::OPENDIR => OPEN_OUT,
        op::WRITE => WRITE_OUT,
        op::STATFS => STATFS_OUT,
        _ => 0,
    }
}

/// The payload a reply to `opcode` may carry, reserved and its guest pages
/// promoted before the request runs: the fixed reply, or the size asked for
/// (`READ`, `READDIR`, `READDIRPLUS`; `READLINK`'s longest target), never
/// more than the driver's buffer holds.
pub fn reply_room(opcode: u32, body: &[u8], max_payload: usize) -> usize {
    let asked = match opcode {
        op::READ | op::READDIR | op::READDIRPLUS => u32_at(body, 16).min(FS_MAX_IO) as usize,
        op::READLINK => SYMLINK_MAX,
        _ => fixed_reply(opcode),
    };
    asked.min(max_payload)
}

/// `fuse_setattr_in` times: seconds as a signed value, nanoseconds clamped.
pub fn ts_at(b: &[u8], secs_at: usize, nsec_at: usize) -> Ts {
    Ts::new(u64_at(b, secs_at) as i64, u32_at(b, nsec_at))
}

/// Room for `n` more reply bytes (`ENOMEM` when the host is out of memory).
/// Every builder below reserves first, so it never reallocates infallibly;
/// a caller that reserved the whole reply up front allocates nothing here.
pub fn reserve(out: &mut Vec<u8>, n: usize) -> Result<(), i32> {
    out.try_reserve(n).map_err(|_| ENOMEM)
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// `struct fuse_attr` (88 bytes, FUSE 7.31), into room already reserved.
fn put_attr(out: &mut Vec<u8>, a: &FsAttr) {
    put_u64(out, a.ino);
    put_u64(out, a.size);
    put_u64(out, a.blocks);
    for t in [a.atime, a.mtime, a.ctime] {
        put_u64(out, t.s as u64);
    }
    for t in [a.atime, a.mtime, a.ctime] {
        put_u32(out, t.ns);
    }
    put_u32(out, a.mode);
    put_u32(out, a.nlink);
    put_u32(out, 0); // uid
    put_u32(out, 0); // gid
    put_u32(out, 0); // rdev
    put_u32(out, BLOCK_SIZE);
    put_u32(out, 0); // padding
}

/// `fuse_entry_out`; `None` is a negative entry (node 0, cached as long).
pub fn put_entry(out: &mut Vec<u8>, a: Option<&FsAttr>) -> Result<(), i32> {
    reserve(out, ENTRY_OUT)?;
    put_u64(out, a.map_or(0, |a| a.ino));
    put_u64(out, 0); // generation
    put_u64(out, VALID_SECS);
    put_u64(out, VALID_SECS);
    put_u32(out, 0);
    put_u32(out, 0);
    match a {
        Some(a) => put_attr(out, a),
        None => out.extend_from_slice(&[0; FUSE_ATTR]),
    }
    Ok(())
}

/// `fuse_attr_out`.
pub fn put_attr_out(out: &mut Vec<u8>, a: &FsAttr) -> Result<(), i32> {
    reserve(out, ATTR_OUT)?;
    put_u64(out, VALID_SECS);
    put_u32(out, 0);
    put_u32(out, 0);
    put_attr(out, a);
    Ok(())
}

/// `fuse_open_out`.
pub fn put_open(out: &mut Vec<u8>, fh: u64) -> Result<(), i32> {
    reserve(out, OPEN_OUT)?;
    put_u64(out, fh);
    put_u32(out, 0); // open_flags
    put_u32(out, 0);
    Ok(())
}

/// `fuse_write_out`.
pub fn put_write_out(out: &mut Vec<u8>, size: u32) -> Result<(), i32> {
    reserve(out, WRITE_OUT)?;
    put_u32(out, size);
    put_u32(out, 0);
    Ok(())
}

/// The first 8 bytes of `fuse_init_out` (major, minor): our version, for a
/// kernel that offered a newer major and gave a buffer too small for the rest.
pub fn put_version(out: &mut Vec<u8>) -> Result<(), i32> {
    reserve(out, 8)?;
    put_u32(out, FUSE_KERNEL_VERSION);
    put_u32(out, FUSE_KERNEL_MINOR);
    Ok(())
}

/// `fuse_init_out` (64 bytes in 7.31).
pub fn put_init_out(out: &mut Vec<u8>, flags: u32, max_readahead: u32) -> Result<(), i32> {
    reserve(out, INIT_OUT)?;
    let start = out.len();
    put_u32(out, FUSE_KERNEL_VERSION);
    put_u32(out, FUSE_KERNEL_MINOR);
    put_u32(out, max_readahead);
    put_u32(out, flags);
    out.extend_from_slice(&16u16.to_le_bytes()); // max_background
    out.extend_from_slice(&12u16.to_le_bytes()); // congestion_threshold
    put_u32(out, FS_MAX_IO); // max_write
    put_u32(out, 1); // time_gran: nanoseconds
    out.extend_from_slice(&FS_MAX_PAGES.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // map_alignment
    out.resize(start + INIT_OUT, 0);
    Ok(())
}

/// `fuse_kstatfs`: the overlay's real remaining bytes and inodes.
pub fn put_statfs(out: &mut Vec<u8>, limits: OverlayLimits, used_bytes: usize, used_inodes: usize) -> Result<(), i32> {
    reserve(out, STATFS_OUT)?;
    let start = out.len();
    let bs = u64::from(BLOCK_SIZE);
    let blocks = limits.max_overlay_bytes as u64 / bs;
    let free = limits.max_overlay_bytes.saturating_sub(used_bytes) as u64 / bs;
    let files = limits.max_overlay_inodes as u64;
    let ffree = limits.max_overlay_inodes.saturating_sub(used_inodes) as u64;
    for v in [blocks, free, free, files, ffree] {
        put_u64(out, v);
    }
    put_u32(out, BLOCK_SIZE);
    put_u32(out, NAME_MAX as u32);
    put_u32(out, BLOCK_SIZE); // frsize
    out.resize(start + STATFS_OUT, 0);
    Ok(())
}

/// Bytes one `fuse_dirent` (or `fuse_direntplus`) takes, padded to 8.
pub fn dirent_len(name_len: usize, plus: bool) -> usize {
    (if plus { ENTRY_OUT } else { 0 }) + (DIRENT_HEADER + name_len).div_ceil(8) * 8
}

/// `fuse_dirent`: inode, the cookie to resume after it, name length, type, name.
pub fn put_dirent(out: &mut Vec<u8>, ino: u64, cookie: u64, name: &str, kind: VfsKind) -> Result<(), i32> {
    reserve(out, dirent_len(name.len(), false))?;
    put_u64(out, ino);
    put_u64(out, cookie);
    put_u32(out, name.len() as u32);
    put_u32(out, match kind {
        VfsKind::Dir => DT_DIR,
        VfsKind::File => DT_REG,
        VfsKind::Symlink => DT_LNK,
    });
    out.extend_from_slice(name.as_bytes());
    out.resize(out.len().div_ceil(8) * 8, 0);
    Ok(())
}
