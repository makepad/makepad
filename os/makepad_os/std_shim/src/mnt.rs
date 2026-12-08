//! Read-only `/mnt/<name>` VFS mount table with atomic detachment and in-flight drain barrier
//! (mirrors `net_sock.rs` for zero-deadlock, zero-UAF sudden USB hot-unplug).

use crate::{pal, Lock, EEXIST, EINVAL, ENODEV, ENOENT, ENOSPC};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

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

/// Per-mount futex mutex serializing `&mut self` calls into a single mounted volume.
/// Never masks signals or holds `FS.lock()` across I/O.
pub(super) struct MountIoLock {
    state: AtomicU32,
}

pub(super) struct MountIoGuard<'a> {
    lock: &'a MountIoLock,
}

impl MountIoLock {
    pub(super) const fn new() -> Self {
        Self { state: AtomicU32::new(0) }
    }

    pub(super) fn lock(&self) -> MountIoGuard<'_> {
        if self.state.compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed).is_err() {
            self.lock_slow();
        }
        MountIoGuard { lock: self }
    }

    #[cold]
    fn lock_slow(&self) {
        for _ in 0..crate::LOCK_SPIN_LIMIT {
            core::hint::spin_loop();
            if self.state.load(Ordering::Relaxed) == 0
                && self.state.compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed).is_ok()
            {
                return;
            }
        }
        while self.state.swap(2, Ordering::Acquire) != 0 {
            if crate::pthread::futex_wait(self.state.as_ptr(), 2, -1) == -EINVAL {
                core::hint::spin_loop();
            }
        }
    }
}

impl Drop for MountIoGuard<'_> {
    fn drop(&mut self) {
        if self.lock.state.swap(0, Ordering::Release) == 2 {
            crate::pthread::futex_wake(self.lock.state.as_ptr(), 1);
        }
    }
}

pub struct MountSlot {
    id: u32,
    name: Vec<u8>,
    read_only: bool,
    ops: AtomicPtr<MountedFsOps>,
    inflight: AtomicU32,
    io_lock: MountIoLock,
}

struct MountGuard<'a> {
    slot: &'a MountSlot,
    ops: &'a MountedFsOps,
}

impl<'a> MountGuard<'a> {
    fn acquire(slot: &'a MountSlot) -> Option<Self> {
        slot.inflight.fetch_add(1, Ordering::SeqCst);
        let ptr = slot.ops.load(Ordering::SeqCst);
        if ptr.is_null() {
            slot.inflight.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Self {
            slot,
            ops: unsafe { &*ptr },
        })
    }
}

impl Drop for MountGuard<'_> {
    fn drop(&mut self) {
        self.slot.inflight.fetch_sub(1, Ordering::SeqCst);
    }
}

impl MountSlot {
    pub(crate) fn id(&self) -> u32 {
        self.id
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub(crate) fn is_mounted(&self) -> bool {
        !self.ops.load(Ordering::SeqCst).is_null()
    }

    pub(crate) fn resolve(&self, rel: &[u8], follow: bool) -> Result<VfsStat, i32> {
        let guard = MountGuard::acquire(self).ok_or(ENODEV)?;
        let _io = self.io_lock.lock();
        if self.ops.load(Ordering::SeqCst).is_null() {
            return Err(ENODEV);
        }
        let mut out = VfsStat::default();
        let rc = (guard.ops.resolve)(guard.ops.ctx, rel.as_ptr(), rel.len(), u32::from(follow), &mut out);
        if rc < 0 { Err(-rc) } else { Ok(out) }
    }

    pub(crate) fn stat_ino(&self, ino: u64) -> Result<VfsStat, i32> {
        let guard = MountGuard::acquire(self).ok_or(ENODEV)?;
        let _io = self.io_lock.lock();
        if self.ops.load(Ordering::SeqCst).is_null() {
            return Err(ENODEV);
        }
        let mut out = VfsStat::default();
        let rc = (guard.ops.stat_ino)(guard.ops.ctx, ino, &mut out);
        if rc < 0 { Err(-rc) } else { Ok(out) }
    }

    pub(crate) fn read_dir(&self, dir_ino: u64, cursor: u64, max_entries: usize) -> Result<(Vec<(u64, u8, Vec<u8>)>, u64), i32> {
        let guard = MountGuard::acquire(self).ok_or(ENODEV)?;
        let _io = self.io_lock.lock();
        if self.ops.load(Ordering::SeqCst).is_null() {
            return Err(ENODEV);
        }
        let mut buf = vec![0u8; READDIR_BUF_BYTES];
        let mut written = 0usize;
        let mut next_cursor = u64::MAX;
        let rc = (guard.ops.read_dir)(
            guard.ops.ctx,
            dir_ino,
            cursor,
            max_entries,
            buf.as_mut_ptr(),
            buf.len(),
            &mut written,
            &mut next_cursor,
        );
        if rc < 0 {
            return Err(-rc);
        }
        let used = written.min(buf.len());
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos + 10 <= used {
            let ino = u64::from_le_bytes([
                buf[pos],
                buf[pos + 1],
                buf[pos + 2],
                buf[pos + 3],
                buf[pos + 4],
                buf[pos + 5],
                buf[pos + 6],
                buf[pos + 7],
            ]);
            let d_type = match buf[pos + 8] {
                VFS_KIND_DIR => DT_DIR,
                VFS_KIND_REGULAR => DT_REG,
                VFS_KIND_SYMLINK => DT_LNK,
                _ => DT_UNKNOWN,
            };
            let name_len = usize::from(buf[pos + 9]);
            pos += 10;
            if pos + name_len > used {
                break;
            }
            out.push((ino, d_type, buf[pos..pos + name_len].to_vec()));
            pos += name_len;
        }
        Ok((out, next_cursor))
    }

    pub(crate) fn open_file(&self, ino: u64) -> Result<u64, i32> {
        let guard = MountGuard::acquire(self).ok_or(ENODEV)?;
        let _io = self.io_lock.lock();
        if self.ops.load(Ordering::SeqCst).is_null() {
            return Err(ENODEV);
        }
        let mut handle = 0u64;
        let rc = (guard.ops.open_file)(guard.ops.ctx, ino, &mut handle);
        if rc < 0 { Err(-rc) } else { Ok(handle) }
    }

    pub(crate) fn read_file(&self, handle: u64, offset: u64, out: &mut [u8]) -> Result<usize, i32> {
        let guard = MountGuard::acquire(self).ok_or(ENODEV)?;
        let _io = self.io_lock.lock();
        if self.ops.load(Ordering::SeqCst).is_null() {
            return Err(ENODEV);
        }
        let mut got = 0usize;
        let rc = (guard.ops.read_file)(guard.ops.ctx, handle, offset, out.as_mut_ptr(), out.len(), &mut got);
        if rc < 0 { Err(-rc) } else { Ok(got.min(out.len())) }
    }

    pub(crate) fn close_file(&self, handle: u64) {
        let Some(guard) = MountGuard::acquire(self) else {
            return;
        };
        let _io = self.io_lock.lock();
        if self.ops.load(Ordering::SeqCst).is_null() {
            return;
        }
        let _ = (guard.ops.close_file)(guard.ops.ctx, handle);
    }

    pub(crate) fn read_link(&self, ino: u64) -> Result<Vec<u8>, i32> {
        let guard = MountGuard::acquire(self).ok_or(ENODEV)?;
        let _io = self.io_lock.lock();
        if self.ops.load(Ordering::SeqCst).is_null() {
            return Err(ENODEV);
        }
        let mut buf = vec![0u8; READLINK_BUF_BYTES];
        let mut len = 0usize;
        let rc = (guard.ops.read_link)(guard.ops.ctx, ino, buf.as_mut_ptr(), buf.len(), &mut len);
        if rc < 0 {
            return Err(-rc);
        }
        buf.truncate(len.min(buf.len()));
        Ok(buf)
    }

    pub(crate) fn statfs(&self) -> Result<VfsStatVfs, i32> {
        let guard = MountGuard::acquire(self).ok_or(ENODEV)?;
        let _io = self.io_lock.lock();
        if self.ops.load(Ordering::SeqCst).is_null() {
            return Err(ENODEV);
        }
        let mut out = VfsStatVfs::default();
        let rc = (guard.ops.statfs)(guard.ops.ctx, &mut out);
        if rc < 0 { Err(-rc) } else { Ok(out) }
    }
}

fn detach_slot(slot: &MountSlot) {
    let saved_ptr = slot.ops.swap(core::ptr::null_mut(), Ordering::SeqCst);
    if saved_ptr.is_null() {
        return;
    }
    while slot.inflight.load(Ordering::SeqCst) != 0 {
        (pal().thread_yield)();
    }
    let saved_ops = unsafe { Box::from_raw(saved_ptr) };
    let _ = (saved_ops.unmount)(saved_ops.ctx);
}

struct MountRegistry {
    next_id: u32,
    mounts: Vec<Arc<MountSlot>>,
}

static MOUNTS: Lock<MountRegistry> = Lock::new(MountRegistry {
    next_id: 1,
    mounts: Vec::new(),
});

fn valid_mount_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=32).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

/// Mounts a volume at `/mnt/<name>` with the given `ops` table (copied by value).
///
/// # Safety
/// `ops` must be a valid pointer to a `MountedFsOps`, and `ops.ctx` must remain valid until
/// `(ops.unmount)(ops.ctx)` is invoked by [`unmount_vfs`].
pub unsafe fn mount_vfs(name: &str, read_only: bool, ops: *const MountedFsOps) -> Result<u32, i32> {
    if ops.is_null() || !valid_mount_name(name) {
        return Err(EINVAL);
    }
    let copied = Box::into_raw(Box::new(*ops));
    let mut reg = MOUNTS.lock();
    if reg.mounts.iter().any(|m| m.name.as_slice() == name.as_bytes()) {
        drop(Box::from_raw(copied));
        return Err(EEXIST);
    }
    if reg.mounts.len() >= MAX_MOUNTS {
        drop(Box::from_raw(copied));
        return Err(ENOSPC);
    }
    let id = reg.next_id;
    reg.next_id = reg.next_id.wrapping_add(1).max(1);
    let slot = Arc::new(MountSlot {
        id,
        name: name.as_bytes().to_vec(),
        read_only,
        ops: AtomicPtr::new(copied),
        inflight: AtomicU32::new(0),
        io_lock: MountIoLock::new(),
    });
    reg.mounts.push(slot);
    Ok(id)
}

/// Unmounts volume `mount_id` (clean unmount OR sudden USB hot-unplug).
/// Removes `/mnt/<name>` immediately, clears `ops`, drains all in-flight calls without holding
/// `MOUNTS`, and invokes `(ops.unmount)(ctx)` exactly once. Open FDs keep their `Arc<MountSlot>`
/// and cleanly observe `ENODEV` until closed.
pub fn unmount_vfs(mount_id: u32) -> Result<(), i32> {
    let slot = {
        let mut reg = MOUNTS.lock();
        let Some(pos) = reg.mounts.iter().position(|m| m.id == mount_id) else {
            return Err(ENOENT);
        };
        reg.mounts.remove(pos)
    };
    detach_slot(&slot);
    Ok(())
}

/// Returns `(mount_id, name)` for every currently mounted volume under `/mnt`.
pub fn list_mounts() -> Vec<(u32, String)> {
    let reg = MOUNTS.lock();
    reg.mounts
        .iter()
        .map(|m| (m.id, String::from_utf8_lossy(&m.name).into_owned()))
        .collect()
}

pub(crate) fn lookup_mount(name: &[u8]) -> Option<Arc<MountSlot>> {
    let reg = MOUNTS.lock();
    reg.mounts
        .iter()
        .find(|m| m.name.as_slice() == name)
        .cloned()
}

pub(crate) fn mount_names() -> Vec<Vec<u8>> {
    let reg = MOUNTS.lock();
    reg.mounts.iter().map(|m| m.name.clone()).collect()
}

#[cfg(test)]
pub(crate) fn clear_all_mounts() {
    let drained: Vec<Arc<MountSlot>> = {
        let mut reg = MOUNTS.lock();
        reg.next_id = 1;
        core::mem::take(&mut reg.mounts)
    };
    for slot in drained {
        detach_slot(&slot);
    }
}
