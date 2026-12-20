//! The `virtio-fs` request handlers (see `virtio_fs`).
//!
//! A handler writes its reply into a buffer already reserved for the
//! largest reply the request may get, so building the reply never allocates
//! after the workspace changed. Directory reads emit `.` and `..` (no lookup
//! references) and then entries with fresh handle-local cookies; a cookie
//! resumes from the handle's latest reply, from a checkpoint, or by stepping
//! at most 31 entries on from the nearest checkpoint below it, the last only
//! while the directory has not changed since that checkpoint (`EINVAL`
//! otherwise: counting entries would land on a different one). A reply
//! that continues the latest one after the directory changed starts with
//! a checkpoint, so every cookie counts from a checkpoint of its own version.
use super::{
    cow_fs::{errno::*, try_string, CowOverlayFs},
    cow_fs_job::ResizeJob,
    cow_fs_ops::{fattr, SetAttr},
    fuse_wire::*,
    virtio_fs::{OpenHandle, Req, VirtioFsDevice, FIRST_ENTRY_COOKIE, MARK_EVERY, MAX_DIR_CURSORS, MAX_OPEN_HANDLES},
};
use alloc::{string::String, vec::Vec};
use makepad_os_arm64_softvm_accel::VfsKind;

/// Where a directory read resumes.
enum Resume {
    /// Before the first entry (cookies 0 to 2).
    Start,
    /// After the named entry; `true` when that is the handle's latest reply's
    /// last entry, so the new reply continues its run.
    After(String, bool),
    /// The cookie's entry is gone with everything after it: end of directory.
    Gone,
}

/// Resolves `cookie` on `h` (an open directory on `node`).
fn resume(fs: &CowOverlayFs, h: &OpenHandle, node: u64, cookie: u64) -> Result<Resume, i32> {
    if cookie < FIRST_ENTRY_COOKIE {
        return Ok(Resume::Start);
    }
    if cookie >= h.next_cookie {
        return Err(EINVAL);
    }
    if let Ok(k) = h.batch.binary_search_by_key(&cookie, |e| e.0) {
        return Ok(Resume::After(try_string(&h.batch[k].1)?, k + 1 == h.batch.len()));
    }
    let k = h.marks.partition_point(|e| e.0 <= cookie);
    let Some((c0, version, name0)) = k.checked_sub(1).map(|k| &h.marks[k]) else { return Err(EINVAL) };
    if *c0 == cookie {
        return Ok(Resume::After(try_string(name0)?, false));
    }
    if *version != fs.dir_version(node) {
        return Err(EINVAL);
    }
    // Every run starts at a checkpoint, so `c0` is in the cookie's run.
    let steps = (cookie - c0) as usize;
    let mut list = fs.readdir_from(node, Some(name0), steps)?;
    Ok(if list.len() < steps { Resume::Gone } else { Resume::After(core::mem::take(&mut list[steps - 1].0), false) })
}

/// Why a directory reply stopped before an entry.
#[derive(Clone, Copy)]
enum Stop {
    Size,
    Cursors,
    Cookies,
}

fn access_mode(flags: u32) -> Result<u8, i32> {
    match flags & 3 {
        3 => Err(EINVAL),
        mode => Ok(mode as u8),
    }
}

impl VirtioFsDevice {
    /// Common checks: fixed arguments present, the fixed reply fits, a session up.
    fn check(&self, req: &Req) -> Result<(), i32> {
        if req.body.len() < min_body(req.opcode) {
            Err(EINVAL)
        } else if fixed_reply(req.opcode) > req.max_payload || !self.mounted {
            Err(EIO)
        } else {
            Ok(())
        }
    }

    /// `WRITE`: a whole body on a handle of this file opened for writing.
    fn check_write(&self, req: &Req) -> Result<(), i32> {
        let (fh, size) = (u64_at(&req.body, 0), u32_at(&req.body, 16));
        if size > FS_MAX_IO || req.body.len() != 40 + size as usize {
            return Err(EINVAL);
        }
        match self.open_files.get(&fh) {
            Some(h) if fh != 0 && h.ino == req.node && !h.dir && matches!(h.access_mode, 1 | 2) => Ok(()),
            _ => Err(EBADF),
        }
    }

    /// The resize a request needs before it can run, if any: checked and
    /// reserved, nothing the guest sees changed.
    pub(super) fn plan(&mut self, req: &Req) -> Result<Option<ResizeJob>, i32> {
        match req.opcode {
            op::WRITE => {
                self.check(req)?;
                self.check_write(req)?;
                self.fs.begin_write(req.node, u64_at(&req.body, 8), req.body.len() - 40)
            }
            op::SETATTR if req.body.len() >= SETATTR_IN && u32_at(&req.body, 0) & fattr::SIZE != 0 => {
                self.check(req)?;
                self.fs.begin_truncate(req.node, u64_at(&req.body, 16))
            }
            _ => Ok(None),
        }
    }

    /// `INIT`. A newer major gets our version back (the kernel retries with
    /// it): the whole `fuse_init_out` when the buffer holds it, else just
    /// major and minor. Only 7.31 and later minors mount; a new session ends
    /// the old one.
    fn init(&mut self, req: &Req, out: &mut Vec<u8>) -> Result<(), i32> {
        let b = &req.body;
        let (major, minor) = (u32_at(b, 0), u32_at(b, 4));
        if major > FUSE_KERNEL_VERSION {
            return match req.max_payload {
                p if p >= INIT_OUT => put_init_out(out, 0, 0),
                p if p >= 8 => put_version(out),
                _ => Err(EIO),
            };
        }
        if major != FUSE_KERNEL_VERSION || minor < FUSE_KERNEL_MINOR || b.len() < 16 {
            return Err(EINVAL);
        }
        if req.max_payload < INIT_OUT {
            return Err(EIO);
        }
        reserve(out, INIT_OUT)?;
        if self.mounted {
            self.end_session();
        }
        self.reserve_teardown().map_err(|_| ENOMEM)?;
        self.proto_minor = FUSE_KERNEL_MINOR;
        self.max_readahead = u32_at(b, 8).min(FS_MAX_IO);
        self.flags = u32_at(b, 12) & SUPPORTED_INIT_FLAGS;
        self.max_write = FS_MAX_IO;
        self.mounted = true;
        put_init_out(out, self.flags, self.max_readahead)
    }

    /// A free handle number with room in the table; `add_handle` then cannot fail.
    fn reserve_handle(&mut self) -> Result<u64, i32> {
        let fh = self.next_fh;
        let next = fh.checked_add(1).filter(|&n| n != u64::MAX);
        if self.open_files.len() >= MAX_OPEN_HANDLES || fh == 0 || next.is_none() || self.open_files.contains_key(&fh) {
            return Err(ENFILE);
        }
        self.open_files.try_reserve_keys(&[&fh]).map_err(|_| ENOMEM)?;
        Ok(fh)
    }

    fn add_handle(&mut self, fh: u64, h: OpenHandle) -> Result<(), i32> {
        self.open_files.insert(fh, h).map_err(|_| ENOMEM)?;
        self.next_fh = fh + 1;
        Ok(())
    }

    /// A nonzero `fh` must be an open handle on `node` of the right kind
    /// (`EBADF` otherwise); 0 is a handleless request.
    fn check_fh(&self, node: u64, fh: u64, dir: bool) -> Result<(), i32> {
        if fh == 0 || self.open_files.get(&fh).is_some_and(|h| h.ino == node && h.dir == dir) {
            Ok(())
        } else {
            Err(EBADF)
        }
    }

    /// `RELEASE`/`RELEASEDIR`: the handle must exist, be on `node` and be of that kind.
    fn release(&mut self, node: u64, body: &[u8], dir: bool) -> Result<(), i32> {
        let fh = u64_at(body, 0);
        if fh == 0 {
            return Err(EBADF);
        }
        self.check_fh(node, fh, dir)?;
        self.drop_handle(fh);
        Ok(())
    }

    fn drop_handle(&mut self, fh: u64) {
        if let Some(h) = self.open_files.remove(&fh) {
            self.cursor_count = self.cursor_count.saturating_sub(h.cursors());
            self.fs.release(h.ino);
        }
    }

    /// `READDIR`/`READDIRPLUS` on an open directory handle: `.` (cookie 1)
    /// and `..` (cookie 2) with no lookup reference (node 0 in a direntplus,
    /// which the kernel never links), then the entries after the resume
    /// point. A cookie never issued is `EINVAL`. When the reply has room for
    /// no entry although entries remain, it is an error, never an empty
    /// end of directory: `EIO` if the driver's buffer is smaller than the
    /// size asked, `EINVAL` if the size asked is, `ENOMEM` when the cursor
    /// table is full. Names and cursors are staged before any lookup
    /// reference is taken.
    fn readdir(&mut self, req: &Req, plus: bool, out: &mut Vec<u8>) -> Result<(), i32> {
        let b = &req.body;
        let (node, fh, cookie) = (req.node, u64_at(b, 0), u64_at(b, 8));
        let asked = u32_at(b, 16).min(FS_MAX_IO) as usize;
        let size = asked.min(req.max_payload);
        let too_small = if req.max_payload < asked { EIO } else { EINVAL };
        let h = self.open_files.get(&fh).filter(|h| h.dir && h.ino == node).ok_or(EBADF)?;
        let (next, old_batch, last_version) = (h.next_cookie, h.batch.len(), h.last_version);
        let (after, continues) = match resume(&self.fs, h, node, cookie)? {
            Resume::Start => (None, false),
            Resume::After(name, continues) => (Some(name), continues),
            Resume::Gone => return Ok(()),
        };
        reserve(out, size)?;
        let parent = self.fs.parent_of(node)?;
        for (c, name, ino) in [(1, ".", node), (2, "..", parent)] {
            if cookie < c {
                if out.len() + dirent_len(name.len(), plus) > size {
                    return if out.is_empty() { Err(too_small) } else { Ok(()) };
                }
                if plus {
                    put_entry(out, None)?;
                }
                put_dirent(out, ino, c, name, VfsKind::Dir)?;
            }
        }
        // Pass 1: how many entries fit the size, the cursor table and the cookies.
        let mut entries = self.fs.readdir_from(node, after.as_deref(), size / dirent_len(1, plus) + 1)?;
        let room = MAX_DIR_CURSORS.saturating_sub(self.cursor_count.saturating_sub(old_batch));
        // A run starts with a checkpoint, and so does a continuation after
        // the directory changed: counting on from an older checkpoint would
        // cross the change.
        let version = self.fs.dir_version(node);
        let fresh = !continues || version != last_version;
        let is_mark = |k: usize, c: u64| (k == 0 && fresh) || (c - FIRST_ENTRY_COOKIE) % MARK_EVERY == 0;
        let (mut used, mut cursors, mut marks_n, mut n, mut stop) = (out.len(), 0usize, 0usize, 0usize, None);
        for (k, (name, _, _)) in entries.iter().enumerate() {
            let c = next + k as u64;
            let mark = is_mark(k, c) as usize;
            let len = dirent_len(name.len(), plus);
            stop = if used + len > size {
                Some(Stop::Size)
            } else if cursors + 1 + mark > room {
                Some(Stop::Cursors)
            } else if c >= u64::MAX - 1 {
                Some(Stop::Cookies)
            } else {
                None
            };
            if stop.is_some() {
                break;
            }
            (used, cursors, marks_n, n) = (used + len, cursors + 1 + mark, marks_n + mark, n + 1);
        }
        if n == 0 {
            return match stop {
                Some(_) if !out.is_empty() => Ok(()),
                Some(Stop::Size) => Err(too_small),
                Some(Stop::Cursors) => Err(ENOMEM),
                Some(Stop::Cookies) => Err(EIO),
                None => Ok(()),
            };
        }
        // Stage the cursors, then take references and emit.
        let (mut batch, mut marks) = (Vec::new(), Vec::new());
        batch.try_reserve_exact(n).map_err(|_| ENOMEM)?;
        marks.try_reserve_exact(marks_n).map_err(|_| ENOMEM)?;
        for (k, (name, _, _)) in entries.iter_mut().take(n).enumerate() {
            let c = next + k as u64;
            if is_mark(k, c) {
                marks.push((c, version, try_string(name)?));
            }
            batch.push((c, core::mem::take(name)));
        }
        let h = self.open_files.get_mut(&fh).ok_or(EBADF)?;
        h.marks.try_reserve(marks.len()).map_err(|_| ENOMEM)?;
        let mut sent = 0usize;
        for (k, (_, ino, kind)) in entries.iter().take(n).enumerate() {
            if plus {
                // Only an entry that goes out takes a lookup reference.
                match self.fs.add_lookup(*ino) {
                    Ok(attr) => put_entry(out, Some(&attr))?,
                    Err(e) if k == 0 => return Err(e),
                    Err(_) => break,
                }
            }
            put_dirent(out, *ino, batch[k].0, &batch[k].1, *kind)?;
            sent += 1;
        }
        batch.truncate(sent);
        let end = next + sent as u64;
        marks.retain(|m| m.0 < end);
        let added = batch.len() + marks.len();
        let h = self.open_files.get_mut(&fh).ok_or(EBADF)?;
        h.marks.append(&mut marks);
        h.batch = batch;
        h.next_cookie = end;
        h.last_version = version;
        self.cursor_count = self.cursor_count - old_batch + added;
        Ok(())
    }

    fn setattr(&mut self, req: &Req, now: u64, out: &mut Vec<u8>) -> Result<(), i32> {
        let b = &req.body;
        let sa = SetAttr {
            valid: u32_at(b, 0),
            size: u64_at(b, 16),
            atime: ts_at(b, 32, 56),
            mtime: ts_at(b, 40, 60),
            ctime: ts_at(b, 48, 64),
            mode: u32_at(b, 68),
        };
        reserve(out, ATTR_OUT)?;
        let attr = self.fs.setattr(req.node, &sa, now)?;
        put_attr_out(out, &attr)
    }

    fn create(&mut self, req: &Req, now: u64, out: &mut Vec<u8>) -> Result<(), i32> {
        let b = &req.body;
        let (flags, mode, umask) = (u32_at(b, 0), u32_at(b, 4), u32_at(b, 8));
        let name = last_name_at(b, 16)?;
        let access = access_mode(flags)?;
        reserve(out, ENTRY_OUT + OPEN_OUT)?;
        let fh = self.reserve_handle()?;
        let attr = self.fs.create(req.node, name, mode, umask, flags, now)?;
        if let Err(e) = self.add_handle(fh, OpenHandle::new(attr.ino, false, access)) {
            self.fs.release(attr.ino);
            self.fs.forget(attr.ino, 1);
            return Err(e);
        }
        put_entry(out, Some(&attr))?;
        put_open(out, fh)
    }

    fn open(&mut self, req: &Req, now: u64, dir: bool, out: &mut Vec<u8>) -> Result<(), i32> {
        let flags = u32_at(&req.body, 0);
        let access = if dir { 0 } else { access_mode(flags)? };
        reserve(out, OPEN_OUT)?;
        let fh = self.reserve_handle()?;
        if dir {
            self.fs.opendir(req.node)?;
        } else {
            self.fs.open(req.node, flags, now)?;
        }
        if let Err(e) = self.add_handle(fh, OpenHandle::new(req.node, dir, access)) {
            self.fs.release(req.node);
            return Err(e);
        }
        put_open(out, fh)
    }

    /// `READ`: `fh` must be a handle on this file not opened write-only, or
    /// 0 when the session negotiated `FUSE_NO_OPEN_SUPPORT` (the kernel then
    /// reads without opening); `EBADF` otherwise.
    fn read(&mut self, req: &Req, out: &mut Vec<u8>) -> Result<(), i32> {
        let b = &req.body;
        let (fh, offset, size) = (u64_at(b, 0), u64_at(b, 8), u32_at(b, 16).min(FS_MAX_IO));
        let handle_ok = match fh {
            0 => self.flags & init_flags::NO_OPEN_SUPPORT != 0,
            _ => self.open_files.get(&fh).is_some_and(|h| h.ino == req.node && !h.dir && h.access_mode != 1),
        };
        if !handle_ok {
            return Err(EBADF);
        }
        let len = self.fs.attr(req.node)?.size;
        let n = (size as usize).min(usize::try_from(len.saturating_sub(offset)).unwrap_or(usize::MAX));
        if n > req.max_payload {
            return Err(EIO);
        }
        reserve(out, n)?;
        out.resize(n, 0);
        let got = self.fs.read_into(req.node, offset, out)?;
        out.truncate(got);
        Ok(())
    }

    fn write(&mut self, req: &Req, now: u64, out: &mut Vec<u8>) -> Result<(), i32> {
        self.check_write(req)?;
        reserve(out, WRITE_OUT)?;
        let n = self.fs.write(req.node, u64_at(&req.body, 8), &req.body[40..], now)?;
        put_write_out(out, n)
    }

    fn rename(&mut self, req: &Req, now: u64, names_at: usize, flags: u32) -> Result<(), i32> {
        let (old, next) = name_at(&req.body, names_at)?;
        let new = last_name_at(&req.body, next)?;
        self.fs.rename(req.node, old, u64_at(&req.body, 0), new, flags, now)
    }

    /// `ACCESS` for the caller's uid and gid (the request header's). Every
    /// inode belongs to root (uid 0, gid 0), so owner/group/other apply as
    /// for root's files: root may read and write anything and execute a
    /// directory or anything with an execute bit; any other uid in group 0
    /// gets the group bits; anyone else the other bits. Supplementary groups
    /// are not sent by FUSE, so they never count.
    fn access(&mut self, req: &Req) -> Result<(), i32> {
        let mask = u32_at(&req.body, 0);
        if mask & !7 != 0 {
            return Err(EINVAL);
        }
        let attr = self.fs.attr(req.node)?;
        let denied = match (req.uid, req.gid) {
            (0, _) => mask & 1 != 0 && attr.kind != VfsKind::Dir && attr.mode & 0o111 == 0,
            (_, 0) => mask & !((attr.mode >> 3) & 7) != 0,
            _ => mask & !(attr.mode & 7) != 0,
        };
        if denied {
            Err(EACCES)
        } else {
            Ok(())
        }
    }

    /// Serves one whole request into `out`; `None` for requests that get no reply.
    pub(super) fn handle(&mut self, req: &Req, out: &mut Vec<u8>, now: u64) -> Option<Result<(), i32>> {
        let (node, b) = (req.node, &req.body[..]);
        match req.opcode {
            op::FORGET => {
                if self.mounted && b.len() == 8 {
                    self.fs.forget(node, u64_at(b, 0));
                }
                return None;
            }
            op::INTERRUPT => return None,
            op::INIT if b.len() >= min_body(op::INIT) => return Some(self.init(req, out)),
            _ => {}
        }
        if let Err(e) = self.check(req) {
            return Some(Err(e));
        }
        let fs = &mut self.fs;
        Some(match req.opcode {
            op::DESTROY => {
                self.end_session();
                Ok(())
            }
            op::LOOKUP => last_name_at(b, 0).and_then(|name| fs.lookup_ref(node, name)).and_then(|a| put_entry(out, a.as_ref())),
            op::GETATTR => fs.attr(node).and_then(|a| put_attr_out(out, &a)),
            op::FLUSH | op::FSYNC => self.check_fh(node, u64_at(b, 0), false).and_then(|_| self.fs.attr(node)).map(|_| ()),
            op::FSYNCDIR => self.check_fh(node, u64_at(b, 0), true).and_then(|_| self.fs.attr(node)).map(|_| ()),
            op::ACCESS => self.access(req),
            op::SETATTR => self.setattr(req, now, out),
            op::READLINK => fs.read_link(node).and_then(|t| {
                reserve(out, t.len())?;
                out.extend_from_slice(t.as_bytes());
                Ok(())
            }),
            op::SYMLINK => name_at(b, 0)
                .and_then(|(name, next)| Ok((name, target_at(b, next)?)))
                .and_then(|(name, target)| fs.symlink(node, name, target, now))
                .and_then(|a| put_entry(out, Some(&a))),
            op::MKNOD | op::LINK => Err(EPERM),
            op::MKDIR => last_name_at(b, 8)
                .and_then(|name| fs.mkdir(node, name, u32_at(b, 0), u32_at(b, 4), now))
                .and_then(|a| put_entry(out, Some(&a))),
            op::UNLINK => last_name_at(b, 0).and_then(|name| fs.unlink(node, name, now)),
            op::RMDIR => last_name_at(b, 0).and_then(|name| fs.rmdir(node, name, now)),
            op::RENAME => self.rename(req, now, 8, 0),
            op::RENAME2 => self.rename(req, now, 16, u32_at(b, 8)),
            op::OPEN => self.open(req, now, false, out),
            op::OPENDIR => self.open(req, now, true, out),
            op::RELEASE => self.release(node, b, false),
            op::RELEASEDIR => self.release(node, b, true),
            op::READ => self.read(req, out),
            op::WRITE => self.write(req, now, out),
            op::STATFS => put_statfs(out, fs.limits(), fs.used_overlay_bytes(), fs.overlay_inode_count()),
            op::CREATE => self.create(req, now, out),
            op::READDIR => self.readdir(req, false, out),
            op::READDIRPLUS => self.readdir(req, true, out),
            _ => Err(ENOSYS),
        })
    }

    /// Takes back what a successful reply carried when it cannot reach the
    /// guest: its lookup references and the handle it opened.
    pub(super) fn undo_reply(&mut self, opcode: u32, payload: &[u8]) {
        match opcode {
            op::LOOKUP | op::MKDIR | op::SYMLINK | op::CREATE => {
                let ino = u64_at(payload, 0);
                if opcode == op::CREATE {
                    self.drop_handle(u64_at(payload, ENTRY_OUT));
                }
                if ino != 0 {
                    self.fs.forget(ino, 1);
                }
            }
            op::OPEN | op::OPENDIR => self.drop_handle(u64_at(payload, 0)),
            op::READDIRPLUS => {
                let mut at = 0;
                while at + ENTRY_OUT + DIRENT_HEADER <= payload.len() {
                    let ino = u64_at(payload, at);
                    if ino != 0 {
                        self.fs.forget(ino, 1);
                    }
                    at += dirent_len(u32_at(payload, at + ENTRY_OUT + 16) as usize, true);
                }
            }
            _ => {}
        }
    }
}
