//! Native driver adapter shared by the resident bridge and the POSIX host harness.
#![forbid(unsafe_code)]

use super::{path::resolve_path, BlockWriter, FileKind, FsError, FsStat, ReadWriteFs, Rename};
use alloc::{boxed::Box, vec::Vec};
use core::marker::PhantomData;
#[cfg(makepad_os)]
use makepad_os_std_shim as shim;
#[cfg(not(makepad_os))]
use super::shim;
use shim::{DirectoryPage, VfsStat, VfsStatVfs, Volume};

pub fn mount_rw<B: BlockWriter + 'static, F: ReadWriteFs<B> + Send + Sync + 'static>(
    path: &str, fs: F, cache_bytes: usize,
) -> Result<u32, i32> {
    let volume = Native { fs, device: PhantomData::<fn() -> B> };
    shim::mount_rw_vfs(path, Box::new(volume), cache_bytes)
}

struct Native<B, F> {
    fs: F,
    device: PhantomData<fn() -> B>,
}

fn text(bytes: &[u8]) -> Result<&str, i32> {
    core::str::from_utf8(bytes).map_err(|_| FsError::InvalidArg.to_errno())
}

fn stat(st: FsStat) -> VfsStat {
    VfsStat {
        ino: st.ino, size: st.size, blocks_512: st.blocks_512, atime_sec: st.atime_sec,
        mtime_sec: st.mtime_sec, ctime_sec: st.ctime_sec, mode: st.mode, nlink: st.nlink,
        uid: st.uid, gid: st.gid, kind: st.kind as u8, _pad: [0; 7],
    }
}

impl<B: BlockWriter, F: ReadWriteFs<B>> Native<B, F> {
    fn parent<'a>(&mut self, rel: &'a [u8]) -> Result<(u64, &'a str), i32> {
        if rel.is_empty() { return Err(FsError::Busy.to_errno()); }
        let rel = text(rel)?;
        let (dir, name) = rel.rsplit_once('/').unwrap_or(("", rel));
        let st = resolve_path(&mut self.fs, dir, true).map_err(FsError::to_errno)?;
        if st.kind != FileKind::Dir { return Err(FsError::NotADir.to_errno()); }
        Ok((st.ino, name))
    }
}

impl<B: BlockWriter, F: ReadWriteFs<B> + Send + Sync> Volume for Native<B, F> {
    fn resolve(&mut self, rel: &[u8], follow: bool) -> Result<VfsStat, i32> {
        resolve_path(&mut self.fs, text(rel)?, follow).map(stat).map_err(FsError::to_errno)
    }

    fn stat(&mut self, ino: u64) -> Result<VfsStat, i32> {
        self.fs.stat(ino).map(stat).map_err(FsError::to_errno)
    }

    fn read_dir(&mut self, ino: u64, cursor: u64, count: usize) -> Result<DirectoryPage, i32> {
        let mut entries = Vec::new();
        let next = self.fs.read_dir(ino, cursor, count, &mut entries).map_err(FsError::to_errno)?;
        Ok((entries.into_iter().map(|e| {
            let dt = match e.kind {
                FileKind::Dir => 4, FileKind::Regular => 8, FileKind::Symlink => 10, FileKind::Other => 0,
            };
            (e.ino, dt, e.name.into_bytes())
        }).collect(), next))
    }

    fn read_link(&mut self, ino: u64) -> Result<Vec<u8>, i32> {
        self.fs.readlink(ino).map_err(FsError::to_errno)
    }

    fn statfs(&mut self) -> Result<VfsStatVfs, i32> {
        let s = self.fs.statfs().map_err(FsError::to_errno)?;
        let mut label = [0; 62];
        let n = label.len().min(s.label.len());
        label[..n].copy_from_slice(&s.label.as_bytes()[..n]);
        Ok(VfsStatVfs {
            block_size: s.block_size, total_blocks: s.total_blocks, free_blocks: s.free_blocks,
            total_inodes: s.total_inodes, free_inodes: s.free_inodes, max_name_len: s.max_name_len,
            fs_kind: s.kind as u32, read_only: u8::from(s.read_only), label, label_len: n as u8,
        })
    }

    fn open(&mut self, ino: u64) -> Result<u64, i32> {
        self.fs.open_file(ino).map_err(FsError::to_errno)
    }

    fn close(&mut self, handle: u64) -> Result<(), i32> {
        self.fs.try_close_file(handle).map_err(FsError::to_errno)
    }

    fn read(&mut self, handle: u64, offset: u64, dst: &mut [u8]) -> Result<usize, i32> {
        self.fs.read_file(handle, offset, dst).map_err(FsError::to_errno)
    }

    fn write(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, i32> {
        self.fs.write_at(ino, offset, data).map_err(FsError::to_errno)
    }

    fn truncate(&mut self, ino: u64, len: u64) -> Result<(), i32> {
        self.fs.truncate(ino, len).map_err(FsError::to_errno)
    }

    fn create(&mut self, path: &[u8], mode: u32, directory: bool) -> Result<u64, i32> {
        let (dir, name) = self.parent(path)?;
        if directory { self.fs.mkdir(dir, name, mode) } else { self.fs.create(dir, name, mode) }
            .map_err(FsError::to_errno)
    }

    fn remove(&mut self, path: &[u8], directory: bool) -> Result<(), i32> {
        let (dir, name) = self.parent(path)?;
        if directory { self.fs.rmdir(dir, name) } else { self.fs.unlink(dir, name) }.map_err(FsError::to_errno)
    }

    fn rename(&mut self, old: &[u8], new: &[u8], flags: u32) -> Result<(), i32> {
        let (from, old) = self.parent(old)?;
        let (to, new) = self.parent(new)?;
        let mode = match flags {
            0 => Rename::Replace, 1 => Rename::NoReplace, 2 => Rename::Exchange,
            _ => return Err(FsError::InvalidArg.to_errno()),
        };
        self.fs.rename(from, old, to, new, mode).map_err(FsError::to_errno)
    }

    fn link(&mut self, ino: u64, path: &[u8]) -> Result<(), i32> {
        let (dir, name) = self.parent(path)?;
        self.fs.link(ino, dir, name).map_err(FsError::to_errno)
    }

    fn symlink(&mut self, target: &[u8], path: &[u8]) -> Result<(), i32> {
        let (dir, name) = self.parent(path)?;
        self.fs.symlink(dir, name, text(target)?).map(|_| ()).map_err(FsError::to_errno)
    }

    fn chmod(&mut self, ino: u64, mode: u32) -> Result<(), i32> {
        self.fs.chmod(ino, mode).map_err(FsError::to_errno)
    }

    fn utimens(&mut self, ino: u64, atime: Option<i64>, mtime: Option<i64>) -> Result<(), i32> {
        let (atime, mtime) = match (atime, mtime) {
            (Some(a), Some(m)) => (a, m),
            (None, None) => return Ok(()),
            _ => {
                let st = self.fs.stat(ino).map_err(FsError::to_errno)?;
                (atime.unwrap_or_else(|| st.atime_sec.saturating_mul(1_000_000_000)),
                 mtime.unwrap_or_else(|| st.mtime_sec.saturating_mul(1_000_000_000)))
            }
        };
        self.fs.utimens(ino, atime, mtime).map_err(FsError::to_errno)
    }

    fn xattr(&mut self, ino: u64, name: Option<&[u8]>) -> Result<Vec<u8>, i32> {
        if let Some(name) = name { return self.fs.getxattr(ino, text(name)?).map_err(FsError::to_errno); }
        let mut bytes = Vec::new();
        for name in self.fs.listxattr(ino).map_err(FsError::to_errno)? {
            bytes.extend_from_slice(name.as_bytes());
            bytes.push(0);
        }
        Ok(bytes)
    }

    fn set_xattr(&mut self, ino: u64, name: &[u8], value: Option<&[u8]>, flags: i32) -> Result<(), i32> {
        let name = text(name)?;
        let Some(value) = value else { return self.fs.removexattr(ino, name).map_err(FsError::to_errno) };
        if !(0..=2).contains(&flags) { return Err(FsError::InvalidArg.to_errno()); }
        if flags != 0 {
            match self.fs.getxattr(ino, name) {
                Ok(_) if flags == 1 => return Err(FsError::Exists.to_errno()),
                Ok(_) => {}
                Err(FsError::NoData) if flags == 1 => {}
                Err(e) => return Err(e.to_errno()),
            }
        }
        self.fs.setxattr(ino, name, value).map_err(FsError::to_errno)
    }

    fn sync(&mut self) -> Result<(), i32> { self.fs.sync().map_err(FsError::to_errno) }
}
