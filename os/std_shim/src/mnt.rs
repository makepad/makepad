//! Mounted filesystems. The registry protects names only. Lock order for file I/O is
//! mapping, drain admission, volume, then the short cache recency lock.

use crate::lru::{Lru, NONE};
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

/// Host-supplied operations for one mounted volume (implemented either by `relax_host::fs_bridge`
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
pub(crate) const RENAME_EXCHANGE: u32 = 2;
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

struct CachedPage {
    key: Key,
    /// `PAGE` bytes, or none while the slot is free. Each page is its own allocation, since the
    /// budget is shared with mapped frames and what leaves the cache must return to the heap.
    data: Box<[u8]>,
    dirty: bool,
    /// The next slot with the same hash.
    chain: u32,
    /// The neighbours in the list of the inode's pages.
    before: u32,
    after: u32,
}

/// The cached pages of one inode.
struct InodePages {
    first: u32,
    count: u64,
    /// No page at or past this one is cached.
    end: u64,
}

/// File pages in slots, found by hash. The slots are numbered by `lru`, which has its own lock
/// so that readers who share the volume can record a use.
struct PageCache {
    slots: Vec<CachedPage>,
    /// The first slot of each hash: a power of two of them, at least one per page.
    buckets: Vec<u32>,
    inodes: BTreeMap<u64, InodePages>,
    /// The pages with `dirty` set, in the order they are written back.
    dirty: BTreeSet<Key>,
    lru: Lock<Lru<()>>,
}

impl PageCache {
    fn new() -> Self {
        Self { slots: Vec::new(), buckets: vec![NONE; 64], inodes: BTreeMap::new(), dirty: BTreeSet::new(), lru: Lock::new(Lru::default()) }
    }

    fn len(&self) -> usize { self.lru.lock().len() }

    fn bucket(&self, (ino, page): Key) -> usize {
        const K: u64 = 0x9e37_79b9_7f4a_7c15;
        let hash = (ino.wrapping_mul(K).rotate_left(32) ^ page).wrapping_mul(K);
        (hash >> (64 - self.buckets.len().trailing_zeros())) as usize
    }

    fn find(&self, key: Key) -> Option<u32> {
        let mut slot = self.buckets[self.bucket(key)];
        while let Some(page) = self.slots.get(slot as usize) {
            if page.key == key { return Some(slot); }
            slot = page.chain;
        }
        None
    }

    fn touch(&self, slot: u32) { self.lru.lock().touch(slot); }

    fn is_dirty(&self, key: Key) -> bool { self.find(key).is_some_and(|slot| self.slots[slot as usize].dirty) }

    /// The page for a write.
    fn change(&mut self, slot: u32) -> &mut [u8] {
        let page = &mut self.slots[slot as usize];
        if !page.dirty {
            page.dirty = true;
            self.dirty.insert(page.key);
        }
        &mut page.data
    }

    fn set_clean(&mut self, key: Key) {
        if self.dirty.remove(&key) {
            if let Some(slot) = self.find(key) { self.slots[slot as usize].dirty = false; }
        }
    }

    /// Adds a clean page that is not cached yet, as the newest.
    fn insert(&mut self, key: Key, data: Box<[u8]>) -> u32 {
        let slot = self.lru.lock().insert(());
        if slot as usize >= self.buckets.len() { self.grow(); }
        let bucket = self.bucket(key);
        let inode = self.inodes.entry(key.0).or_insert(InodePages { first: NONE, count: 0, end: 0 });
        let after = core::mem::replace(&mut inode.first, slot);
        inode.count += 1;
        inode.end = inode.end.max(key.1 + 1);
        if let Some(page) = self.slots.get_mut(after as usize) { page.before = slot; }
        let chain = core::mem::replace(&mut self.buckets[bucket], slot);
        let page = CachedPage { key, data, dirty: false, chain, before: NONE, after };
        match self.slots.get_mut(slot as usize) {
            Some(free) => *free = page,
            None => self.slots.push(page),
        }
        slot
    }

    /// For a slot past the last one, so every slot there is holds a page.
    fn grow(&mut self) {
        self.buckets = vec![NONE; self.buckets.len() * 2];
        for slot in 0..self.slots.len() {
            let bucket = self.bucket(self.slots[slot].key);
            self.slots[slot].chain = core::mem::replace(&mut self.buckets[bucket], slot as u32);
        }
    }

    fn remove(&mut self, slot: u32) {
        if self.lru.lock().remove(slot).is_none() { return; }
        let page = &mut self.slots[slot as usize];
        page.data = Box::default();
        let CachedPage { key, chain, before, after, .. } = *page;
        if core::mem::take(&mut page.dirty) { self.dirty.remove(&key); }
        let bucket = self.bucket(key);
        if self.buckets[bucket] == slot {
            self.buckets[bucket] = chain;
        } else {
            let mut at = self.buckets[bucket];
            while self.slots[at as usize].chain != slot { at = self.slots[at as usize].chain; }
            self.slots[at as usize].chain = chain;
        }
        if let Some(page) = self.slots.get_mut(after as usize) { page.before = before; }
        if let Some(page) = self.slots.get_mut(before as usize) { page.after = after; }
        let Some(inode) = self.inodes.get_mut(&key.0) else { return };
        if inode.first == slot { inode.first = after; }
        inode.count -= 1;
        if inode.count == 0 { self.inodes.remove(&key.0); }
    }

    /// Drops the pages of `ino` from `first` on: looks each up, or goes through all the inode
    /// has when that is less.
    fn remove_from(&mut self, ino: u64, first: u64) {
        let Some(inode) = self.inodes.get_mut(&ino) else { return };
        let (end, mut slot) = (inode.end, inode.first);
        if first >= end { return; }
        inode.end = first;
        if end - first <= inode.count {
            for page in first..end {
                if let Some(slot) = self.find((ino, page)) { self.remove(slot); }
            }
        } else {
            while let Some(page) = self.slots.get(slot as usize) {
                let after = page.after;
                if page.key.1 >= first { self.remove(slot); }
                slot = after;
            }
        }
    }
}

struct OpenInode {
    size: u64,
    refs: usize,
    /// Why the last write of its dirty pages failed.
    error: Option<i32>,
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
    pages: PageCache,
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

    /// Runs `op`. Blocks freed since the last commit are only free after the next, so a full
    /// volume with a commit outstanding gets that commit and one more try.
    fn reclaiming<T>(&mut self, mut op: impl FnMut(&mut Self) -> Result<T, i32>) -> Result<T, i32> {
        match op(self) {
            Err(ENOSPC) if self.pending && self.commit().is_ok() => op(self),
            result => result,
        }
    }

    // Only retire a run after the entire write succeeds. A failing barrier
    // leaves pending set so another fsync cannot report a spurious success.
    fn write_dirty(&mut self, ino: u64) -> Result<(), i32> {
        while let Some(&(_, first)) = self.pages.dirty.range((ino, 0)..=(ino, u64::MAX)).next() {
            let start = first * PAGE as u64;
            let size = self.size(ino)?;
            let mut run = Vec::new();
            let mut page = first;
            while let Some(cached) = self.pages.find((ino, page)).map(|slot| &self.pages.slots[slot as usize]) {
                if !cached.dirty || run.len() >= 256 * 1024 { break; }
                let bytes = (size - page * PAGE as u64).min(PAGE as u64) as usize;
                run.extend_from_slice(&cached.data[..bytes]);
                page += 1;
            }
            if self.change_file(ino).write(ino, start, &run)? != run.len() { return Err(EIO); }
            for i in first..page { self.pages.set_clean((ino, i)); }
            self.pending = true;
        }
        self.retire(ino);
        Ok(())
    }

    /// A close that could not write keeps the inode's logical length until its last page is
    /// written or dropped.
    fn retire(&mut self, ino: u64) {
        if self.open.get(&ino).is_some_and(|file| file.refs == 0) && self.pages.dirty.range((ino, 0)..=(ino, u64::MAX)).next().is_none() {
            self.open.remove(&ino);
        }
    }

    /// Hands dirty pages to the driver. An inode that cannot be written keeps its pages and its
    /// error, and does not hold up the others. Returns the first error.
    fn writeback(&mut self, only: Option<u64>) -> Result<(), i32> {
        let mut result = Ok(());
        let mut next = Some(only.unwrap_or(0));
        while let Some(&(ino, _)) = next.and_then(|from| self.pages.dirty.range((from, 0)..=(only.unwrap_or(u64::MAX), u64::MAX)).next()) {
            let written = self.reclaiming(|v| v.write_dirty(ino));
            if let Some(file) = self.open.get_mut(&ino) {
                if let Some(e) = written.err().filter(|_| file.error != written.err()) {
                    use core::fmt::Write;
                    let _ = writeln!(crate::Console, "[fs] inode {ino} cannot be written back (errno {e}), its pages stay in memory");
                }
                file.error = written.err();
            }
            result = result.and(written);
            next = if only.is_some() { None } else { ino.checked_add(1) };
        }
        result
    }

    fn commit(&mut self) -> Result<(), i32> {
        if self.pending {
            self.driver.sync()?;
            self.pending = false;
        }
        Ok(())
    }

    /// Commits everything that can be written, whatever cannot.
    fn flush(&mut self) -> Result<(), i32> {
        let written = self.writeback(None);
        self.commit()?;
        written
    }

    fn sync(&mut self) -> Result<(), i32> {
        self.flush()?;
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
            let Some((oldest, _)) = self.pages.lru.lock().oldest() else { break };
            if self.pages.slots[oldest as usize].dirty {
                if let Err(e) = self.flush() {
                    if self.pending || self.pages.dirty.len() >= self.pages.len() { return Err(e); }
                    // Pages that cannot be written stay, clean ones make room for them.
                    for slot in self.pages.dirty.iter().filter_map(|&key| self.pages.find(key)) { self.pages.touch(slot); }
                    continue;
                }
            }
            self.pages.remove(oldest);
        }
        Ok(())
    }

    /// The slot of a page, read from the driver unless it is cached or about to be overwritten.
    fn load(&mut self, key: Key, handle: u64, overwrite: bool) -> Result<u32, i32> {
        if let Some(slot) = self.pages.find(key) { return Ok(slot); }
        self.trim(self.capacity - 1)?;
        let mut page = vec![0; PAGE].into_boxed_slice();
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
        Ok(self.pages.insert(key, page))
    }

    /// Pages past `len` are dropped unwritten, so a file the volume has no room for can shrink.
    fn truncate(&mut self, ino: u64, len: u64) -> Result<(), i32> {
        self.reclaiming(|v| v.change_file(ino).truncate(ino, len))?;
        self.pending = true;
        if let Some(file) = self.open.get_mut(&ino) { file.size = len; }
        self.pages.remove_from(ino, len.div_ceil(PAGE as u64));
        if let Some(slot) = self.pages.find((ino, len / PAGE as u64)) { self.pages.slots[slot as usize].data[len as usize % PAGE..].fill(0); }
        self.retire(ino);
        Ok(())
    }

    /// The file that loses its last name when `rel` goes.
    fn last_name(&mut self, rel: &[u8]) -> Option<u64> {
        self.resolve(rel, false).ok().filter(|st| st.kind == VFS_KIND_REGULAR && st.nlink <= 1).map(|st| st.ino)
    }

    /// Changes the names. A file this leaves with no name and no open handle has no reader for its
    /// unwritten pages, and its inode number may name another file next.
    fn unname(&mut self, unnamed: Option<u64>, mut op: impl FnMut(&mut dyn Volume) -> Result<(), i32>) -> Result<(), i32> {
        self.reclaiming(|v| op(v.change()))?;
        self.pending = true;
        if let Some(ino) = unnamed.filter(|ino| self.open.get(ino).is_none_or(|file| file.refs == 0)) {
            self.pages.remove_from(ino, 0);
            self.attributes.forget(ino);
            self.open.remove(&ino);
        }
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

    pub(crate) fn remove(&self, rel: &[u8], directory: bool) -> Result<(), i32> {
        if self.read_only { return Err(EROFS); }
        self.access(|v| {
            let unnamed = v.last_name(rel);
            v.unname(unnamed, |driver| driver.remove(rel, directory))
        })
    }

    pub(crate) fn rename(&self, from: &[u8], to: &[u8], flags: u32) -> Result<(), i32> {
        if self.read_only { return Err(EROFS); }
        self.access(|v| {
            // Two spellings of one name may differ only in case.
            let source = v.resolve(from, false)?.ino;
            let replaced = if flags == RENAME_EXCHANGE { None } else { v.last_name(to).filter(|&ino| ino != source) };
            v.unname(replaced, |driver| driver.rename(from, to, flags))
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
                    let ino = v.reclaiming(|v| v.change().create(rel, create.unwrap(), false))?;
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
            v.open.entry(stat.ino).or_insert(OpenInode { size: stat.size, refs: 0, error: None }).refs += 1;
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
                    v.pages.remove_from(ino, 0);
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
            if let Some(slot) = state.pages.find(key) {
                state.pages.touch(slot);
                dst[done..done + n].copy_from_slice(&state.pages.slots[slot as usize].data[within..within + n]);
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
                let ready = if v.pages.dirty.len() >= v.capacity.div_ceil(4) && !v.pages.is_dirty(key) {
                    // Another file's unwritable pages do not stop this one.
                    v.flush().or_else(|e| if v.pending || v.open[&ino].error.is_some() { Err(e) } else { Ok(()) })
                } else { Ok(()) };
                let slot = match ready.and_then(|_| v.load(key, handle, n == PAGE)) {
                    Ok(slot) => slot,
                    Err(e) => return if done == 0 { Err(e) } else { Ok((start, done)) },
                };
                v.pages.touch(slot);
                v.pages.change(slot)[within..within + n].copy_from_slice(&src[done..done + n]);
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
            driver, attributes: Attributes { limit: budget / 32, ..Attributes::default() }, open: BTreeMap::new(), capacity: budget / PAGE, pages: PageCache::new(),
            pending: false, close_error: None,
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

/// Stands in for a volume that is there but cannot be mounted, so that nothing below `path`
/// is taken for it: read-only, with [`UNAVAILABLE_NOTE`] saying `why` and `EIO` for the rest.
pub fn mount_unavailable(path: &str, why: String) -> Result<u32, i32> {
    install(path, true, Box::new(Unavailable(why)), 0)
}

pub const UNAVAILABLE_NOTE: &str = "UNAVAILABLE.txt";
struct Unavailable(String);

impl Volume for Unavailable {
    fn resolve(&mut self, rel: &[u8], _: bool) -> Result<VfsStat, i32> {
        if rel.is_empty() { self.stat(1) } else if rel == UNAVAILABLE_NOTE.as_bytes() { self.stat(2) } else { Err(EIO) }
    }
    fn stat(&mut self, ino: u64) -> Result<VfsStat, i32> {
        let (kind, mode, nlink, size) = if ino == 1 { (VFS_KIND_DIR, 0o040555, 2, 0) } else { (VFS_KIND_REGULAR, 0o100444, 1, self.0.len() as u64) };
        Ok(VfsStat { ino, kind, mode, nlink, size, blocks_512: size.div_ceil(512), ..VfsStat::default() })
    }
    fn read_dir(&mut self, _: u64, cursor: u64, _: usize) -> Result<DirectoryPage, i32> {
        Ok((if cursor == 0 { vec![(2, DT_REG, UNAVAILABLE_NOTE.into())] } else { Vec::new() }, u64::MAX))
    }
    fn read_link(&mut self, _: u64) -> Result<Vec<u8>, i32> { Err(EINVAL) }
    fn statfs(&mut self) -> Result<VfsStatVfs, i32> { Ok(VfsStatVfs::default()) }
    fn open(&mut self, ino: u64) -> Result<u64, i32> { Ok(ino) }
    fn close(&mut self, _: u64) -> Result<(), i32> { Ok(()) }
    fn read(&mut self, _: u64, offset: u64, dst: &mut [u8]) -> Result<usize, i32> {
        let rest = usize::try_from(offset).ok().and_then(|at| self.0.as_bytes().get(at..)).unwrap_or_default();
        let n = rest.len().min(dst.len());
        dst[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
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
            cache_bytes: state.pages.len() * PAGE, dirty_pages: state.pages.dirty.len(),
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

#[cfg(all(test, feature = "self-tests"))]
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
        handles: BTreeMap<u64, u32>,
        asked: std::sync::Arc<AtomicU32>,
        /// Bytes it holds, when bounded. What is freed is free again after the next sync.
        room: Option<usize>,
        freed: usize,
        durable: Durable,
    }

    /// The named files as of the last sync.
    type Durable = std::sync::Arc<std::sync::Mutex<BTreeMap<Vec<u8>, Vec<u8>>>>;

    impl Flat {
        fn reap(&mut self, ino: u64) {
            if self.handles.get(&ino).is_none_or(|&n| n == 0) && self.files[&ino].0.nlink == 0 {
                self.freed += self.files.remove(&ino).unwrap().1.len();
            }
        }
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
        fn open(&mut self, ino: u64) -> Result<u64, i32> { *self.handles.entry(ino).or_default() += 1; Ok(ino) }
        fn close(&mut self, ino: u64) -> Result<(), i32> {
            *self.handles.get_mut(&ino).ok_or(EIO)? -= 1;
            self.reap(ino);
            Ok(())
        }
        fn sync(&mut self) -> Result<(), i32> {
            self.freed = 0;
            *self.durable.lock().unwrap() = self.names.iter().map(|(name, ino)| (name.clone(), self.files[ino].1.clone())).collect();
            Ok(())
        }
        fn read(&mut self, ino: u64, at: u64, dst: &mut [u8]) -> Result<usize, i32> {
            let bytes = self.file(ino)?.1.get(at as usize..).unwrap_or_default();
            let n = bytes.len().min(dst.len());
            dst[..n].copy_from_slice(&bytes[..n]);
            Ok(n)
        }
        fn write(&mut self, ino: u64, at: u64, src: &[u8]) -> Result<usize, i32> {
            let end = at as usize + src.len();
            let used = self.freed + self.files.iter().map(|(&i, f)| if i == ino { f.1.len().max(end) } else { f.1.len() }).sum::<usize>();
            if self.room.is_some_and(|room| used > room) { return Err(ENOSPC); }
            let (stat, bytes) = self.file(ino)?;
            bytes.resize(bytes.len().max(end), 0);
            bytes[at as usize..end].copy_from_slice(src);
            (stat.size, stat.mtime_sec) = (bytes.len() as u64, stat.mtime_sec + 1);
            Ok(src.len())
        }
        fn truncate(&mut self, ino: u64, len: u64) -> Result<(), i32> {
            let (stat, bytes) = self.file(ino)?;
            let freed = bytes.len().saturating_sub(len as usize);
            bytes.resize(len as usize, 0);
            (stat.size, stat.mtime_sec) = (len, stat.mtime_sec + 1);
            self.freed += freed;
            Ok(())
        }
        fn create(&mut self, rel: &[u8], mode: u32, _: bool) -> Result<u64, i32> {
            let ino = self.files.last_key_value().map_or(2, |(&last, _)| last + 1);
            self.files.insert(ino, (VfsStat { ino, mode, nlink: 1, kind: VFS_KIND_REGULAR, ..VfsStat::default() }, Vec::new()));
            self.names.insert(rel.to_vec(), ino);
            Ok(ino)
        }
        fn remove(&mut self, rel: &[u8], _: bool) -> Result<(), i32> {
            let ino = self.names.remove(rel).ok_or(ENOENT)?;
            self.file(ino)?.0.nlink -= 1;
            self.reap(ino);
            Ok(())
        }
        fn rename(&mut self, old: &[u8], new: &[u8], _: u32) -> Result<(), i32> {
            let ino = self.names.remove(old).ok_or(ENOENT)?;
            if self.names.contains_key(new) { self.remove(new, false)?; }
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
        assert_eq!(slot.rename(b"a", b"b", 0), Ok(()));
        assert_eq!((seen(b"a"), seen(b"b")), (Err(ENOENT), Ok((ino, 1, 0o640, 3, 1))));
        let (made, handle) = slot.open(b"a", Some(0o600), true, false, false).unwrap();
        assert_eq!(seen(b"a"), Ok((made.ino, 0, 0o600, 0, 1)), "a new file replaces the absent name");
        slot.close_file(made.ino, handle.unwrap(), false).unwrap();
        slot.remove(b"b", false).unwrap();
        assert_eq!((seen(b"b"), slot.stat_ino(ino).map(|st| st.nlink)), (Err(ENOENT), Ok(0)));
        slot.close_file(ino, ino, false).unwrap();
        assert_eq!(slot.stat_ino(ino).map(|st| st.nlink), Err(ENOENT), "the last close ends a removed file");
        drop(slot);
        unmount_vfs(id).unwrap();
    }

    /// A bounded volume and what it holds durably.
    fn bounded(name: &str, room: usize) -> (u32, Arc<MountSlot>, Durable) {
        let volume = Flat { room: Some(room), ..Flat::default() };
        let durable = volume.durable.clone();
        let id = mount_rw_vfs(name, Box::new(volume), 64 * PAGE).unwrap();
        (id, lookup_mount(name.as_bytes()).unwrap(), durable)
    }

    fn make(slot: &MountSlot, name: &[u8], bytes: &[u8]) -> Result<u64, i32> {
        let (stat, handle) = slot.open(name, Some(0o600), false, false, false)?;
        assert_eq!(slot.write_file(stat.ino, handle.unwrap(), Some(0), bytes), Ok((0, bytes.len())));
        slot.close_file(stat.ino, handle.unwrap(), false).map(|_| stat.ino)
    }

    #[test]
    fn a_file_that_cannot_be_written_holds_up_no_other_and_leaves_with_its_name() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (id, slot, durable) = bounded("full_probe", 4 * PAGE);
        let names = || durable.lock().unwrap().iter().map(|(name, bytes)| (name.clone(), bytes.len())).collect::<Vec<_>>();
        assert_eq!(make(&slot, b"big", &[1; 6 * PAGE]), Err(ENOSPC));
        make(&slot, b"fits", &[2; PAGE]).unwrap();
        assert_eq!(slot.sync(), Err(ENOSPC), "the loss is reported");
        assert_eq!(names(), [(b"big".to_vec(), 0), (b"fits".to_vec(), PAGE)], "the healthy file is durable");
        // Removed, or replaced by a rename: its pages go with its name.
        slot.remove(b"big", false).unwrap();
        assert_eq!(slot.sync(), Ok(()));
        assert_eq!(make(&slot, b"big", &[3; 6 * PAGE]), Err(ENOSPC));
        slot.rename(b"fits", b"big", 0).unwrap();
        assert_eq!(slot.sync(), Ok(()));
        assert_eq!(names(), [(b"big".to_vec(), PAGE)]);
        assert!(slot.state.read().pages.dirty.is_empty() && slot.state.read().open.is_empty());
        // The next file may get the removed inode's number, but none of its pages.
        let old = make(&slot, b"next", &[4; 2 * PAGE]).unwrap();
        slot.remove(b"next", false).unwrap();
        let (stat, handle) = slot.open(b"next", Some(0o600), false, false, false).unwrap();
        slot.write_file(stat.ino, handle.unwrap(), Some(PAGE as u64), b"x").unwrap();
        let mut seen = [9; 2];
        slot.read_file(stat.ino, handle.unwrap(), 0, &mut seen).unwrap();
        assert_eq!((stat.ino, seen), (old, [0; 2]));
        slot.close_file(stat.ino, handle.unwrap(), false).unwrap();
        drop(slot);
        unmount_vfs(id).unwrap();
    }

    #[test]
    fn a_full_volume_commits_to_reuse_freed_blocks_and_lets_a_file_shrink() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (id, slot, durable) = bounded("reuse_probe", 4 * PAGE);
        make(&slot, b"old", &[1; 4 * PAGE]).unwrap();
        slot.remove(b"old", false).unwrap();
        make(&slot, b"new", &[2; 3 * PAGE]).expect("the removed file's blocks are free after a commit");
        let (stat, handle) = slot.open(b"over", Some(0o600), false, false, false).unwrap();
        slot.write_file(stat.ino, handle.unwrap(), Some(0), &[3; 3 * PAGE]).unwrap();
        slot.truncate(stat.ino, 10).unwrap();
        slot.truncate(stat.ino, 20).unwrap();
        slot.close_file(stat.ino, handle.unwrap(), false).unwrap();
        slot.sync().unwrap();
        assert_eq!(durable.lock().unwrap()[&b"over"[..]], [[3; 10], [0; 10]].concat());
        drop(slot);
        unmount_vfs(id).unwrap();
    }

    #[test]
    fn page_cache_matches_an_ordered_map() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let mut cache = PageCache::new();
        // The model: the pages' first bytes and dirtiness, and the keys from the oldest use.
        let mut model: BTreeMap<Key, (u8, bool)> = BTreeMap::new();
        let mut order: Vec<Key> = Vec::new();
        let mut state = 1u32;
        let mut random = move |n: u32| { state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223); (state >> 8) % n };
        for step in 0..30_000u32 {
            // One page of each inode is far from the others, as in a sparse file.
            let page = random(80);
            let key = (u64::from(random(4)), if page == 79 { 1 << 40 } else { page.into() });
            let used = match random(200) {
                0 => {
                    cache.remove_from(key.0, key.1);
                    model.retain(|k, _| k.0 != key.0 || k.1 < key.1);
                    order.retain(|k| model.contains_key(k));
                    None
                }
                1..40 => {
                    if let Some((slot, _)) = cache.lru.lock().oldest() {
                        assert_eq!(cache.slots[slot as usize].key, order[0], "the least recently used page goes first");
                    }
                    if !order.is_empty() {
                        let slot = cache.lru.lock().oldest().map(|(slot, _)| slot).unwrap();
                        cache.remove(slot);
                        model.remove(&order.remove(0));
                    }
                    None
                }
                40..60 => {
                    cache.set_clean(key);
                    if let Some(page) = model.get_mut(&key) { page.1 = false; }
                    None
                }
                kind => {
                    let slot = cache.find(key).unwrap_or_else(|| cache.insert(key, vec![0; PAGE].into_boxed_slice()));
                    cache.touch(slot);
                    let page = model.entry(key).or_insert((0, false));
                    if kind < 100 {
                        cache.change(slot)[0] = step as u8;
                        *page = (step as u8, true);
                    }
                    Some(key)
                }
            };
            if let Some(key) = used {
                order.retain(|&k| k != key);
                order.push(key);
            }
            let found = cache.find(key).map(|slot| &cache.slots[slot as usize]).map(|page| (page.data[0], page.dirty));
            assert_eq!(found, model.get(&key).copied());
            assert_eq!(cache.is_dirty(key), found.is_some_and(|page| page.1));
            if step % 64 == 0 {
                assert_eq!(cache.len(), model.len());
                assert!(model.keys().all(|&key| cache.find(key).is_some()));
                assert!(cache.dirty.iter().eq(model.iter().filter(|(_, page)| page.1).map(|(key, _)| key)));
                assert_eq!(cache.inodes.values().map(|inode| inode.count).sum::<u64>(), model.len() as u64);
                // What left the cache holds no memory.
                assert_eq!(cache.slots.iter().filter(|page| !page.data.is_empty()).count(), model.len());
            }
        }
        for ino in 0..4 { cache.remove_from(ino, 0); }
        assert!(cache.len() == 0 && cache.inodes.is_empty() && cache.dirty.is_empty());
        assert!(cache.buckets.iter().all(|&slot| slot == NONE));
    }

    #[test]
    fn a_full_cache_evicts_the_oldest_page_and_writes_dirty_ones_first() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let (id, slot, durable) = bounded("evict_probe", 1 << 20);
        let (stat, handle) = slot.open(b"f", Some(0o600), false, false, false).unwrap();
        let (ino, handle) = (stat.ino, handle.unwrap());
        let capacity = slot.state.read().capacity;
        let cached = |page: usize| slot.state.read().pages.find((ino, page as u64)).is_some();
        let read = |page: usize| {
            let mut byte = [0];
            assert_eq!(slot.read_file(ino, handle, (page * PAGE) as u64, &mut byte), Ok(1));
            byte[0]
        };
        for page in 0..capacity {
            slot.write_file(ino, handle, Some((page * PAGE) as u64), &[page as u8 + 1; PAGE]).unwrap();
        }
        assert_eq!(slot.state.read().pages.len(), capacity);
        // A hit saves page 0, so page 1 is the next to go.
        assert_eq!(read(0), 1);
        slot.write_file(ino, handle, Some((capacity * PAGE) as u64), &[99; PAGE]).unwrap();
        assert_eq!((cached(0), cached(1), cached(2)), (true, false, true));
        assert_eq!(slot.state.read().pages.len(), capacity);
        // The oldest page is dirty again: evicting it must not lose the write.
        for page in 3..=capacity { read(page); }
        slot.write_file(ino, handle, Some(2 * PAGE as u64), b"!").unwrap();
        for page in (3..=capacity).chain([0, 1]) { read(page); }
        assert!(!cached(2));
        assert_eq!((read(2), read(1)), (b'!', 2));
        // Shrinking drops what lies past the end, and only that.
        slot.truncate(ino, 2 * PAGE as u64 + 1).unwrap();
        assert!((3..=capacity).all(|page| !cached(page)) && cached(2));
        slot.close_file(ino, handle, false).unwrap();
        slot.sync().unwrap();
        assert_eq!(durable.lock().unwrap()[&b"f"[..]].len(), 2 * PAGE + 1);
        slot.remove(b"f", false).unwrap();
        assert_eq!(slot.state.read().pages.len(), 0);
        drop(slot);
        unmount_vfs(id).unwrap();
    }

    #[test]
    fn mapped_frames_leave_in_order_of_last_fault_and_private_copies_stay() {
        use crate::{fs_store, heap};
        const FRAMES: usize = 8;
        let _serial = TEST_SERIAL.lock().unwrap();
        fs_store::test_env::install_fresh_store(64);
        let page = heap::page_size();
        let id = mount_rw_vfs("frame_probe", Box::new(Flat::default()), 2 * FRAMES * page).unwrap();
        // SAFETY: the path is NUL-terminated.
        let fd = unsafe { fs_store::open(c"/mnt/frame_probe/f".as_ptr(), 0o102, 0o600) };
        assert_eq!(fs_store::ftruncate64(fd, (4 * FRAMES * page) as i64), 0);
        let map = |flags| {
            // SAFETY: the PAL chooses an unused address.
            let base = unsafe { heap::mmap_impl(core::ptr::null_mut(), 4 * FRAMES * page, 3, flags, fd, 0) };
            assert_ne!(base, heap::MAP_FAILED);
            base as usize
        };
        let (shared, private) = (map(1), map(2));
        let fault = |addr: usize, write| assert!(heap::file_fault(addr, write));
        let resident = |base: usize| (0..4 * FRAMES).filter(|n| heap::is_resident(id, base + n * page)).collect::<Vec<_>>();
        for n in 0..FRAMES { fault(shared + n * page, n == 2); }
        // A second fault, reading or writing, makes a frame the newest.
        fault(shared, false);
        fault(shared + page, true);
        for n in FRAMES..FRAMES + 3 { fault(shared + n * page, false); }
        assert_eq!(resident(shared), [0, 1, 5, 6, 7, 8, 9, 10], "frames 2, 3 and 4 were the oldest");
        // A private page is clean and can go, until its first write makes it the only copy.
        fault(private, false);
        fault(private + page, false);
        assert_eq!(resident(shared).len(), FRAMES - 2);
        fault(private, true);
        for n in 0..2 * FRAMES { fault(shared + n * page, false); }
        assert_eq!(resident(shared), (FRAMES..2 * FRAMES).collect::<Vec<_>>());
        assert_eq!(resident(private), [0]);
        for base in [shared, private] {
            assert_eq!(heap::munmap_impl(base as *mut _, 4 * FRAMES * page), 0);
        }
        assert_eq!(heap::resident_pages(id), 0);
        assert_eq!(fs_store::close(fd), 0);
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
