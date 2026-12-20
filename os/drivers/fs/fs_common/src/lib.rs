//! Shared safe-Rust filesystem traits, types, bounded LRU block cache, binary helpers,
//! and symlink-safe path resolution for MakepadOS on-demand JIT filesystem drivers.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

pub mod binary;
pub mod cache;
pub mod path;
#[cfg(feature = "mpfs")]
mod mpfs;
#[cfg(feature = "mpfs")]
pub use mpfs::SectorDevice;
#[cfg(feature = "mpfs")]
pub use fs_mpfs;
#[cfg(all(makepad_os, feature = "mpfs"))]
mod native;
#[cfg(all(makepad_os, feature = "mpfs"))]
pub use native::mount_rw;

/// Safety budgets shared across every filesystem driver.
pub const MAX_PATH_DEPTH: usize = 128;
pub const MAX_SYMLINK_DEPTH: usize = 16;
pub const MAX_SYMLINK_LEN: usize = 4096;
pub const MAX_NAME_BYTES: usize = 255;
pub const MAX_OPEN_HANDLES: usize = 1024;
pub const DEFAULT_CACHE_BYTES: usize = 2 * 1024 * 1024; // 2 MiB (512 x 4 KiB pages)
pub const MAX_CACHE_BYTES: usize = 4 * 1024 * 1024; // 4 MiB hard cap per volume
pub const CACHE_PAGE_SIZE: usize = 4096;
pub const STREAM_BYPASS_THRESHOLD: usize = 16 * 1024; // > 16 KiB data reads stream without evicting metadata LRU

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FsKind {
    Unknown = 0,
    Fat12 = 1,
    Fat16 = 2,
    Fat32 = 3,
    ExFat = 4,
    Ext2 = 5,
    Ext3 = 6,
    Ext4 = 7,
    Ntfs = 8,
    Iso9660 = 9,
    Mpfs = 10,
}

impl FsKind {
    pub const fn manifest_key(self) -> Option<&'static str> {
        match self {
            Self::Fat12 => Some("fat12"),
            Self::Fat16 => Some("fat16"),
            Self::Fat32 => Some("fat32"),
            Self::ExFat => Some("exfat"),
            Self::Ext2 => Some("ext2"),
            Self::Ext3 => Some("ext3"),
            Self::Ext4 => Some("ext4"),
            Self::Ntfs => Some("ntfs"),
            Self::Iso9660 => Some("iso9660"),
            Self::Mpfs => Some("mpfs"),
            Self::Unknown => None,
        }
    }

    pub const fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::Fat12,
            2 => Self::Fat16,
            3 => Self::Fat32,
            4 => Self::ExFat,
            5 => Self::Ext2,
            6 => Self::Ext3,
            7 => Self::Ext4,
            8 => Self::Ntfs,
            9 => Self::Iso9660,
            10 => Self::Mpfs,
            _ => Self::Unknown,
        }
    }
}

#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsError {
    NotFound = -2,     // ENOENT
    Io = -5,           // EIO
    Corrupt = -500,    // mapped to -EIO (-5) at POSIX boundary, distinct in host tests
    Busy = -16,        // EBUSY
    Exists = -17,      // EEXIST
    DeviceGone = -19,  // ENODEV (sudden USB unplug)
    NotADir = -20,     // ENOTDIR
    IsADir = -21,      // EISDIR
    InvalidArg = -22,  // EINVAL
    TooManyOpen = -24, // EMFILE
    TooLarge = -27,    // EFBIG
    NoSpace = -28,     // ENOSPC
    ReadOnly = -30,    // EROFS
    NameTooLong = -36, // ENAMETOOLONG
    NotEmpty = -39,    // ENOTEMPTY
    SymlinkLoop = -40, // ELOOP
    NoData = -61,      // ENODATA (no such xattr)
    Unsupported = -95, // EOPNOTSUPP (BitLocker / NTFS compressed or encrypted / ext4 fscrypt)
}

impl FsError {
    pub const fn to_errno(self) -> i32 {
        match self {
            Self::Corrupt => 5, // EIO
            other => -(other as i32),
        }
    }

    pub const fn from_i32(code: i32) -> Self {
        match code {
            -2 => Self::NotFound,
            -5 => Self::Io,
            -500 => Self::Corrupt,
            -16 => Self::Busy,
            -17 => Self::Exists,
            -19 => Self::DeviceGone,
            -20 => Self::NotADir,
            -21 => Self::IsADir,
            -22 => Self::InvalidArg,
            -24 => Self::TooManyOpen,
            -27 => Self::TooLarge,
            -28 => Self::NoSpace,
            -30 => Self::ReadOnly,
            -36 => Self::NameTooLong,
            -39 => Self::NotEmpty,
            -40 => Self::SymlinkLoop,
            -61 => Self::NoData,
            -95 => Self::Unsupported,
            _ => Self::Io,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Regular = 1,
    Dir = 2,
    Symlink = 3,
    Other = 4,
}

impl FileKind {
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Regular,
            2 => Self::Dir,
            3 => Self::Symlink,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FsStat {
    pub ino: u64,
    pub kind: FileKind,
    pub mode: u32, // POSIX st_mode including S_IF* bits
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub blocks_512: u64,
    pub atime_sec: i64,
    pub mtime_sec: i64,
    pub ctime_sec: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsDirEntry {
    pub ino: u64,
    pub kind: FileKind,
    pub name: String, // UTF-8, length 1..=255, never ".", "..", or containing '/'/'\0'
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsStatVfs {
    pub block_size: u64,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub total_inodes: u64,
    pub free_inodes: u64,
    pub max_name_len: u32,
    pub read_only: bool,
    pub kind: FsKind,
    pub label: String,
}

/// Logical-sector block reader (supports 512, 1024, 2048, 4096 B sectors).
pub trait BlockReader {
    fn sector_size(&self) -> u32;
    fn sector_count(&self) -> u64;
    fn read_sectors(&mut self, start_lba: u64, buf: &mut [u8]) -> Result<(), FsError>;
}

/// Whole-sector writes. A successful flush makes all preceding writes durable.
pub trait BlockWriter: BlockReader {
    fn write_sectors(&mut self, start_lba: u64, buf: &[u8]) -> Result<(), FsError>;
    fn flush(&mut self) -> Result<(), FsError>;
}

/// Core read-only filesystem interface shared by all filesystem drivers.
/// Takes `&mut self` (serialization lives in the host per-mount lock) so drivers need
/// zero `std::sync` / `UnsafeCell` and pass Relax's safe-Rust sandbox verbatim.
pub trait ReadOnlyFs<B: BlockReader>: Sized {
    fn mount(dev: cache::BlockCache<B>) -> Result<Self, FsError>;
    fn kind(&self) -> FsKind;
    fn root_ino(&self) -> u64;

    /// Looks up a single non-empty path component (no '/', not "." or "..") in `dir_ino`.
    fn lookup(&mut self, dir_ino: u64, name: &str) -> Result<FsStat, FsError>;
    fn stat(&mut self, ino: u64) -> Result<FsStat, FsError>;

    /// Reads up to `max_entries` directory entries starting from opaque cursor `offset` (0 = start).
    /// Returns the next cursor, or `u64::MAX` when directory iteration is complete.
    fn read_dir(
        &mut self,
        dir_ino: u64,
        offset: u64,
        max_entries: usize,
        out: &mut Vec<FsDirEntry>,
    ) -> Result<u64, FsError>;

    /// Opens an existing regular file inode for reading, returning a driver-local handle
    /// (caches cluster cursor / inode / NTFS runlist for O(1) sequential & O(log R) random reads).
    fn open_file(&mut self, ino: u64) -> Result<u64, FsError>;
    fn read_file(&mut self, handle: u64, offset: u64, dst: &mut [u8]) -> Result<usize, FsError>;
    fn close_file(&mut self, handle: u64);

    /// Reads symlink target bytes for `ino`, or returns `Err(FsError::InvalidArg)` if not a symlink.
    fn read_link(&mut self, ino: u64, out: &mut Vec<u8>) -> Result<(), FsError>;
    fn statfs(&mut self) -> Result<FsStatVfs, FsError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rename { Replace, NoReplace, Exchange }

/// Mutations use inode numbers so open files remain usable across rename and unlink.
/// Changes are visible to readers immediately and durable after a successful `sync`.
pub trait ReadWriteFs<B: BlockWriter>: ReadOnlyFs<B> {
    fn create(&mut self, dir: u64, name: &str, mode: u32) -> Result<u64, FsError>;
    fn mkdir(&mut self, dir: u64, name: &str, mode: u32) -> Result<u64, FsError>;
    fn write_at(&mut self, ino: u64, offset: u64, src: &[u8]) -> Result<usize, FsError>;
    fn truncate(&mut self, ino: u64, size: u64) -> Result<(), FsError>;
    fn unlink(&mut self, dir: u64, name: &str) -> Result<(), FsError>;
    fn rmdir(&mut self, dir: u64, name: &str) -> Result<(), FsError>;
    fn rename(&mut self, from: u64, name: &str, to: u64, new: &str, mode: Rename) -> Result<(), FsError>;
    fn link(&mut self, ino: u64, dir: u64, name: &str) -> Result<(), FsError>;
    fn symlink(&mut self, dir: u64, name: &str, target: &str) -> Result<u64, FsError>;
    fn readlink(&mut self, ino: u64) -> Result<Vec<u8>, FsError> {
        let mut target = Vec::new();
        self.read_link(ino, &mut target)?;
        Ok(target)
    }
    fn chmod(&mut self, ino: u64, mode: u32) -> Result<(), FsError>;
    fn utimens(&mut self, ino: u64, atime_ns: i64, mtime_ns: i64) -> Result<(), FsError>;
    fn getxattr(&mut self, ino: u64, name: &str) -> Result<Vec<u8>, FsError>;
    fn setxattr(&mut self, ino: u64, name: &str, data: &[u8]) -> Result<(), FsError>;
    fn removexattr(&mut self, ino: u64, name: &str) -> Result<(), FsError>;
    fn listxattr(&mut self, ino: u64) -> Result<Vec<String>, FsError>;

    /// Drivers with orphan reclamation can report failures on the last close.
    fn try_close_file(&mut self, handle: u64) -> Result<(), FsError> {
        self.close_file(handle);
        Ok(())
    }

    fn sync(&mut self) -> Result<(), FsError>;
}
