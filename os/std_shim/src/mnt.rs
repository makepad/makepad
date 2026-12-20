//! Mounted filesystems. The registry protects names only. Lock order for file I/O is
//! mapping, drain admission, volume, then the short cache recency lock.

use crate::sync::{DrainBarrier, FutexRwLock};
use crate::{Lock, EEXIST, EINVAL, ENODEV, ENOENT, ENOSPC};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

pub const MAX_MOUNTS: usize = 32;
pub const VFS_KIND_REGULAR: u8 = 1;
pub const VFS_KIND_DIR: u8 = 2;
pub const VFS_KIND_SYMLINK: u8 = 3;
pub const VFS_KIND_OTHER: u8 = 4;

const DT_UNKNOWN: u8 = 0;
const DT_DIR: u8 = 4;
const DT_REG: u8 = 8;
const DT_LNK: u8 = 10;

const READDIR_BUF_BYTES: usize = 16 * 1024;
const READLINK_BUF_BYTES: usize = 4096;

/// ABI-stable stat record returned across `MountedFsOps` (layout matches `RawFsStat`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VfsStat {
    pub ino: u64,
    pub size: u64,
    pub blocks_512: u64,
    pub atime_sec: i64,
    pub mtime_sec: i64,
    pub ctime_sec: i64,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub kind: u8,
    pub _pad: [u8; 7],
}

const _: () = assert!(core::mem::size_of::<VfsStat>() == 72);

/// ABI-stable statvfs record returned across `MountedFsOps` (layout matches `RawFsStatVfs`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VfsStatVfs {
    pub block_size: u64,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub total_inodes: u64,
    pub free_inodes: u64,
    pub max_name_len: u32,
    pub fs_kind: u32,
    pub read_only: u8,
    pub label_len: u8,
    pub label: [u8; 62],
}

const _: () = assert!(core::mem::size_of::<VfsStatVfs>() == 112);

impl Default for VfsStatVfs {
    fn default() -> Self {
        Self {
            block_size: 4096,
            total_blocks: 0,
            free_blocks: 0,
            total_inodes: 0,
            free_inodes: 0,
            max_name_len: 255,
            fs_kind: 0,
            read_only: 1,
            label_len: 0,
            label: [0; 62],
        }
    }
}

/// Host-supplied operations for one mounted volume (implemented either by `jit_host::fs_bridge`
/// dispatching into a Relax-JIT `fs_*` driver, or by a direct native adapter in host tests).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MountedFsOps {
    pub ctx: *mut u8,
    pub resolve: extern "C" fn(ctx: *mut u8, rel: *const u8, rel_len: usize, follow: u32, out: *mut VfsStat) -> i32,
    pub stat_ino: extern "C" fn(ctx: *mut u8, ino: u64, out: *mut VfsStat) -> i32,
    pub read_dir: extern "C" fn(
        ctx: *mut u8,
        dir_ino: u64,
        cursor: u64,
        max_entries: usize,
        out_buf: *mut u8,
        out_cap: usize,
        out_written: *mut usize,
        out_next: *mut u64,
    ) -> i32,
    pub open_file: extern "C" fn(ctx: *mut u8, ino: u64, out_handle: *mut u64) -> i32,
    pub read_file: extern "C" fn(ctx: *mut u8, handle: u64, offset: u64, out: *mut u8, len: usize, out_read: *mut usize) -> i32,
    pub close_file: extern "C" fn(ctx: *mut u8, handle: u64) -> i32,
    pub read_link: extern "C" fn(ctx: *mut u8, ino: u64, out: *mut u8, cap: usize, out_len: *mut usize) -> i32,
    pub statfs: extern "C" fn(ctx: *mut u8, out: *mut VfsStatVfs) -> i32,
    pub unmount: extern "C" fn(ctx: *mut u8) -> i32,
}


pub(crate) const EBUSY: i32 = 16;
const EIO: i32 = 5;
const EROFS: i32 = 30;
const PAGE: usize = 4096;
type Key = (u64, u64);
pub type DirectoryPage = (Vec<(u64, u8, Vec<u8>)>, u64);

/// Driver operations with a single receiver, erased at the mount boundary.
/// Directory entries use Linux d_type. Errors are positive errno values.
pub trait Volume: Send + Sync {
    fn resolve(&mut self, rel: &[u8], follow: bool) -> Result<VfsStat, i32>;
    fn stat(&mut self, ino: u64) -> Result<VfsStat, i32>;
    fn read_dir(&mut self, ino: u64, cursor: u64, count: usize) -> Result<DirectoryPage, i32>;
    fn read_link(&mut self, ino: u64) -> Result<Vec<u8>, i32>;
    fn statfs(&mut self) -> Result<VfsStatVfs, i32>;
    fn open(&mut self, ino: u64) -> Result<u64, i32>;
    fn close(&mut self, handle: u64) -> Result<(), i32>;
    fn read(&mut self, handle: u64, offset: u64, dst: &mut [u8]) -> Result<usize, i32>;
    fn write(&mut self, _: u64, _: u64, _: &[u8]) -> Result<usize, i32> { Err(EROFS) }
    fn truncate(&mut self, _: u64, _: u64) -> Result<(), i32> { Err(EROFS) }
    fn create(&mut self, _: &[u8], _: u32, _: bool) -> Result<u64, i32> { Err(EROFS) }
    fn remove(&mut self, _: &[u8], _: bool) -> Result<(), i32> { Err(EROFS) }
    fn rename(&mut self, _: &[u8], _: &[u8], _: u32) -> Result<(), i32> { Err(EROFS) }
    fn link(&mut self, _: u64, _: &[u8]) -> Result<(), i32> { Err(EROFS) }
    fn symlink(&mut self, _: &[u8], _: &[u8]) -> Result<(), i32> { Err(EROFS) }
    fn chmod(&mut self, _: u64, _: u32) -> Result<(), i32> { Err(EROFS) }
    fn utimens(&mut self, _: u64, _: Option<i64>, _: Option<i64>) -> Result<(), i32> { Err(EROFS) }
    fn xattr(&mut self, _: u64, _: Option<&[u8]>) -> Result<Vec<u8>, i32> { Err(95) }
    fn set_xattr(&mut self, _: u64, _: &[u8], _: Option<&[u8]>, _: i32) -> Result<(), i32> { Err(EROFS) }
    fn sync(&mut self) -> Result<(), i32> { Ok(()) }
    fn unmount(&mut self) -> Result<(), i32> { Ok(()) }
}

struct ReadOnly(MountedFsOps);
// SAFETY: mount_vfs requires a transferable context. Only an exclusive volume
// guard can invoke it, and unmount runs once after all such guards have left.
unsafe impl Send for ReadOnly {}
unsafe impl Sync for ReadOnly {}

fn status(rc: i32) -> Result<(), i32> {
    if rc < 0 { Err(rc.saturating_neg()) } else { Ok(()) }
}

impl Volume for ReadOnly {
    fn resolve(&mut self, rel: &[u8], follow: bool) -> Result<VfsStat, i32> {
        let mut st = VfsStat::default();
        status((self.0.resolve)(self.0.ctx, rel.as_ptr(), rel.len(), u32::from(follow), &mut st))?;
        Ok(st)
    }

    fn stat(&mut self, ino: u64) -> Result<VfsStat, i32> {
        let mut st = VfsStat::default();
        status((self.0.stat_ino)(self.0.ctx, ino, &mut st))?;
        Ok(st)
    }

    fn read_dir(&mut self, ino: u64, cursor: u64, count: usize) -> Result<DirectoryPage, i32> {
        let mut buf = vec![0u8; READDIR_BUF_BYTES];
        let (mut used, mut next) = (0, u64::MAX);
        status((self.0.read_dir)(self.0.ctx, ino, cursor, count, buf.as_mut_ptr(), buf.len(), &mut used, &mut next))?;
        let mut bytes = buf.get(..used).ok_or(EIO)?;
        let mut out = Vec::new();
        while !bytes.is_empty() {
            let header = bytes.get(..10).ok_or(EIO)?;
            let ino = u64::from_le_bytes(header[..8].try_into().unwrap());
            let kind = match header[8] {
                VFS_KIND_DIR => DT_DIR,
                VFS_KIND_REGULAR => DT_REG,
                VFS_KIND_SYMLINK => DT_LNK,
                _ => DT_UNKNOWN,
            };
            let end = 10 + usize::from(header[9]);
            out.push((ino, kind, bytes.get(10..end).ok_or(EIO)?.to_vec()));
            bytes = &bytes[end..];
        }
        Ok((out, next))
    }

    fn open(&mut self, ino: u64) -> Result<u64, i32> {
        let mut handle = 0;
        status((self.0.open_file)(self.0.ctx, ino, &mut handle))?;
        Ok(handle)
    }

    fn read(&mut self, handle: u64, offset: u64, out: &mut [u8]) -> Result<usize, i32> {
        let mut got = 0;
        status((self.0.read_file)(self.0.ctx, handle, offset, out.as_mut_ptr(), out.len(), &mut got))?;
        Ok(got.min(out.len()))
    }

    fn close(&mut self, handle: u64) -> Result<(), i32> { status((self.0.close_file)(self.0.ctx, handle)) }

    fn read_link(&mut self, ino: u64) -> Result<Vec<u8>, i32> {
        let mut buf = vec![0; READLINK_BUF_BYTES];
        let mut len = 0;
        status((self.0.read_link)(self.0.ctx, ino, buf.as_mut_ptr(), buf.len(), &mut len))?;
        buf.truncate(len);
        Ok(buf)
    }

    fn statfs(&mut self) -> Result<VfsStatVfs, i32> {
        let mut info = VfsStatVfs::default();
        status((self.0.statfs)(self.0.ctx, &mut info))?;
        Ok(info)
    }

    fn unmount(&mut self) -> Result<(), i32> { status((self.0.unmount)(self.0.ctx)) }
}

struct Recency {
    clock: u64,
    ages: BTreeMap<Key, u64>,
    order: BTreeMap<u64, Key>,
}

impl Recency {
    fn remove(&mut self, key: Key) {
        if let Some(age) = self.ages.remove(&key) { self.order.remove(&age); }
    }

    fn touch(&mut self, key: Key) {
        self.remove(key);
        self.clock += 1;
        self.ages.insert(key, self.clock);
        self.order.insert(self.clock, key);
    }
}

struct OpenInode {
    size: u64,
    refs: usize,
}

/// The driver's answers about names and inodes, read under the shared volume guard.
/// Whoever lets the driver change one of them drops it under the exclusive guard.
#[derive(Default)]
struct Attributes {
    /// By whether a final link is followed. Only `ENOENT` is kept of the errors.
    names: [BTreeMap<Vec<u8>, Result<u64, i32>>; 2],
    stats: BTreeMap<u64, VfsStat>,
    bytes: usize,
    limit: usize,
}

impl Attributes {
    /// The size of an entry without its name.
    const ENTRY: usize = 128;

    fn resolve(&self, rel: &[u8], follow: bool) -> Option<Result<VfsStat, i32>> {
        match *self.names[usize::from(follow)].get(rel)? {
            Ok(ino) => self.stats.get(&ino).copied().map(Ok),
            Err(e) => Some(Err(e)),
        }
    }

    fn keep(&mut self, stat: VfsStat) {
        if self.bytes > self.limit { self.clear(); }
        if self.stats.insert(stat.ino, stat).is_none() { self.bytes += Self::ENTRY; }
    }

    fn keep_name(&mut self, rel: &[u8], follow: bool, found: Result<VfsStat, i32>) {
        if found.is_err_and(|e| e != ENOENT) { return; }
        if self.bytes > self.limit { self.clear(); }
        if let Ok(stat) = found { self.keep(stat); }
        if self.names[usize::from(follow)].insert(rel.to_vec(), found.map(|stat| stat.ino)).is_none() {
            self.bytes += Self::ENTRY + rel.len();
        }
    }

    fn forget(&mut self, ino: u64) {
        if self.stats.remove(&ino).is_some() { self.bytes -= Self::ENTRY; }
    }

    fn clear(&mut self) { *self = Self { limit: self.limit, ..Self::default() }; }
}

struct VolumeState {
    driver: Box<dyn Volume>,
    attributes: Attributes,
    open: BTreeMap<u64, OpenInode>,
    pages: BTreeMap<Key, Box<[u8; PAGE]>>,
    lru: Lock<Recency>,
    dirty: BTreeSet<Key>,
    capacity: usize,
    pending: bool,
    close_error: Option<i32>,
}

impl VolumeState {
    fn resolve(&mut self, rel: &[u8], follow: bool) -> Result<VfsStat, i32> {
        if let Some(known) = self.attributes.resolve(rel, follow) { return known; }
        let found = self.driver.resolve(rel, follow);
        self.attributes.keep_name(rel, follow, found);
        found
    }

    fn stat(&mut self, ino: u64) -> Result<VfsStat, i32> {
        if let Some(&known) = self.attributes.stats.get(&ino) { return Ok(known); }
        let stat = self.driver.stat(ino)?;
        self.attributes.keep(stat);
        Ok(stat)
    }

    /// The driver, for a change to the names or to more than one inode.
    fn change(&mut self) -> &mut dyn Volume {
        self.attributes.clear();
        &mut *self.driver
    }

    /// The driver, for a change to the contents of `ino`.
    fn change_file(&mut self, ino: u64) -> &mut dyn Volume {
        self.attributes.forget(ino);
        &mut *self.driver
    }

    fn visible(&self, mut stat: VfsStat) -> VfsStat {
        if let Some(open) = self.open.get(&stat.ino) { stat.size = open.size; }
        stat
    }

    fn size(&self, ino: u64) -> Result<u64, i32> {
        self.open.get(&ino).map(|file| file.size).ok_or(EIO)
    }

    fn discard(&mut self, key: Key) {
        self.lru.lock().remove(key);
        self.pages.remove(&key);
        self.dirty.remove(&key);
    }

    fn discard_from(&mut self, ino: u64, first: u64) {
        while let Some((&key, _)) = self.pages.range((ino, first)..=(ino, u64::MAX)).next() {
            self.discard(key);
        }
    }

    // Only retire a run after the entire write succeeds. A failing barrier
    // leaves pending set so another fsync cannot report a spurious success.
    fn writeback(&mut self, only: Option<u64>) -> Result<(), i32> {
        let range = (only.unwrap_or(0), 0)..=(only.unwrap_or(u64::MAX), u64::MAX);
        while let Some(&(ino, first)) = self.dirty.range(range.clone()).next() {
            let start = first * PAGE as u64;
            let size = self.size(ino)?;
            let mut run = Vec::new();
            let mut page = first;
            while self.dirty.contains(&(ino, page)) && run.len() < 256 * 1024 {
                let bytes = (size - page * PAGE as u64).min(PAGE as u64) as usize;
                run.extend_from_slice(&self.pages[&(ino, page)][..bytes]);
                page += 1;
            }
            if self.change_file(ino).write(ino, start, &run)? != run.len() { return Err(EIO); }
            for i in first..page { self.dirty.remove(&(ino, i)); }
            self.pending = true;
            // A previous close may have failed to stage this inode. Retain
            // its logical length only until the last run has been retried.
            if self.open[&ino].refs == 0 && self.dirty.range((ino, page)..=(ino, u64::MAX)).next().is_none() {
                self.open.remove(&ino);
            }
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<(), i32> {
        self.writeback(None)?;
        if self.pending {
            self.driver.sync()?;
            self.pending = false;
        }
        if let Some(e) = self.close_error.take() { return Err(e); }
        Ok(())
    }

    /// Even a clean page cache can have driver metadata awaiting a final
    /// device barrier (exFAT volume flags and allocation metadata).
    fn sync_before_unmount(&mut self) -> Result<(), i32> {
        self.pending = true;
        self.sync()
    }

    fn trim(&mut self, limit: usize) -> Result<(), i32> {
        while self.pages.len() > limit {
            let oldest = *self.lru.lock().order.first_key_value().unwrap().1;
            if self.dirty.contains(&oldest) { self.sync()?; }
            self.discard(oldest);
        }
        Ok(())
    }

    fn load(&mut self, key: Key, handle: u64, overwrite: bool) -> Result<(), i32> {
        if self.pages.contains_key(&key) { return Ok(()); }
        self.trim(self.capacity - 1)?;
        let mut page = Box::new([0; PAGE]);
        let at = key.1 * PAGE as u64;
        if !overwrite && at < self.size(key.0)? {
            let mut done = 0;
            while done < PAGE {
                let n = self.driver.read(handle, at + done as u64, &mut page[done..])?;
                if n == 0 { break; }
                if n > PAGE - done { return Err(EIO); }
                done += n;
            }
        }
        self.pages.insert(key, page);
        self.lru.lock().touch(key);
        Ok(())
    }

    fn truncate(&mut self, ino: u64, len: u64) -> Result<(), i32> {
        self.writeback(Some(ino))?;
        self.change_file(ino).truncate(ino, len)?;
        self.pending = true;
        if let Some(file) = self.open.get_mut(&ino) { file.size = len; }
        self.discard_from(ino, len / PAGE as u64);
        Ok(())
    }
}

pub struct MountSlot {
    id: u32,
    path: Vec<u8>,
    read_only: bool,
    mounted: AtomicBool,
    drain: DrainBarrier,
    state: FutexRwLock<VolumeState>,
    budget: usize,
}

impl Drop for MountSlot {
    fn drop(&mut self) {
        // A detached read-only volume can still have outstanding munmaps.
        crate::heap::unregister_pager(self.id);
    }
}

impl MountSlot {
    pub(crate) fn id(&self) -> u32 { self.id }
    pub(crate) fn is_read_only(&self) -> bool { self.read_only }
    pub(crate) fn is_mounted(&self) -> bool { self.mounted.load(Ordering::Acquire) }
    pub(crate) fn budget(&self) -> usize { self.budget }

    // Called with this mount's pager locked. Reclaimable VM frames and the
    // file LRU share the budget. A private copy belongs to its writer.
    pub(crate) fn reserve_mapped(&self, bytes: usize) -> Result<(), i32> {
        if self.read_only { return Ok(()); }
        self.access(|v| {
            let capacity = (self.budget - bytes) / PAGE;
            v.trim(capacity)?;
            v.capacity = capacity;
            Ok(())
        })
    }

    fn access<T>(&self, f: impl FnOnce(&mut VolumeState) -> Result<T, i32>) -> Result<T, i32> {
        let _guard = self.drain.enter().ok_or(ENODEV)?;
        let mut state = self.state.write();
        if !self.is_mounted() { return Err(ENODEV); }
        f(&mut state)
    }

    pub(crate) fn modify<T>(&self, f: impl FnOnce(&mut dyn Volume) -> Result<T, i32>) -> Result<T, i32> {
        if self.read_only { return Err(EROFS); }
        self.access(|v| {
            let out = f(v.change())?;
            v.pending = true;
            Ok(out)
        })
    }

    /// What `get` finds without the driver, while other threads look as well.
    fn known<T>(&self, get: impl FnOnce(&VolumeState) -> Option<T>) -> Result<Option<T>, i32> {
        let _guard = self.drain.enter().ok_or(ENODEV)?;
        let state = self.state.read();
        if !self.is_mounted() { return Err(ENODEV); }
        Ok(get(&state))
    }

    pub(crate) fn resolve(&self, rel: &[u8], follow: bool) -> Result<VfsStat, i32> {
        let known = self.known(|v| Some(v.attributes.resolve(rel, follow)?.map(|stat| v.visible(stat))))?;
        known.unwrap_or_else(|| self.access(|v| v.resolve(rel, follow).map(|stat| v.visible(stat))))
    }

    pub(crate) fn stat_ino(&self, ino: u64) -> Result<VfsStat, i32> {
        let known = self.known(|v| v.attributes.stats.get(&ino).map(|&stat| v.visible(stat)))?;
        known.map_or_else(|| self.access(|v| v.stat(ino).map(|stat| v.visible(stat))), Ok)
    }

    pub(crate) fn read_dir(&self, ino: u64, cursor: u64, count: usize) -> Result<DirectoryPage, i32> {
        self.access(|v| v.driver.read_dir(ino, cursor, count))
    }

    pub(crate) fn read_link(&self, ino: u64) -> Result<Vec<u8>, i32> {
        self.access(|v| v.driver.read_link(ino))
    }

    pub(crate) fn xattr(&self, rel: &[u8], name: Option<&[u8]>) -> Result<Vec<u8>, i32> {
        let name = name.map(|n| n.to_vec());
        self.access(|v| {
            let ino = v.resolve(rel, true)?.ino;
            v.driver.xattr(ino, name.as_deref())
        })
    }

    pub(crate) fn statfs(&self) -> Result<VfsStatVfs, i32> {
        self.access(|v| v.driver.statfs())
    }

    pub(crate) fn open(&self, rel: &[u8], create: Option<u32>, exclusive: bool, directory: bool, nofollow: bool)
        -> Result<(VfsStat, Option<u64>), i32>
    {
        self.access(|v| {
            let stat = match v.resolve(rel, !(exclusive || nofollow)) {
                Ok(_) if exclusive => return Err(EEXIST),
                Ok(st) => v.visible(st),
                Err(ENOENT) if !directory && create.is_some() => {
                    let ino = v.change().create(rel, create.unwrap(), false)?;
                    v.pending = true;
                    v.stat(ino)?
                }
                Err(e) => return Err(e),
            };
            if stat.kind == VFS_KIND_DIR { return Ok((stat, None)); }
            if directory { return Err(20); }
            if stat.kind == VFS_KIND_SYMLINK { return Err(40); }
            if stat.kind != VFS_KIND_REGULAR { return Err(95); }
            let handle = v.driver.open(stat.ino)?;
            v.open.entry(stat.ino).or_insert(OpenInode { size: stat.size, refs: 0 }).refs += 1;
            Ok((stat, Some(handle)))
        })
    }

    pub(crate) fn close_file(&self, ino: u64, handle: u64, deferred: bool) -> Result<(), i32> {
        self.access(|v| {
            let open = v.open.get_mut(&ino).ok_or(EIO)?;
            open.refs -= 1;
            let mut result = Ok(());
            if open.refs == 0 {
                if !self.read_only && v.stat(ino).is_ok_and(|s| s.nlink == 0) {
                    // Closing the final handle reaps the orphan. Staging its
                    // unobservable bytes could fail on a full disk.
                    v.discard_from(ino, 0);
                    v.attributes.forget(ino);
                    v.pending = true;
                } else if !self.read_only {
                    result = v.writeback(Some(ino));
                }
                if result.is_ok() { v.open.remove(&ino); }
            }
            result = result.and(v.driver.close(handle));
            if deferred && result.is_err() { v.close_error = result.err(); }
            result
        })
    }

    pub(crate) fn read_file(&self, ino: u64, handle: u64, offset: u64, dst: &mut [u8]) -> Result<usize, i32> {
        if self.read_only { return self.access(|v| v.driver.read(handle, offset, dst)); }
        let _guard = self.drain.enter().ok_or(ENODEV)?;
        let mut done = 0;
        while done < dst.len() {
            let at = offset + done as u64;
            let key = (ino, at / PAGE as u64);
            let within = at as usize % PAGE;
            let state = self.state.read();
            let left = state.size(ino)?.saturating_sub(at);
            let n = (PAGE - within).min(dst.len() - done).min(left as usize);
            if n == 0 { break; }
            if let Some(page) = state.pages.get(&key) {
                state.lru.lock().touch(key);
                dst[done..done + n].copy_from_slice(&page[within..within + n]);
                done += n;
            } else {
                drop(state);
                let mut v = self.state.write();
                if at >= v.size(ino)? { break; }
                if let Err(e) = v.load(key, handle, false) {
                    return if done == 0 { Err(e) } else { Ok(done) };
                }
            }
        }
        Ok(done)
    }

    pub(crate) fn write_file(&self, ino: u64, handle: u64, offset: Option<u64>, src: &[u8]) -> Result<(u64, usize), i32> {
        if self.read_only { return Err(EROFS); }
        self.access(|v| {
            let start = offset.unwrap_or(v.size(ino)?);
            if start.checked_add(src.len() as u64).is_none_or(|n| n > i64::MAX as u64) { return Err(27); }
            let mut done = 0;
            while done < src.len() {
                let at = start + done as u64;
                let key = (ino, at / PAGE as u64);
                let within = at as usize % PAGE;
                let n = (PAGE - within).min(src.len() - done);
                let ready = if v.dirty.len() >= v.capacity.div_ceil(4) && !v.dirty.contains(&key) {
                    v.sync()
                } else { Ok(()) };
                if let Err(e) = ready.and_then(|_| v.load(key, handle, n == PAGE)) {
                    return if done == 0 { Err(e) } else { Ok((start, done)) };
                }
                v.pages.get_mut(&key).unwrap()[within..within + n].copy_from_slice(&src[done..done + n]);
                v.lru.lock().touch(key);
                v.dirty.insert(key);
                let open = v.open.get_mut(&ino).unwrap();
                open.size = open.size.max(at + n as u64);
                done += n;
            }
            Ok((start, done))
        })
    }

    pub(crate) fn truncate(&self, ino: u64, len: u64) -> Result<(), i32> {
        if self.read_only { return Err(EROFS); }
        self.access(|v| v.truncate(ino, len))
    }

    pub(crate) fn sync(&self) -> Result<(), i32> {
        if self.read_only { return Ok(()); }
        self.access(VolumeState::sync)
    }
}

struct MountRegistry {
    next_id: u32,
    mounts: Vec<Arc<MountSlot>>,
}

static MOUNTS: Lock<MountRegistry> = Lock::new(MountRegistry { next_id: 1, mounts: Vec::new() });

fn mount_path(name: &str) -> Result<Vec<u8>, i32> {
    if name.starts_with('/') {
        if name.len() >= 4096 || name.contains('\0') || (name != "/" &&
            name[1..].split('/').any(|p| p.is_empty() || p == "." || p == ".." || p.len() > 255)) {
            return Err(EINVAL);
        }
        // The vault is always owned by its authenticated filesystem.
        if name == "/secrets" || name.starts_with("/secrets/") { return Err(1); }
        return Ok(name.as_bytes().to_vec());
    }
    if !(1..=32).contains(&name.len()) ||
        !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') { return Err(EINVAL); }
    Ok([b"/mnt/".as_slice(), name.as_bytes()].concat())
}

fn install(name: &str, read_only: bool, driver: Box<dyn Volume>, cache_bytes: usize) -> Result<u32, i32> {
    let path = mount_path(name)?;
    let budget = if cache_bytes == 0 {
        (crate::pal().total_ram_bytes as usize / 8).clamp(32 << 20, 256 << 20)
    } else { cache_bytes.max(PAGE + crate::heap::page_size()) };
    let mut reg = MOUNTS.lock();
    if reg.mounts.iter().any(|m| m.path == path) { return Err(EEXIST); }
    if reg.mounts.len() >= MAX_MOUNTS { return Err(ENOSPC); }
    let id = reg.next_id;
    reg.next_id = id.checked_add(1).ok_or(ENOSPC)?;
    let slot = Arc::new(MountSlot {
        id, path, read_only, budget,
        mounted: AtomicBool::new(true),
        drain: DrainBarrier::new(),
        state: FutexRwLock::new(VolumeState {
            driver, attributes: Attributes { limit: budget / 32, ..Attributes::default() }, open: BTreeMap::new(), capacity: budget / PAGE, pages: BTreeMap::new(),
            dirty: BTreeSet::new(), pending: false, close_error: None,
            lru: Lock::new(Recency { clock: 0, ages: BTreeMap::new(), order: BTreeMap::new() }),
        }),
    });
    crate::heap::register_pager(id);
    reg.mounts.push(slot);
    Ok(id)
}

/// Installs an existing read-only driver. A bare name denotes /mnt/<name>.
///
/// # Safety
/// The ops table must be readable and its context callable from any thread
/// until the single unmount callback. Calls into the context are serialized.
pub unsafe fn mount_vfs(name: &str, read_only: bool, ops: *const MountedFsOps) -> Result<u32, i32> {
    if !read_only || ops.is_null() { return Err(EINVAL); }
    // SAFETY: the caller guarantees a readable table. Its contents are copied.
    install(name, true, Box::new(ReadOnly(*ops)), 0)
}

/// A zero budget uses one eighth of RAM, clamped to 32–256 MiB. The minimum
/// holds one file page and one native VM frame so a fault can make progress.
pub fn mount_rw_vfs(path: &str, mut driver: Box<dyn Volume>, cache_bytes: usize) -> Result<u32, i32> {
    let stats = driver.statfs()?;
    // A native removable driver may have recovered a read-only volume.
    // Never start writeback or grant write access to such a mount.
    if stats.read_only != 0 {
        if path.starts_with('/') && !path.starts_with("/mnt/") { return Err(EROFS); }
        return install(path, true, driver, cache_bytes);
    }
    // FsKind::Mpfs in the filesystem ABI. The shim cannot depend on the
    // resident adapter, which itself depends on this mount table.
    const MPFS: u32 = 10;
    if path == "/home" && stats.fs_kind == MPFS {
        crate::fs_store::migrate_store_home_to_mpfs(&mut *driver)?;
    }
    #[cfg(not(test))]
    ensure_writeback()?;
    install(path, false, driver, cache_bytes)
}

/// The registry keeps the name reserved until the barrier is durable. A live
/// descriptor, mapping, or in-flight path operation pins a writable volume.
pub fn unmount_vfs(id: u32) -> Result<(), i32> {
    let slot = {
        let reg = MOUNTS.lock();
        let slot = reg.mounts.iter().find(|m| m.id == id).ok_or(ENOENT)?;
        if !slot.is_mounted() || (!slot.read_only && (Arc::strong_count(slot) != 1
            || reg.mounts.iter().any(|other| other.id != id && relative(&other.path, &slot.path).is_some()))) {
            return Err(EBUSY);
        }
        slot.mounted.store(false, Ordering::Release);
        slot.clone()
    };
    crate::fs_store::wake_mount_locks(id);
    slot.drain.close_and_drain();
    let mut state = slot.state.write();
    if !slot.read_only {
        if let Err(e) = state.sync_before_unmount() {
            slot.drain.reopen();
            slot.mounted.store(true, Ordering::Release);
            return Err(e);
        }
    }
    let result = state.driver.unmount();
    drop(state);
    MOUNTS.lock().mounts.retain(|m| m.id != id);
    result
}

fn relative<'a>(path: &'a [u8], root: &[u8]) -> Option<&'a [u8]> {
    if path == root { return Some(b""); }
    if root == b"/" { return path.strip_prefix(b"/"); }
    path.strip_prefix(root)?.strip_prefix(b"/")
}

pub(crate) fn find(path: &[u8]) -> Option<(Arc<MountSlot>, &[u8])> {
    if path == b"/secrets" || path.starts_with(b"/secrets/") { return None; }
    let reg = MOUNTS.lock();
    reg.mounts.iter().filter_map(|m| relative(path, &m.path).map(|p| (m, p)))
        .max_by_key(|(m, _)| m.path.len()).map(|(slot, path)| (slot.clone(), path))
}

pub(crate) fn children(path: &[u8]) -> Vec<Vec<u8>> {
    let mut names: Vec<_> = MOUNTS.lock().mounts.iter().filter_map(|m| {
        let rel = relative(&m.path, path)?;
        (!rel.is_empty()).then(|| rel.split(|&b| b == b'/').next().unwrap().to_vec())
    }).collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// Legacy enumeration returns bare names for volumes directly under /mnt.
pub fn list_mounts() -> Vec<(u32, String)> {
    MOUNTS.lock().mounts.iter().map(|m| {
        let name = m.path.strip_prefix(b"/mnt/").filter(|p| !p.contains(&b'/')).unwrap_or(&m.path);
        (m.id, String::from_utf8_lossy(name).into_owned())
    }).collect()
}

#[derive(Clone, Debug)]
pub struct MountInfo {
    pub id: u32,
    pub path: String,
    pub label: String,
    pub kind: u32,
    pub capacity: u64,
    pub free_bytes: u64,
    pub read_only: bool,
    pub cache_bytes: usize,
    pub dirty_pages: usize,
}

pub fn mount_info() -> Result<Vec<MountInfo>, i32> {
    let mounts = MOUNTS.lock().mounts.clone();
    mounts.iter().map(|slot| {
        let info = slot.statfs()?;
        let state = slot.state.read();
        Ok(MountInfo {
            id: slot.id, path: String::from_utf8_lossy(&slot.path).into_owned(),
            kind: info.fs_kind, read_only: slot.read_only || info.read_only != 0,
            label: String::from_utf8_lossy(&info.label[..usize::from(info.label_len).min(info.label.len())]).into_owned(),
            capacity: info.total_blocks.saturating_mul(info.block_size),
            free_bytes: info.free_blocks.saturating_mul(info.block_size),
            cache_bytes: state.pages.len() * PAGE, dirty_pages: state.dirty.len(),
        })
    }).collect()
}

pub(crate) fn flush_all() -> Result<(), i32> {
    let mounts = MOUNTS.lock().mounts.clone();
    let mut result = Ok(());
    for slot in mounts.into_iter().filter(|s| !s.read_only && s.is_mounted()) {
        if let Err(e) = crate::heap::flush_maps(slot.id, None).and_then(|_| slot.sync()) {
            if result.is_ok() { result = Err(e); }
        }
    }
    result
}

#[cfg(not(test))]
fn ensure_writeback() -> Result<(), i32> {
    use core::ffi::c_void;
    use core::sync::atomic::AtomicU32;
    static STARTED: Lock<bool> = Lock::new(false);
    static TIMER: AtomicU32 = AtomicU32::new(0);

    extern "C" fn writeback(_: *mut c_void) -> *mut c_void {
        loop {
            (crate::pal().futex_wait)(TIMER.as_ptr(), 0, 2_000_000_000);
            if let Err(e) = flush_all() {
                use core::fmt::Write;
                let _ = writeln!(crate::Console, "[fs] mounted volume writeback failed (errno {e})");
            }
        }
    }

    let mut started = STARTED.lock();
    if !*started {
        let mut tid = 0;
        // SAFETY: the worker has no borrowed arguments and lives with the shim.
        let rc = unsafe { crate::pthread::pthread_create(&mut tid, core::ptr::null(), writeback, core::ptr::null_mut()) };
        if rc != 0 { return Err(rc); }
        *started = true;
        // SAFETY: tid belongs to the joinable worker just started.
        unsafe { crate::pthread::pthread_detach(tid); }
    }
    Ok(())
}

#[cfg(test)]
fn lookup_mount(name: &[u8]) -> Option<Arc<MountSlot>> {
    let path = mount_path(core::str::from_utf8(name).ok()?).ok()?;
    find(&path).map(|(m, _)| m)
}

#[cfg(test)]
pub(crate) fn clear_all_mounts() {
    for (id, _) in list_mounts() { unmount_vfs(id).unwrap(); }
    MOUNTS.lock().next_id = 1;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_store::test_env::{await_parked, pal_counts, TEST_SERIAL};
    use std::sync::atomic::{AtomicBool, AtomicU32};
    use std::sync::Barrier;

    /// A volume whose `stat_ino` holds its caller until released.
    struct Probe {
        entered: Barrier,
        release: Barrier,
        unmounts: AtomicU32,
    }

    fn probe<'a>(ctx: *mut u8) -> &'a Probe {
        unsafe { &*(ctx as *const Probe) }
    }

    extern "C" fn p_resolve(_: *mut u8, _: *const u8, _: usize, _: u32, _: *mut VfsStat) -> i32 {
        -ENOENT
    }
    extern "C" fn p_stat_ino(ctx: *mut u8, ino: u64, out: *mut VfsStat) -> i32 {
        let p = probe(ctx);
        p.entered.wait();
        p.release.wait();
        unsafe { out.write(VfsStat { ino, kind: VFS_KIND_REGULAR, ..VfsStat::default() }) };
        0
    }
    extern "C" fn p_read_dir(_: *mut u8, _: u64, _: u64, _: usize, _: *mut u8, _: usize, _: *mut usize, _: *mut u64) -> i32 {
        -ENOENT
    }
    extern "C" fn p_open_file(_: *mut u8, _: u64, _: *mut u64) -> i32 {
        -ENOENT
    }
    extern "C" fn p_read_file(_: *mut u8, _: u64, _: u64, _: *mut u8, _: usize, _: *mut usize) -> i32 {
        -ENOENT
    }
    extern "C" fn p_close_file(_: *mut u8, _: u64) -> i32 {
        0
    }
    extern "C" fn p_read_link(_: *mut u8, _: u64, _: *mut u8, _: usize, _: *mut usize) -> i32 {
        -ENOENT
    }
    extern "C" fn p_statfs(_: *mut u8, _: *mut VfsStatVfs) -> i32 {
        -ENOENT
    }
    extern "C" fn p_unmount(ctx: *mut u8) -> i32 {
        probe(ctx).unmounts.fetch_add(1, Ordering::SeqCst);
        0
    }

    #[test]
    fn test_mnt_detach_drains_via_futex_not_yield() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let probe = Probe { entered: Barrier::new(2), release: Barrier::new(2), unmounts: AtomicU32::new(0) };
        let ops = MountedFsOps {
            ctx: &probe as *const Probe as *mut u8,
            resolve: p_resolve,
            stat_ino: p_stat_ino,
            read_dir: p_read_dir,
            open_file: p_open_file,
            read_file: p_read_file,
            close_file: p_close_file,
            read_link: p_read_link,
            statfs: p_statfs,
            unmount: p_unmount,
        };
        let id = unsafe { mount_vfs("drain_probe", true, &ops) }.expect("mount");
        let slot = lookup_mount(b"drain_probe").expect("mounted");
        let before = pal_counts();
        std::thread::scope(|s| {
            let reader = s.spawn(|| slot.stat_ino(7).map(|st| st.ino));
            probe.entered.wait();
            let unmounter = s.spawn(|| unmount_vfs(id));
            // The detach sleeps on the barrier's futex while the call is in flight.
            await_parked(1);
            assert_eq!(probe.unmounts.load(Ordering::SeqCst), 0, "unmount ran under an in-flight call");
            probe.release.wait();
            assert_eq!(reader.join().unwrap(), Ok(7), "the in-flight call completes");
            assert_eq!(unmounter.join().unwrap(), Ok(()));
        });
        let after = pal_counts();
        assert_eq!(probe.unmounts.load(Ordering::SeqCst), 1, "unmount runs exactly once");
        assert!(after[0] > before[0], "detach must sleep in futex_wait");
        assert!(after[1] > before[1], "the last in-flight call must futex_wake the detach");
        assert_eq!(after[2], before[2], "detach must not call thread_yield");
        assert_eq!(slot.stat_ino(7).map(|st| st.ino), Err(ENODEV), "a detached slot refuses calls");
    }

    /// A flat directory in memory that counts the questions about names and inodes.
    #[derive(Default)]
    struct Flat {
        names: BTreeMap<Vec<u8>, u64>,
        files: BTreeMap<u64, (VfsStat, Vec<u8>)>,
        asked: std::sync::Arc<AtomicU32>,
    }

    impl Flat {
        fn file(&mut self, ino: u64) -> Result<&mut (VfsStat, Vec<u8>), i32> { self.files.get_mut(&ino).ok_or(ENOENT) }
    }

    impl Volume for Flat {
        fn resolve(&mut self, rel: &[u8], _: bool) -> Result<VfsStat, i32> {
            self.asked.fetch_add(1, Ordering::Relaxed);
            if rel == b"broken" { return Err(EIO); }
            let ino = *self.names.get(rel).ok_or(ENOENT)?;
            Ok(self.file(ino)?.0)
        }
        fn stat(&mut self, ino: u64) -> Result<VfsStat, i32> {
            self.asked.fetch_add(1, Ordering::Relaxed);
            Ok(self.file(ino)?.0)
        }
        fn read_dir(&mut self, _: u64, _: u64, _: usize) -> Result<DirectoryPage, i32> { Err(EIO) }
        fn read_link(&mut self, _: u64) -> Result<Vec<u8>, i32> { Err(EINVAL) }
        fn statfs(&mut self) -> Result<VfsStatVfs, i32> { Ok(VfsStatVfs { read_only: 0, ..VfsStatVfs::default() }) }
        fn open(&mut self, ino: u64) -> Result<u64, i32> { Ok(ino) }
        fn close(&mut self, ino: u64) -> Result<(), i32> {
            if self.file(ino)?.0.nlink == 0 { self.files.remove(&ino); }
            Ok(())
        }
        fn read(&mut self, ino: u64, at: u64, dst: &mut [u8]) -> Result<usize, i32> {
            let bytes = self.file(ino)?.1.get(at as usize..).unwrap_or_default();
            let n = bytes.len().min(dst.len());
            dst[..n].copy_from_slice(&bytes[..n]);
            Ok(n)
        }
        fn write(&mut self, ino: u64, at: u64, src: &[u8]) -> Result<usize, i32> {
            let (stat, bytes) = self.file(ino)?;
            let end = at as usize + src.len();
            bytes.resize(bytes.len().max(end), 0);
            bytes[at as usize..end].copy_from_slice(src);
            (stat.size, stat.mtime_sec) = (bytes.len() as u64, stat.mtime_sec + 1);
            Ok(src.len())
        }
        fn truncate(&mut self, ino: u64, len: u64) -> Result<(), i32> {
            let (stat, bytes) = self.file(ino)?;
            bytes.resize(len as usize, 0);
            (stat.size, stat.mtime_sec) = (len, stat.mtime_sec + 1);
            Ok(())
        }
        fn create(&mut self, rel: &[u8], mode: u32, _: bool) -> Result<u64, i32> {
            let ino = self.files.len() as u64 + 2;
            self.files.insert(ino, (VfsStat { ino, mode, nlink: 1, kind: VFS_KIND_REGULAR, ..VfsStat::default() }, Vec::new()));
            self.names.insert(rel.to_vec(), ino);
            Ok(ino)
        }
        fn remove(&mut self, rel: &[u8], _: bool) -> Result<(), i32> {
            let ino = self.names.remove(rel).ok_or(ENOENT)?;
            self.file(ino)?.0.nlink -= 1;
            Ok(())
        }
        fn rename(&mut self, old: &[u8], new: &[u8], _: u32) -> Result<(), i32> {
            let ino = self.names.remove(old).ok_or(ENOENT)?;
            self.names.insert(new.to_vec(), ino);
            Ok(())
        }
        fn chmod(&mut self, ino: u64, mode: u32) -> Result<(), i32> { self.file(ino)?.0.mode = mode; Ok(()) }
    }

    /// A mounted `Flat` with the file `a` open and holding `abc`.
    fn flat(name: &str, cache_bytes: usize) -> (u32, Arc<MountSlot>, std::sync::Arc<AtomicU32>, u64) {
        let volume = Flat::default();
        let asked = volume.asked.clone();
        let id = mount_rw_vfs(name, Box::new(volume), cache_bytes).unwrap();
        let slot = lookup_mount(name.as_bytes()).unwrap();
        let (stat, _) = slot.open(b"a", Some(0o600), false, false, false).unwrap();
        assert_eq!(slot.write_file(stat.ino, stat.ino, None, b"abc"), Ok((0, 3)));
        slot.sync().unwrap();
        (id, slot, asked, stat.ino)
    }

    #[test]
    fn cached_answers_need_no_driver_and_no_exclusive_guard() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (id, slot, asked, ino) = flat("shared_probe", 0);
        let ask = move |slot: &MountSlot| {
            let mut bytes = [0; 4];
            (slot.resolve(b"a", true).map(|st| (st.ino, st.size)), slot.resolve(b"none", false).map(|st| st.ino),
                slot.stat_ino(ino).map(|st| st.size), slot.read_file(ino, ino, 0, &mut bytes), bytes)
        };
        let first = ask(&slot);
        assert_eq!(first, (Ok((ino, 3)), Err(ENOENT), Ok(3), Ok(3), *b"abc\0"));
        let before = asked.load(Ordering::Relaxed);
        let (sent, answers) = std::sync::mpsc::channel();
        let reading = slot.state.read();
        let other = std::thread::spawn({
            let slot = slot.clone();
            move || sent.send(ask(&slot))
        });
        let during = answers.recv_timeout(std::time::Duration::from_secs(10));
        drop(reading);
        other.join().unwrap().unwrap();
        assert_eq!(during, Ok(first), "a second reader does not wait for the first");
        assert_eq!(asked.load(Ordering::Relaxed), before);
        // Only an absent name is an answer. A failed lookup is asked again.
        for more in 1..=2 {
            assert_eq!(slot.resolve(b"broken", true).map(|st| st.ino), Err(EIO));
            assert_eq!(asked.load(Ordering::Relaxed), before + more);
        }
        slot.close_file(ino, ino, false).unwrap();
        drop(slot);
        unmount_vfs(id).unwrap();
    }

    #[test]
    fn every_change_shows_in_the_next_answer() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (id, slot, _, ino) = flat("change_probe", 0);
        let seen = |name: &[u8]| slot.resolve(name, true).map(|st| (st.ino, st.size, st.mode, st.mtime_sec, st.nlink));
        assert_eq!((seen(b"a"), seen(b"b")), (Ok((ino, 3, 0o600, 1, 1)), Err(ENOENT)));
        slot.modify(|v| v.chmod(ino, 0o640)).unwrap();
        assert_eq!(seen(b"a"), Ok((ino, 3, 0o640, 1, 1)));
        slot.write_file(ino, ino, Some(3), b"de").unwrap();
        assert_eq!(seen(b"a"), Ok((ino, 5, 0o640, 1, 1)), "an unwritten page shows in the size");
        slot.sync().unwrap();
        assert_eq!(seen(b"a"), Ok((ino, 5, 0o640, 2, 1)));
        slot.truncate(ino, 1).unwrap();
        assert_eq!(seen(b"a"), Ok((ino, 1, 0o640, 3, 1)));
        assert_eq!(slot.modify(|v| v.rename(b"a", b"b", 0)), Ok(()));
        assert_eq!((seen(b"a"), seen(b"b")), (Err(ENOENT), Ok((ino, 1, 0o640, 3, 1))));
        let (made, handle) = slot.open(b"a", Some(0o600), true, false, false).unwrap();
        assert_eq!(seen(b"a"), Ok((made.ino, 0, 0o600, 0, 1)), "a new file replaces the absent name");
        slot.close_file(made.ino, handle.unwrap(), false).unwrap();
        slot.modify(|v| v.remove(b"b", false)).unwrap();
        assert_eq!((seen(b"b"), slot.stat_ino(ino).map(|st| st.nlink)), (Err(ENOENT), Ok(0)));
        slot.close_file(ino, ino, false).unwrap();
        assert_eq!(slot.stat_ino(ino).map(|st| st.nlink), Err(ENOENT), "the last close ends a removed file");
        drop(slot);
        unmount_vfs(id).unwrap();
    }

    #[test]
    fn cached_names_stay_within_their_share_of_the_budget() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (id, slot, asked, ino) = flat("bounded_probe", 1 << 20);
        for n in 0..2_000 {
            assert!(slot.resolve(format!("absent/{n}").as_bytes(), true).is_err_and(|e| e == ENOENT));
            let cached = &slot.state.read().attributes;
            assert!(cached.bytes <= cached.limit + 1024, "{} bytes", cached.bytes);
            let names = cached.names.iter().flatten();
            let held = names.map(|(name, _)| name.len() + Attributes::ENTRY).sum::<usize>() + cached.stats.len() * Attributes::ENTRY;
            assert_eq!(cached.bytes, held);
        }
        let before = asked.load(Ordering::Relaxed);
        assert!(slot.resolve(b"absent/1999", true).is_err());
        assert_eq!(asked.load(Ordering::Relaxed), before, "the newest name is kept");
        slot.close_file(ino, ino, false).unwrap();
        drop(slot);
        unmount_vfs(id).unwrap();
    }

    #[test]
    fn test_drain_barrier_reopen_cycle_uses_futex() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let barrier = DrainBarrier::new_closed();
        assert!(barrier.enter().is_none(), "a barrier made closed admits nobody");
        barrier.reopen();
        let before = pal_counts();
        let drained = AtomicBool::new(false);
        std::thread::scope(|s| {
            let a = barrier.enter().expect("a reopened barrier admits a call");
            let b = barrier.enter().expect("and a second one");
            let closer = s.spawn(|| {
                barrier.close_and_drain();
                drained.store(true, Ordering::Release);
            });
            await_parked(1);
            assert!(barrier.enter().is_none(), "no call is admitted while closing");
            drop(a);
            assert!(!drained.load(Ordering::Acquire), "the drain waits for every admitted call");
            drop(b);
            closer.join().unwrap();
        });
        let after = pal_counts();
        assert!(drained.load(Ordering::Acquire));
        assert!(barrier.enter().is_none(), "a drained barrier stays closed");
        barrier.reopen();
        assert!(barrier.enter().is_some(), "reopen admits calls again");
        assert!(after[0] > before[0], "the drain must sleep in futex_wait");
        assert!(after[1] > before[1], "the last call out must futex_wake the drain");
        assert_eq!(after[2], before[2], "the drain must not call thread_yield");
    }
}
