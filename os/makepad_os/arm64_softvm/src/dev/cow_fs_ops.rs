//! `CowOverlayFs` mutations with POSIX semantics: writes and truncation
//! (materializing base bodies lazily under the byte cap), `SETATTR` with
//! nanosecond timestamps, `CREATE` (`O_EXCL`/`O_TRUNC`), `MKDIR`, `SYMLINK`,
//! `UNLINK`, `RMDIR` and atomic `RENAME`/`RENAME2` with an iterative cycle check.
//!
//! Quotas: every non-root inode that becomes persistent (created, written,
//! chmod-ed, moved, or a directory whose entries changed) is counted against
//! `max_overlay_inodes` before anything changes, and a directory that gains
//! an entry is counted then, so removing that entry later needs no inode:
//! deletes of overlay files always work at the cap. Each slot is charged
//! exactly the capacity of the buffers it holds (see `cow_fs_job`).
//! Every allocation a mutation needs (slots, inode-map and directory entries,
//! names) is made before its first change, so an `ENOMEM` leaves no count or
//! flag behind; a rename links the new name before it unlinks the old one,
//! so the source is never lost. Resizes go through `cow_fs_job`, references
//! through `cow_fs_refs`.
use super::cow_fs::{
    check_name, errno::*, try_string, CowOverlayFs, FileData, FsAttr, InodeData, InodeSlot, OverlayEntry, Ts,
    ROOT_INO, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, SYMLINK_MAX,
};
use crate::audit::quota;
use alloc::string::String;
use makepad_os_arm64_softvm_accel::VfsKind;

pub const O_EXCL: u32 = 0o200;
pub const O_TRUNC: u32 = 0o1000;
pub const RENAME_NOREPLACE: u32 = 1;
pub const RENAME_EXCHANGE: u32 = 2;

/// `fuse_setattr_in.valid` bits.
pub mod fattr {
    pub const MODE: u32 = 1 << 0;
    pub const UID: u32 = 1 << 1;
    pub const GID: u32 = 1 << 2;
    pub const SIZE: u32 = 1 << 3;
    pub const ATIME: u32 = 1 << 4;
    pub const MTIME: u32 = 1 << 5;
    pub const FH: u32 = 1 << 6;
    pub const ATIME_NOW: u32 = 1 << 7;
    pub const MTIME_NOW: u32 = 1 << 8;
    pub const LOCKOWNER: u32 = 1 << 9;
    pub const CTIME: u32 = 1 << 10;
}

/// The parts of `fuse_setattr_in` the overlay acts on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SetAttr {
    pub valid: u32,
    pub mode: u32,
    pub size: u64,
    pub atime: Ts,
    pub mtime: Ts,
    pub ctime: Ts,
}

const ACTED_ON: u32 = fattr::MODE | fattr::SIZE | fattr::ATIME | fattr::MTIME | fattr::ATIME_NOW | fattr::MTIME_NOW | fattr::CTIME;

impl CowOverlayFs {
    pub(super) fn quota_bytes(&mut self, extra: usize) -> Result<(), i32> {
        if self.used_overlay_bytes.checked_add(extra).is_none_or(|t| t > self.limits.max_overlay_bytes) {
            self.quota_hit = Some(quota::OVERLAY_BYTES);
            return Err(ENOSPC);
        }
        Ok(())
    }

    /// Checks, changing nothing, that the distinct non-root inodes in `inos`
    /// not counted yet, plus `new` inodes about to be created, fit the inode cap.
    pub(super) fn reserve_own(&mut self, inos: &[u64], new: usize) -> Result<(), i32> {
        let mut needed = new;
        for (k, &ino) in inos.iter().enumerate() {
            let counted = self.slot_of(ino).is_some_and(|s| s.overlay_owned);
            if ino != ROOT_INO && !counted && !inos[..k].contains(&ino) {
                needed += 1;
            }
        }
        if self.overlay_inode_count.checked_add(needed).is_none_or(|t| t > self.limits.max_overlay_inodes) {
            self.quota_hit = Some(quota::OVERLAY_INODES);
            return Err(ENOSPC);
        }
        Ok(())
    }

    /// Makes `ino` persistent and counted (after `reserve_own`); the root never counts.
    pub(super) fn mark_owned(&mut self, ino: u64) -> Result<usize, i32> {
        let i = self.ensure_slot(ino)?;
        let s = self.slot_at(i)?;
        if ino != ROOT_INO && !s.overlay_owned {
            s.overlay_owned = true;
            self.overlay_inode_count += 1;
        }
        Ok(i)
    }

    /// `reserve_own` and `mark_owned` for one inode.
    fn own(&mut self, ino: u64) -> Result<usize, i32> {
        self.reserve_own(&[ino], 0)?;
        self.mark_owned(ino)
    }

    fn new_slot(&self, ino: u64, parent: u64, mode: u32, now: Ts, data: InodeData) -> InodeSlot {
        InodeSlot {
            ino,
            parent,
            base_idx: None,
            lookups: 1,
            opens: 0,
            ref_gen: self.session_gen,
            unlinked: false,
            overlay_owned: true,
            charged_bytes: 0,
            moved: false,
            meta_dirty: false,
            mode,
            atime: now,
            mtime: now,
            ctime: now,
            data,
        }
    }

    /// Room in `dir`'s overlay for entries named `names`, so `link` allocates nothing.
    fn reserve_entries(&mut self, dir: u64, names: &[&str]) -> Result<(), i32> {
        let i = self.ensure_slot(dir)?;
        let InodeData::Dir(d) = &mut self.slot_at(i)?.data else { return Err(ENOTDIR) };
        d.overlay.try_reserve_keys(names).map_err(|_| ENOMEM)
    }

    /// Evicts what a failed mutation made resident but never changed.
    fn settle_all(&mut self, inos: &[u64]) {
        for &ino in inos {
            self.settle(ino);
        }
    }

    /// Records that `dir` gained or lost an entry; it is persistent from now on.
    fn touch_dir(&mut self, dir: u64, now: Ts) -> Result<(), i32> {
        let i = self.mark_owned(dir)?;
        let s = self.slot_at(i)?;
        (s.mtime, s.ctime, s.meta_dirty) = (now, now, true);
        Ok(())
    }

    /// Points `dir/key` at `ino` (or removes it), whiting out a base entry of
    /// that name and dropping overlay entries that just restate the base.
    /// `key` is allocated by the caller before anything changed.
    fn link(&mut self, dir: u64, key: String, ino: Option<u64>) -> Result<(), i32> {
        let i = self.ensure_slot(dir)?;
        let base = self.slot_at(i)?.base_idx.and_then(|b| self.base_child(b, &key)).map(|c| c as u64 + 1);
        let entry = match ino {
            Some(x) if base == Some(x) => None,
            Some(x) => Some(OverlayEntry::Present(x)),
            None if base.is_some() => Some(OverlayEntry::Whiteout),
            None => None,
        };
        let InodeData::Dir(d) = &mut self.slot_at(i)?.data else { return Err(ENOTDIR) };
        match entry {
            Some(e) => {
                d.overlay.insert(key, e).map_err(|_| ENOMEM)?;
            }
            None => {
                d.overlay.remove(key.as_str());
            }
        }
        d.version = d.version.wrapping_add(1);
        Ok(())
    }

    fn truncate_slot(&mut self, ino: u64, size: u64, now: Ts) -> Result<usize, i32> {
        let i = match self.begin_truncate(ino, size)? {
            Some(job) => self.finish_resize(job)?,
            None => self.own(ino)?,
        };
        let s = self.slot_at(i)?;
        (s.mtime, s.ctime) = (now, now);
        Ok(i)
    }

    /// FUSE `WRITE`: bytes written. Zero-filled past EOF; `ENOSPC` at the byte
    /// cap. The body first grows to the write's end (`begin_write`, which the
    /// device runs in steps), then `data` is copied in place.
    pub fn write(&mut self, ino: u64, offset: u64, data: &[u8], wall_ns: u64) -> Result<u32, i32> {
        if let Some(job) = self.begin_write(ino, offset, data.len())? {
            self.finish_resize(job)?;
        }
        if data.is_empty() {
            return Ok(0);
        }
        let off = usize::try_from(offset).map_err(|_| EFBIG)?;
        let end = off.checked_add(data.len()).ok_or(EFBIG)?;
        let i = self.ensure_slot(ino)?;
        let now = Ts::from_wall_ns(wall_ns);
        let s = self.slot_at(i)?;
        let InodeData::File(FileData::Owned(f)) = &mut s.data else { return Err(EIO) };
        if end > f.len || f.write_at(off, data) != data.len() {
            return Err(EIO);
        }
        (s.mtime, s.ctime) = (now, now);
        self.work_bytes = self.work_bytes.saturating_add(data.len() as u64);
        Ok(data.len() as u32)
    }

    /// FUSE `SETATTR`: mode (type bits kept), size, and times (`*_NOW` from
    /// the virtual wall clock; `ctime` as given under `FATTR_CTIME`, else the
    /// virtual wall clock). uid, gid and lock owner are ignored.
    pub fn setattr(&mut self, ino: u64, sa: &SetAttr, wall_ns: u64) -> Result<FsAttr, i32> {
        let valid = sa.valid & ACTED_ON;
        if valid == 0 {
            return self.attr(ino);
        }
        let now = Ts::from_wall_ns(wall_ns);
        let i = if valid & fattr::SIZE != 0 { self.truncate_slot(ino, sa.size, now)? } else { self.own(ino)? };
        let s = self.slot_at(i)?;
        if valid & fattr::MODE != 0 {
            s.mode = (s.mode & S_IFMT) | (sa.mode & 0o7777);
        }
        if valid & fattr::ATIME_NOW != 0 {
            s.atime = now;
        } else if valid & fattr::ATIME != 0 {
            s.atime = sa.atime;
        }
        if valid & fattr::MTIME_NOW != 0 {
            s.mtime = now;
        } else if valid & fattr::MTIME != 0 {
            s.mtime = sa.mtime;
        }
        s.ctime = if valid & fattr::CTIME != 0 { sa.ctime } else { now };
        s.meta_dirty = true;
        self.attr(ino)
    }

    /// FUSE `CREATE`: a new regular file, or with no `O_EXCL` the existing one
    /// (truncated under `O_TRUNC`). Takes a lookup and an open reference.
    pub fn create(&mut self, parent: u64, name: &str, mode: u32, umask: u32, flags: u32, wall_ns: u64) -> Result<FsAttr, i32> {
        check_name(name)?;
        let now = Ts::from_wall_ns(wall_ns);
        if let Some(ino) = self.child_of(parent, name)? {
            if flags & O_EXCL != 0 {
                return Err(EEXIST);
            }
            match self.kind_of(ino)? {
                VfsKind::Dir => return Err(EISDIR),
                VfsKind::Symlink => return Err(EEXIST),
                VfsKind::File => {}
            }
            let i = if flags & O_TRUNC != 0 { self.truncate_slot(ino, 0, now)? } else { self.ensure_slot(ino)? };
            self.add_open(i)?;
            return self.add_lookup(ino);
        }
        let ino = self.new_child(parent, name, S_IFREG | (mode & !umask & 0o7777), now, InodeData::File(FileData::EMPTY))?;
        if let Some(&i) = self.ino_to_slot.get(&ino) {
            self.add_open(i)?;
        }
        self.attr(ino)
    }

    /// Links a new overlay inode at `parent/name` (which must be free). The
    /// new inode and, if not counted yet, the parent are reserved and every
    /// allocation is made before anything changes.
    fn new_child(&mut self, parent: u64, name: &str, mode: u32, now: Ts, data: InodeData) -> Result<u64, i32> {
        check_name(name)?;
        if self.child_of(parent, name)?.is_some() {
            return Err(EEXIST);
        }
        let bytes = if let InodeData::Symlink(t) = &data { t.len() } else { 0 };
        self.reserve_own(&[parent], 1)?;
        self.quota_bytes(bytes)?;
        let ino = self.next_ino;
        let next = ino.checked_add(1).ok_or(ENOSPC)?;
        let key = try_string(name)?;
        let prepared = self.reserve_entries(parent, &[name]).and_then(|_| self.reserve_slot(ino));
        if let Err(e) = prepared {
            self.settle(parent);
            return Err(e);
        }
        self.mark_owned(parent)?;
        self.next_ino = next;
        let mut slot = self.new_slot(ino, parent, mode, now, data);
        slot.charged_bytes = bytes;
        self.insert_slot(slot)?;
        self.overlay_inode_count += 1;
        self.used_overlay_bytes += bytes;
        self.link(parent, key, Some(ino))?;
        self.touch_dir(parent, now)?;
        Ok(ino)
    }

    pub fn mkdir(&mut self, parent: u64, name: &str, mode: u32, umask: u32, wall_ns: u64) -> Result<FsAttr, i32> {
        let mode = S_IFDIR | (mode & !umask & 0o7777);
        let ino = self.new_child(parent, name, mode, Ts::from_wall_ns(wall_ns), InodeData::Dir(Default::default()))?;
        self.attr(ino)
    }

    /// An opaque symlink: the target is stored as given and never resolved here.
    pub fn symlink(&mut self, parent: u64, name: &str, target: &str, wall_ns: u64) -> Result<FsAttr, i32> {
        check_name(name)?;
        if target.is_empty() || target.contains('\0') {
            return Err(EINVAL);
        }
        if target.len() > SYMLINK_MAX {
            return Err(ENAMETOOLONG);
        }
        let data = InodeData::Symlink(try_string(target)?);
        let ino = self.new_child(parent, name, S_IFLNK | 0o777, Ts::from_wall_ns(wall_ns), data)?;
        self.attr(ino)
    }

    /// FUSE `OPEN`: regular files only; `O_TRUNC` truncates (atomic O_TRUNC).
    pub fn open(&mut self, ino: u64, flags: u32, wall_ns: u64) -> Result<(), i32> {
        match self.kind_of(ino)? {
            VfsKind::Dir => return Err(EISDIR),
            VfsKind::Symlink => return Err(ELOOP),
            VfsKind::File => {}
        }
        let i = if flags & O_TRUNC != 0 { self.truncate_slot(ino, 0, Ts::from_wall_ns(wall_ns))? } else { self.ensure_slot(ino)? };
        self.add_open(i)
    }

    pub fn opendir(&mut self, ino: u64) -> Result<(), i32> {
        self.dir_parts(ino)?;
        let i = self.ensure_slot(ino)?;
        self.add_open(i)
    }

    /// Takes `ino` out of the namespace; its data lives while it is referenced.
    fn unlink_inode(&mut self, ino: u64, now: Ts) -> Result<(), i32> {
        let i = self.ensure_slot(ino)?;
        let s = self.slot_at(i)?;
        (s.unlinked, s.ctime) = (true, now);
        self.settle(ino);
        Ok(())
    }

    pub fn unlink(&mut self, parent: u64, name: &str, wall_ns: u64) -> Result<(), i32> {
        check_name(name)?;
        let ino = self.child_of(parent, name)?.ok_or(ENOENT)?;
        if self.kind_of(ino)? == VfsKind::Dir {
            return Err(EISDIR);
        }
        self.remove_entry(parent, name, ino, Ts::from_wall_ns(wall_ns))
    }

    pub fn rmdir(&mut self, parent: u64, name: &str, wall_ns: u64) -> Result<(), i32> {
        check_name(name)?;
        let ino = self.child_of(parent, name)?.ok_or(ENOENT)?;
        if self.kind_of(ino)? != VfsKind::Dir {
            return Err(ENOTDIR);
        }
        if !self.is_empty_dir(ino)? {
            return Err(ENOTEMPTY);
        }
        self.remove_entry(parent, name, ino, Ts::from_wall_ns(wall_ns))
    }

    /// Needs one inode only for a parent not counted yet (a base directory
    /// losing a base entry); the parent of an overlay entry already is.
    fn remove_entry(&mut self, parent: u64, name: &str, ino: u64, now: Ts) -> Result<(), i32> {
        self.reserve_own(&[parent], 0)?;
        let key = try_string(name)?;
        let prepared = self.ensure_slot(ino).and_then(|_| self.reserve_entries(parent, &[name]));
        if let Err(e) = prepared {
            self.settle_all(&[ino, parent]);
            return Err(e);
        }
        self.mark_owned(parent)?;
        self.link(parent, key, None)?;
        self.touch_dir(parent, now)?;
        self.unlink_inode(ino, now)
    }

    /// `RENAME`/`RENAME2`: atomic replace of the target. `RENAME_NOREPLACE`
    /// refuses an existing target (even the source itself); `RENAME_EXCHANGE`
    /// and unknown flags are `EINVAL`. The source and both parents become
    /// persistent, reserved before anything changes.
    pub fn rename(&mut self, parent: u64, name: &str, new_parent: u64, new_name: &str, flags: u32, wall_ns: u64) -> Result<(), i32> {
        if flags & !RENAME_NOREPLACE != 0 {
            return Err(EINVAL);
        }
        check_name(name)?;
        check_name(new_name)?;
        let src = self.child_of(parent, name)?.ok_or(ENOENT)?;
        let dst = self.child_of(new_parent, new_name)?;
        if dst.is_some() && flags & RENAME_NOREPLACE != 0 {
            return Err(EEXIST);
        }
        if dst == Some(src) {
            return Ok(());
        }
        let src_dir = self.kind_of(src)? == VfsKind::Dir;
        if let Some(d) = dst {
            let dst_dir = self.kind_of(d)? == VfsKind::Dir;
            if src_dir && !dst_dir {
                return Err(ENOTDIR);
            }
            if !src_dir && dst_dir {
                return Err(EISDIR);
            }
            if dst_dir && !self.is_empty_dir(d)? {
                return Err(ENOTEMPTY);
            }
        }
        if src_dir {
            // A directory may not move into itself or below itself: walk up from the target.
            let mut cur = new_parent;
            let mut steps = 0usize;
            let bound = self.base_nodes.len() + self.inodes.len() + 1;
            while cur != ROOT_INO {
                if cur == src || steps > bound {
                    return Err(EINVAL);
                }
                cur = self.parent_of(cur)?;
                steps += 1;
            }
        }
        // Quota and everything that can fail to allocate, first.
        self.reserve_own(&[src, parent, new_parent], 0)?;
        let (old_key, new_key) = (try_string(name)?, try_string(new_name)?);
        let prepared = (|| {
            for ino in [parent, new_parent, src].into_iter().chain(dst) {
                self.ensure_slot(ino)?;
            }
            if parent == new_parent {
                self.reserve_entries(parent, &[name, new_name])
            } else {
                self.reserve_entries(parent, &[name])?;
                self.reserve_entries(new_parent, &[new_name])
            }
        })();
        if let Err(e) = prepared {
            self.settle_all(&[src, parent, new_parent, dst.unwrap_or(src)]);
            return Err(e);
        }
        for ino in [src, parent, new_parent] {
            self.mark_owned(ino)?;
        }
        let now = Ts::from_wall_ns(wall_ns);
        // The new name first: removing the old one never allocates, and
        // the room reserved for the new one cannot go with it.
        self.link(new_parent, new_key, Some(src))?;
        self.link(parent, old_key, None)?;
        let home = self.base_idx_of(src).map(|b| (self.base_nodes[b].parent as u64 + 1, self.base_nodes[b].name.as_str() == new_name));
        let at_home = home.is_some_and(|(p, same)| p == new_parent && same);
        let i = self.ensure_slot(src)?;
        let s = self.slot_at(i)?;
        (s.parent, s.moved, s.ctime, s.meta_dirty) = (new_parent, !at_home, now, true);
        self.touch_dir(parent, now)?;
        self.touch_dir(new_parent, now)?;
        if let Some(d) = dst {
            self.unlink_inode(d, now)?;
        }
        Ok(())
    }
}
